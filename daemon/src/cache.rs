use std::collections::HashMap;

use crate::apply_affinity::{affinity_restore, affinity_set, tid_starttime, AffinityOutcome};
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
    /// 首次绑定前线程原 nice/RT：恢复时还原原值而非清零，
    /// 系统线程原有 -10 等优先级不被删规则/改名抹掉
    pub orig_nice: Option<i32>,
    pub orig_rt: Option<i32>,
    pub prio_checked: bool,
    /// 线程启动时间（/proc/<tid>/stat field22）：tid 复用身份校验，
    /// 不符说明原线程已死、tid 被新线程占用，不得对新线程恢复/绑核
    pub starttime: Option<u64>,
    /// 周期同步计数：每 10 轮强制回读优先级，纠正外部漂移
    pub sync_ticks: u32,
    /// 已确认真绑（Applied）且已透出给调用方维护占位：
    /// 周期同步只在 Applied↔Clamped/Failed 状态翻转时透出
    /// 结果，避免每轮对全部已绑线程重写/重删 APPLIED 占位
    pub confirmed_applied: bool,
}

/// 条目身份是否仍是同一线程。starttime 未记录（读不到）时放行旧逻辑；
/// 记录过且当前读不到/不符 = 原线程已死或 tid 已复用。
pub fn entry_identity_ok(tid: i32, entry: &TaskEntry) -> bool {
    match entry.starttime {
        None => true,
        Some(st) => tid_starttime(tid) == Some(st),
    }
}

/// unchanged 跳过下发前回读校验：实际 affinity 必须等于
/// 目标才可跳过。读不到（线程已死/出错）返回 false 走
/// apply_fn，由其判定 Dead/Failed，不假报 Applied。
fn skip_apply_verified(target: &CpuSet, actual: Option<CpuSet>) -> bool {
    actual.is_some_and(|curr| curr == *target)
}

/// 周期同步占位透出判定：仅状态翻转时返回新 confirmed 值
/// （调用方据此写/删 APPLIED 占位），状态未变返回 None
/// 不透出，免每轮 map 写删。Dead 由 dead_tids 单独清理。
fn placeholder_transition(confirmed: bool, outcome: AffinityOutcome) -> Option<bool> {
    match outcome {
        AffinityOutcome::Applied if !confirmed => Some(true),
        AffinityOutcome::Clamped | AffinityOutcome::Failed if confirmed => Some(false),
        _ => None,
    }
}

