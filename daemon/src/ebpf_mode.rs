use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::CString;
use std::fs;
use std::os::unix::io::{AsRawFd, RawFd};
use std::sync::mpsc;
use std::thread;

use aya::maps::{Array as AyaArray, HashMap as AyaHashMap};
use aya::{programs::TracePoint as AyaTracePoint, Ebpf, EbpfLoader, Pod};

use crate::apply_affinity::{affinity_set, read_cmdline, task_tids, tid_comm, AffinityOutcome};

/// RingBuf/通道满丢弃的事件数：主循环发现增长即安排增量重扫兜底，
/// 漏掉的 FORK/RENAME 不再永久漏绑
pub static EBPF_DROPPED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
use crate::cache::ProcCache;
use crate::config::{AppConfig, CURRENT_CONFIG};
use crate::cpuset::CpuSet;

/// eBPF 进程事件，布局需与内核态 ProcEvent 一致
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EbpfProcEvent {
    pub pid: i32,
    pub tid: i32,
    pub comm: [u8; 16],
    pub event_type: u32,
}

pub const EBPF_EVENT_FORK: u32 = 1;
pub const EBPF_EVENT_EXEC: u32 = 2;
pub const EBPF_EVENT_RENAME: u32 = 3;
pub const EBPF_EVENT_EXIT: u32 = 4;

/// 用户态注入内核的 tracepoint 字段偏移，布局需与内核态 TracepointOffsets 一致
#[repr(C)]
#[derive(Clone, Copy)]
struct EbpfOffsets {
    fork_child_pid: u32,
    fork_child_comm: u32,
    rename_newcomm: u32,
}

unsafe impl Pod for EbpfOffsets {}

/// 将内核 comm 截断于首个 NUL 并 trim 尾部空白
fn comm_str(comm: &[u8; 16]) -> &str {
    let end = comm.iter().position(|&b| b == 0).unwrap_or(16);
    std::str::from_utf8(&comm[..end]).unwrap_or("").trim()
}

pub struct EbpfState {
    pub event_rx: mpsc::Receiver<EbpfProcEvent>,
    pub reader_thread: Option<thread::JoinHandle<()>>,
    pub bpf: Ebpf,
    pub cache: ProcCache,
    pub wakeup_fd: RawFd,
    pub comm_capacity: u32,
    /// 分片扫描任务（full_scan/rescan 启动，主循环限时推进）
    pub scan_job: Option<ScanJob>,
}

/// 分片 /proc 扫描：开机全量扫描原先一次性走完数千线程，
/// 主循环阻塞数十至数百毫秒且与桌面/解锁抢 CPU。现拆成
/// 任务由主循环每轮限时推进，事件派发在片间照常进行。
pub struct ScanJob {
    cfg: std::sync::Arc<AppConfig>,
    entries: Option<fs::ReadDir>,
    cur: Option<(i32, String, bool, VecDeque<i32>)>,
    seen: HashSet<i32>,
    old_tids: VecDeque<i32>,
}

impl Drop for EbpfState {
    fn drop(&mut self) {
        // 写 eventfd 唤醒 reader 线程的 epoll_wait 后 join 等待退出
        if self.wakeup_fd >= 0 {
            let val: u64 = 1;
            unsafe {
                libc::write(self.wakeup_fd, &val as *const u64 as *const _, 8);
            }
        }
        if let Some(handle) = self.reader_thread.take() {
            let _ = handle.join();
        }
        if self.wakeup_fd >= 0 {
            unsafe { libc::close(self.wakeup_fd); }
        }
    }
}

pub fn ebpf_probe() -> bool {
    fs::metadata("/sys/kernel/btf/vmlinux").is_ok()
}

fn attach_tracepoint(bpf: &mut Ebpf, category: &str, name: &str, required: bool) -> bool {
    let Some(prog) = bpf.program_mut(name) else {
        if required {
            eprintln!("eBPF: 未找到 {} 程序", name);
        }
        return false;
    };
    let Ok(tp): Result<&mut AyaTracePoint, _> = prog.try_into() else {
        if required {
            eprintln!("eBPF: {} 类型转换失败", name);
        }
        return false;
    };
    if let Err(e) = tp.load() {
        if required {
            eprintln!("eBPF: {} 加载失败 ({})", name, e);
        }
        return false;
    }
    if let Err(e) = tp.attach(category, name) {
        if required {
            eprintln!("eBPF: {} 附加失败 ({})", name, e);
        }
        return false;
    }
    true
}

/// 构建白名单键，每个包名生成前 15 字节与末 15 字节键
fn comm_keys_build<'a, I: IntoIterator<Item = &'a String>>(pkgs: I) -> Vec<[u8; 15]> {
    let mut entries: Vec<[u8; 15]> = Vec::new();
    for pkg in pkgs {
        let bytes = pkg.as_bytes();
        if bytes.is_empty() {
            continue;
        }
        let mut prefix = [0u8; 15];
        let end = bytes.len().min(15);
        prefix[..end].copy_from_slice(&bytes[..end]);
        entries.push(prefix);
        if bytes.len() > 15 {
            let mut suffix = [0u8; 15];
            suffix.copy_from_slice(&bytes[bytes.len() - 15..]);
            entries.push(suffix);
        }
    }
    entries.sort();
    entries.dedup();
    entries
}

