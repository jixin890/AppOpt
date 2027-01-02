use std::collections::HashMap;

use crate::apply_affinity::{affinity_set, tid_starttime, AffinityOutcome};
use crate::config::{is_game_pkg, AppConfig, RuleMods, RUN_MODE_ASOUL};
use std::sync::atomic::Ordering;
use crate::cpuset::CpuSet;
use crate::rule_match::{comm_to_pkg, thread_affinity};

pub struct TaskEntry {
    pub pid: i32,
    pub pkg: String,
    pub thread: String,
    pub cpus: CpuSet,
    pub cpuset_dir: String,
    pub is_thread_rule: bool,
    pub applied_nice: Option<i32>,
    pub applied_rt: Option<i32>,
    pub prio_checked: bool,
    /// 线程启动时间（/proc/<tid>/stat field22）：tid 复用身份校验，
    /// 不符说明原线程已死、tid 被新线程占用，不得对新线程恢复/绑核
    pub starttime: Option<u64>,
    /// 周期同步计数：每 10 轮强制回读优先级，纠正外部漂移
    pub sync_ticks: u32,
}

/// 条目身份是否仍是同一线程。starttime 未记录（读不到）时放行旧逻辑；
/// 记录过且当前读不到/不符 = 原线程已死或 tid 已复用。
pub fn entry_identity_ok(tid: i32, entry: &TaskEntry) -> bool {
    match entry.starttime {
        None => true,
        Some(st) => tid_starttime(tid) == Some(st),
    }
}

/// 应用 nice/rt 修饰符。
/// 回读当前值再决定是否下发：首次失败不记已应用、外部改回能纠正。
fn apply_priority(entry: &mut TaskEntry, tid: i32, mods: &RuleMods) {
    let want_nice = mods.nice;
    let want_rt = mods.rt;
    // 已回读确认过且目标未变：跳过 getpriority/sched_* 三连系统调用
    // （周期同步对全部线程逐个回读是掉帧来源之一）
    if entry.prio_checked && entry.applied_nice == want_nice && entry.applied_rt == want_rt {
        return;
    }
    let want_nice_val = want_nice.unwrap_or(0);
    // getpriority 返回 -1 可能是合法 nice=-1，须先清 errno 再判
    let cur_nice = unsafe {
        #[cfg(target_os = "android")]
        let errno_ptr = libc::__errno();
        #[cfg(not(target_os = "android"))]
        let errno_ptr = libc::__errno_location();
        *errno_ptr = 0;
        let v = libc::getpriority(libc::PRIO_PROCESS, tid as libc::id_t);
        if v == -1 && *errno_ptr != 0 { None } else { Some(v) }
    };
    if cur_nice != Some(want_nice_val) {
        if unsafe { libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, want_nice_val) } == 0 {
            entry.applied_nice = want_nice;
        } else {
            entry.applied_nice = None;
        }
    } else {
        entry.applied_nice = want_nice;
    }
    let (want_policy, want_prio) = match want_rt {
        Some(r) => (libc::SCHED_FIFO, r),
        None => (0, 0), // SCHED_OTHER（Android libc 无此常量）
    };
    let cur_policy = unsafe { libc::sched_getscheduler(tid) };
    let mut cur_param = libc::sched_param { sched_priority: 0 };
    let cur_prio = if unsafe { libc::sched_getparam(tid, &mut cur_param) } == 0 {
        cur_param.sched_priority
    } else { -1 };
    if cur_policy != want_policy || (want_rt.is_some() && cur_prio != want_prio) {
        let param = libc::sched_param { sched_priority: want_prio };
        if unsafe { libc::sched_setscheduler(tid, want_policy, &param) } == 0 {
            entry.applied_rt = want_rt;
        } else {
            entry.applied_rt = None;
        }
    } else {
        entry.applied_rt = want_rt;
    }
    entry.prio_checked = true;
}

/// 恢复单个条目到默认状态（全核 + nice 0 + SCHED_OTHER），删规则/asoul/改名时用。
/// tid 已复用（starttime 不符）时绝不恢复：那会把新线程的
/// affinity/nice/FIFO 误改成默认。
pub fn restore_entry(tid: i32, entry: &mut TaskEntry, topo: &crate::cpuset::CpuTopology) {
    if !entry_identity_ok(tid, entry) {
        return;
    }
    entry.prio_checked = false;
    apply_priority(entry, tid, &RuleMods::default());
    affinity_set(tid, &topo.present_cpus, "", topo);
}