/// 读线程当前 nice 与 RT 优先级（非 FIFO 时 rt=None）
fn capture_priority(tid: i32) -> (Option<i32>, Option<i32>) {
    let nice = unsafe {
        #[cfg(target_os = "android")]
        let errno_ptr = libc::__errno();
        #[cfg(not(target_os = "android"))]
        let errno_ptr = libc::__errno_location();
        *errno_ptr = 0;
        let v = libc::getpriority(libc::PRIO_PROCESS, tid as libc::id_t);
        if v == -1 && *errno_ptr != 0 { None } else { Some(v) }
    };
    let policy = unsafe { libc::sched_getscheduler(tid) };
    let rt = if policy == libc::SCHED_FIFO {
        let mut param = libc::sched_param { sched_priority: 0 };
        if unsafe { libc::sched_getparam(tid, &mut param) } == 0 {
            Some(param.sched_priority)
        } else {
            None
        }
    } else {
        None
    };
    (nice, rt)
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
    let orig = RuleMods {
        nice: entry.orig_nice,
        rt: entry.orig_rt,
        ..RuleMods::default()
    };
    apply_priority(entry, tid, &orig);
    // 只放宽 affinity、不逃逸根组：系统组钳制即恢复 QoS
    // （旧 affinity_set(present) 把恢复线程全移进根组）
    affinity_restore(tid, topo);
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

        // 条目 mask 未变也不能直接记 Applied 跳过：旧条目可能
        // 是假 Applied（钳制时误记）或实际 affinity 已被外部
        // （系统移组/其它模块）改走。跳过前回读实际 affinity
        // 与目标比对，不符真下发自愈。性能取舍：只多一次
        // sched_getaffinity 系统调用（affinity_set 本身第一步
        // 也是它），零 /proc 读取，已在目标核的零 /proc 优化
        // 不变；回读相符仍跳过 apply_fn，省 eBPF 占位重写。
        let unchanged = match self.tasks.get(&tid) {
            Some(old) if old.cpus == result.cpus && old.cpuset_dir == result.cpuset_dir => {
                skip_apply_verified(&result.cpus, CpuSet::get_affinity(tid))
            }
            _ => false,
        };
        let mut outcome = AffinityOutcome::Applied;
        if !unchanged {
            outcome = apply_fn(tid, &result.cpus, &result.cpuset_dir);
            if outcome == AffinityOutcome::Dead {
                self.tasks.remove(&tid);
                return false;
            }
        }

        let mut entry = self.tasks.remove(&tid).unwrap_or_else(|| {
            let (orig_nice, orig_rt) = capture_priority(tid);
            TaskEntry {
            pid,
            pkg: pkg.to_string(),
            thread: thread_name.to_string(),
            cpus: CpuSet::new(),
            cpuset_dir: String::new(),
            is_thread_rule: result.is_thread_rule,
            applied_nice: None,
            applied_rt: None,
            orig_nice,
            orig_rt,
            prio_checked: false,
            starttime: tid_starttime(tid),
            sync_ticks: 0,
            confirmed_applied: false,
            }
        });
        entry.pid = pid;
        entry.pkg = pkg.to_string();
        entry.thread = thread_name.to_string();
        // apply_fn 已按 outcome 维护占位（eBPF 路径），此处
        // 同步 confirmed 标记供周期同步翻转判定
        match outcome {
            AffinityOutcome::Applied => {
                entry.cpus = result.cpus;
                entry.cpuset_dir = result.cpuset_dir;
                // unchanged 回读跳过未走 apply_fn、占位未重写：
                // 保留原 confirmed，原为 false 时周期同步翻转
                // 透出补写占位，不在此误标已透出
                if !unchanged {
                    entry.confirmed_applied = true;
                }
            }
            AffinityOutcome::Clamped => {
                // QoS 钳制未真绑：清已应用记录（旧 mask 可能
                // 正等于目标的假 Applied 残留），下轮扫描/
                // 周期同步因 mask 不符重试，组变宽后真绑
                entry.cpus = CpuSet::new();
                entry.cpuset_dir = String::new();
                entry.confirmed_applied = false;
            }
            // Failed：保留旧 mask（新条目为空集），周期同步/下轮扫描
            // 因 mask 不符自动重试，绝不假报已应用
            AffinityOutcome::Failed | AffinityOutcome::Dead => {
                entry.confirmed_applied = false;
            }
        }
        entry.is_thread_rule = result.is_thread_rule;
        if entry.starttime.is_none() {
            entry.starttime = tid_starttime(tid);
        }
        apply_priority(&mut entry, tid, &result.mods);
        self.tasks.insert(tid, entry);
        true
    }

    /// 分片同步队列是否还有未处理条目（proc 模式 force 同步
    /// 分片推进、队列排空才清 force 标记用）
    pub fn sync_pending(&self) -> bool {
        !self.sync_queue.is_empty()
    }

    /// 周期重评估（选举/模式切换）并应用亲和性。返回报告供
    /// eBPF 调用方维护 APPLIED_MAP：dead 清占位，outcomes 中
    /// Applied 写占位、Clamped/Failed 清占位（旧实现同步直调
    /// affinity_set 不透出结果，钳制恢复真绑后占位也不补写）。
    /// budget>0 时每轮只处理一片（分片队列轮转），全量同步不再
    /// 一次性阻塞主循环；budget=0 全量（proc 模式低频调用）。
    pub fn affinity_sync(&mut self, cfg: &AppConfig, budget: usize) -> AffinitySyncReport {
        let topo = &cfg.topo;
        if self.sync_queue.is_empty() {
            self.sync_queue = self.tasks.keys().copied().collect();
        }
        let take = if budget == 0 { self.sync_queue.len() } else { budget.min(self.sync_queue.len()) };
        let tids: Vec<i32> = self.sync_queue.drain(..take).collect();
        let mut dead_tids = Vec::new();
        let mut outcomes = Vec::new();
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
                    // 纠正；Clamped 清已应用记录、Failed 保留旧
                    // mask，均下轮重试（组变宽后真绑），Dead 清理。
                    // Clamped 每轮只多 set+getaffinity 两次系统
                    // 调用、无日志，不刷屏不逃逸根组。
                    let outcome = affinity_set(tid, &result.cpus, &result.cpuset_dir, topo);
                    if outcome == AffinityOutcome::Dead {
                        dead_tids.push(tid);
                        continue;
                    }
                    let entry = self.tasks.get_mut(&tid).unwrap();
                    // 仅状态翻转透出占位维护，稳态零 map 写删
                    if let Some(confirmed) =
                        placeholder_transition(entry.confirmed_applied, outcome)
                    {
                        entry.confirmed_applied = confirmed;
                        outcomes.push((tid, outcome));
                    }
                    match outcome {
                        AffinityOutcome::Applied => {
                            entry.cpus = result.cpus;
                            entry.cpuset_dir = result.cpuset_dir;
                        }
                        AffinityOutcome::Clamped => {
                            entry.cpus = CpuSet::new();
                            entry.cpuset_dir = String::new();
                        }
                        AffinityOutcome::Failed | AffinityOutcome::Dead => {}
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
        AffinitySyncReport { dead_tids, outcomes }
    }

}

