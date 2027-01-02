use std::collections::HashSet;
use std::time::{Duration, Instant};

use crate::apply_affinity::{affinity_set, proc_walk, task_tids, tid_comm};
use crate::cache::ProcCache;
use crate::config::AppConfig;

pub struct ProcScanState {
    pub cache: ProcCache,
    pub last_proc_count: i32,
    pub scan_all_proc: bool,
    pub tracked_pids: HashSet<i32>,
    pub last_proc_total: i32,
    pub force_affinity: bool,
    /// 显式强制扫描（配置变更/模式切换）：不受最小扫描间隔门控
    pub scan_forced: bool,
    pub last_full_scan: Instant,
    seen_tids: HashSet<i32>,
}

impl ProcScanState {
    pub fn new() -> Self {
        Self {
            cache: ProcCache::new(),
            last_proc_count: 0,
            scan_all_proc: false,
            tracked_pids: HashSet::new(),
            last_proc_total: 0,
            force_affinity: false,
            scan_forced: false,
            last_full_scan: Instant::now() - Duration::from_secs(3600),
            seen_tids: HashSet::new(),
        }
    }
}

pub fn proc_scan(cfg: &AppConfig, state: &mut ProcScanState) -> usize {
    // v254 修 proc 模式不绑核: 原先每轮全量恢复全核再以哑回调
    // 填充缓存, affinity_sync 又因 mask 未变跳过下发, 线程恒全核。
    // 现扫描时真下发 affinity; 不再全量恢复重绑(每 30 秒全线程
    // 迁移一遍致卡顿), 只恢复本轮消失的旧条目, 删规则/asoul
    // 由 task_apply 当场恢复移除。
    state.last_full_scan = Instant::now();
    state.scan_forced = false;
    state.seen_tids.clear();
    let old_tids: Vec<i32> = state.cache.tasks.keys().copied().collect();

    let (count, current_proc_total) = proc_walk(
        cfg,
        |pid| state.scan_all_proc || state.tracked_pids.contains(&pid),
        |pid, pkg, has_thread_rules| {
            proc_tasks(pid, pkg, has_thread_rules, cfg, &mut state.cache, &mut state.seen_tids);
        },
    );
    // /proc 读取失败（total=0）时 seen 为空，不得把全部已绑
    // 线程误判消失恢复
    if current_proc_total > 0 {
        for tid in old_tids {
            if !state.seen_tids.contains(&tid) {
                state.cache.task_del_restore(tid, &cfg.topo);
            }
        }
    }

    state.scan_all_proc = current_proc_total > state.last_proc_total;
    state.last_proc_total = current_proc_total;

    count
}

/// sysinfo 进程数变化或 kill(pid,0) 失败时触发 proc_scan
pub fn cache_sync(state: &mut ProcScanState, cfg: &AppConfig) {
    // 周期全量扫描兜底：已跟踪进程内新线程/线程改名靠进程数变化发现不了
    let mut need_reload = state.scan_all_proc
        || state.last_full_scan.elapsed() >= Duration::from_secs(30);
    if need_reload {
        state.scan_all_proc = true;
    }

    let mut info: libc::sysinfo = unsafe { std::mem::zeroed() };
    if unsafe { libc::sysinfo(&mut info) } != 0 {
        need_reload = true;
    } else {
        let current_proc_count = info.procs as i32;
        // 进程数任何增加都增量发现（原 >11 才扫，少量新进程会永久漏掉）
        if current_proc_count > state.last_proc_count {
            need_reload = true;
            state.scan_all_proc = true;
        }
        state.last_proc_count = current_proc_count;
    }

    if !need_reload {
        for &pid in state.tracked_pids.iter() {
            if unsafe { libc::kill(pid, 0) } != 0 {
                need_reload = true;
                break;
            }
        }
    }

    // 开机进程数持续增长会让每轮都全量扫描（/proc 全走 +
    // 全部命中线程 task_apply），与桌面/解锁抢 CPU；非显式
    // 触发的扫描最小间隔 4 秒，期间 scan_all_proc 保持置位，
    // 下轮到期再扫，新进程最多迟绑一个间隔
    if need_reload
        && !state.scan_forced
        && state.last_full_scan.elapsed() < Duration::from_secs(4)
    {
        return;
    }

    if need_reload {
        let new_count = proc_scan(cfg, state);

        state.tracked_pids.clear();
        state.tracked_pids.reserve(new_count);
        state
            .tracked_pids
            .extend(state.cache.tasks.values().map(|t| t.pid));

        state.force_affinity = true;
    }
}

/// 扫描 task 下全部 tid 仅填充缓存，返回 true 表示至少一个 tid 插入成功
fn proc_tasks(
    pid: i32,
    pkg: &str,
    has_thread_rules: bool,
    cfg: &AppConfig,
    cache: &mut ProcCache,
    seen_tids: &mut HashSet<i32>,
) -> bool {
    let Some(tids) = task_tids(pid) else { return false };
    let mut any_inserted = false;
    for tid in tids {
        seen_tids.insert(tid);
        let thread_name = if has_thread_rules {
            tid_comm(tid).unwrap_or_default()
        } else {
            String::new()
        };

        let topo = &cfg.topo;
        let inserted = cache.task_apply(tid, pid, pkg, &thread_name, cfg, |t, cpus, dir| {
            affinity_set(t, cpus, dir, topo)
        });
        any_inserted |= inserted;
    }
    any_inserted
}