/// 白名单键增量差分：返回（待删旧键， 待插新键）
fn comm_keys_diff(
    old: &[[u8; 15]],
    new: &[[u8; 15]],
) -> (Vec<[u8; 15]>, Vec<[u8; 15]>) {
    let new_set: HashSet<&[u8; 15]> = new.iter().collect();
    let old_set: HashSet<&[u8; 15]> = old.iter().collect();
    (
        old.iter().filter(|k| !new_set.contains(k)).copied().collect(),
        new.iter().filter(|k| !old_set.contains(k)).copied().collect(),
    )
}

/// 初始化 TARGET_COMM_MAP，返回 true 表示需重载
pub fn comm_map_init(bpf: &mut Ebpf, pkgs: &HashSet<String>, comm_capacity: u32) -> bool {
    let entries = comm_keys_build(pkgs.iter());

    if entries.len() > comm_capacity as usize {
        eprintln!(
            "eBPF: 白名单容量不足（需 {} > 现 {}），触发内核端重载",
            entries.len(),
            comm_capacity
        );
        return true;
    }

    let Some(map) = bpf.map_mut("TARGET_COMM_MAP") else {
        eprintln!("eBPF: 未找到 TARGET_COMM_MAP，触发重载/回退");
        return true;
    };
    let mut target_map = match AyaHashMap::<_, [u8; 15], u32>::try_from(map) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("eBPF: TARGET_COMM_MAP 类型转换失败 ({})，触发重载/回退", e);
            return true;
        }
    };

    // 增量更新：旧实现每次配置重载都删光再插入全部键
    // （约 1800 次 bpf 系统调用在主循环一次性执行，且删除
    // 窗口内白名单为空、事件全漏）；现只删失效键、插新增键
    let old_keys: Vec<[u8; 15]> = target_map.keys().filter_map(|r| r.ok()).collect();
    let (to_remove, to_insert) = comm_keys_diff(&old_keys, &entries);
    for key in &to_remove {
        let _ = target_map.remove(key);
    }
    let mut inserted = 0usize;
    for key in &to_insert {
        if target_map.insert(key, 1, 0).is_ok() {
            inserted += 1;
        }
    }
    if inserted < to_insert.len() {
        eprintln!(
            "eBPF: 白名单插入部分失败（{}/{}），触发重载",
            inserted,
            to_insert.len()
        );
        return true;
    }

    println!(
        "eBPF: 白名单已配置，{} 个包名 > {} 条匹配规则（增量 +{} -{}）",
        pkgs.len(),
        entries.len(),
        to_insert.len(),
        to_remove.len()
    );
    false
}

/// 检测 tracefs 根路径，现代内核优先 tracing 旧内核回退 debug/tracing
fn tracefs_root() -> Option<&'static str> {
    if fs::metadata("/sys/kernel/tracing").is_ok() {
        return Some("/sys/kernel/tracing");
    }
    if fs::metadata("/sys/kernel/debug/tracing").is_ok() {
        return Some("/sys/kernel/debug/tracing");
    }
    None
}

/// 解析 tracepoint format 文件提取字段名到偏移映射，字段名剥离数组下标
fn tracepoint_parse(root: &str, category: &str, name: &str) -> Option<HashMap<String, u32>> {
    let path = format!("{}/events/{}/{}/format", root, category, name);
    let content = fs::read_to_string(&path).ok()?;
    let mut offsets = HashMap::new();
    for line in content.lines() {
        let Some(rest) = line.trim().strip_prefix("field:") else {
            continue;
        };
        let parts: Vec<&str> = rest.split(';').map(|s| s.trim()).collect();
        if parts.len() < 2 {
            continue;
        }
        let field_name = parts[0].split_whitespace().last().unwrap_or("").split('[').next().unwrap_or("");
        if field_name.is_empty() {
            continue;
        }
        for part in &parts[1..] {
            if let Some(off_str) = part.strip_prefix("offset:")
                && let Ok(off) = off_str.trim().parse::<u32>() {
                    offsets.insert(field_name.to_string(), off);
                    break;
                }
        }
    }
    Some(offsets)
}

