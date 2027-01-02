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
    let mtime = fs::metadata("./gamelist.prop")
        .and_then(|m| m.modified())
        .and_then(|t| t.duration_since(UNIX_EPOCH).map_err(|_| std::io::Error::other("mtime")))
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(-2);
    let mut guard = lock_ignore_poison(&GAMELIST);
    if guard.0 != mtime {
        let pkgs = fs::read_to_string("./gamelist.prop")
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

/// 是否游戏包：名单命中或当前线程为引擎线程
pub fn is_game_pkg(pkg: &str, comm: &str) -> bool {
    is_engine_thread(comm) || game_pkgs().contains(pkg)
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

/// 模块目录 = 守护进程工作目录（service.sh 先 cd $MODDIR 再启动）
pub fn module_dir() -> Option<PathBuf> {
    std::env::current_dir().ok()?.canonicalize().ok()
}

/// 把 config_file 限制在模块目录内，返回规范化绝对路径；越界/非法返回 None。
/// 相对路径含 .. 一律拒绝；已存在文件按 canonicalize 判定（防符号链接逃逸），
/// 不存在时 canonicalize 父目录再拼文件名（父目录须在模块目录内）。
pub fn resolve_config_path(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() || s.len() >= 256 || s.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let base = module_dir()?;
    let p = Path::new(s);
    if !p.is_absolute()
        && p.components().any(|c| matches!(c, Component::ParentDir))
    {
        return None;
    }
    let joined = if p.is_absolute() { p.to_path_buf() } else { base.join(p) };
    let file_name = joined.file_name()?.to_os_string();
    if file_name == "." || file_name == ".." {
        return None;
    }
    let resolved = match joined.canonicalize() {
        Ok(c) => {
            if c.is_dir() {
                return None;
            }
            c
        }
        Err(_) => {
            let parent = joined.parent()?.canonicalize().ok()?;
            parent.join(&file_name)
        }
    };
    if resolved == base || !resolved.starts_with(&base) {
        return None;
    }
    // 只允许模块根目录下 .conf 配置文件，防覆盖脚本/设置/token/gamelist
    if resolved.parent() != Some(base.as_path()) {
        return None;
    }
    let name = file_name.to_string_lossy().to_ascii_lowercase();
    if !name.ends_with(".conf")
        || matches!(name.as_str(), "appopt.json" | "gamelist.prop" | "module.prop")
    {
        return None;
    }
    resolved.to_str().map(str::to_string)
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
    // 同 LHS（包名+线程名）重复规则后写覆盖，不累加
    if let Some(old) = rules.iter_mut().find(|r| r.pkg == pkg && r.thread == thread) {
        old.cpus = set;
        old.cpuset_dir = cpuset_dir;
        old.mods = mods;
        return true;
    }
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

/// 加载配置文件，返回 None 表示未变化或解析失败
pub fn load_config(
    config_file: &str,
    topo: &CpuTopology,
    last_mtime: &mut i64,
) -> Option<AppConfig> {
    let metadata = fs::metadata(config_file).ok()?;
    let mtime = metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos() as i64;

    if *last_mtime == mtime && *last_mtime != -1 {
        return None;
    }

    let content = fs::read_to_string(config_file).ok()?;
    let content = content.strip_prefix('\u{feff}').map(str::to_string).unwrap_or(content);

    let mut rules: Vec<AffinityRule> = Vec::new();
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
                    if add_rule(&mut rules, topo, &cur_pkg, thread, cpus) {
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
                if add_rule(&mut rules, topo, pkg, thread, cpus) {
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
                if add_rule(&mut rules, topo, pkg, "", cpus) {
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

    // 全量解析失败（有内容但 0 条有效规则）：返回 None，热重载保留旧配置不替换；
    // 空文件/纯注释（fail_cnt==0）视为用户主动清空，正常生效。初始加载仍由 main 退出。
    if rules.is_empty() && fail_cnt > 0 {
        eprintln!("警告: 配置解析失败（{} 行无效、0 条有效规则），保留旧配置", fail_cnt);
        return None;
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

    Some(AppConfig {
        rules,
        rules_by_pkg,
        names,
        pkgs,
        has_thread_rules,
        reserved_by_pkg,
        all_reserved,
        topo: topo.clone(),
    })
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

/// 串行化重载，旧快照不覆盖新配置；返回是否已装载新配置
fn config_reload(last_mtime: &mut i64) -> bool {
    let _guard = lock_ignore_poison(&RELOAD_LOCK);
    let Some(cfg) = lock_ignore_poison(&CURRENT_CONFIG).clone() else {
        return false;
    };
    let file = lock_ignore_poison(&CONFIG_FILE).clone();
    let Some(new_cfg) = load_config(&file, &cfg.topo, last_mtime) else {
        return false;
    };
    {
        let mut guard = lock_ignore_poison(&CURRENT_CONFIG);
        *guard = Some(Arc::new(new_cfg));
    }
    CONFIG_UPDATED.store(true, Ordering::Release);
    true
}

pub fn config_reload_now() -> bool {
    let mut mtime: i64 = -1;
    config_reload(&mut mtime)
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
    let cfg_cstr = match CString::new(lock_ignore_poison(&CONFIG_FILE).clone()) {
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
