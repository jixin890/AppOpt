use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::ffi::CString;
use std::fs;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use crate::{lock_ignore_poison, CONFIG_UPDATED, MAX_PKG_LEN, MAX_THREAD_LEN};
use crate::cpuset::{ensure_cpuset_dir, parse_cpu_spec, CpuSet, CpuTopology};

pub static INOTIFY_SUPPORTED: AtomicBool = AtomicBool::new(false);
pub static INOTIFY_FD: AtomicI32 = AtomicI32::new(-1);
pub static INOTIFY_WD: AtomicI32 = AtomicI32::new(-1);

/// 运行时可调参数，web 端热更新
pub static CHECK_INTERVAL: AtomicU64 = AtomicU64::new(2);
pub static FORCE_RELOAD: AtomicBool = AtomicBool::new(false);
pub static CONFIG_FILE: Mutex<String> = Mutex::new(String::new());

/// 运行模式：false=default（全绑定），true=asoul（游戏只识别不绑定，日常不变）
pub static RUN_MODE_ASOUL: AtomicBool = AtomicBool::new(false);

/// 游戏名单 gamelist.prop（模块目录，包名一行，# 注释），mtime 判变热重载
static GAMELIST: std::sync::LazyLock<Mutex<(i64, Arc<HashSet<String>>)>> =
    std::sync::LazyLock::new(|| Mutex::new((-1, Arc::new(HashSet::new()))));

pub fn game_pkgs() -> Arc<HashSet<String>> {
    // 2 秒 TTL：is_game_pkg 在每线程 task_apply/周期同步都调
    // 本函数，旧实现每次都 metadata("./gamelist.prop")，
    // 数千线程一轮就是数千次文件系统调用。名单编辑最多
    // 迟滞 2 秒生效。
    static LAST_CHECK_MS: AtomicU64 = AtomicU64::new(0);
    let now_ms = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    if now_ms.saturating_sub(LAST_CHECK_MS.load(Ordering::Relaxed)) < 2000 {
        return lock_ignore_poison(&GAMELIST).1.clone();
    }
    LAST_CHECK_MS.store(now_ms, Ordering::Relaxed);
    let gamelist_path = module_dir()
        .map(|d| d.join("gamelist.prop"))
        .unwrap_or_else(|| PathBuf::from("./gamelist.prop"));
    let mtime = fs::metadata(&gamelist_path)
        .and_then(|m| m.modified())
        .and_then(|t| t.duration_since(UNIX_EPOCH).map_err(|_| std::io::Error::other("mtime")))
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(-2);
    let mut guard = lock_ignore_poison(&GAMELIST);
    if guard.0 != mtime {
        let pkgs = fs::read_to_string(&gamelist_path)
            .map(|text| {
                text.strip_prefix('\u{feff}').unwrap_or(&text).lines()
                    .map(|l| strip_comment(l.trim()).trim().to_string())
                    .filter(|l| !l.is_empty() && !l.starts_with('#'))
                    .collect()
            })
            .unwrap_or_default();
        *guard = (mtime, Arc::new(pkgs));
    }
    guard.1.clone()
}

/// 引擎线程名识别（Unity/UE/Cocos 等游戏引擎特征线程）
pub fn is_engine_thread(comm: &str) -> bool {
    matches!(
        comm,
        "UnityMain"
            | "UnityChoreographer"
            | "UnityGfxDeviceW"
            | "GameThread"
            | "RHIThread"
            | "UnrealThread"
            | "Cocos2dxRenderer"
            | "GodotMain"
            | "libunity.so"
    ) || comm.starts_with("Unity")
}

/// 名单命中：精确相等，或条目以 '.' 结尾且包名以其为前缀
/// （gamelist 头注释承诺的前缀语义；补点边界防 com.Yostar
/// 误伤 com.YostarXYZ）。旧实现只精确匹配，前缀行全是死行。
pub fn gamelist_match(pkgs: &HashSet<String>, pkg: &str) -> bool {
    (pkgs.contains(pkg) && !pkg.ends_with('.'))
        || pkgs
            .iter()
            .any(|e| e.ends_with('.') && pkg.len() > e.len() && pkg.starts_with(e.as_str()))
}

/// 是否游戏包：名单命中或当前线程为引擎线程
pub fn is_game_pkg(pkg: &str, comm: &str) -> bool {
    is_engine_thread(comm) || gamelist_match(&game_pkgs(), pkg)
}

/// 规则修饰符：`hp-core;独占;nice=-20` / `p-core;选举` / `e-core;隔离;rt=10`
#[derive(Clone, Copy, Default)]
pub struct RuleMods {
    pub exclusive: bool,
    pub elect: bool,
    pub isolate: bool,
    pub nice: Option<i32>,
    pub rt: Option<i32>,
}

impl RuleMods {
    pub fn merge(&mut self, other: &RuleMods) {
        self.exclusive |= other.exclusive;
        self.elect |= other.elect;
        self.isolate |= other.isolate;
        self.nice = match (self.nice, other.nice) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        self.rt = match (self.rt, other.rt) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
    }

    pub fn suffix(&self) -> String {
        let mut s = String::new();
        if self.exclusive {
            s.push_str(";独占");
        }
        if self.elect {
            s.push_str(";选举");
        }
        if self.isolate {
            s.push_str(";隔离");
        }
        if let Some(n) = self.nice {
            s.push_str(&format!(";nice={}", n));
        }
        if let Some(r) = self.rt {
            s.push_str(&format!(";rt={}", r));
        }
        s
    }
}

/// 拆 CPU 规格与修饰符，未知修饰符/数值越界返回 None
pub fn split_mods(spec: &str) -> Option<(&str, RuleMods)> {
    let mut parts = spec.split(';');
    let cpu_part = parts.next()?.trim();
    let mut mods = RuleMods::default();
    for part in parts {
        let p = part.trim();
        match p {
            "独占" => mods.exclusive = true,
            "选举" => mods.elect = true,
            "隔离" => mods.isolate = true,
            _ => {
                if let Some(v) = p.strip_prefix("nice=") {
                    let n: i32 = v.trim().parse().ok()?;
                    if !(-20..=19).contains(&n) {
                        return None;
                    }
                    mods.nice = Some(n);
                } else if let Some(v) = p.strip_prefix("rt=") {
                    let r: i32 = v.trim().parse().ok()?;
                    if !(1..=99).contains(&r) {
                        return None;
                    }
                    mods.rt = Some(r);
                } else {
                    return None;
                }
            }
        }
    }
    Some((cpu_part, mods))
}

