use std::fs;
use std::io::Write as _;
use std::os::unix::fs::FileExt;

use crate::{MAX_PKG_LEN, MAX_THREAD_LEN};
use crate::config::AppConfig;
use crate::cpuset::{
    base_cpuset, base_cpuset_name, cpuset_move_ok, ensure_cpuset_dir_force,
    heal_base_cpuset, parse_cpu_ranges, CpuSet, CpuTopology,
};

/// 栈上构建 /proc/{pid}/{suffix} 路径读取文件
fn read_proc_file<'a>(pid: i32, suffix: &str, buf: &'a mut [u8]) -> Option<&'a [u8]> {
    let mut path = [0u8; 32];
    let mut cur = std::io::Cursor::new(&mut path[..]);
    write!(cur, "/proc/{}/{}", pid, suffix).ok()?;
    let len = cur.position() as usize;
    let path_str = std::str::from_utf8(&path[..len]).ok()?;
    let file = fs::File::open(path_str).ok()?;
    let n = file.read_at(buf, 0).ok()?;
    (n > 0).then_some(&buf[..n])
}

pub(crate) fn read_cmdline(pid: i32) -> Option<String> {
    let mut buf = [0u8; MAX_PKG_LEN];
    let bytes = read_proc_file(pid, "cmdline", &mut buf)?;
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let cmdline = std::str::from_utf8(&bytes[..end]).ok()?;
    let name = cmdline.rsplit('/').next().unwrap_or(cmdline);
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

/// 解析 /proc/<tid>/stat 中 comm 之后字段：rest[0]=state(field3)，
/// want 为 rest 下标（如 starttime field22 -> 19，flags field9 -> 6）。
/// comm 可含空格/括号，必须从最后一个 ')' 后切分。
fn parse_stat_fields(stat: &str, want: &[usize], out: &mut [u64]) -> bool {
    debug_assert_eq!(want.len(), out.len());
    let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else {
        return false;
    };
    let mut found = 0usize;
    for (i, tok) in rest.split_whitespace().enumerate() {
        if let Some(pos) = want.iter().position(|&w| w == i) {
            match tok.parse::<u64>() {
                Ok(v) => {
                    out[pos] = v;
                    found += 1;
                    if found == want.len() {
                        return true;
                    }
                }
                Err(_) => return false,
            }
        }
    }
    false
}

/// 读 stat 指定字段：栈缓冲 read_at 免分配（周期同步/事件路径
/// 每线程都读 stat，原 read_to_string 全量分配是突发开销之一）；
/// 缓冲截断解析不到时回退全量读，不误判身份。
pub(crate) fn stat_fields(tid: i32, want: &[usize], out: &mut [u64]) -> bool {
    let mut buf = [0u8; 1024];
    if let Some(bytes) = read_proc_file(tid, "stat", &mut buf) {
        if let Ok(s) = std::str::from_utf8(bytes) {
            if parse_stat_fields(s, want, out) {
                return true;
            }
            if bytes.len() < buf.len() {
                return false;
            }
        }
    } else {
        return false;
    }
    match fs::read_to_string(format!("/proc/{}/stat", tid)) {
        Ok(s) => parse_stat_fields(&s, want, out),
        Err(_) => false,
    }
}

/// 线程启动时间（/proc/<tid>/stat field22），tid 复用身份校验用
pub(crate) fn tid_starttime(tid: i32) -> Option<u64> {
    let mut out = [0u64; 1];
    stat_fields(tid, &[19], &mut out).then_some(out[0])
}

pub(crate) fn tid_comm(tid: i32) -> Option<String> {
    let mut buf = [0u8; MAX_THREAD_LEN];
    let bytes = read_proc_file(tid, "comm", &mut buf)?;
    let end = bytes
        .iter()
        .position(|&b| b == 0 || b == b'\n')
        .unwrap_or(bytes.len());
    let name = std::str::from_utf8(&bytes[..end]).ok()?;
    Some(name.trim().to_string())
}

pub(crate) fn task_tids(pid: i32) -> Option<Vec<i32>> {
    let mut path_buf = [0u8; 32];
    let mut cur = std::io::Cursor::new(&mut path_buf[..]);
    write!(cur, "/proc/{}/task", pid).ok()?;
    let len = cur.position() as usize;
    let task_path = std::str::from_utf8(&path_buf[..len]).unwrap();
    let task_dir = fs::read_dir(task_path).ok()?;
    Some(
        task_dir
            .flatten()
            .filter_map(|tent| tent.file_name().to_string_lossy().parse::<i32>().ok())
            .collect(),
    )
}

/// cpuset 移组失败日志限频：60 秒只记一条汇总（真机曾刷 6 万行、
/// 日志涨到 6MB）。返回本次应记的累计失败数，0 表示不记。
fn cpuset_fail_log_due() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(0);
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let n = COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    let last = LAST.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= 60
        && LAST
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        COUNT.store(0, Ordering::Relaxed);
        n
    } else {
        0
    }
}