/// 解析本机 format 文件并注入 OFFSETS_MAP 索引 0，失败返回 false 由调用方回退 /proc
fn offsets_inject(bpf: &mut Ebpf) -> bool {
    let Some(root) = tracefs_root() else {
        eprintln!("eBPF: tracefs 不可用，回退到 /proc 轮询");
        return false;
    };

    let offsets = (|| {
        let fork_fields = tracepoint_parse(root, "sched", "sched_process_fork")?;
        let rename_fields = tracepoint_parse(root, "task", "task_rename")?;
        Some(EbpfOffsets {
            fork_child_pid: *fork_fields.get("child_pid")?,
            fork_child_comm: *fork_fields.get("child_comm")?,
            rename_newcomm: *rename_fields.get("newcomm")?,
        })
    })();
    let Some(offsets) = offsets else {
        eprintln!(
            "eBPF: tracepoint format 解析失败 [{}]，回退到 /proc 轮询",
            root
        );
        return false;
    };

    let Some(map) = bpf.map_mut("OFFSETS_MAP") else {
        eprintln!("eBPF: 未找到 OFFSETS_MAP，回退到 /proc 轮询");
        return false;
    };
    let Ok(mut offsets_map) = AyaArray::<_, EbpfOffsets>::try_from(map) else {
        eprintln!("eBPF: OFFSETS_MAP 类型转换失败，回退到 /proc 轮询");
        return false;
    };
    if offsets_map.set(0, offsets, 0).is_err() {
        eprintln!("eBPF: OFFSETS_MAP 注入失败，回退到 /proc 轮询");
        return false;
    }

    println!(
        "eBPF: tracepoint 偏移注入 [{}] fork[child_pid={}, child_comm={}] rename[newcomm={}]",
        root, offsets.fork_child_pid, offsets.fork_child_comm, offsets.rename_newcomm
    );
    true
}

/// 初始化 eBPF，加载程序 attach tracepoint 创建 RingBuf 线程，失败回退 /proc
pub fn ebpf_init() -> Option<EbpfState> {
    if !ebpf_probe() {
        eprintln!("eBPF: 内核不支持（缺少 BTF），回退到 /proc 轮询");
        return None;
    }

    let ebpf_path = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.join("AppOpt-ebpf")))?;

    if !ebpf_path.exists() {
        eprintln!("eBPF: 未找到 {}，回退到 /proc 轮询", ebpf_path.display());
        return None;
    }

    let ebpf_data = match fs::read(&ebpf_path) {
        Ok(d) => d,
        Err(e) => {
            eprintln!(
                "eBPF: 读取 {} 失败 ({})，回退到 /proc 轮询",
                ebpf_path.display(),
                e
            );
            return None;
        }
    };

    if ebpf_data.is_empty() {
        eprintln!("eBPF: {} 文件为空，回退到 /proc 轮询", ebpf_path.display());
        return None;
    }

    println!(
        "eBPF: 从 {} 加载程序 ({} bytes)",
        ebpf_path.display(),
        ebpf_data.len()
    );

    let pkgs_len = crate::lock_ignore_poison(&CURRENT_CONFIG)
        .as_ref()
        .map(|cfg| cfg.pkgs.len())
        .unwrap_or(0);
    let capacity = (pkgs_len * 2).max(512).next_power_of_two() as u32;

    let mut loader = EbpfLoader::new();
    loader.map_max_entries("TARGET_COMM_MAP", capacity);
    let mut bpf = match loader.load(&ebpf_data) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("eBPF: 加载失败 ({})，回退到 /proc 轮询", e);
            return None;
        }
    };

    // attach 前注入偏移避免首批事件读到空 map
    if !offsets_inject(&mut bpf) {
        return None;
    }

    if !attach_tracepoint(&mut bpf, "sched", "sched_process_fork", true) {
        return None;
    }
    if !attach_tracepoint(&mut bpf, "sched", "sched_process_exec", true) {
        return None;
    }
    if !attach_tracepoint(&mut bpf, "sched", "sched_process_exit", true) {
        return None;
    }
    if !attach_tracepoint(&mut bpf, "task", "task_rename", true) {
        return None;
    }

    let ring_buf = match bpf.take_map("EVENTS") {
        Some(map) => match aya::maps::RingBuf::try_from(map) {
            Ok(rb) => rb,
            Err(e) => {
                eprintln!("eBPF: EVENTS map 类型转换失败 ({})，回退到 /proc 轮询", e);
                return None;
            }
        },
        None => {
            eprintln!("eBPF: 未找到 EVENTS map，回退到 /proc 轮询");
            return None;
        }
    };

    let (tx, rx) = mpsc::sync_channel::<EbpfProcEvent>(4096);
    let wakeup_fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if wakeup_fd < 0 {
        eprintln!("eBPF: eventfd 创建失败，回退到 /proc 轮询");
        return None;
    }
    let reader_thread = thread::spawn(move || {
        ebpf_reader(ring_buf, tx, wakeup_fd);
    });

    println!("eBPF: 初始化成功");

    Some(EbpfState {
        event_rx: rx,
        reader_thread: Some(reader_thread),
        bpf,
        cache: ProcCache::new(),
        wakeup_fd,
        comm_capacity: capacity,
        scan_job: None,
    })
}

