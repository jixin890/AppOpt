use std::ffi::CString;
use std::fmt::Write as _;
use std::fs;
use std::io;

use std::sync::RwLock;

pub const CPU_SETSIZE: usize = 1024;
pub const CPU_WORD_BITS: usize = 64;
pub const CPU_WORDS: usize = CPU_SETSIZE / CPU_WORD_BITS;

/// 配置的 BASE_CPUSET 目录名，web 端可热更新，未设置时默认 AppOpt。
/// 照原版路径：/dev/cpuset/AppOpt/<掩码>/tasks（原版 cpuset.rs
/// base_cpuset() 默认 /dev/cpuset/AppOpt，子组为掩码名）。
static BASE_CPUSET_PATH: RwLock<Option<String>> = RwLock::new(None);

/// 子组移组是否被内核接受（启动探针实测）。真机 Ace3/ColorOS：
/// 子组 cpus/mems/父组 cpus 全正常、线程 affinity 全核且已在根组，
/// 写子组 tasks 仍恒 EINVAL，根组 tasks 却能写——内核拒绝移入
/// 自建子组，与掩码交集无关。探针失败后停用子组移组，只走
/// affinity+根组逃逸（绑核真生效），不再逐线程重试累计报错。
static CPUSET_MOVE_OK: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

pub fn cpuset_move_ok() -> bool {
    CPUSET_MOVE_OK.load(std::sync::atomic::Ordering::Relaxed)
}

pub const DEFAULT_CPUSET_NAME: &str = "AppOpt";

/// cpuset 目录名校验：单段名称，禁 . / .. 与路径分隔符，防逃出 /dev/cpuset
pub fn valid_cpuset_name(name: &str) -> bool {
    // 拒绝系统保留组名，防接管/改写 Android 系统 cpuset 组
    const RESERVED: &[&str] = &[
        "foreground", "background", "top-app", "system", "system-background",
        "restricted", "system-control-apps", "tasks", "cpus", "mems", "cgroup.procs", "cpu_exclusive",
        "mem_exclusive", "sched_load_balance", "notify_on_release",
    ];
    !name.is_empty()
        && name.len() < 64
        && name != "."
        && name != ".."
        && !RESERVED.contains(&name)
        && !name.contains('/')
        && !name.contains('\\')
        && !name.bytes().any(|b| b <= b' ' || b == 0x7f)
}

/// 设置 BASE_CPUSET 目录名，名称非法时忽略
pub fn set_base_cpuset(name: &str) {
    if !valid_cpuset_name(name) {
        return;
    }
    *BASE_CPUSET_PATH.write().unwrap_or_else(|e| e.into_inner()) =
        Some(name.to_string());
}

/// 配置名（设置/状态展示用），默认 AppOpt
pub fn base_cpuset_name() -> String {
    BASE_CPUSET_PATH
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(|| DEFAULT_CPUSET_NAME.to_string())
}

pub fn base_cpuset() -> String {
    format!("/dev/cpuset/{}", base_cpuset_name())
}

const _: () = assert!(std::mem::size_of::<CpuSet>() == std::mem::size_of::<libc::cpu_set_t>());

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuSet {
    pub bits: [u64; CPU_WORDS],
}

impl std::fmt::Debug for CpuSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CpuSet({})", self.to_range_string())
    }
}

impl CpuSet {
    pub fn new() -> Self {
        CpuSet::default()
    }

    pub fn set(&mut self, cpu: usize) {
        if cpu < CPU_SETSIZE {
            self.bits[cpu / CPU_WORD_BITS] |= 1u64 << (cpu % CPU_WORD_BITS);
        }
    }

    pub fn is_set(&self, cpu: usize) -> bool {
        cpu < CPU_SETSIZE && self.bits[cpu / CPU_WORD_BITS] & (1u64 << (cpu % CPU_WORD_BITS)) != 0
    }

    pub fn count(&self) -> usize {
        self.bits.iter().map(|&b| b.count_ones() as usize).sum()
    }

    pub fn single(cpu: usize) -> CpuSet {
        let mut s = CpuSet::new();
        s.set(cpu);
        s
    }

