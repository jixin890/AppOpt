use std::fs;
use std::io::Write as _;
use std::os::unix::fs::FileExt;

use crate::{MAX_PKG_LEN, MAX_THREAD_LEN};
use crate::config::AppConfig;
use crate::cpuset::{
    base_cpuset, cpuset_move_ok, ensure_cpuset_dir_force, heal_base_cpuset,
    parse_cpu_ranges, CpuSet,
    CpuTopology,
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

/// 线程启动时间（/proc/<tid>/stat field22），tid 复用身份校验用
pub(crate) fn tid_starttime(tid: i32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{}/stat", tid)).ok()?;
    let rest = stat.rsplit_once(')')?.1;
    // rest[0]=state(field3)，starttime=field22 -> 下标 19
    rest.split_whitespace().nth(19)?.parse().ok()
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
/// 已在组内就不再重复写 tasks：周期同步原先每轮对全部线程重移组。
fn already_in_group(tid: i32, base: &str, dir: &str) -> bool {
    let rel = base.strip_prefix("/dev/cpuset").unwrap_or(base);
    let expect = if dir.is_empty() {
        if rel.is_empty() { "/".to_string() } else { rel.to_string() }
    } else {
        format!("{}/{}", rel, dir)
    };
    fs::read_to_string(format!("/proc/{}/cpuset", tid))
        .map(|s| s.trim() == expect)
        .unwrap_or(false)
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
    let Ok(stat) = fs::read_to_string(format!("/proc/{}/stat", tid)) else {
        return false;
    };
    let Some(rest) = stat.rsplit(") ").next() else { return false };
    // rest 首字段是 state(field3)，flags 是 field9 => 下标 6
    rest.split_whitespace()
        .nth(6)
        .and_then(|f| f.parse::<u64>().ok())
        .is_some_and(|flags| flags & 0x200000 != 0)
}

fn root_superset(cpus: &CpuSet) -> bool {
    // 根组 cpus 基本不变，缓存一次免逐线程读文件
    static ROOT: std::sync::OnceLock<CpuSet> = std::sync::OnceLock::new();
    let root = ROOT.get_or_init(|| {
        fs::read_to_string("/dev/cpuset/cpus")
            .map(|s| parse_cpu_ranges(s.trim(), None))
            .unwrap_or_default()
    });
    root.count() > 0 && cpus.subtract(root).count() == 0
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AffinityOutcome {
    Applied,
    Dead,
    Failed,
}

/// 对单线程应用亲和性。Failed 不得记为已应用，调用方须保留旧
/// mask 并在周期同步重试；Dead 才清理条目。
/// 移组顺序（cpuset 全修）：内核 attach 校验要求线程当前 affinity
/// 与目标组 cpus 有交集，affinity 已被收窄到目标外时
/// 直接写 tasks 恒 EINVAL——旧实现只移组后设 affinity，
/// 这类线程永远移不进去、累计失败。现依次尝试：
/// 移组 -> 先设目标 affinity 再移 -> 放宽全核再移 -> 自愈重建组
/// 再移 -> 逃逸根组+设目标 affinity+再移子组；全失败才逃逸根组
/// 只设 affinity（绑核真生效）并限频记一条带诊断的日志。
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
    let mask_ok = cur_aff.is_some_and(|curr| curr == *cpus);
    if mask_ok {
        // 已在目标 mask：绑核已生效，直接返回。原先仍读
        // /proc/<tid>/stat+cpuset、写根组 tasks 做移组确认，
        // 应用打开时几十线程逐个走全套是卡顿来源；
        // 组被系统改窄时 affinity 会被钳制，下轮 mask 不符
        // 自然走完整逃逸路径
        return AffinityOutcome::Applied;
    }
    if is_kernel_thread(tid) {
        // 内核线程有意跳过，不当失败无限重试
        return AffinityOutcome::Applied;
    }
    let mut moved = false;
    let mut move_err: Option<std::io::Error> = None;
    if topo.cpuset_enabled && !cpuset_move_ok() {
        // 探针已实测内核拒绝子组移组：不再逐线程重试报错，
        // 直接逃逸根组（根组 tasks 可写）+ affinity 收尾绑核
        if already_in_group(tid, "/dev/cpuset", "") {
            moved = true;
        } else if root_superset(cpus)
            && move_to_tasks("/dev/cpuset/tasks", tid).is_ok()
        {
            moved = true;
        }
    } else if topo.cpuset_enabled && !move_breaker::suspended(cpuset_dir) {
        let tasks_of = |dir: &str| -> String {
            if dir.is_empty() {
                format!("{}/tasks", base_cpuset())
            } else {
                format!("{}/{}/tasks", base_cpuset(), dir)
            }
        };
        if already_in_group(tid, &base_cpuset(), cpuset_dir) {
            moved = true;
            move_breaker::on_success(cpuset_dir);
        } else {
            // 尝试序列，每步失败才进下一步；ESRCH 立即返回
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
                // affinity 与目标无交集是 EINVAL 主因：先把 affinity
                // 设到目标（当前组允许时）再移
                let _ = cpus.set_affinity(tid);
                if try_move(&tasks_of(cpuset_dir))? {
                    return Ok(true);
                }
                // 放宽到全核（内核按当前组钳制）再移
                let _ = topo.present_cpus.set_affinity(tid);
                if try_move(&tasks_of(cpuset_dir))? {
                    return Ok(true);
                }
                // 自愈父组+强制复验重建子组（cpus/mems 被改写时）
                heal_base_cpuset(topo);
                let dir = ensure_cpuset_dir_force(cpus, topo);
                if try_move(&tasks_of(&dir))? {
                    return Ok(true);
                }
                // 逃逸根组（全核组，与任何 affinity 有交集）后设
                // 目标 affinity，再移子组：当前组与目标互斥时唯一通路
                if root_superset(cpus) && move_to_tasks("/dev/cpuset/tasks", tid).is_ok() {
                    let _ = cpus.set_affinity(tid);
                    if try_move(&tasks_of(&dir))? {
                        return Ok(true);
                    }
                    // 子组仍移不进：留根组+目标 affinity，绑核已生效
                    let _ = move_to_tasks("/dev/cpuset/tasks", tid);
                    let _ = cpus.set_affinity(tid);
                }
                Ok(false)
            })();
            match seq {
                Err(()) => return AffinityOutcome::Dead,
                Ok(true) => {
                    moved = true;
                    move_breaker::on_success(cpuset_dir);
                }
                Ok(false) => {
                    move_breaker::on_failure(cpuset_dir);
                    let n = cpuset_fail_log_due();
                    if n > 0 {
                        let grp = fs::read_to_string(format!("/proc/{}/cpuset", tid))
                            .map(|s| s.trim().to_string())
                            .unwrap_or_default();
                        let aff = CpuSet::get_affinity(tid)
                            .map(|a| a.to_range_string())
                            .unwrap_or_default();
                        let base = base_cpuset();
                        let sub_cpus = fs::read_to_string(
                            format!("{}/{}/cpus", base, cpuset_dir),
                        )
                        .map(|s| s.trim().to_string())
                        .unwrap_or_default();
                        let sub_mems = fs::read_to_string(
                            format!("{}/{}/mems", base, cpuset_dir),
                        )
                        .map(|s| s.trim().to_string())
                        .unwrap_or_default();
                        let parent_cpus = fs::read_to_string(format!("{}/cpus", base))
                            .map(|s| s.trim().to_string())
                            .unwrap_or_default();
                        eprintln!(
                            "cpuset: 线程 {}({}) 移入 {}/{} 失败 ({})，已逃逸根组绑核（当前组={} affinity={} 子组cpus={} mems={} 父组cpus={}，60 秒内累计 {} 次，只记此条）",
                            tid,
                            tid_comm(tid).unwrap_or_default(),
                            base,
                            cpuset_dir,
                            move_err.as_ref().map(|e| e.to_string()).unwrap_or_default(),
                            grp, aff, sub_cpus, sub_mems, parent_cpus, n
                        );
                    }
                }
            }
        }
    }
    // affinity 收尾：已符合且已移组则零操作；否则设目标并回读，
    // 被当前组钳制（回读不等）且未移组成功时逃逸根组再设一次
    let need_aff = !mask_ok
        || CpuSet::get_affinity(tid).is_some_and(|curr| curr != *cpus);
    if need_aff {
        if let Err(e) = cpus.set_affinity(tid) {
            if e.raw_os_error() == Some(libc::ESRCH) {
                return AffinityOutcome::Dead;
            }
            if root_superset(cpus) {
                let _ = move_to_tasks("/dev/cpuset/tasks", tid);
                if cpus.set_affinity(tid).is_ok()
                    && CpuSet::get_affinity(tid).is_some_and(|curr| curr == *cpus)
                {
                    return AffinityOutcome::Applied;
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
        if CpuSet::get_affinity(tid).is_some_and(|curr| curr != *cpus)
            && root_superset(cpus)
        {
            // 设成功但被组钳制截断（已移组也一样）：逃逸根组
            // 重设，绑核才真生效；回读仍不等记 Failed 待重试
            let _ = move_to_tasks("/dev/cpuset/tasks", tid);
            let _ = cpus.set_affinity(tid);
        }
    }
    let _ = moved;
    match CpuSet::get_affinity(tid) {
        Some(curr) if curr == *cpus => AffinityOutcome::Applied,
        Some(_) => AffinityOutcome::Failed,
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