pub struct AffinityRule {
    pub pkg: String,
    pub thread: String,
    pub thread_pattern: CString,
    pub cpuset_dir: String,
    pub cpus: CpuSet,
    pub mods: RuleMods,
    /// 独占/选举保留的强核（解析后分配，尽量互不冲突）
    pub reserved: Option<usize>,
}

pub struct AppConfig {
    pub rules: Vec<AffinityRule>,
    /// 包名 -> rules 下标（线程匹配只扫本包规则，原全表 7.6k 条逐事件扫描拖慢应用打开）
    pub rules_by_pkg: HashMap<String, Vec<usize>>,
    /// 包名 -> 应用名（行尾注释 `# 应用名` 或分组注释 `# @app 应用名`）
    pub names: HashMap<String, String>,
    pub pkgs: HashSet<String>,
    pub has_thread_rules: HashSet<String>,
    /// 包 -> 独占/选举保留核（其余线程钳共享核避开）
    pub reserved_by_pkg: HashMap<String, Vec<usize>>,
    pub all_reserved: Vec<usize>,
    pub topo: CpuTopology,
}

impl AppConfig {
    /// 空配置：初始配置损坏/不可读时守护照常启动（Web 可用、
    /// 用户修好文件后热重载生效），不再直接退出致 8889 无响应
    pub fn empty(topo: CpuTopology) -> Self {
        Self {
            rules: Vec::new(),
            rules_by_pkg: HashMap::new(),
            names: HashMap::new(),
            pkgs: HashSet::new(),
            has_thread_rules: HashSet::new(),
            reserved_by_pkg: HashMap::new(),
            all_reserved: Vec::new(),
            topo,
        }
    }
}

pub static CURRENT_CONFIG: Mutex<Option<Arc<AppConfig>>> = Mutex::new(None);

pub static PARSE_FAILS: AtomicUsize = AtomicUsize::new(0);

/// 模块目录 = 守护进程工作目录（service.sh 先 cd $MODDIR 再启动）。
/// 覆盖安装立即启动时 cwd 是暂存目录 modules_update/<id>，管理器
/// 重启/迁移后该目录消失，cwd 甚至已删除（getcwd 失败）——此时
/// 返回 None，路径解析改走固定模块目录候选，不再整体失效。
pub fn module_dir() -> Option<PathBuf> {
    std::env::current_dir().ok()?.canonicalize().ok()
}

/// 本模块固定目录（Magisk/KSU/APatch 均为 /data/adb 下）
pub const MODULE_DIR_CANONICAL: &str = "/data/adb/modules/AppOpt_Jixin";
pub const MODULE_DIR_STAGING: &str = "/data/adb/modules_update/AppOpt_Jixin";

/// modules/<id> <-> modules_update/<id> 对应目录（同前缀、同 id）。
/// 不是这种形态返回 None。
pub(crate) fn counterpart_module_dir(dir: &Path) -> Option<PathBuf> {
    let id = dir.file_name()?;
    if id == "." || id == ".." {
        return None;
    }
    let parent = dir.parent()?;
    let other = match parent.file_name()?.to_str()? {
        "modules" => "modules_update",
        "modules_update" => "modules",
        _ => return None,
    };
    Some(parent.parent()?.join(other).join(id))
}

/// 是否暂存目录形态 modules_update/<id>
fn is_staging_dir(dir: &Path) -> bool {
    dir.parent()
        .and_then(|p| p.file_name())
        .is_some_and(|n| n == "modules_update")
}

/// 规范化模块目录：modules_update/<id> 映射到 modules/<id>，
/// 其余原样。v255 根治：暂存路径被存进 AppOpt.json 后，迁移后
/// 重载恒报不可读——规范化后保存的永远是正式目录路径。
fn canonical_module_dir(dir: &Path) -> PathBuf {
    if is_staging_dir(dir) {
        counterpart_module_dir(dir).unwrap_or_else(|| dir.to_path_buf())
    } else {
        dir.to_path_buf()
    }
}

/// 允许的模块目录集合（安全边界）：当前 cwd、其 modules/
/// modules_update 对应目录、本模块固定正式/暂存目录。
/// 其它模块目录（如 modules/Other）不在集合内，一律拒绝。
fn allowed_module_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let push = |d: PathBuf, dirs: &mut Vec<PathBuf>| {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    };
    if let Some(cwd) = module_dir() {
        if let Some(cp) = counterpart_module_dir(&cwd) {
            push(cp, &mut dirs);
        }
        push(cwd, &mut dirs);
    }
    push(PathBuf::from(MODULE_DIR_CANONICAL), &mut dirs);
    push(PathBuf::from(MODULE_DIR_STAGING), &mut dirs);
    dirs
}

/// 目录是否在允许集合内：词法相等，或 canonicalize 后相等
/// （/data/adb 等上层符号链接时两边同口径比较）。
fn dir_allowed(dir: &Path, allowed: &[PathBuf]) -> bool {
    if allowed.iter().any(|a| a == dir) {
        return true;
    }
    let Ok(canon) = dir.canonicalize() else {
        return false;
    };
    allowed.iter().any(|a| {
        a == &canon || a.canonicalize().is_ok_and(|ac| ac == canon)
    })
}

fn valid_config_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".conf")
        && !matches!(lower.as_str(), "appopt.json" | "gamelist.prop" | "module.prop")
}