    pub fn intersect(&self, other: &CpuSet) -> CpuSet {
        let mut s = CpuSet::new();
        for (d, (a, b)) in s.bits.iter_mut().zip(self.bits.iter().zip(other.bits.iter())) {
            *d = a & b;
        }
        s
    }

    pub fn subtract(&self, other: &CpuSet) -> CpuSet {
        let mut s = CpuSet::new();
        for (d, (a, b)) in s.bits.iter_mut().zip(self.bits.iter().zip(other.bits.iter())) {
            *d = a & !b;
        }
        s
    }

    pub fn highest(&self) -> Option<usize> {
        (0..CPU_SETSIZE).rev().find(|&c| self.is_set(c))
    }

    pub fn or(&mut self, other: &CpuSet) {
        for (d, &s) in self.bits.iter_mut().zip(other.bits.iter()) {
            *d |= s;
        }
    }

    pub fn to_range_string(self) -> String {
        let mut result = String::new();
        let mut start: Option<usize> = None;
        let mut end: Option<usize> = None;
        let mut first = true;

        for (word_idx, &word) in self.bits.iter().enumerate() {
            if word == 0 {
                if start.is_some() {
                    push_range(&mut result, start, end, &mut first);
                    start = None;
                    end = None;
                }
                continue;
            }
            let base = word_idx * CPU_WORD_BITS;
            for bit in 0..CPU_WORD_BITS {
                if word & (1u64 << bit) != 0 {
                    let cpu = base + bit;
                    if start.is_none() {
                        start = Some(cpu);
                        end = Some(cpu);
                    } else if end.is_some_and(|e| cpu == e + 1) {
                        end = Some(cpu);
                    } else {
                        push_range(&mut result, start, end, &mut first);
                        start = Some(cpu);
                        end = Some(cpu);
                    }
                }
            }
        }
        push_range(&mut result, start, end, &mut first);
        result
    }

    pub fn get_affinity(tid: i32) -> Option<CpuSet> {
        let mut curr = CpuSet::new();
        let ret = unsafe {
            libc::sched_getaffinity(
                tid,
                std::mem::size_of::<CpuSet>(),
                &mut curr as *mut CpuSet as *mut libc::cpu_set_t,
            )
        };
        if ret == -1 {
            None
        } else {
            Some(curr)
        }
    }

    pub fn set_affinity(&self, tid: i32) -> io::Result<()> {
        let ret = unsafe {
            libc::sched_setaffinity(
                tid,
                std::mem::size_of::<CpuSet>(),
                self as *const CpuSet as *const libc::cpu_set_t,
            )
        };
        if ret == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

fn push_range(s: &mut String, start: Option<usize>, end: Option<usize>, first: &mut bool) {
    if let (Some(lo), Some(hi)) = (start, end) {
        if !*first {
            s.push(',');
        }
        if lo == hi {
            let _ = write!(s, "{}", lo);
        } else {
            let _ = write!(s, "{}-{}", lo, hi);
        }
        *first = false;
    }
}

pub fn parse_cpu_ranges(spec: &str, present: Option<&CpuSet>) -> CpuSet {
    let mut set = CpuSet::new();
    if spec.is_empty() {
        return set;
    }
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (lo, hi) = if let Some(pos) = part.find('-') {
            let a: usize = part[..pos].parse().ok().unwrap_or(usize::MAX);
            let b: usize = part[pos + 1..].parse().ok().unwrap_or(a);
            if a == usize::MAX {
                continue;
            }
            if a > b {
                (b, a)
            } else {
                (a, b)
            }
        } else {
            let a: usize = part.parse().ok().unwrap_or(usize::MAX);
            if a == usize::MAX {
                continue;
            }
            (a, a)
        };
        for i in lo..=hi.min(CPU_SETSIZE - 1) {
            if let Some(present) = present
                && !present.is_set(i) {
                    continue;
                }
            set.set(i);
        }
    }
    set
}

/// 解析 CPU 规格，支持语义核心名(e-core/p-core/hp-core)与数字范围混合
pub fn parse_cpu_spec(spec: &str, topo: &CpuTopology) -> CpuSet {
    let mut set = CpuSet::new();
    if spec.is_empty() {
        return set;
    }
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        // hp1/hp2/hp3-core: 最强/次强/第三单核（按 present 核号降序，
        // 核数不足时回退最强核），和平精英三线程独占规则用
        if let Some(rank) = match part {
            "hp1-core" => Some(0usize),
            "hp2-core" => Some(1),
            "hp3-core" => Some(2),
            _ => None,
        } {
            // 按性能排名（频率降序、同频核号降序），非单纯核号降序
            let ranked: &Vec<usize> = &topo.ranked_cpus;
            if let Some(&cpu) = ranked.get(rank).or_else(|| ranked.first()) {
                set.set(cpu);
            }
            continue;
        }
        // 语义名展开为对应核心层，其余按数字范围解析
        let seg = match part {
            "e-core" => &topo.e_core,
            "p-core" => &topo.p_core,
            "hp-core" => &topo.hp_core,
            "all-core" => &topo.present_cpus,
            _ => {
                set.or(&parse_cpu_ranges(part, Some(&topo.present_cpus)));
                continue;
            }
        };
        // 拓扑探测不到该层(单簇/无 cpufreq)时回退全核, 不整条丢弃规则
        if seg.count() == 0 {
            set.or(&topo.present_cpus);
        } else {
            set.or(seg);
        }
    }
    set
}

