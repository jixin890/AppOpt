use std::collections::HashMap;
use std::ffi::CString;
use std::fs;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::MAX_THREAD_LEN;
use crate::apply_affinity::read_cmdline;
use crate::config::{AppConfig, RuleMods};
use crate::cpuset::{ensure_cpuset_dir, CpuSet};
use crate::lock_ignore_poison;

/// 线程亲和性计算结果
pub struct AffinityResult {
    pub cpus: CpuSet,
    pub cpuset_dir: String,
    pub is_thread_rule: bool,
    pub mods: RuleMods,
}

// ---------- 选举：同包选举线程按 CPU 时间增量选最重者上强核，带迟滞 ----------

struct ElectState {
    /// tid -> (累计 jiffies, 采样时刻, 速率 jiffies/秒)
    samples: HashMap<i32, (u64, Instant, f64)>,
    winner: Option<i32>,
    since: Instant,
}

static ELECT: std::sync::LazyLock<Mutex<HashMap<String, ElectState>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
/// 选举最小驻留：赢家至少坐满 5 秒才允许被挑战
const ELECT_DWELL: Duration = Duration::from_secs(5);

fn thread_jiffies(tid: i32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{}/stat", tid)).ok()?;
    // comm 可能含空格/括号，从最后一个 ')' 后切分：其后字段从 state(3) 起
    let rest = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // fields[0]=state(3)，utime=14 -> fields[11]，stime=15 -> fields[12]
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some(utime + stime)
}

/// 注册选举候选并返回当前赢家 tid。迟滞：挑战者速率须 > 赢家 1.5 倍 + 0.05，
/// 且赢家驻留满 ELECT_DWELL；赢家消失/采样过期则重选速率最高者。
fn elect_winner(pkg: &str, tid: i32) -> i32 {
    let now = Instant::now();
    let mut map = lock_ignore_poison(&ELECT);
    let st = map.entry(pkg.to_string()).or_insert_with(|| ElectState {
        samples: HashMap::new(),
        winner: None,
        since: now,
    });
    if let Some(j) = thread_jiffies(tid) {
        let rate = match st.samples.get(&tid) {
            Some(&(prev_j, prev_t, _)) => {
                let dt = now.duration_since(prev_t).as_secs_f64();
                if dt > 0.1 {
                    j.saturating_sub(prev_j) as f64 / dt
                } else {
                    st.samples[&tid].2
                }
            }
            None => 0.0,
        };
        st.samples.insert(tid, (j, now, rate));
    }
    // 清理过期采样（线程已退出或长期未评估）
    st.samples
        .retain(|_, (_, t, _)| now.duration_since(*t) < Duration::from_secs(30));
    let best = st
        .samples
        .iter()
        .max_by(|a, b| a.1 .2.partial_cmp(&b.1 .2).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(t, _)| *t);
    match st.winner {
        None => {
            st.winner = best.or(Some(tid));
            st.since = now;
        }
        Some(w) if !st.samples.contains_key(&w) => {
            st.winner = best.or(Some(tid));
            st.since = now;
        }
        Some(w) => {
            if let Some(b) = best {
                if b != w && now.duration_since(st.since) >= ELECT_DWELL {
                    let wr = st.samples.get(&w).map(|s| s.2).unwrap_or(0.0);
                    let br = st.samples.get(&b).map(|s| s.2).unwrap_or(0.0);
                    if br > wr * 1.5 + 0.05 {
                        st.winner = Some(b);
                        st.since = now;
                    }
                }
            }
        }
    }
    st.winner.unwrap_or(tid)
}