/// 把 config_file 限制在模块目录内，返回规范化绝对路径；越界/非法返回 None。
/// v255：modules_update/<id> 自动映射 modules/<id>（保存路径规范化到
/// 正式目录）；仅当正式目录文件尚不存在、而守护正从暂存目录运行且
/// 暂存文件可读时（全新安装未重启），才暂用暂存路径——迁移后重载
/// 回退会再切到正式目录。相对路径含 .. 一律拒绝；已存在文件按
/// canonicalize 判定（防符号链接逃逸到模块目录外）。
pub fn resolve_config_path(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() || s.len() >= 256 || s.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let p = Path::new(s);
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return None;
    }
    let cwd = module_dir();
    let allowed = allowed_module_dirs();
    // 意图目录：绝对路径取其父目录；相对路径取 cwd（cwd 已删除时
    // 取固定正式目录）；相对路径只允许模块根目录下单文件。
    let (intended_dir, file_name) = if p.is_absolute() {
        let name = p.file_name()?.to_os_string();
        (p.parent()?.to_path_buf(), name)
    } else {
        let mut comps = p.components().filter(|c| !matches!(c, Component::CurDir));
        let name = comps.next()?.as_os_str().to_os_string();
        if comps.next().is_some() {
            return None;
        }
        let dir = cwd.clone().unwrap_or_else(|| PathBuf::from(MODULE_DIR_CANONICAL));
        (dir, name)
    };
    if file_name == "." || file_name == ".." {
        return None;
    }
    let name_str = file_name.to_string_lossy();
    if !valid_config_name(&name_str) {
        return None;
    }
    if !dir_allowed(&intended_dir, &allowed) {
        return None;
    }
    // 候选目录按优先序：规范化正式目录、意图目录、对应目录、cwd、固定目录
    let mut cand_dirs: Vec<PathBuf> = Vec::new();
    let push_dir = |d: PathBuf, v: &mut Vec<PathBuf>| {
        if dir_allowed(&d, &allowed) && !v.contains(&d) {
            v.push(d);
        }
    };
    push_dir(canonical_module_dir(&intended_dir), &mut cand_dirs);
    push_dir(intended_dir.clone(), &mut cand_dirs);
    if let Some(cp) = counterpart_module_dir(&intended_dir) {
        push_dir(cp, &mut cand_dirs);
    }
    if let Some(c) = &cwd {
        push_dir(canonical_module_dir(c), &mut cand_dirs);
        push_dir(c.clone(), &mut cand_dirs);
    }
    push_dir(PathBuf::from(MODULE_DIR_CANONICAL), &mut cand_dirs);
    push_dir(PathBuf::from(MODULE_DIR_STAGING), &mut cand_dirs);

    // 已存在文件优先（正式目录在前）；符号链接逃逸出允许目录一律拒绝，
    // 不回退到其它候选掩盖越界指向。
    for dir in &cand_dirs {
        let cand = dir.join(&file_name);
        if let Ok(canon) = cand.canonicalize() {
            if canon.is_dir() {
                continue;
            }
            let parent = canon.parent()?;
            if !dir_allowed(parent, &allowed) {
                return None;
            }
            return canon.to_str().map(str::to_string);
        }
    }
    // 文件尚不存在：守护正从暂存目录运行且意图是暂存/相对路径时，
    // 先在暂存目录建/用（全新安装正式目录还不存在，映射过去会读空）；
    // 其余情况一律规范化到正式目录。
    let cwd_is_staging = cwd.as_deref().is_some_and(is_staging_dir);
    let chosen_dir = if cwd_is_staging && is_staging_dir(&intended_dir) {
        intended_dir
    } else {
        canonical_module_dir(&intended_dir)
    };
    chosen_dir.join(&file_name).to_str().map(str::to_string)
}