/// 移组熔断（按组隔离）：某组连续失败达阈值后该组暂停移组
/// 15 秒（只设 affinity），到期放行探针，成功即恢复。旧实现全局
/// 熔断：一组失败连累全部组 60 秒不移组，线程留在系统窄组被钳。
mod move_breaker {
    use std::collections::HashMap;
    use std::sync::Mutex;
    static STATE: std::sync::LazyLock<Mutex<HashMap<String, (u64, u64)>>> =
        std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
    fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }
    pub fn suspended(dir: &str) -> bool {
        let map = STATE.lock().unwrap_or_else(|e| e.into_inner());
        map.get(dir).is_some_and(|&(_, until)| now() < until)
    }
    pub fn on_success(dir: &str) {
        STATE.lock().unwrap_or_else(|e| e.into_inner()).remove(dir);
    }
    pub fn on_failure(dir: &str) {
        let mut map = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let e = map.entry(dir.to_string()).or_insert((0, 0));
        e.0 += 1;
        if e.0 >= 16 {
            e.1 = now() + 15;
            e.0 = 0;
        }
    }
}

/// 线程是否已在目标 cpuset 组（/proc/<tid>/cpuset 为相对挂载点路径）。
/// 线程当前 cpuset 组相对挂载点路径（/proc/<tid>/cpuset），
/// 如 "/"、"/top-app"、"/background"、"/AppOpt/6-7"。
fn current_group_rel(tid: i32) -> Option<String> {
    let s = fs::read_to_string(format!("/proc/{}/cpuset", tid)).ok()?;
    let rel = s.trim();
    if rel.is_empty() || !rel.starts_with('/') || rel.contains("..") {
        return None;
    }
    Some(rel.to_string())
}

/// 是否本模块自建组（基组或其子组）。只有这类组离开时不损失
/// 系统 QoS；top-app/background/system 等系统组承载前后台
/// 管理，逃逸到根组后系统不再按前后台钳制该线程——后台应用
/// 也能占大核、开机自启线程全挤强核，是卡桌面/解锁延迟与
/// 功耗的来源之一，故系统组内线程绝不为绑核逃逸根组。
fn is_own_group_rel(rel: &str, base_name: &str) -> bool {
    rel.strip_prefix('/')
        .is_some_and(|r| r == base_name || r.starts_with(&format!("{}/", base_name)))
}

/// 组 effective cpus（优先 effective_cpus，缺失回退 cpus）。
/// 500ms 缓存：突发绑核时数百线程同组共享一次读文件；系统
/// 改组掩码（游戏模式等）最多迟滞半秒，周期同步会纠正。
fn group_cpus(rel: &str) -> Option<CpuSet> {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static CACHE: std::sync::LazyLock<Mutex<HashMap<String, (Instant, CpuSet)>>> =
        std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
    {
        let cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, set)) = cache.get(rel) {
            if at.elapsed() < Duration::from_millis(500) {
                return Some(*set);
            }
        }
    }
    let dir = if rel == "/" {
        "/dev/cpuset".to_string()
    } else {
        format!("/dev/cpuset{}", rel)
    };
    let set = ["effective_cpus", "cpus"].iter().find_map(|f| {
        fs::read_to_string(format!("{}/{}", dir, f))
            .ok()
            .map(|s| parse_cpu_ranges(s.trim(), None))
            .filter(|set| set.count() > 0)
    })?;
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() > 64 {
        cache.clear();
    }
    cache.insert(rel.to_string(), (Instant::now(), set));
    Some(set)
}

/// 目标 mask 在当前组 QoS 天花板下能达到的实际 mask。
/// 交集为空表示目标与系统组完全互斥（如后台组 0-3 遇 hp 规则）：
/// 保持系统钳制，不逃逸；应用回前台系统移入 top-app 后，
/// 周期同步发现 mask 不符即在组内补绑。
fn clamped_expected(target: &CpuSet, group: &CpuSet) -> CpuSet {
    target.intersect(group)
}