/// 线程规则 CPU 累加，无线程匹配走包级 fallback，仍无则返回 None。
/// 修饰符语义：独占=单占保留强核、其余线程钳共享核；选举=赢家上强核、
/// 其余共享；隔离=避开全部保留核。
pub fn thread_affinity(
    pkg: &str,
    thread: &str,
    tid: i32,
    cfg: &AppConfig,
) -> Option<AffinityResult> {
    let mut cpus = CpuSet::new();
    let mut cpuset_dir = String::new();
    let mut matched = false;
    let mut mods = RuleMods::default();
    let mut reserved: Option<usize> = None;
    let mut reserved_all: Vec<usize> = Vec::new();

    let pkg_rules: &[usize] = cfg.rules_by_pkg.get(pkg).map(|v| v.as_slice()).unwrap_or(&[]);
    if !thread.is_empty() {
        for &ri in pkg_rules {
            let rule = &cfg.rules[ri];
            if rule.thread.is_empty() {
                continue;
            }
            if fnmatch_c(&rule.thread_pattern, thread) {
                cpus.or(&rule.cpus);
                mods.merge(&rule.mods);
                if reserved.is_none() {
                    reserved = rule.reserved;
                }
                if let Some(r) = rule.reserved {
                    if !reserved_all.contains(&r) { reserved_all.push(r); }
                }
                matched = true;
            }
        }
    }

    if !matched {
        let mut fallback_seen = false;
        for &ri in pkg_rules {
            let rule = &cfg.rules[ri];
            if !rule.thread.is_empty() {
                continue;
            }
            cpus.or(&rule.cpus);
            mods.merge(&rule.mods);
            if reserved.is_none() {
                reserved = rule.reserved;
            }
            if let Some(r) = rule.reserved {
                if !reserved_all.contains(&r) { reserved_all.push(r); }
            }
            if !fallback_seen {
                cpuset_dir = rule.cpuset_dir.clone();
                fallback_seen = true;
            } else {
                cpuset_dir.clear();
            }
        }
    }

    if cpus.count() == 0 {
        // 线程规则未命中且无包级 fallback：不主动放开到 all-core，保持系统默认
        return None;
    }

    let shared_minus = |set: CpuSet, cores: &[usize]| -> CpuSet {
        let mut ban = CpuSet::new();
        for &c in cores {
            ban.set(c);
        }
        let out = set.subtract(&ban);
        if out.count() == 0 { set } else { out }
    };

    if mods.exclusive {
        if let Some(core) = reserved {
            cpus = CpuSet::single(core);
        }
    } else if mods.elect {
        let winner = elect_winner(pkg, tid);
        if winner == tid {
            if let Some(core) = reserved {
                cpus = CpuSet::single(core);
            }
        } else if let Some(core) = reserved {
            cpus = shared_minus(cpus, &[core]);
        }
    } else if let Some(cores) = cfg.reserved_by_pkg.get(pkg) {
        // 其余线程钳共享核：避开本包独占/选举保留核
        cpus = shared_minus(cpus, cores);
    }
    // 隔离独立叠加（选举落选线程也避开全部保留核，含多规则合并的 reserved）
    if mods.isolate && !mods.exclusive {
        let mut ban: Vec<usize> = cfg.all_reserved.clone();
        for r in &reserved_all {
            if !ban.contains(r) { ban.push(*r); }
        }
        if !ban.is_empty() {
            cpus = shared_minus(cpus, &ban);
        }
    }

    if matched || mods.exclusive || mods.elect {
        cpuset_dir = ensure_cpuset_dir(&cpus, &cfg.topo);
    }

    Some(AffinityResult {
        cpus,
        cpuset_dir,
        is_thread_rule: matched,
        mods,
    })
}

/// POSIX fnmatch 封装，需预转换为 CString
fn fnmatch_c(pattern: &CString, string: &str) -> bool {
    if string.len() >= MAX_THREAD_LEN {
        return false;
    }
    let mut buf = [0u8; MAX_THREAD_LEN];
    buf[..string.len()].copy_from_slice(string.as_bytes());
    unsafe { libc::fnmatch(pattern.as_ptr(), buf.as_ptr() as *const _, libc::FNM_NOESCAPE) == 0 }
}

/// 通过内核 comm 匹配配置包名
pub fn comm_to_pkg(pid: i32, comm: &str, cfg: &AppConfig) -> Option<String> {
    if cfg.pkgs.contains(comm) {
        return Some(comm.to_string());
    }
    // comm 大于等于15字节则读取 cmdline
    if comm.len() >= 15
        && cfg
            .pkgs
            .iter()
            .any(|p| p.starts_with(comm) || p.ends_with(comm))
    {
        return read_cmdline(pid).filter(|name| cfg.pkgs.contains(name));
    }
    None
}