/// 同名模块目录候选（重载不可读时回退）：当前路径的正式/暂存
/// 对应路径、cwd 下同名文件、固定正式/暂存目录同名文件。
/// 全部经允许目录过滤，其它模块的路径不会被生成或尝试。
fn config_candidates(current: &str) -> Vec<String> {
    let allowed = allowed_module_dirs();
    let cur = Path::new(current.trim());
    let Some(file_name) = cur.file_name() else {
        return Vec::new();
    };
    if !valid_config_name(&file_name.to_string_lossy()) {
        return Vec::new();
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    let push_dir = |d: PathBuf, v: &mut Vec<PathBuf>| {
        if dir_allowed(&d, &allowed) && !v.contains(&d) {
            v.push(d);
        }
    };
    if let Some(parent) = cur.parent() {
        // 现保存路径经 resolve 校验入内存，其正式/暂存对应目录
        // 同为本模块目录：cwd 已删除时允许集合只剩固定路径，
        // 对应目录须从现路径本身推导（限本模块 id，防 Other 串入）
        if parent.file_name().is_some_and(|n| n == "AppOpt_Jixin") {
            for d in [
                canonical_module_dir(parent),
                parent.to_path_buf(),
            ] {
                if !dirs.contains(&d) {
                    dirs.push(d);
                }
            }
            if let Some(cp) = counterpart_module_dir(parent) {
                if !dirs.contains(&cp) {
                    dirs.push(cp);
                }
            }
        } else {
            push_dir(canonical_module_dir(parent), &mut dirs);
            push_dir(parent.to_path_buf(), &mut dirs);
            if let Some(cp) = counterpart_module_dir(parent) {
                push_dir(cp, &mut dirs);
            }
        }
    }
    if let Some(cwd) = module_dir() {
        push_dir(canonical_module_dir(&cwd), &mut dirs);
        push_dir(cwd, &mut dirs);
    }
    push_dir(PathBuf::from(MODULE_DIR_CANONICAL), &mut dirs);
    push_dir(PathBuf::from(MODULE_DIR_STAGING), &mut dirs);
    dirs.iter()
        .filter_map(|d| d.join(file_name).to_str().map(str::to_string))
        .collect()
}

/// 当前配置路径（规则编辑用）：现路径可读直接用；不可读时回退
/// 同名模块目录候选并更新保存路径，避免编辑写进已迁移的暂存目录。
pub fn config_file_for_edit() -> String {
    let current = lock_ignore_poison(&CONFIG_FILE).clone();
    if fs::metadata(&current).is_ok_and(|m| m.is_file()) {
        return current;
    }
    for cand in config_candidates(&current) {
        if cand != current && fs::metadata(&cand).is_ok_and(|m| m.is_file()) {
            adopt_config_path(&cand);
            return cand;
        }
    }
    current
}

/// 采用新配置路径：更新内存保存路径、落盘设置、触发 inotify
/// 重新监听（loader 线程消费 FORCE_RELOAD 时 rewatch 新文件）。
fn adopt_config_path(path: &str) {
    {
        let mut guard = lock_ignore_poison(&CONFIG_FILE);
        if *guard == path {
            return;
        }
        eprintln!("配置路径已切换: {} -> {}", guard, path);
        *guard = path.to_string();
    }
    FORCE_RELOAD.store(true, Ordering::Release);
    // 落盘失败不回滚内存路径（下次保存/重启映射仍会规范化），
    // 但必须留日志，不静默假保存。
    if !crate::web::settings_save() {
        eprintln!("警告: 配置路径 {} 已生效但落盘 AppOpt.json 失败", path);
    }
}

/// 校验 CPU 规格形态
pub fn spec_like(s: &str) -> bool {
    let Some((cpu_part, _)) = split_mods(s) else {
        return false;
    };
    let mut any = false;
    for part in cpu_part.split(',') {
        let t = part.trim();
        if t.is_empty() {
            continue;
        }
        any = true;
        let ok = matches!(t, "e-core" | "p-core" | "hp-core" | "hp1-core" | "hp2-core" | "hp3-core" | "all-core")
            || t.bytes().all(|b| b.is_ascii_digit())
            || t.split_once('-').is_some_and(|(a, b)| {
                !a.is_empty()
                    && !b.is_empty()
                    && a.bytes().all(|b| b.is_ascii_digit())
                    && b.bytes().all(|b| b.is_ascii_digit())
            });
        if !ok {
            return false;
        }
    }
    any
}

pub fn comment_at(s: &str) -> Option<usize> {
    let mut prev_ws = false;
    let mut depth = 0i32;
    for (i, c) in s.char_indices() {
        // 线程名 {} 内的 # 不是注释(如 {BG Thread #?})；
        // 但块开头行尾 `{ # 注释` 的 # 是注释（{ 后只有空白）
        let block_open_comment = depth == 1 && prev_ws
            && s[..i].trim_end().ends_with('{');
        if (depth == 0 || block_open_comment) && prev_ws
            && (c == '#' || (c == '/' && s[i..].starts_with("//")))
        {
            return Some(s[..i].trim_end().len());
        }
        match c {
            '{' => depth += 1,
            '}' => depth = (depth - 1).max(0),
            _ => {}
        }
        prev_ws = c.is_whitespace();
    }
    None
}

pub fn strip_comment(s: &str) -> &str {
    &s[..comment_at(s).unwrap_or(s.len())]
}

/// 行尾注释里的应用名：`规则 # 微信` / `规则 // 微信`，可带 @app / 应用: 前缀。
/// 注释即应用名（最终格式），过长/含控制字符视为普通注释不收。
pub fn comment_name(s: &str) -> Option<String> {
    let at = comment_at(s)?;
    let raw = s[at..].trim_start();
    let text = raw.strip_prefix('#').or_else(|| raw.strip_prefix("//"))?.trim();
    clean_app_name(text)
}

/// 分组注释行应用名：仅 `# @app 微信` / `# 应用: 微信` 形式，避免普通注释误认
pub fn group_comment_name(s: &str) -> Option<String> {
    let t = s.trim();
    let text = t.strip_prefix('#').or_else(|| t.strip_prefix("//"))?.trim();
    let rest = text
        .strip_prefix("@app")
        .or_else(|| text.strip_prefix("应用:"))
        .or_else(|| text.strip_prefix("应用："))?
        .trim();
    clean_app_name(rest)
}

fn clean_app_name(text: &str) -> Option<String> {
    let mut text = text.trim();
    if let Some(r) = text.strip_prefix("@app") {
        text = r.trim();
    }
    if let Some(r) = text.strip_prefix("应用:").or_else(|| text.strip_prefix("应用：")) {
        text = r.trim();
    }
    (!text.is_empty()
        && text.len() <= 64
        && !text.bytes().any(|b| b < 0x20 || b == 0x7f))
        .then(|| text.to_string())
}

/// 定位规格分隔的 '='：修饰符 nice=/rt= 自带 '='，不能用 rfind；
/// 取第一个使右侧构成合法 CPU 规格（可带修饰符/尾随 {）的 '='。
pub fn spec_eq(s: &str) -> Option<usize> {
    s.match_indices('=').find_map(|(eq, _)| {
        let rhs = s[eq + 1..].trim().trim_end_matches('{').trim();
        spec_like(rhs).then_some(eq)
    })
}

pub fn split_rule_line(p: &str) -> Option<(&str, &str, bool)> {
    let p = strip_comment(p);
    fn kv(s: &str) -> Option<(&str, &str)> {
        spec_eq(s)
            .or_else(|| s.rfind('='))
            .map(|eq| (s[..eq].trim(), s[eq + 1..].trim()))
            .filter(|(k, _)| !k.is_empty())
    }
    p.match_indices('}')
        .find_map(|(cb, _)| kv(&p[..cb]).map(|(k, v)| (k, v, true)))
        .or_else(|| kv(p).map(|(k, v)| (k, v, false)))
}

pub fn close_like(p: &str) -> bool {
    p.strip_prefix('}').is_some_and(|r| {
        r.is_empty() || r.starts_with(char::is_whitespace) || r.starts_with('#') || r.starts_with("//")
    })
}

pub fn split_single_line(body: &str) -> Option<(&str, &str, &str)> {
    let eq = spec_eq(body).or_else(|| body.rfind('='))?;
    let cpus = body[eq + 1..].trim();
    let left = body[..eq].trim_end().strip_suffix('}')?.trim_end();
    let ob = left.find('{')?;
    let (pkg, thread) = (left[..ob].trim(), left[ob + 1..].trim());
    (!pkg.is_empty() && !thread.is_empty()).then_some((pkg, thread, cpus))
}

pub enum OuterLine<'a> {
    Rule { pkg: &'a str, cpus: &'a str, open: bool },
    BareOpen { pkg: &'a str },
    Pending { pkg: &'a str },
    Single { pkg: &'a str, thread: &'a str, cpus: &'a str, open: bool },
    Junk,
}

pub fn parse_outer(p: &str) -> OuterLine<'_> {
    let p = strip_comment(p);
    let (open, body) = match p.strip_suffix('{') {
        Some(b) => (true, b.trim_end()),
        None => (false, p),
    };
    if let Some((pkg, thread, cpus)) = split_single_line(body) {
        return OuterLine::Single { pkg, thread, cpus, open };
    }
    if !open && close_like(body) {
        return OuterLine::Junk;
    }
    match spec_eq(body).or_else(|| body.rfind('=')) {
        Some(eq) => {
            let (pkg, cpus) = (body[..eq].trim(), body[eq + 1..].trim());
            if cpus.is_empty() {
                return if open {
                    OuterLine::BareOpen { pkg }
                } else {
                    OuterLine::Pending { pkg }
                };
            }
            OuterLine::Rule { pkg, cpus, open }
        }
        None => {
            if open {
                OuterLine::BareOpen { pkg: body }
            } else {
                OuterLine::Pending { pkg: body }
            }
        }
    }
}

fn add_rule(
    rules: &mut Vec<AffinityRule>,
    index: &mut HashMap<String, Vec<usize>>,
    topo: &CpuTopology,
    pkg: &str,
    thread: &str,
    cpus_spec: &str,
) -> bool {
    if pkg.is_empty() || pkg.len() >= MAX_PKG_LEN || thread.len() >= MAX_THREAD_LEN {
        return false;
    }
    if pkg.bytes().chain(thread.bytes()).any(|b| b < 0x20 || b == 0x7f) {
        return false;
    }
    if !spec_like(cpus_spec) {
        return false;
    }
    let (cpu_part, mods) = split_mods(cpus_spec).unwrap();
    let set = parse_cpu_spec(cpu_part, topo);
    if set.count() == 0 {
        return false;
    }
    // ensure 内含父组自愈 + 子组 cpus 内容校验/重建，不再直建空组
    let cpuset_dir = if thread.is_empty() {
        ensure_cpuset_dir(&set, topo)
    } else {
        String::new()
    };
    // 同 LHS（包名+线程名）重复规则后写覆盖，不累加。
    // 经包名索引只在本包规则内找：旧实现每条规则全表线性
    // 扫描，7500+ 条规则解析是 O(n²) 数千万次字符串比较，
    // 初始加载与每次热重载都白烧一截 CPU（开机正撞桌面）
    if let Some(idxs) = index.get(pkg) {
        if let Some(&i) = idxs.iter().find(|&&i| rules[i].thread == thread) {
            rules[i].cpus = set;
            rules[i].cpuset_dir = cpuset_dir;
            rules[i].mods = mods;
            return true;
        }
    }
    index.entry(pkg.to_string()).or_default().push(rules.len());
    rules.push(AffinityRule {
        pkg: pkg.to_string(),
        thread: thread.to_string(),
        thread_pattern: CString::new(thread).unwrap_or_default(),
        cpuset_dir,
        cpus: set,
        mods,
        reserved: None,
    });
    true
}

/// 配置加载失败分类（v255 区分透出，不再笼统报
/// "不可读或解析失败"）：不可读可触发同名候选回退，
/// 解析失败保留旧配置且不回退掩盖坏文件。
#[derive(Debug)]
pub enum ConfigLoadError {
    /// 文件不存在/无权限/IO 错误，附路径与系统错误
    Unreadable(String),
    /// 文件可读但内容无效（非法 UTF-8 或 0 条有效规则）
    Parse(String),
}

impl std::fmt::Display for ConfigLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigLoadError::Unreadable(m) => write!(f, "配置文件不可读：{}", m),
            ConfigLoadError::Parse(m) => write!(f, "配置文件解析失败：{}", m),
        }
    }
}