/// 双模式共用进程缓存，eBPF 事件驱动增量维护，proc 模式触发全量重建
pub struct ProcCache {
    pub tasks: HashMap<i32, TaskEntry>,
    /// 周期同步分片队列：每轮只处理一小片，避免全量同步
    /// 一次性占满主循环数十毫秒致掉帧/事件积压
    sync_queue: Vec<i32>,
}

impl ProcCache {
    pub fn new() -> Self {
        Self {
            tasks: HashMap::new(),
            sync_queue: Vec::new(),
        }
    }

    /// 全量扫描前先把旧条目全部恢复默认再清缓存：
    /// 删规则/清空/asoul 切换后旧 affinity/nice/FIFO 不残留
    pub fn clear_and_restore(&mut self, topo: &crate::cpuset::CpuTopology) {
        for (tid, mut entry) in self.tasks.drain() {
            restore_entry(tid, &mut entry, topo);
        }
    }

    pub fn task_del(&mut self, tid: i32) {
        self.tasks.remove(&tid);
    }

    pub fn task_del_restore(&mut self, tid: i32, topo: &crate::cpuset::CpuTopology) {
        if let Some(mut old) = self.tasks.remove(&tid) {
            restore_entry(tid, &mut old, topo);
        }
    }

    /// comm 匹配包名，线程名时回退主线程条目
    pub fn pkg_lookup_comm(&self, pid: i32, comm: &str, cfg: &AppConfig) -> Option<String> {
        comm_to_pkg(pid, comm, cfg).or_else(|| self.tasks.get(&pid).map(|e| e.pkg.clone()))
    }

    /// 计算并应用线程亲和性，保护已有线程规则绑定防止降级
    pub fn task_apply<F>(
        &mut self,
        tid: i32,
        pid: i32,
        pkg: &str,
        comm: &str,
        cfg: &AppConfig,
        apply_fn: F,
    ) -> bool
    where
        F: FnOnce(i32, &CpuSet, &str) -> AffinityOutcome,
    {
        // tid 复用：旧条目身份不符说明原线程已死、tid 换了新线程，
        // 旧条目直接丢弃（不恢复，避免误改新线程），按新线程处理
        if self
            .tasks
            .get(&tid)
            .is_some_and(|old| !entry_identity_ok(tid, old))
        {
            self.tasks.remove(&tid);
        }
        // asoul 模式：游戏包只识别不绑定（日常线程原绑定不变）；
        // 此前已绑定的游戏线程恢复全核并移除条目
        if RUN_MODE_ASOUL.load(Ordering::Relaxed) && is_game_pkg(pkg, comm) {
            if let Some(mut old) = self.tasks.remove(&tid) {
                restore_entry(tid, &mut old, &cfg.topo);
            }
            return false;
        }
        let thread_name = if cfg.has_thread_rules.contains(pkg) { comm } else { "" };
        let Some(result) = thread_affinity(pkg, thread_name, tid, cfg) else {
            // 不再命中规则：恢复旧绑定/提权后移除，不留残留
            self.task_del_restore(tid, &cfg.topo);
            return false;
        };

        // 线程规则保护仅限身份未变；改名/换包后旧线程规则条目先恢复再重绑
        if !result.is_thread_rule
            && self.tasks.get(&tid).is_some_and(|old| {
                old.is_thread_rule && old.pkg == pkg && old.thread == thread_name
            })
        {
            return true;
        }
        if self.tasks.get(&tid).is_some_and(|old| old.pkg != pkg) {
            self.task_del_restore(tid, &cfg.topo);
        }

        // 已在目标 mask 不重绑（affinity_set 内亦有 getaffinity 短路）；
        // 外部漂移由周期 affinity_sync 回读纠正，不靠事件路径
        let unchanged = self
            .tasks
            .get(&tid)
            .is_some_and(|old| old.cpus == result.cpus && old.cpuset_dir == result.cpuset_dir);
        let mut outcome = AffinityOutcome::Applied;
        if !unchanged {
            outcome = apply_fn(tid, &result.cpus, &result.cpuset_dir);
            if outcome == AffinityOutcome::Dead {
                self.tasks.remove(&tid);
                return false;
            }
        }

        let mut entry = self.tasks.remove(&tid).unwrap_or(TaskEntry {
            pid,
            pkg: pkg.to_string(),
            thread: thread_name.to_string(),
            cpus: CpuSet::new(),
            cpuset_dir: String::new(),
            is_thread_rule: result.is_thread_rule,
            applied_nice: None,
            applied_rt: None,
            prio_checked: false,
            starttime: tid_starttime(tid),
            sync_ticks: 0,
        });
        entry.pid = pid;
        entry.pkg = pkg.to_string();
        entry.thread = thread_name.to_string();
        if outcome == AffinityOutcome::Applied {
            entry.cpus = result.cpus;
            entry.cpuset_dir = result.cpuset_dir;
        }
        // Failed：保留旧 mask（新条目为空集），周期同步/下轮扫描
        // 因 mask 不符自动重试，绝不假报已应用
        entry.is_thread_rule = result.is_thread_rule;
        if entry.starttime.is_none() {
            entry.starttime = tid_starttime(tid);
        }
        apply_priority(&mut entry, tid, &result.mods);
        self.tasks.insert(tid, entry);
        true
    }

