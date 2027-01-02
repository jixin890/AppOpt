use std::collections::HashSet;
use std::time::{Duration, Instant};

use crate::apply_affinity::{proc_walk, task_tids, tid_comm};
use crate::cache::ProcCache;
use crate::config::AppConfig;

pub struct ProcScanState {
    pub cache: ProcCache,
    pub last_proc_count: i32,
    pub scan_all_proc: bool,
    pub tracked_pids: HashSet<i32>,
    pub last_proc_total: i32,
    pub force_affinity: bool,
    pub last_full_scan: Instant,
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
            last_full_scan: Instant::now() - Duration::from_secs(3600),
        }
    }
}

pub fn proc_scan(cfg: &AppConfig, state: &mut ProcScanState) -> usize {
    // 先恢复旧条目再重建，删规则/asoul 后不残留旧绑定与 FIFO/nice
    state.cache.clear_and_restore(&cfg.topo);
    state.last_full_scan = Instant::now();

    let (count, current_proc_total) = proc_walk(
        cfg,
        |pid| state.scan_all_proc || state.tracked_pids.contains(&pid),
        |pid, pkg, has_thread_rules| {
            proc_tasks(pid, pkg, has_thread_rules, cfg, &mut state.cache);
        },
    );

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
) -> bool {
    let Some(tids) = task_tids(pid) else { return false };
    let mut any_inserted = false;
    for tid in tids {
        let thread_name = if has_thread_rules {
            tid_comm(tid).unwrap_or_default()
        } else {
            String::new()
        };

        let inserted = cache.task_apply(tid, pid, pkg, &thread_name, cfg, |_, _, _| false);
        any_inserted |= inserted;
    }
    any_inserted
}