/// 加载配置文件：Ok(Some)=新配置，Ok(None)=mtime 未变化，
/// Err 区分不可读/解析失败。
pub fn load_config_detailed(
    config_file: &str,
    topo: &CpuTopology,
    last_mtime: &mut i64,
) -> Result<Option<AppConfig>, ConfigLoadError> {
    let metadata = fs::metadata(config_file).map_err(|e| {
        ConfigLoadError::Unreadable(format!("{}（{}）", config_file, e))
    })?;
    if !metadata.is_file() {
        return Err(ConfigLoadError::Unreadable(format!(
            "{}（不是普通文件）",
            config_file
        )));
    }
    let mtime = metadata
        .modified()
        .and_then(|t| {
            t.duration_since(UNIX_EPOCH)
                .map_err(|_| io::Error::other("mtime 早于纪元"))
        })
        .map_err(|e| ConfigLoadError::Unreadable(format!("{}（{}）", config_file, e)))?
        .as_nanos() as i64;

    if *last_mtime == mtime && *last_mtime != -1 {
        return Ok(None);
    }

    let content = fs::read_to_string(config_file).map_err(|e| {
        if e.kind() == io::ErrorKind::InvalidData {
            ConfigLoadError::Parse(format!("{}（不是合法 UTF-8 文本）", config_file))
        } else {
            ConfigLoadError::Unreadable(format!("{}（{}）", config_file, e))
        }
    })?;
    let content = content.strip_prefix('\u{feff}').map(str::to_string).unwrap_or(content);

    let mut rules: Vec<AffinityRule> = Vec::new();
    let mut rule_index: HashMap<String, Vec<usize>> = HashMap::new();
    let mut names: HashMap<String, String> = HashMap::new();
    let mut pending_name: Option<String> = None;
    let mut fail_cnt: usize = 0;
    let mut cur_pkg = String::new();
    let mut pending_pkg = String::new();
    let mut in_block = false;

    for line in content.lines() {
        let p = line.trim();
        if p.is_empty() {
            continue;
        }
        if p.starts_with('#') || p.starts_with("//") {
            if let Some(n) = group_comment_name(p) {
                pending_name = Some(n);
            }
            continue;
        }
        // 行尾注释应用名优先，分组注释次之；首条命中该包的规则定名，后写覆盖
        let inline_name = comment_name(p);
        let record_name = |names: &mut HashMap<String, String>, pkg: &str| {
            if let Some(n) = inline_name.clone().or_else(|| pending_name.clone()) {
                names.insert(pkg.to_string(), n);
            }
        };

        if in_block {
            if close_like(p) {
                in_block = false;
                cur_pkg.clear();
                continue;
            }
            match split_rule_line(p) {
                Some((thread, cpus, closed)) => {
                    if add_rule(&mut rules, &mut rule_index, topo, &cur_pkg, thread, cpus) {
                        let pkg = cur_pkg.clone();
                        record_name(&mut names, &pkg);
                    } else {
                        fail_cnt += 1;
                    }
                    if closed {
                        in_block = false;
                        cur_pkg.clear();
                    }
                }
                None => {
                    fail_cnt += 1;
                    if p.contains('}') {
                        in_block = false;
                        cur_pkg.clear();
                    }
                }
            }
            continue;
        }

        match parse_outer(p) {
            OuterLine::Single { pkg, thread, cpus, open } => {
                if !pending_pkg.is_empty() {
                    fail_cnt += 1;
                }
                pending_pkg.clear();
                if add_rule(&mut rules, &mut rule_index, topo, pkg, thread, cpus) {
                    record_name(&mut names, pkg);
                    pending_name = None;
                } else {
                    fail_cnt += 1;
                }
                if open {
                    cur_pkg = pkg.to_string();
                    in_block = true;
                }
            }
            OuterLine::Rule { pkg, cpus, open } => {
                if !pending_pkg.is_empty() {
                    fail_cnt += 1;
                }
                if add_rule(&mut rules, &mut rule_index, topo, pkg, "", cpus) {
                    record_name(&mut names, pkg);
                    pending_name = None;
                } else {
                    fail_cnt += 1;
                }
                if open {
                    cur_pkg = pkg.to_string();
                    in_block = true;
                }
                pending_pkg.clear();
            }
            OuterLine::BareOpen { pkg } => {
                let owner = if !pkg.is_empty() {
                    if !pending_pkg.is_empty() {
                        fail_cnt += 1;
                    }
                    pkg.to_string()
                } else {
                    pending_pkg.clone()
                };
                if owner.is_empty() {
                    fail_cnt += 1;
                    continue;
                }
                record_name(&mut names, &owner);
                pending_name = None;
                cur_pkg = owner;
                pending_pkg.clear();
                in_block = true;
            }
            OuterLine::Pending { pkg } => {
                if !pending_pkg.is_empty() {
                    fail_cnt += 1;
                }
                pending_pkg = pkg.to_string();
            }
            OuterLine::Junk => {
                fail_cnt += 1;
                pending_pkg.clear();
            }
        }
    }

    if in_block || !pending_pkg.is_empty() {
        fail_cnt += 1;
    }

    *last_mtime = mtime;
    PARSE_FAILS.store(fail_cnt, Ordering::Relaxed);

    // 全量解析失败（有内容但 0 条有效规则）：报错，热重载保留旧配置不替换；
    // 空文件/纯注释（fail_cnt==0）视为用户主动清空，正常生效。
    if rules.is_empty() && fail_cnt > 0 {
        return Err(ConfigLoadError::Parse(format!(
            "{}（{} 行无效、0 条有效规则，保留旧配置）",
            config_file, fail_cnt
        )));
    }

    // 独占/选举保留强核分配：优先规则集∩hp 的最高核，多规则尽量错开
    let mut used: Vec<usize> = Vec::new();
    for rule in rules.iter_mut() {
        if !(rule.mods.exclusive || rule.mods.elect) {
            continue;
        }
        let strong = rule.cpus.intersect(&topo.hp_core);
        let pool = if strong.count() > 0 { strong } else { rule.cpus };
        let pick = (0..crate::cpuset::CPU_SETSIZE)
            .rev()
            .filter(|&c| pool.is_set(c))
            .find(|c| !used.contains(c))
            .or_else(|| pool.highest());
        rule.reserved = pick;
        if let Some(c) = pick {
            if !used.contains(&c) {
                used.push(c);
            }
        }
    }
    let mut reserved_by_pkg: HashMap<String, Vec<usize>> = HashMap::new();
    for rule in &rules {
        if let Some(c) = rule.reserved {
            let v = reserved_by_pkg.entry(rule.pkg.clone()).or_default();
            if !v.contains(&c) {
                v.push(c);
            }
        }
    }
    let all_reserved = used;

    let mut rules_by_pkg: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, r) in rules.iter().enumerate() {
        rules_by_pkg.entry(r.pkg.clone()).or_default().push(i);
    }
    let pkgs: HashSet<String> = rules.iter().map(|r| r.pkg.clone()).collect();
    let has_thread_rules: HashSet<String> = rules
        .iter()
        .filter(|r| !r.thread.is_empty())
        .map(|r| r.pkg.clone())
        .collect();
    let num_rules = rules.len();

    println!("配置文件解析完成，共加载 {} 条规则", num_rules);
    if fail_cnt > 0 {
        eprintln!("警告: {} 条规则因格式无效被跳过", fail_cnt);
    }

    Ok(Some(AppConfig {
        rules,
        rules_by_pkg,
        names,
        pkgs,
        has_thread_rules,
        reserved_by_pkg,
        all_reserved,
        topo: topo.clone(),
    }))
}