/// RingBuf 读取线程，epoll 阻塞等待事件 wakeup_fd 用于 Drop 唤醒退出
fn ebpf_reader(
    mut ring_buf: aya::maps::RingBuf<aya::maps::MapData>,
    tx: mpsc::SyncSender<EbpfProcEvent>,
    wakeup_fd: RawFd,
) {
    let name = CString::new("EbpfReader").unwrap();
    unsafe {
        libc::pthread_setname_np(libc::pthread_self(), name.as_ptr());
    }

    let epfd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if epfd < 0 {
        eprintln!("eBPF: epoll_create1 失败");
        return;
    }

    let ring_fd = ring_buf.as_raw_fd();
    let mut ring_ev: libc::epoll_event = unsafe { std::mem::zeroed() };
    ring_ev.events = libc::EPOLLIN as u32;
    ring_ev.u64 = 0;
    if unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, ring_fd, &mut ring_ev) } < 0 {
        eprintln!("eBPF: epoll_ctl ADD ring_fd 失败");
        unsafe { libc::close(epfd) };
        return;
    }

    let mut wake_ev: libc::epoll_event = unsafe { std::mem::zeroed() };
    wake_ev.events = libc::EPOLLIN as u32;
    wake_ev.u64 = 1;
    if unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, wakeup_fd, &mut wake_ev) } < 0 {
        eprintln!("eBPF: epoll_ctl ADD wakeup_fd 失败");
        unsafe { libc::close(epfd) };
        return;
    }

    let mut events: [libc::epoll_event; 2] = unsafe { std::mem::zeroed() };
    loop {
        let n = unsafe { libc::epoll_wait(epfd, events.as_mut_ptr(), 2, -1) };
        if n <= 0 {
            if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }

        // wakeup 事件优先退出
        if events.iter().take(n as usize).any(|e| e.u64 == 1) {
            break;
        }

        // 单次唤醒限量排空：开机 fork/rename 风暴时读线程
        // 无界排空会与桌面/解锁抢 CPU；epoll 电平触发，
        // 剩余数据下轮 epoll_wait 立即再报，不丢事件
        let mut drained = 0usize;
        while drained < 1024 {
            let Some(item) = ring_buf.next() else { break };
            drained += 1;
            let bytes: &[u8] = &item;
            if bytes.len() >= std::mem::size_of::<EbpfProcEvent>() {
                let event: EbpfProcEvent =
                    unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const EbpfProcEvent) };
                // 有界通道满时丢弃事件并计数，主循环增量重扫兜底，不无限积压
                match tx.try_send(event) {
                    Ok(()) => {}
                    Err(mpsc::TrySendError::Full(_)) => {
                        EBPF_DROPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => {
                        unsafe { libc::close(epfd) };
                        return;
                    }
                }
            }
        }
    }
    unsafe { libc::close(epfd) };
}

fn applied_get(bpf: &mut Ebpf) -> Option<AyaHashMap<&mut aya::maps::MapData, u32, u64>> {
    AyaHashMap::<_, u32, u64>::try_from(bpf.map_mut("APPLIED_MAP")?).ok()
}

fn applied_set(bpf: &mut Ebpf, tid: i32, cpus: &CpuSet) {
    let Some(mut applied) = applied_get(bpf) else { return };
    if let Err(e) = applied.insert(tid as u32, cpus.bits[0], 0) {
        // map 满时每线程一条日志会在风暴中刷爆日志文件，
        // 60 秒只记一条
        use std::sync::atomic::{AtomicU64, Ordering};
        static LAST_LOG: AtomicU64 = AtomicU64::new(0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let last = LAST_LOG.load(Ordering::Relaxed);
        if now.saturating_sub(last) >= 60
            && LAST_LOG
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            eprintln!("eBPF: APPLIED_MAP 插入失败 tid={} ({})，map 可能已满（60 秒只记此条）", tid, e);
        }
    }
}

fn applied_del(bpf: &mut Ebpf, tid: i32) {
    let Some(mut applied) = applied_get(bpf) else { return };
    let _ = applied.remove(&(tid as u32));
}

/// 应用亲和性并维护 APPLIED_MAP：只有真 Applied 才写占位，
/// Clamped（QoS 钳制未真绑）/Failed 清占位待周期重试，
/// Dead 清占位删条目
fn affinity_apply(
    tid: i32,
    cpus: &CpuSet,
    cpuset_dir: &str,
    cfg: &AppConfig,
    bpf: &mut Ebpf,
) -> AffinityOutcome {
    let outcome = affinity_set(tid, cpus, cpuset_dir, &cfg.topo);
    match outcome {
        AffinityOutcome::Applied => applied_set(bpf, tid, cpus),
        AffinityOutcome::Clamped | AffinityOutcome::Failed | AffinityOutcome::Dead => {
            applied_del(bpf, tid)
        }
    }
    outcome
}