/// 读 cpus 文件并与期望集合比对（格式差异不误判，如 0-7 与 0,1,..）
fn cpus_file_matches(path: &str, expect: &CpuSet) -> bool {
    match fs::read_to_string(format!("{}/cpus", path)) {
        Ok(s) => {
            let cur = parse_cpu_ranges(s.trim(), None);
            cur.count() > 0 && cur == *expect
        }
        Err(_) => false,
    }
}

/// 组 effective 校验：cpus/mems 文件看着正常不等于能移组，
/// effective_cpus/effective_mems 为空（父组 mems 空、旧组状态
/// 损坏等）时写 tasks 恒 EINVAL。文件不存在的内核不判失败。
fn group_effective_ok(path: &str, expect: &CpuSet) -> bool {
    if let Ok(s) = fs::read_to_string(format!("{}/effective_cpus", path)) {
        let eff = parse_cpu_ranges(s.trim(), None);
        if eff.count() == 0 || eff.intersect(expect).count() == 0 {
            return false;
        }
    }
    if let Ok(s) = fs::read_to_string(format!("{}/effective_mems", path)) {
        if s.trim().is_empty() {
            return false;
        }
    }
    true
}

fn write_group_config(path: &str, cpus: &str, mems: &str) -> bool {
    // 写入顺序与 C 版/原版一致：先 cpus 后 mems。上一版改成
    // mems 先写，真机子组仍全 EINVAL，回退已验证顺序。
    let expect = parse_cpu_ranges(cpus, None);
    if !cpus_file_matches(path, &expect) {
        if fs::write(format!("{}/cpus", path), cpus).is_err() {
            return false;
        }
        if !cpus_file_matches(path, &expect) {
            return false;
        }
    }
    let _ = fs::write(format!("{}/mems", path), mems);
    let mems_cur = fs::read_to_string(format!("{}/mems", path))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if mems_cur.is_empty() {
        return false;
    }
    group_effective_ok(path, &expect)
}

/// 创建 cpuset 子目录并写入 cpus 与 mems。
/// chmod/chown 尽力而为：组已存在且属系统/SELinux 拒绝改属性时
/// 原实现直接判失败、连 cpus/mems 都不写，子组 cpus 为空移组
/// 永远 EINVAL（真机日志 6 万行刷屏根因）；真正决定绑核的是
/// cpus/mems/tasks 可写，属性失败不挡路。写后回读校验 cpus
/// 与 effective；旧组 effective 损坏且无任务时删组重建一次。
pub(crate) fn create_cpuset_dir(path: &str, cpus: &str, mems: &str) -> bool {
    let c_path = match CString::new(path) {
        Ok(p) => p,
        Err(_) => return false,
    };
    let mkdir_group = |c_path: &CString| -> bool {
        let ret = unsafe { libc::mkdir(c_path.as_ptr(), 0o755) };
        if ret != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EEXIST) {
                return false;
            }
        }
        unsafe {
            libc::chmod(c_path.as_ptr(), 0o755);
            libc::chown(c_path.as_ptr(), 0, 0);
        }
        true
    };
    if !mkdir_group(&c_path) {
        return false;
    }
    if write_group_config(path, cpus, mems) {
        return true;
    }
    // 旧组状态损坏（effective 空等）：无任务时删组重建再写一次
    let tasks_empty = fs::read_to_string(format!("{}/tasks", path))
        .map(|s| s.trim().is_empty())
        .unwrap_or(false);
    if tasks_empty && unsafe { libc::rmdir(c_path.as_ptr()) } == 0 {
        if mkdir_group(&c_path) {
            return write_group_config(path, cpus, mems);
        }
    }
    false
}