pub fn config_loader() {
    let name = CString::new("ConfigLoader").unwrap();
    unsafe {
        libc::pthread_setname_np(libc::pthread_self(), name.as_ptr());
    }

    let mut last_mtime: i64 = -1;

    loop {
        let interval = CHECK_INTERVAL.load(Ordering::Relaxed).max(1);
        if FORCE_RELOAD.swap(false, Ordering::AcqRel) {
            last_mtime = -1;
            if INOTIFY_SUPPORTED.load(Ordering::Acquire) {
                let fd = INOTIFY_FD.load(Ordering::Acquire);
                inotify_rewatch(fd);
            }
            config_reload(&mut last_mtime);
        }
        if INOTIFY_SUPPORTED.load(Ordering::Acquire) {
            inotify_handle(interval, &mut last_mtime);
        } else {
            config_reload(&mut last_mtime);
            thread::sleep(Duration::from_secs(interval.min(2)));
        }
    }
}

pub fn init_inotify(config_file: &str) {
    let inotify_fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    if inotify_fd < 0 {
        println!("inotify初始化失败，使用轮询模式");
        return;
    }
    let cfg_cstr = match CString::new(config_file) {
        Ok(c) => c,
        Err(_) => {
            eprintln!("错误: 配置文件路径包含非法字符，使用轮询模式");
            unsafe { libc::close(inotify_fd); }
            return;
        }
    };
    let wd = unsafe {
        libc::inotify_add_watch(
            inotify_fd,
            cfg_cstr.as_ptr(),
            libc::IN_CLOSE_WRITE | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF,
        )
    };
    if wd >= 0 {
        INOTIFY_SUPPORTED.store(true, Ordering::Release);
        INOTIFY_FD.store(inotify_fd, Ordering::Release);
        INOTIFY_WD.store(wd, Ordering::Release);
        println!("启用inotify监控配置文件变更");
    } else {
        unsafe {
            libc::close(inotify_fd);
        }
        println!("inotify初始化失败，使用轮询模式");
    }
}

fn disable_inotify(inotify_fd: i32) {
    INOTIFY_SUPPORTED.store(false, Ordering::Release);
    unsafe {
        libc::close(inotify_fd);
    }
    INOTIFY_FD.store(-1, Ordering::Release);
    INOTIFY_WD.store(-1, Ordering::Release);
}

static RELOAD_LOCK: Mutex<()> = Mutex::new(());

/// 上次重载错误（轮询去重日志，同一错误不每轮刷屏）
static LAST_RELOAD_ERR: Mutex<String> = Mutex::new(String::new());

fn install_config(new_cfg: AppConfig) {
    {
        let mut guard = lock_ignore_poison(&CURRENT_CONFIG);
        *guard = Some(Arc::new(new_cfg));
    }
    CONFIG_UPDATED.store(true, Ordering::Release);
}