/// 事件派发，按 event_type 增量处理 FORK/RENAME/EXEC/EXIT。
/// 返回 Some(pkg) 表示目标包刚 exec（调用方安排延迟重扫补绑
/// 启动期陆续创建的游戏线程）。
pub fn event_dispatch(
    event: &EbpfProcEvent,
    cfg: &AppConfig,
    state: &mut EbpfState,
) -> Option<String> {
    let tid = event.tid;
    let pid = event.pid;
    let comm = comm_str(&event.comm);

    match event.event_type {
        EBPF_EVENT_EXIT => {
            state.cache.task_del(tid);
            applied_del(&mut state.bpf, tid);
        }

        EBPF_EVENT_EXEC => {
            let pkg = event_pkg(&state.cache, pid, comm, cfg);
            if !event_apply(&mut state.cache, &mut state.bpf, tid, pid, comm, cfg, false) {
                // exec 到非目标：恢复旧 affinity/nice/FIFO 再删条目
                state.cache.task_del_restore(tid, &cfg.topo);
                applied_del(&mut state.bpf, tid);
                return None;
            }
            return pkg;
        }

        EBPF_EVENT_FORK => {
            // 子线程立即按继承名/包级规则绑核并写入 APPLIED_MAP
            // 跟踪：旧实现 FORK 派发 no-op 且主循环丢弃，父线程
            // 未跟踪时内核态不占位，随后 RENAME（GameThread 等）
            // 被白名单过滤，游戏线程只能等 60 秒周期重扫才绑，
            // 启动期全 0-7。包名识别不到（非目标）直接忽略，
            // 不恢复（子线程尚无旧条目可恢复）。
            let _ = event_apply(&mut state.cache, &mut state.bpf, tid, pid, comm, cfg, false);
        }

        EBPF_EVENT_RENAME => {
            // 改名识别失败（包名读不到/新名无规则）不销毁已有
            // 绑定与 APPLIED 占位：启动期 cmdline/主线程条目未就绪、
            // 中间名过渡都属暂时识别不到，清掉后线程回全核且后续
            // 改名被内核过滤，只能等周期重扫。保留跟踪，下一次
            // 改名/延迟重扫/周期扫描再判定；真消失由 EXIT 与
            // 扫描 sweep 清理。asoul 游戏改名命中规则时 task_apply
            // 内部仍恢复移除（模式语义），占位保留供切回默认模式。
            let _ = event_apply(&mut state.cache, &mut state.bpf, tid, pid, comm, cfg, true);
        }

        _ => {}
    }
    None
}

/// 事件包名识别：comm 映射/主线程缓存优先，失败回退读
/// /proc/<pid>/cmdline（改名事件 comm 是线程名，主线程条目
/// 不在缓存时旧实现直接放弃并恢复全核）。
fn event_pkg(cache: &ProcCache, pid: i32, comm: &str, cfg: &AppConfig) -> Option<String> {
    cache
        .pkg_lookup_comm(pid, comm, cfg)
        .or_else(|| read_cmdline(pid).filter(|name| cfg.pkgs.contains(name)))
}

/// 新线程名是否有规则可绑（镜像 thread_affinity 的命中/fallback
/// 判定，只判有无不算 mask）：线程规则命中看命中规则 cpus，
/// 未命中看包级 fallback cpus，均为空即 thread_affinity 返回 None。
/// task_apply 在规则为 None 时会恢复并删已有条目，RENAME 保留
/// 路径须在调用前拦下，故需此无副作用预检（thread_affinity 本身
/// 带选举采样副作用不可预跑）。改 thread_affinity 判定须同步此处。
fn rule_would_match(cfg: &AppConfig, pkg: &str, comm: &str) -> bool {
    let thread_name = if cfg.has_thread_rules.contains(pkg) { comm } else { "" };
    let mut matched = false;
    let mut matched_cpus = CpuSet::new();
    let mut fallback_cpus = CpuSet::new();
    let pkg_rules: &[usize] = cfg.rules_by_pkg.get(pkg).map(|v| v.as_slice()).unwrap_or(&[]);
    for &ri in pkg_rules {
        let rule = &cfg.rules[ri];
        if rule.thread.is_empty() {
            fallback_cpus.or(&rule.cpus);
        } else if !thread_name.is_empty() && fnmatch_thread(&rule.thread_pattern, thread_name) {
            matched = true;
            matched_cpus.or(&rule.cpus);
        }
    }
    if matched {
        matched_cpus.count() > 0
    } else {
        fallback_cpus.count() > 0
    }
}

/// POSIX fnmatch 封装（同 rule_match::fnmatch_c 口径）
fn fnmatch_thread(pattern: &CString, string: &str) -> bool {
    if string.len() >= crate::MAX_THREAD_LEN {
        return false;
    }
    let mut buf = [0u8; crate::MAX_THREAD_LEN];
    buf[..string.len()].copy_from_slice(string.as_bytes());
    unsafe { libc::fnmatch(pattern.as_ptr(), buf.as_ptr() as *const _, libc::FNM_NOESCAPE) == 0 }
}

/// 统一事件处理 pkg_lookup_comm 到 task_apply。
/// preserve_on_miss（仅 RENAME）：包名识别不到或新名无规则时
/// 直接返回、不进 task_apply，已有缓存绑定与占位原样保留。
fn event_apply(
    cache: &mut ProcCache,
    bpf: &mut Ebpf,
    tid: i32,
    pid: i32,
    comm: &str,
    cfg: &AppConfig,
    preserve_on_miss: bool,
) -> bool {
    let Some(pkg) = event_pkg(cache, pid, comm, cfg) else {
        return false;
    };
    if preserve_on_miss && !rule_would_match(cfg, &pkg, comm) {
        return false;
    }

    cache.task_apply(tid, pid, &pkg, comm, cfg, |t, c, d| {
        affinity_apply(t, c, d, cfg, bpf)
    })
}