    /// 周期重评估（选举/模式切换）并应用亲和性，
    /// 返回 dead_tids 供 eBPF 调用方清理 APPLIED_MAP。mask 未变不重绑。
    /// budget>0 时每轮只处理一片（分片队列轮转），全量同步不再
    /// 一次性阻塞主循环；budget=0 全量（proc 模式低频调用）。
    pub fn affinity_sync(&mut self, cfg: &AppConfig, budget: usize) -> Vec<i32> {
        let topo = &cfg.topo;
        if self.sync_queue.is_empty() {
            self.sync_queue = self.tasks.keys().copied().collect();
        }
        let take = if budget == 0 { self.sync_queue.len() } else { budget.min(self.sync_queue.len()) };
        let tids: Vec<i32> = self.sync_queue.drain(..take).collect();
        let mut dead_tids = Vec::new();
        for tid in tids {
            let Some(entry) = self.tasks.get(&tid) else { continue };
            // tid 复用：原线程已死，不对新线程绑核/恢复，清条目
            if !entry_identity_ok(tid, entry) {
                dead_tids.push(tid);
                continue;
            }
            let (_pid, pkg, thread) = (entry.pid, entry.pkg.clone(), entry.thread.clone());
            if RUN_MODE_ASOUL.load(Ordering::Relaxed) && is_game_pkg(&pkg, &thread) {
                if let Some(mut old) = self.tasks.remove(&tid) {
                    restore_entry(tid, &mut old, topo);
                }
                continue;
            }
            match thread_affinity(&pkg, &thread, tid, cfg) {
                Some(result) => {
                    // 每轮都走 affinity_set：mask 已符合时内部只做
                    // 一次 getaffinity 回读短路（无 /proc 读取），
                    // 外部漂移（系统/其它模块改了 affinity）当场
                    // 纠正；Failed 保留旧 mask 下轮重试，Dead 清理
                    match affinity_set(tid, &result.cpus, &result.cpuset_dir, topo) {
                        AffinityOutcome::Dead => {
                            dead_tids.push(tid);
                            continue;
                        }
                        AffinityOutcome::Applied => {
                            let entry = self.tasks.get_mut(&tid).unwrap();
                            entry.cpus = result.cpus;
                            entry.cpuset_dir = result.cpuset_dir;
                        }
                        AffinityOutcome::Failed => {}
                    }
                    let entry = self.tasks.get_mut(&tid).unwrap();
                    entry.sync_ticks = entry.sync_ticks.wrapping_add(1);
                    if entry.sync_ticks % 10 == 0 {
                        // 周期回读优先级，纠正外部 nice/FIFO 漂移
                        entry.prio_checked = false;
                    }
                    apply_priority(entry, tid, &result.mods);
                }
                None => {
                    self.task_del_restore(tid, topo);
                }
            }
        }
        for tid in &dead_tids {
            self.task_del(*tid);
        }
        dead_tids
    }

}