/// 串行化重载，旧快照不覆盖新配置。
/// Ok(true)=已装载新配置（含路径回退后 mtime 未变），
/// Ok(false)=未变化，Err=区分不可读/解析失败的透出信息。
/// 现路径不可读时自动回退同名模块目录候选（modules_update
/// 迁移到 modules 后暂存路径失效是典型场景），成功后更新
/// 保存路径；解析失败不回退，避免旧候选掩盖坏文件。
fn config_reload_detailed(last_mtime: &mut i64) -> Result<bool, String> {
    let _guard = lock_ignore_poison(&RELOAD_LOCK);
    let Some(cfg) = lock_ignore_poison(&CURRENT_CONFIG).clone() else {
        return Err("规则重载失败（配置未就绪）".to_string());
    };
    let file = lock_ignore_poison(&CONFIG_FILE).clone();
    // 先规范化现保存路径：暂存路径且正式文件已存在时直接切正式
    // 目录（adopt 落盘），不再等它变不可读才回退。
    let file = match resolve_config_path(&file) {
        Some(resolved) if resolved != file
            && fs::metadata(&resolved).is_ok_and(|m| m.is_file()) =>
        {
            adopt_config_path(&resolved);
            resolved
        }
        _ => file,
    };
    match load_config_detailed(&file, &cfg.topo, last_mtime) {
        Ok(Some(new_cfg)) => {
            install_config(new_cfg);
            Ok(true)
        }
        Ok(None) => Ok(false),
        Err(ConfigLoadError::Parse(m)) => {
            Err(format!("规则重载失败（配置文件解析失败：{}）", m))
        }
        Err(ConfigLoadError::Unreadable(first)) => {
            let mut tried: Vec<String> = vec![file.clone()];
            // 透出以现保存路径的错误为准，候选列表附后供排查
            let last_err = first;
            for cand in config_candidates(&file) {
                if tried.contains(&cand) {
                    continue;
                }
                tried.push(cand.clone());
                // 候选各自独立 mtime 判定：迁移文件 mtime 不变时
                // Ok(None) 也算回退成功（规则本就是同一份）。
                let mut cand_mtime = *last_mtime;
                match load_config_detailed(&cand, &cfg.topo, &mut cand_mtime) {
                    Ok(Some(new_cfg)) => {
                        *last_mtime = cand_mtime;
                        install_config(new_cfg);
                        adopt_config_path(&cand);
                        return Ok(true);
                    }
                    Ok(None) => {
                        adopt_config_path(&cand);
                        return Ok(true);
                    }
                    Err(ConfigLoadError::Parse(m)) => {
                        // 候选可读但内容坏：路径本身是对的，更新
                        // 保存路径后按解析失败透出，不再试其它候选。
                        *last_mtime = cand_mtime;
                        adopt_config_path(&cand);
                        return Err(format!(
                            "规则重载失败（配置文件解析失败：{}）",
                            m
                        ));
                    }
                    Err(ConfigLoadError::Unreadable(_)) => {}
                }
            }
            Err(format!(
                "规则重载失败（配置文件不可读：{}；已尝试同名模块目录候选：{}）",
                last_err,
                tried.join(", ")
            ))
        }
    }
}

/// 轮询/inotify 重载：成功清错误记录，失败同错只记一条日志
fn config_reload(last_mtime: &mut i64) -> bool {
    match config_reload_detailed(last_mtime) {
        Ok(changed) => {
            lock_ignore_poison(&LAST_RELOAD_ERR).clear();
            changed
        }
        Err(e) => {
            let mut last = lock_ignore_poison(&LAST_RELOAD_ERR);
            if *last != e {
                eprintln!("{}", e);
                *last = e;
            }
            false
        }
    }
}

/// 立即重载（Web「全部应用」/规则编辑后）：错误区分透出给前端
pub fn config_reload_now() -> Result<(), String> {
    let mut mtime: i64 = -1;
    match config_reload_detailed(&mut mtime) {
        Ok(_) => {
            lock_ignore_poison(&LAST_RELOAD_ERR).clear();
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn inotify_handle(interval: u64, last_mtime: &mut i64) {
    let inotify_fd = INOTIFY_FD.load(Ordering::Acquire);

    let mut pfd = libc::pollfd {
        fd: inotify_fd,
        events: libc::POLLIN,
        revents: 0,
    };

    // poll 上限 1 秒：FORCE_RELOAD（模式/路径切换）不被长间隔堵住
    let timeout_ms = interval.clamp(1, 1) as libc::c_int * 1000;
    let ret = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };

    if ret < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            return;
        }
        disable_inotify(inotify_fd);
        return;
    } else if ret == 0 {
        return;
    }

    #[repr(align(8))]
    struct InotifyBuf([u8; 4096]);
    let mut buf = InotifyBuf([0u8; 4096]);
    let mut reload_needed = false;
    let mut needs_rewatch = false;
    let hdr = std::mem::size_of::<libc::inotify_event>();

    loop {
        let len = unsafe {
            libc::read(
                inotify_fd,
                buf.0.as_mut_ptr() as *mut libc::c_void,
                buf.0.len(),
            )
        };
        if len <= 0 {
            let err = io::Error::last_os_error();
            let errno = err.raw_os_error();
            if errno == Some(libc::EAGAIN)
                || errno == Some(libc::EWOULDBLOCK)
                || errno == Some(libc::EINTR)
            {
                break;
            }
            disable_inotify(inotify_fd);
            return;
        }

        let mut offset = 0;
        while offset + hdr <= len as usize {
            let event = unsafe { &*(buf.0.as_ptr().add(offset) as *const libc::inotify_event) };
            if event.mask & (libc::IN_CLOSE_WRITE | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0
            {
                reload_needed = true;
                *last_mtime = -1;
                if event.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                    needs_rewatch = true;
                }
            }
            offset += hdr + event.len as usize;
        }
    }

    if needs_rewatch {
        thread::sleep(Duration::from_secs(interval.min(2)));
        if !inotify_rewatch(inotify_fd) {
            return;
        }
    }

    if reload_needed {
        config_reload(last_mtime);
    }
}