/// 定期纠正：分片同步（每轮 128 条/500ms，吞吐同旧
/// 256 条/1 秒但单片阻塞减半）并清死亡 tid。
pub fn affinity_check(state: &mut EbpfState, cfg: &AppConfig) {
    // 同步结果透出维护占位：钳制组变宽真绑后补写占位恢复
    // fork 跟踪，Clamped/Failed/Dead 清占位不假报已应用
    let report = state.cache.affinity_sync(cfg, 128);
    for (tid, outcome) in report.outcomes {
        match outcome {
            AffinityOutcome::Applied => {
                if let Some(entry) = state.cache.tasks.get(&tid) {
                    let cpus = entry.cpus;
                    applied_set(&mut state.bpf, tid, &cpus);
                }
            }
            AffinityOutcome::Clamped | AffinityOutcome::Failed | AffinityOutcome::Dead => {
                applied_del(&mut state.bpf, tid)
            }
        }
    }
    for tid in report.dead_tids {
        applied_del(&mut state.bpf, tid);
    }
}

/// 启动或配置更新时扫描 /proc（分片任务，主循环限时推进）。
/// 增量语义：旧实现先 clear_and_restore 把全部已绑线程恢复
/// 全核+逃逸根组、再逐个重绑，配置每次重载都是一轮全线程
/// 迁移风暴（开机/解锁时正撞桌面），且 APPLIED_MAP 清空后
/// 未变线程不再写回占位、子线程 fork 跟踪丢失。现只绑
/// 新增/变更、恢复消失/删规则条目，未变线程零下发。
pub fn full_scan(cfg: &std::sync::Arc<AppConfig>, state: &mut EbpfState) {
    scan_start(cfg, state);
}

/// 增量重扫兜底（漏事件/周期）：同 full_scan 分片任务，
/// 消失的旧条目身份校验后恢复移除。
pub fn rescan(cfg: &std::sync::Arc<AppConfig>, state: &mut EbpfState) {
    scan_start(cfg, state);
}

fn scan_start(cfg: &std::sync::Arc<AppConfig>, state: &mut EbpfState) {
    // 新任务取代未完成的旧任务：旧任务的 sweep 不执行，
    // 以当前缓存快照重新判定消失条目，不误恢复
    // /proc 读不到时不建任务：旧 rescan 在此情况下 seen 为空、
    // sweep 会把全部已绑线程误判消失并恢复
    let entries = match fs::read_dir("/proc") {
        Ok(e) => e,
        Err(e) => {
            eprintln!("扫描: 读取 /proc 失败 ({})，跳过本轮扫描", e);
            state.scan_job = None;
            return;
        }
    };
    state.scan_job = Some(ScanJob {
        cfg: cfg.clone(),
        entries: Some(entries),
        cur: None,
        seen: HashSet::new(),
        old_tids: state.cache.tasks.keys().copied().collect(),
    });
}

/// 限时推进扫描任务，返回 true 表示已完成（含 sweep）。
/// 每处理 16 个条目查一次时限，单片阻塞有界。
pub fn scan_step(state: &mut EbpfState, budget: std::time::Duration) -> bool {
    let Some(mut job) = state.scan_job.take() else {
        return true;
    };
    let cfg = job.cfg.clone();
    let start = std::time::Instant::now();
    let mut since_check = 0usize;
    loop {
        if job.cur.is_none() && job.entries.is_none() {
            // sweep 阶段：扫描开始时存在、本轮未见的旧条目
            // 恢复移除，同样限时分片（消失线程多时不一口气恢复完）
            let Some(tid) = job.old_tids.pop_front() else {
                return true;
            };
            if !job.seen.contains(&tid) {
                state.cache.task_del_restore(tid, &cfg.topo);
                applied_del(&mut state.bpf, tid);
            }
            since_check += 1;
            if since_check >= 16 {
                since_check = 0;
                if start.elapsed() >= budget {
                    state.scan_job = Some(job);
                    return false;
                }
            }
            continue;
        }
        if job.cur.is_none() {
            let entries = job.entries.as_mut().unwrap();
            let Some(entry) = entries.next() else {
                job.entries = None;
                continue;
            };
            since_check += 1;
            if since_check >= 16 {
                since_check = 0;
                if start.elapsed() >= budget {
                    state.scan_job = Some(job);
                    return false;
                }
            }
            let Ok(entry) = entry else { continue };
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
                continue;
            };
            let Some(pkg) = read_cmdline(pid).or_else(|| tid_comm(pid)) else {
                continue;
            };
            if !cfg.pkgs.contains(&pkg) {
                continue;
            }
            let has_thread_rules = cfg.has_thread_rules.contains(&pkg);
            let Some(tids) = task_tids(pid) else { continue };
            job.cur = Some((pid, pkg, has_thread_rules, tids.into()));
            continue;
        }
        let (pid, pkg, has_thread_rules, tids) = job.cur.as_mut().unwrap();
        let Some(tid) = tids.pop_front() else {
            job.cur = None;
            continue;
        };
        let (pid, pkg, has_thread_rules) = (*pid, pkg.clone(), *has_thread_rules);
        job.seen.insert(tid);
        let t_name = if has_thread_rules {
            tid_comm(tid).unwrap_or_default()
        } else {
            String::new()
        };
        state.cache.task_apply(tid, pid, &pkg, &t_name, &cfg, |tid, cpus, cpuset_dir| {
            affinity_apply(tid, cpus, cpuset_dir, &cfg, &mut state.bpf)
        });
        since_check += 1;
        if since_check >= 16 {
            since_check = 0;
            if start.elapsed() >= budget {
                state.scan_job = Some(job);
                return false;
            }
        }
    }
}