/// 父组自愈：系统（游戏模式/Joyose/温控）运行中可能把父组 cpus
/// 改窄甚至删组，子组 cpus 不再是父组子集时写子组/移组全
/// EINVAL。复验父组 cpus/mems 并写回 present，组不存在则重建。
pub fn heal_base_cpuset(topo: &CpuTopology) -> bool {
    if topo.present_str.is_empty() {
        return false;
    }
    // 自愈节流：移组失败/建组路径曾每线程都 heal（读+写父组文件），
    // 数百线程失败时启动被拖慢且白耗 IO。2 秒内只真 heal 一次，
    // 基组不存在时不节流（必须先建出来）。
    static LAST_HEAL_MS: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    let base = base_cpuset();
    if std::path::Path::new(&base).is_dir() {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let last = LAST_HEAL_MS.load(std::sync::atomic::Ordering::Relaxed);
        if now_ms.saturating_sub(last) < 2000
            && LAST_HEAL_MS
                .compare_exchange(last, last, std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed)
                .is_ok()
        {
            return true;
        }
        LAST_HEAL_MS.store(now_ms, std::sync::atomic::Ordering::Relaxed);
    }
    if !std::path::Path::new(&base).is_dir() {
        return create_cpuset_dir(&base, &topo.present_str, &topo.mems_str);
    }
    let mut ok = true;
    if !cpus_file_matches(&base, &topo.present_cpus) {
        // 父组比 present 宽（如含热插拔核）不收窄；只在缺核时写回
        let cur = fs::read_to_string(format!("{}/cpus", base))
            .map(|s| parse_cpu_ranges(s.trim(), None))
            .unwrap_or_default();
        let missing = topo.present_cpus.subtract(&cur);
        if missing.count() > 0
            && fs::write(format!("{}/cpus", base), &topo.present_str).is_err()
        {
            ok = false;
        }
    }
    let mems_cur = fs::read_to_string(format!("{}/mems", base))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if mems_cur != topo.mems_str
        && fs::write(format!("{}/mems", base), &topo.mems_str).is_err()
        && mems_cur.is_empty()
    {
        ok = false;
    }
    ok
}

/// 按合并后的 CPU 集合确保 cpuset 子目录存在，返回目录名（cpuset 未启用或创建失败返回空串）
/// 缓存命中直接返回不再读文件校验：配置解析 7600+ 条规则与周期
/// 同步每线程都调这里，旧实现每次读子组 cpus 文件比对，启动与
/// 同步被文件 IO 拖慢。组被系统改写时移组会失败，失败路径走
/// ensure_cpuset_dir_force 强制复验重建，不靠这里每次校验。
pub fn ensure_cpuset_dir(cpus: &CpuSet, topo: &CpuTopology) -> String {
    ensure_cpuset_dir_inner(cpus, topo, false)
}

/// 强制复验版：移组失败自愈重试时用，绕过缓存验 cpus/mems 并重建
pub fn ensure_cpuset_dir_force(cpus: &CpuSet, topo: &CpuTopology) -> String {
    ensure_cpuset_dir_inner(cpus, topo, true)
}