fn inotify_rewatch(inotify_fd: i32) -> bool {
    let inotify_wd = INOTIFY_WD.load(Ordering::Acquire);
    unsafe {
        libc::inotify_rm_watch(inotify_fd, inotify_wd.try_into().unwrap_or_default());
    }
    let cfg_path = lock_ignore_poison(&CONFIG_FILE).clone();
    let cfg_cstr = match CString::new(cfg_path) {
        Ok(c) => c,
        Err(_) => {
            eprintln!("错误: 配置文件路径包含非法字符，降级为轮询模式");
            disable_inotify(inotify_fd);
            return false;
        }
    };
    let new_wd = unsafe {
        libc::inotify_add_watch(
            inotify_fd,
            cfg_cstr.as_ptr(),
            libc::IN_CLOSE_WRITE | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF,
        )
    };

    if new_wd < 0 {
        disable_inotify(inotify_fd);
        return false;
    }
    INOTIFY_WD.store(new_wd, Ordering::Release);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpuset::CpuSet;

    #[test]
    fn gamelist_prefix_match_with_dot_boundary() {
        let pkgs: HashSet<String> = ["com.tencent.tmgp.", "com.tencent.uc", "com.Yostar"]
            .iter().map(|s| s.to_string()).collect();
        assert!(gamelist_match(&pkgs, "com.tencent.tmgp.codev"));
        assert!(gamelist_match(&pkgs, "com.tencent.uc"));
        assert!(!gamelist_match(&pkgs, "com.tencent.tmgp."));
        assert!(!gamelist_match(&pkgs, "com.YostarXYZ"));
        assert!(!gamelist_match(&pkgs, "com.tencent.mm"));
    }

    fn test_topo() -> CpuTopology {
        let set = |a: usize, b: usize| {
            let mut s = CpuSet::new();
            for c in a..=b {
                s.set(c);
            }
            s
        };
        CpuTopology {
            present_cpus: set(0, 7),
            present_str: "0-7".to_string(),
            mems_str: "0".to_string(),
            cpuset_enabled: false,
            e_core: set(0, 3),
            p_core: set(4, 5),
            hp_core: set(6, 7),
            ranked_cpus: vec![7, 6, 5, 4, 3, 2, 1, 0],
        }
    }

    #[test]
    fn staging_dir_maps_to_canonical() {
        let staging = Path::new("/data/adb/modules_update/AppOpt_Jixin");
        assert_eq!(
            canonical_module_dir(staging),
            PathBuf::from("/data/adb/modules/AppOpt_Jixin")
        );
        assert_eq!(
            counterpart_module_dir(Path::new("/data/adb/modules/AppOpt_Jixin")),
            Some(PathBuf::from("/data/adb/modules_update/AppOpt_Jixin"))
        );
        // 非 modules/modules_update 形态不映射
        assert_eq!(counterpart_module_dir(Path::new("/data/adb/other/AppOpt_Jixin")), None);
        assert_eq!(
            canonical_module_dir(Path::new("/data/adb/modules/AppOpt_Jixin")),
            PathBuf::from("/data/adb/modules/AppOpt_Jixin")
        );
    }

    #[test]
    fn resolve_staging_config_normalizes_to_modules() {
        // 守护不在暂存目录运行时，暂存保存路径规范化到正式目录
        assert_eq!(
            resolve_config_path("/data/adb/modules_update/AppOpt_Jixin/applist.conf"),
            Some("/data/adb/modules/AppOpt_Jixin/applist.conf".to_string())
        );
        assert_eq!(
            resolve_config_path("/data/adb/modules/AppOpt_Jixin/applist.conf"),
            Some("/data/adb/modules/AppOpt_Jixin/applist.conf".to_string())
        );
    }

    #[test]
    fn resolve_rejects_outside_module_dir() {
        // 其它模块目录、模块目录外、子目录、..、非 .conf 一律拒绝
        assert_eq!(resolve_config_path("/data/adb/modules/Other/applist.conf"), None);
        assert_eq!(resolve_config_path("/data/adb/modules_update/Other/applist.conf"), None);
        assert_eq!(resolve_config_path("/etc/applist.conf"), None);
        assert_eq!(resolve_config_path("../applist.conf"), None);
        assert_eq!(resolve_config_path("sub/applist.conf"), None);
        assert_eq!(resolve_config_path("/data/adb/modules/AppOpt_Jixin/AppOpt.json"), None);
        assert_eq!(resolve_config_path("/data/adb/modules/AppOpt_Jixin/service.sh"), None);
        assert_eq!(resolve_config_path(""), None);
    }

    #[test]
    fn candidates_fall_back_to_canonical_first() {
        let cands = config_candidates("/data/adb/modules_update/AppOpt_Jixin/applist.conf");
        assert_eq!(
            cands.first().map(String::as_str),
            Some("/data/adb/modules/AppOpt_Jixin/applist.conf")
        );
        assert!(cands.contains(&"/data/adb/modules_update/AppOpt_Jixin/applist.conf".to_string()));
        // 候选只含本模块正式/暂存目录，不含其它模块
        assert!(cands.iter().all(|c| !c.contains("/Other/")));
    }

    #[test]
    fn load_distinguishes_unreadable_and_parse() {
        let topo = test_topo();
        let dir = std::env::temp_dir().join(format!("appopt_cfg_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let mut mtime = -1;

        let missing = dir.join("missing.conf");
        match load_config_detailed(missing.to_str().unwrap(), &topo, &mut mtime) {
            Err(ConfigLoadError::Unreadable(m)) => assert!(m.contains("missing.conf")),
            other => panic!("应为不可读, got {:?}", other.map(|_| ())),
        }

        let bad = dir.join("bad.conf");
        fs::write(&bad, "!!!不是规则!!!\n").unwrap();
        mtime = -1;
        match load_config_detailed(bad.to_str().unwrap(), &topo, &mut mtime) {
            Err(ConfigLoadError::Parse(m)) => assert!(m.contains("0 条有效规则")),
            other => panic!("应为解析失败, got {:?}", other.map(|_| ())),
        }

        let bin = dir.join("bin.conf");
        fs::write(&bin, [0xff, 0xfe, 0x00, 0x01]).unwrap();
        mtime = -1;
        match load_config_detailed(bin.to_str().unwrap(), &topo, &mut mtime) {
            Err(ConfigLoadError::Parse(_)) => {}
            other => panic!("非法 UTF-8 应为解析失败, got {:?}", other.map(|_| ())),
        }

        let good = dir.join("good.conf");
        fs::write(&good, "com.example=0-3 # 示例\n").unwrap();
        mtime = -1;
        let cfg = load_config_detailed(good.to_str().unwrap(), &topo, &mut mtime)
            .expect("合法规则应加载")
            .expect("应有新配置");
        assert_eq!(cfg.rules.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_rule_last_write_wins() {
        let topo = test_topo();
        let dir = std::env::temp_dir().join(format!("appopt_cfg_dup_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let f = dir.join("dup.conf");
        fs::write(
            &f,
            "com.example=0-3\ncom.example=4-5\ncom.example {\n RenderThread=6-7\n RenderThread=0-1\n}\ncom.other=0-1\n",
        )
        .unwrap();
        let mut mtime = -1;
        let cfg = load_config_detailed(f.to_str().unwrap(), &topo, &mut mtime)
            .expect("应加载")
            .expect("应有新配置");
        assert_eq!(cfg.rules.len(), 3);
        let pkg_rule = cfg.rules.iter().find(|r| r.pkg == "com.example" && r.thread.is_empty()).unwrap();
        assert_eq!(pkg_rule.cpus.to_range_string(), "4-5");
        let thr_rule = cfg.rules.iter().find(|r| r.thread == "RenderThread").unwrap();
        assert_eq!(thr_rule.cpus.to_range_string(), "0-1");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn error_display_distinguishes_kind() {
        assert!(ConfigLoadError::Unreadable("x".into())
            .to_string()
            .starts_with("配置文件不可读"));
        assert!(ConfigLoadError::Parse("x".into())
            .to_string()
            .starts_with("配置文件解析失败"));
    }
}