/// 事件合并：同 tid 只保留最后一条（按最后出现顺序）。
/// 开机/应用启动时同一线程连环 rename/exec，逐条派发每条都
/// 读 /proc+绑核+写 map，是事件风暴主因；最终状态只由最后
/// 一条决定（RENAME 后 EXIT 留 EXIT、EXIT 后 tid 复用 RENAME
/// 留 RENAME，旧条目身份校验会清掉）。FORK 后有 RENAME 时
/// 只留 RENAME；只有 FORK 时保留，派发即跟踪子线程。
pub fn coalesce_events(
    events: std::collections::VecDeque<EbpfProcEvent>,
) -> std::collections::VecDeque<EbpfProcEvent> {
    let mut seen: HashSet<i32> = HashSet::new();
    let mut kept: Vec<EbpfProcEvent> = Vec::with_capacity(events.len());
    for event in events.into_iter().rev() {
        if seen.insert(event.tid) {
            kept.push(event);
        }
    }
    kept.reverse();
    kept.into()
}

/// 延迟重扫时刻入队：上限 8，与已有时刻相差 <2 秒视为重复。
/// 相差判定须双向 saturating 后取与：duration_since 对未来时刻
/// 饱和为 0，旧写法 `a.duration_since(b)<2 || b.duration_since(a)<2`
/// 恒真，队列非空后新时刻全被挡（10 秒补绑从未入队）。
pub fn rescan_deadline_push(
    deadlines: &mut VecDeque<std::time::Instant>,
    at: std::time::Instant,
) -> bool {
    if deadlines.len() >= 8 {
        return false;
    }
    let near = deadlines.iter().any(|d| {
        d.saturating_duration_since(at) < std::time::Duration::from_secs(2)
            && at.saturating_duration_since(*d) < std::time::Duration::from_secs(2)
    });
    if near {
        return false;
    }
    deadlines.push_back(at);
    true
}