fn move_to_tasks(tasks_path: &str, tid: i32) -> std::io::Result<()> {
    fs::OpenOptions::new()
        .append(true)
        .open(tasks_path)
        .and_then(|mut f| writeln!(f, "{}", tid))
}

/// 内核线程判定：/proc/<tid>/stat flags 的 PF_KTHREAD 位。
/// 内核线程写 cpuset tasks 恒 EINVAL（真机线程 102 即此类），
/// 绑核/移组对它都无意义，直接跳过不报错不重试。
fn is_kernel_thread(tid: i32) -> bool {
    if tid <= 2 {
        return true;
    }
    let mut out = [0u64; 1];
    // rest 首字段是 state(field3)，flags 是 field9 => 下标 6
    stat_fields(tid, &[6], &mut out) && out[0] & 0x200000 != 0
}

fn root_superset(cpus: &CpuSet) -> bool {
    group_cpus("/").is_some_and(|root| cpus.subtract(&root).count() == 0)
}

/// 恢复线程到系统默认：只放宽 affinity 到全核（被当前系统组
/// 钳制即恢复系统 QoS），绝不逃逸根组。旧实现经 affinity_set
/// (present) 把每个被恢复线程都移进根组，配置重载/删规则后
/// 全体线程脱离 top-app/background 管理。仅当线程还留在本
/// 模块自建子组（窄掩码会钳住恢复）时才移回根组。
pub fn affinity_restore(tid: i32, topo: &CpuTopology) {
    if is_kernel_thread(tid) {
        return;
    }
    if let Some(rel) = current_group_rel(tid) {
        let base_rel = format!("/{}", base_cpuset_name());
        if is_own_group_rel(&rel, &base_cpuset_name()) && rel != base_rel {
            let _ = move_to_tasks("/dev/cpuset/tasks", tid);
        }
    }
    let _ = topo.present_cpus.set_affinity(tid);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AffinityOutcome {
    /// 实际 affinity 已回读等于目标 mask，真绑核
    Applied,
    /// 系统组 QoS 天花板钳制：实际 mask 只是目标与组掩码的
    /// 交集（或交集为空、保持系统钳制），目标并未真绑上。
    /// 不得记已应用/不写 APPLIED 占位；条目保留，周期同步
    /// 在组变宽（回前台 top-app 等）后重试真绑。不逃逸根组
    /// 丢 QoS，也不记失败日志刷屏。
    Clamped,
    Dead,
    Failed,
}

/// 钳制交集对应的结果：交集即目标本身才是真 Applied，
/// 部分交集/空交集都是 Clamped（假 Applied 会让调用方记
/// 已应用、写占位，组变宽后也无人重试，游戏线程恒全核/
/// 窄核即此缺口之一）。
fn clamped_outcome(target: &CpuSet, inter: &CpuSet) -> AffinityOutcome {
    if inter == target {
        AffinityOutcome::Applied
    } else {
        AffinityOutcome::Clamped
    }
}

/// 回读实际 affinity 判定结果：等于目标 Applied；等于
/// 目标∩组掩码且非空、且不等于目标 Clamped；其余 Failed
/// （外部漂移/未知状态，保留旧 mask 下轮重试）。
fn verify_outcome(target: &CpuSet, group: Option<&CpuSet>, curr: &CpuSet) -> AffinityOutcome {
    if curr == target {
        return AffinityOutcome::Applied;
    }
    match group {
        Some(g) => {
            let inter = clamped_expected(target, g);
            if inter.count() > 0 && *curr == inter {
                AffinityOutcome::Clamped
            } else {
                AffinityOutcome::Failed
            }
        }
        None => AffinityOutcome::Failed,
    }
}

/// 对单线程应用亲和性。Failed 不得记为已应用，调用方须保留旧
/// mask 并在周期同步重试；Dead 才清理条目。
///
/// QoS 原则（v256 修移组逃逸丢系统组 QoS）：系统 cpuset 组
/// （top-app/foreground/background/system 等）是前后台天花板，
/// 规则 mask 只在天花板内生效。旧实现子组移组不可用/失败时
/// 无条件把线程逃逸到根组：后台与开机自启线程脱离 background
/// 钳制占大核、前台线程脱离 top-app 管理，开机卡桌面/解锁
/// 延迟与功耗都与此有关。现行规则：
/// - 子组移组可用：移入自建子组（原设计）；根组只作中转，
///   子组仍移不进则移回原系统组，不留根组。
/// - 子组移组不可用/熔断/未启用：不移组，只在原组内设
///   affinity；目标超出组掩码时被钳制到交集（交集为空保持
///   系统钳制），记 Clamped 单独成态（天花板内已达最佳，
///   但不记已应用/不写占位），回前台组变宽后周期同步补绑。
/// - 仅线程已在本模块自建窄子组、或已在根组时，才用根组
///   落点（无系统 QoS 可丢）。
pub fn affinity_set(
    tid: i32,
    cpus: &CpuSet,
    cpuset_dir: &str,
    topo: &CpuTopology,
) -> AffinityOutcome {
    let cur_aff = CpuSet::get_affinity(tid);
    if cur_aff.is_none() && !std::path::Path::new(&format!("/proc/{}", tid)).exists() {
        return AffinityOutcome::Dead;
    }
    if cur_aff.is_some_and(|curr| curr == *cpus) {
        // 已在目标 mask：绑核已生效，直接返回。原先仍读
        // /proc/<tid>/stat+cpuset、写根组 tasks 做移组确认，
        // 应用打开时几十线程逐个走全套是卡顿来源；
        // 组被系统改窄时 affinity 会被钳制，下轮 mask 不符
        // 自然走完整路径
        return AffinityOutcome::Applied;
    }
    if is_kernel_thread(tid) {
        // 内核线程有意跳过，不当失败无限重试
        return AffinityOutcome::Applied;
    }
    let base_name = base_cpuset_name();
    let mut orig_rel = current_group_rel(tid);
    let mut orig_cpus = orig_rel.as_deref().and_then(group_cpus);
    let orig_is_own = orig_rel
        .as_deref()
        .is_some_and(|rel| is_own_group_rel(rel, &base_name));
    let orig_is_root = orig_rel.as_deref() == Some("/");
    let mut move_err: Option<std::io::Error> = None;

    if topo.cpuset_enabled && cpuset_move_ok() && !move_breaker::suspended(cpuset_dir) {
        let tasks_of = |dir: &str| -> String {
            if dir.is_empty() {
                format!("{}/tasks", base_cpuset())
            } else {
                format!("{}/{}/tasks", base_cpuset(), dir)
            }
        };
        let expect_rel = if cpuset_dir.is_empty() {
            format!("/{}", base_name)
        } else {
            format!("/{}/{}", base_name, cpuset_dir)
        };
        if orig_rel.as_deref() == Some(expect_rel.as_str()) {
            move_breaker::on_success(cpuset_dir);
        } else {
            // 尝试序列，每步失败才进下一步；ESRCH 立即返回。
            // 内核 attach 校验要求当前 affinity 与目标组有交集，
            // 故先设目标/放宽全核再移；与原组完全互斥时经根组
            // 中转（瞬时），子组成功即离开根组。
            let mut try_move = |path: &str| -> Result<bool, ()> {
                match move_to_tasks(path, tid) {
                    Ok(()) => Ok(true),
                    Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Err(()),
                    Err(e) => {
                        move_err = Some(e);
                        Ok(false)
                    }
                }
            };
            let seq = (|| -> Result<bool, ()> {
                if try_move(&tasks_of(cpuset_dir))? {
                    return Ok(true);
                }
                let _ = cpus.set_affinity(tid);
                if try_move(&tasks_of(cpuset_dir))? {
                    return Ok(true);
                }
                let _ = topo.present_cpus.set_affinity(tid);
                if try_move(&tasks_of(cpuset_dir))? {
                    return Ok(true);
                }
                heal_base_cpuset(topo);
                let dir = ensure_cpuset_dir_force(cpus, topo);
                if try_move(&tasks_of(&dir))? {
                    return Ok(true);
                }
                if root_superset(cpus) && move_to_tasks("/dev/cpuset/tasks", tid).is_ok() {
                    let _ = cpus.set_affinity(tid);
                    if try_move(&tasks_of(&dir))? {
                        return Ok(true);
                    }
                    // 子组仍移不进：原系统组线程移回去保 QoS，
                    // 不再留根组；原已在自建组/根组才留根组绑核
                    if !orig_is_own && !orig_is_root {
                        if let Some(rel) = &orig_rel {
                            let _ = move_to_tasks(
                                &format!("/dev/cpuset{}/tasks", rel),
                                tid,
                            );
                        }
                    }
                }
                Ok(false)
            })();
            match seq {
                Err(()) => return AffinityOutcome::Dead,
                Ok(true) => {
                    move_breaker::on_success(cpuset_dir);
                    orig_cpus = Some(*cpus);
                }
                Ok(false) => {
                    move_breaker::on_failure(cpuset_dir);
                    // 移组失败后线程可能已不在原组（根组中转后
                    // 移回也失败）：刷新原组信息供尾部钳制判定
                    if let Some(rel) = current_group_rel(tid) {
                        orig_cpus = group_cpus(&rel);
                        orig_rel = Some(rel);
                    }
                    let n = cpuset_fail_log_due();
                    if n > 0 {
                        eprintln!(
                            "cpuset: 线程 {}({}) 移入 {}/{} 失败 ({})，保留原组 {} 内绑核不逃逸根组（affinity={}，60 秒内累计 {} 次，只记此条）",
                            tid,
                            tid_comm(tid).unwrap_or_default(),
                            base_cpuset(),
                            cpuset_dir,
                            move_err.as_ref().map(|e| e.to_string()).unwrap_or_default(),
                            orig_rel.as_deref().unwrap_or("?"),
                            CpuSet::get_affinity(tid)
                                .map(|a| a.to_range_string())
                                .unwrap_or_default(),
                            n
                        );
                    }
                }
            }
        }
    } else if orig_is_own
        && orig_cpus.is_some_and(|g| cpus.subtract(&g).count() > 0)
        && root_superset(cpus)
    {
        // 线程还留在本模块自建窄子组且子组移组当前不可用：
        // 移根组才能应用新 mask（自建组无系统 QoS 可丢）
        if move_to_tasks("/dev/cpuset/tasks", tid).is_ok() {
            orig_cpus = group_cpus("/");
        }
    }
    // affinity 收尾：在当前组天花板内设目标 mask。系统组内
    // 绝不因钳制逃逸根组（见函数头 QoS 原则）。
    match cpus.set_affinity(tid) {
        Ok(()) => {}
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => {
            return AffinityOutcome::Dead;
        }
        Err(e) => {
            // 目标与当前组完全互斥时 setaffinity 恒 EINVAL：
            // 保持系统钳制即天花板内最佳，记 Clamped 待组变宽
            // 后周期同步补绑，不刷失败日志、不逃逸根组
            if let Some(g) = orig_cpus {
                let inter = clamped_expected(cpus, &g);
                if inter.count() == 0 {
                    return clamped_outcome(cpus, &inter);
                }
                // 交集非空却设失败：显式设交集再判；交集只是
                // 目标子集时记 Clamped，不假报 Applied
                if inter.set_affinity(tid).is_ok()
                    && CpuSet::get_affinity(tid).is_some_and(|curr| curr == inter)
                {
                    return clamped_outcome(cpus, &inter);
                }
            }
            let n = cpuset_fail_log_due();
            if n > 0 {
                eprintln!(
                    "affinity: 线程 {} 绑核失败 ({})（60 秒内累计 {} 次，只记此条）",
                    tid, e, n
                );
            }
            return AffinityOutcome::Failed;
        }
    }
    match CpuSet::get_affinity(tid) {
        // 等于目标 Applied；被系统组钳制到交集 Clamped
        // （天花板内已达最佳但未真绑，见 QoS 原则）；其余 Failed
        Some(curr) => verify_outcome(cpus, orig_cpus.as_ref(), &curr),
        None if !std::path::Path::new(&format!("/proc/{}", tid)).exists() => {
            AffinityOutcome::Dead
        }
        None => AffinityOutcome::Failed,
    }
}

/// 遍历 /proc 匹配目标进程，返回 匹配数与总进程数
pub(crate) fn proc_walk(
    cfg: &AppConfig,
    filter: impl Fn(i32) -> bool,
    mut f: impl FnMut(i32, &str, bool),
) -> (usize, i32) {
    let Some(entries) = fs::read_dir("/proc").ok() else { return (0, 0) };
    let mut count = 0;
    let mut total: i32 = 0;
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else { continue };
        total += 1;
        if !filter(pid) { continue; }
        let Some(pkg) = read_cmdline(pid).or_else(|| tid_comm(pid)) else { continue };
        if !cfg.pkgs.contains(&pkg) { continue; }
        f(pid, &pkg, cfg.has_thread_rules.contains(&pkg));
        count += 1;
    }
    (count, total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(cpus: &[usize]) -> CpuSet {
        let mut s = CpuSet::new();
        for &c in cpus {
            s.set(c);
        }
        s
    }

    #[test]
    fn own_group_detection_excludes_system_groups() {
        assert!(is_own_group_rel("/AppOpt", "AppOpt"));
        assert!(is_own_group_rel("/AppOpt/6-7", "AppOpt"));
        assert!(!is_own_group_rel("/", "AppOpt"));
        assert!(!is_own_group_rel("/top-app", "AppOpt"));
        assert!(!is_own_group_rel("/background", "AppOpt"));
        assert!(!is_own_group_rel("/AppOptOther/6-7", "AppOpt"));
    }

    #[test]
    fn clamped_expected_is_group_ceiling_intersection() {
        // 后台组 0-3 遇 hp 规则 6-7：交集为空，保持系统钳制
        assert_eq!(clamped_expected(&set(&[6, 7]), &set(&[0, 1, 2, 3])).count(), 0);
        // top-app 全核覆盖目标：交集即目标本身
        assert_eq!(
            clamped_expected(&set(&[4, 5, 6, 7]), &set(&[0, 1, 2, 3, 4, 5, 6, 7])),
            set(&[4, 5, 6, 7])
        );
        // 部分覆盖：钳制到交集
        assert_eq!(
            clamped_expected(&set(&[4, 5, 6, 7]), &set(&[0, 1, 2, 3, 4, 5])),
            set(&[4, 5])
        );
    }

    #[test]
    fn clamped_outcome_only_full_intersection_is_applied() {
        // 交集即目标：真绑
        assert_eq!(
            clamped_outcome(&set(&[6, 7]), &set(&[6, 7])),
            AffinityOutcome::Applied
        );
        // 部分交集：钳制，不记已应用
        assert_eq!(
            clamped_outcome(&set(&[4, 5, 6, 7]), &set(&[4, 5])),
            AffinityOutcome::Clamped
        );
        // 空交集（后台组遇 hp 规则）：钳制，保持系统 QoS
        assert_eq!(
            clamped_outcome(&set(&[6, 7]), &set(&[])),
            AffinityOutcome::Clamped
        );
    }

    #[test]
    fn verify_outcome_distinguishes_applied_clamped_failed() {
        let target = set(&[4, 5, 6, 7]);
        // 回读等于目标：Applied（组再宽也不影响）
        assert_eq!(
            verify_outcome(&target, Some(&set(&[0, 1, 2, 3, 4, 5])), &target),
            AffinityOutcome::Applied
        );
        // 回读等于目标∩组掩码：Clamped，组变宽后周期重试
        assert_eq!(
            verify_outcome(&target, Some(&set(&[0, 1, 2, 3, 4, 5])), &set(&[4, 5])),
            AffinityOutcome::Clamped
        );
        // 交集为空时实际停在系统组内：不是钳制交集，记 Failed 重试
        // （空交集的 Clamped 由 setaffinity EINVAL 分支判定）
        assert_eq!(
            verify_outcome(&set(&[6, 7]), Some(&set(&[0, 1, 2, 3])), &set(&[0, 1, 2, 3])),
            AffinityOutcome::Failed
        );
        // 外部漂移到无关 mask / 无组信息：Failed
        assert_eq!(
            verify_outcome(&target, Some(&set(&[0, 1, 2, 3, 4, 5, 6, 7])), &set(&[0, 1])),
            AffinityOutcome::Failed
        );
        assert_eq!(
            verify_outcome(&target, None, &set(&[0, 1, 2, 3, 4, 5, 6, 7])),
            AffinityOutcome::Failed
        );
    }

    #[test]
    fn parse_stat_fields_handles_parens_and_spaces_in_comm() {
        // comm 含空格与括号；rest 下标 6=flags、11=utime、19=starttime
        let stat = "123 (my (thread) name) S 1 2 3 4 5 4194304 7 8 9 10 111 222 13 14 15 16 17 18 9999 20";
        let mut out = [0u64; 3];
        assert!(parse_stat_fields(stat, &[6, 11, 19], &mut out));
        assert_eq!(out, [4194304, 111, 9999]);
        assert!(!parse_stat_fields("123 (x) S 1 2", &[19], &mut [0u64; 1]));
    }
}