/// affinity_sync 结果：dead_tids 已在缓存内清理，outcomes
/// 为本片状态翻转线程的结果（Applied 写占位、Clamped/
/// Failed 删占位），供 eBPF 调用方同步 APPLIED_MAP。
pub struct AffinitySyncReport {
    pub dead_tids: Vec<i32>,
    pub outcomes: Vec<(i32, AffinityOutcome)>,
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
    fn skip_apply_only_when_actual_matches_target() {
        let target = set(&[6, 7]);
        // 回读等于目标：可跳过下发
        assert!(skip_apply_verified(&target, Some(set(&[6, 7]))));
        // 假 Applied/外部漂移：实际全核或钳制子集，必须真下发
        assert!(!skip_apply_verified(&target, Some(set(&[0, 1, 2, 3, 4, 5, 6, 7]))));
        assert!(!skip_apply_verified(&target, Some(set(&[6]))));
        // 读不到（已死/出错）：走 apply_fn 判定，不假报
        assert!(!skip_apply_verified(&target, None));
    }

    #[test]
    fn placeholder_transition_only_on_state_flip() {
        // 钳制恢复真绑：透出补写占位
        assert_eq!(
            placeholder_transition(false, AffinityOutcome::Applied),
            Some(true)
        );
        // 真绑后被钳制/漂移失败：透出删占位
        assert_eq!(
            placeholder_transition(true, AffinityOutcome::Clamped),
            Some(false)
        );
        assert_eq!(
            placeholder_transition(true, AffinityOutcome::Failed),
            Some(false)
        );
        // 稳态不透出，免每轮 map 写删
        assert_eq!(placeholder_transition(true, AffinityOutcome::Applied), None);
        assert_eq!(placeholder_transition(false, AffinityOutcome::Clamped), None);
        assert_eq!(placeholder_transition(false, AffinityOutcome::Failed), None);
        assert_eq!(placeholder_transition(true, AffinityOutcome::Dead), None);
    }
}