/// 是否应启动重扫（延迟到期或周期/丢事件到期），启动则消费
/// 全部已到期时刻、保留未来时刻。扫描任务运行中一律不启动
/// 且不消费：旧逻辑先 pop 到期时刻再判 scan_job，扫描未完时
/// 延迟重扫被吞，只能等 60 秒周期。队列未必有序（多游戏
/// 交错入队），到期判定扫全队列而非只看队首。
pub fn delayed_rescan_should_start(
    deadlines: &mut VecDeque<std::time::Instant>,
    now: std::time::Instant,
    scan_running: bool,
    other_due: bool,
) -> bool {
    if scan_running {
        return false;
    }
    if !other_due && !deadlines.iter().any(|d| now >= *d) {
        return false;
    }
    deadlines.retain(|d| now < *d);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    fn ev(tid: i32, event_type: u32) -> EbpfProcEvent {
        EbpfProcEvent { pid: tid, tid, comm: [0u8; 16], event_type }
    }

    #[test]
    fn coalesce_keeps_last_per_tid_and_fork_only() {
        let q: VecDeque<_> = [
            ev(1, EBPF_EVENT_FORK),
            ev(1, EBPF_EVENT_RENAME),
            ev(2, EBPF_EVENT_RENAME),
            ev(1, EBPF_EVENT_RENAME),
            ev(2, EBPF_EVENT_EXIT),
        ]
        .into();
        let out: Vec<_> = coalesce_events(q)
            .iter()
            .map(|e| (e.tid, e.event_type))
            .collect();
        assert_eq!(out, vec![(1, EBPF_EVENT_RENAME), (2, EBPF_EVENT_EXIT)]);
        // 只有 FORK 时保留（派发即跟踪子线程，防改名被过滤）
        let q: VecDeque<_> = [ev(3, EBPF_EVENT_FORK)].into();
        let out = coalesce_events(q);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].event_type, EBPF_EVENT_FORK);
    }

    #[test]
    fn comm_keys_diff_only_changes() {
        let k = |b: u8| [b; 15];
        let (rm, ins) = comm_keys_diff(&[k(1), k(2), k(3)], &[k(2), k(3), k(4)]);
        assert_eq!(rm, vec![k(1)]);
        assert_eq!(ins, vec![k(4)]);
        let (rm, ins) = comm_keys_diff(&[k(1)], &[k(1)]);
        assert!(rm.is_empty() && ins.is_empty());
    }

    #[test]
    fn rescan_deadline_push_keeps_3s_and_10s() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let mut q = VecDeque::new();
        assert!(rescan_deadline_push(&mut q, t0 + Duration::from_secs(3)));
        // 旧去重恒真会把 10 秒时刻挡掉
        assert!(rescan_deadline_push(&mut q, t0 + Duration::from_secs(10)));
        assert_eq!(q.len(), 2);
        // 相差 <2 秒的重复时刻拒绝，相差恰 2 秒放行
        assert!(!rescan_deadline_push(&mut q, t0 + Duration::from_secs(4)));
        assert!(!rescan_deadline_push(&mut q, t0 + Duration::from_secs(9)));
        assert!(rescan_deadline_push(&mut q, t0 + Duration::from_secs(5)));
        // 上限 8
        let mut q = VecDeque::new();
        for i in 0..8 {
            assert!(rescan_deadline_push(&mut q, t0 + Duration::from_secs(i * 3)));
        }
        assert!(!rescan_deadline_push(&mut q, t0 + Duration::from_secs(100)));
    }

    #[test]
    fn delayed_rescan_not_swallowed_by_running_scan() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        // 未排序队列：到期时刻在未来时刻之后
        let mut q: VecDeque<Instant> =
            [t0 + Duration::from_secs(10), t0 + Duration::from_secs(3)].into();
        // 未到期不启动
        assert!(!delayed_rescan_should_start(&mut q, t0, false, false));
        assert_eq!(q.len(), 2);
        // 已到期但扫描运行中：不启动、不消费
        assert!(!delayed_rescan_should_start(
            &mut q,
            t0 + Duration::from_secs(4),
            true,
            false
        ));
        assert_eq!(q.len(), 2);
        // 扫描结束：启动，只消费到期时刻、保留 10 秒时刻
        assert!(delayed_rescan_should_start(
            &mut q,
            t0 + Duration::from_secs(4),
            false,
            false
        ));
        assert_eq!(q.len(), 1);
        assert_eq!(q[0], t0 + Duration::from_secs(10));
        // 周期/丢事件到期启动同样消费到期时刻
        assert!(delayed_rescan_should_start(
            &mut q,
            t0 + Duration::from_secs(11),
            false,
            true
        ));
        assert!(q.is_empty());
        // 无到期且无其他到期原因不启动
        assert!(!delayed_rescan_should_start(&mut q, t0, false, false));
    }

    #[test]
    fn rule_would_match_thread_and_fallback() {
        use crate::config::{AffinityRule, RuleMods};
        let set = |a: usize, b: usize| {
            let mut s = CpuSet::new();
            for c in a..=b {
                s.set(c);
            }
            s
        };
        let topo = crate::cpuset::CpuTopology {
            present_cpus: set(0, 7),
            present_str: "0-7".to_string(),
            mems_str: "0".to_string(),
            cpuset_enabled: false,
            e_core: set(0, 3),
            p_core: set(4, 5),
            hp_core: set(6, 7),
            ranked_cpus: vec![7, 6, 5, 4, 3, 2, 1, 0],
        };
        let rule = |pkg: &str, thread: &str| AffinityRule {
            pkg: pkg.to_string(),
            thread: thread.to_string(),
            thread_pattern: CString::new(thread).unwrap(),
            cpuset_dir: String::new(),
            cpus: set(6, 7),
            mods: RuleMods::default(),
            reserved: None,
        };
        let mut cfg = AppConfig::empty(topo);
        // 只有线程规则、无包级 fallback 的包
        cfg.rules = vec![
            rule("com.tencent.tmgp.codev", "RenderThread*"),
            rule("com.tencent.uc", ""),
        ];
        cfg.rules_by_pkg.insert("com.tencent.tmgp.codev".to_string(), vec![0]);
        cfg.rules_by_pkg.insert("com.tencent.uc".to_string(), vec![1]);
        cfg.has_thread_rules.insert("com.tencent.tmgp.codev".to_string());
        // 改名到命中线程规则：可绑
        assert!(rule_would_match(&cfg, "com.tencent.tmgp.codev", "RenderThread"));
        // 改名到中间名、无 fallback：识别不到规则，RENAME 应保留旧绑定
        assert!(!rule_would_match(&cfg, "com.tencent.tmgp.codev", "Thread-3"));
        // 有包级 fallback：任意线程名可绑
        assert!(rule_would_match(&cfg, "com.tencent.uc", "Thread-3"));
        // 无规则包：不可绑
        assert!(!rule_would_match(&cfg, "com.example.none", "RenderThread"));
    }

    #[test]
    fn coalesce_exit_then_reuse_rename_keeps_rename() {
        let q: VecDeque<_> = [ev(7, EBPF_EVENT_EXIT), ev(7, EBPF_EVENT_RENAME)].into();
        let out = coalesce_events(q);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].event_type, EBPF_EVENT_RENAME);
    }
}