fn ensure_cpuset_dir_inner(cpus: &CpuSet, topo: &CpuTopology, force: bool) -> String {
    if !topo.cpuset_enabled {
        return String::new();
    }
    let dir_name = cpus.to_range_string();
    if dir_name.is_empty() {
        return String::new();
    }
    let path = format!("{}/{}", base_cpuset(), dir_name);
    static ENSURED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    if !force {
        let set = ENSURED.lock().unwrap_or_else(|e| e.into_inner());
        if set.contains(&path) {
            return dir_name;
        }
    }
    heal_base_cpuset(topo);
    let path = format!("{}/{}", base_cpuset(), dir_name);
    if create_cpuset_dir(&path, &dir_name, &topo.mems_str) {
        ENSURED.lock().unwrap_or_else(|e| e.into_inner()).insert(path);
        dir_name
    } else {
        ENSURED.lock().unwrap_or_else(|e| e.into_inner()).remove(&path);
        String::new()
    }
}

#[derive(Clone)]
pub struct CpuTopology {
    pub present_cpus: CpuSet,
    pub present_str: String,
    pub mems_str: String,
    pub cpuset_enabled: bool,
    pub e_core: CpuSet,
    pub p_core: CpuSet,
    pub hp_core: CpuSet,
    /// 性能排名核号（频率降序、同频核号降序），hp1/2/3 用
    pub ranked_cpus: Vec<usize>,
}

/// 按 cpufreq 策略检测核心分层，按最高频率升序分组：首组为 e-core，末组为 hp-core，中间为 p-core
fn detect_core_types() -> (CpuSet, CpuSet, CpuSet) {
    let mut groups: Vec<(u64, Vec<usize>)> = Vec::new();
    // 读取每个 policy 的 related_cpus 与 cpuinfo_max_freq，按频率合并同组
    if let Ok(entries) = fs::read_dir("/sys/devices/system/cpu/cpufreq") {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("policy"))
            {
                continue;
            }
            let freq: u64 = fs::read_to_string(path.join("cpuinfo_max_freq"))
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0);
            if freq == 0 {
                continue;
            }
            let cpus: Vec<usize> = fs::read_to_string(path.join("related_cpus"))
                .ok()
                .map(|s| s.split_whitespace().filter_map(|c| c.parse().ok()).collect())
                .unwrap_or_default();
            if cpus.is_empty() {
                continue;
            }
            if let Some(g) = groups.iter_mut().find(|(f, _)| *f == freq) {
                g.1.extend(cpus);
            } else {
                groups.push((freq, cpus));
            }
        }
    }
    groups.sort_by_key(|(f, _)| *f);
    let mut e = CpuSet::new();
    let mut p = CpuSet::new();
    let mut h = CpuSet::new();
    let n = groups.len();
    for (i, (_, cpus)) in groups.iter().enumerate() {
        let target = if i == 0 {
            &mut e
        } else if i == n - 1 {
            &mut h
        } else {
            &mut p
        };
        for &cpu in cpus {
            target.set(cpu);
        }
    }
    (e, p, h)
}

/// 初始化 CPU 拓扑，检测 cpuset 可用性并创建 BASE_CPUSET 目录
pub fn init_cpu_topo() -> CpuTopology {
    let mut topo = CpuTopology {
        present_cpus: CpuSet::new(),
        present_str: String::new(),
        mems_str: String::new(),
        cpuset_enabled: false,
        e_core: CpuSet::new(),
        p_core: CpuSet::new(),
        hp_core: CpuSet::new(),
        ranked_cpus: Vec::new(),
    };

    if let Ok(content) = fs::read_to_string("/sys/devices/system/cpu/present") {
        topo.present_str = content.trim().to_string();
    }
    topo.present_cpus = parse_cpu_ranges(&topo.present_str, None);
    if topo.present_cpus.count() == 0 {
        // present 读不到时回退 online，再回退当前进程 affinity，不整表丢规则
        if let Ok(content) = fs::read_to_string("/sys/devices/system/cpu/online") {
            topo.present_str = content.trim().to_string();
            topo.present_cpus = parse_cpu_ranges(&topo.present_str, None);
        }
    }
    if topo.present_cpus.count() == 0 {
        if let Some(aff) = CpuSet::get_affinity(0) {
            topo.present_cpus = aff;
            topo.present_str = aff.to_range_string();
        }
    }
    let (e, p, h) = detect_core_types();
    topo.e_core = e;
    topo.p_core = p;
    topo.hp_core = h;
    // 性能排名：hp 层核号降序、p 层次之、e 层最后；未分层核按核号降序补尾
    let mut ranked: Vec<usize> = Vec::new();
    for layer in [&topo.hp_core, &topo.p_core, &topo.e_core] {
        let mut v: Vec<usize> = (0..CPU_SETSIZE).rev()
            .filter(|&c| layer.is_set(c) && topo.present_cpus.is_set(c)).collect();
        ranked.append(&mut v);
    }
    for c in (0..CPU_SETSIZE).rev() {
        if topo.present_cpus.is_set(c) && !ranked.contains(&c) {
            ranked.push(c);
        }
    }
    topo.ranked_cpus = ranked;

    let cpuset_path = CString::new("/dev/cpuset").expect("常量字符串无 NUL");
    if unsafe { libc::access(cpuset_path.as_ptr(), libc::F_OK) } != 0 {
        return topo;
    }

    let mems = fs::read_to_string("/dev/cpuset/mems")
        .ok()
        .and_then(|s| {
            let t = s.trim().to_string();
            if t.is_empty() { None } else { Some(t) }
        })
        .unwrap_or_else(|| "0".to_string());
    topo.mems_str = mems;

    if heal_base_cpuset(&topo)
        || create_cpuset_dir(&base_cpuset(), &topo.present_str, &topo.mems_str)
    {
        topo.cpuset_enabled = true;
    }

    if topo.cpuset_enabled {
        probe_cpuset_move(&topo);
    }

    topo
}

/// 启动探针：拿守护自己实测子组移组。建 present 全核子组，
/// 写自己 tid 到 tasks，成功再移回根组；失败（真机 Ace3 恒
/// EINVAL）则停用子组移组并只记一条带诊断的日志，后续绑核
/// 走 affinity+根组逃逸，不再逐线程重试累计上万次报错。
fn probe_cpuset_move(topo: &CpuTopology) {
    let base = base_cpuset();
    let probe_dir = format!("{}/{}", base, topo.present_str);
    if !create_cpuset_dir(&probe_dir, &topo.present_str, &topo.mems_str) {
        CPUSET_MOVE_OK.store(false, std::sync::atomic::Ordering::Relaxed);
        eprintln!(
            "cpuset: 探针子组 {} 创建/校验失败（effective 异常），停用子组移组，仅亲和性绑核+根组逃逸",
            probe_dir
        );
        return;
    }
    let tid = unsafe { libc::getpid() };
    let tasks = format!("{}/tasks", probe_dir);
    let moved = fs::OpenOptions::new()
        .append(true)
        .open(&tasks)
        .and_then(|mut f| {
            use std::io::Write as _;
            writeln!(f, "{}", tid)
        });
    match moved {
        Ok(()) => {
            CPUSET_MOVE_OK.store(true, std::sync::atomic::Ordering::Relaxed);
            // 移回根组，守护不留在子组
            let _ = fs::OpenOptions::new()
                .append(true)
                .open("/dev/cpuset/tasks")
                .and_then(|mut f| {
                    use std::io::Write as _;
                    writeln!(f, "{}", tid)
                });
        }
        Err(e) => {
            CPUSET_MOVE_OK.store(false, std::sync::atomic::Ordering::Relaxed);
            let read = |p: String| {
                fs::read_to_string(p)
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default()
            };
            eprintln!(
                "cpuset: 子组移组探针失败 ({})，内核拒绝移入自建子组，停用子组移组，仅亲和性绑核+根组逃逸（父组cpus={} 父组mems={} 子组cpus={} 子组mems={} effective_cpus={} effective_mems={} cpu_exclusive={} sched_load_balance={}）",
                e,
                read(format!("{}/cpus", base)),
                read(format!("{}/mems", base)),
                read(format!("{}/cpus", probe_dir)),
                read(format!("{}/mems", probe_dir)),
                read(format!("{}/effective_cpus", probe_dir)),
                read(format!("{}/effective_mems", probe_dir)),
                read(format!("{}/cpu_exclusive", probe_dir)),
                read(format!("{}/sched_load_balance", probe_dir)),
            );
        }
    }
}
