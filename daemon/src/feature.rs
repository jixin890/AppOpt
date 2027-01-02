//! 进程/功能开关后端：守护调用模块内 Scripts/control.sh 执行
//! （oiface / Joyose / 高通 irqbalance / 防杀 ksud / 清理云控），
//! 解析其 key=value 输出。开关持久化归守护（AppOpt.json），脚本无状态、
//! status 读真实系统状态。

use std::collections::HashMap;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};


/// oiface 设置：0=默认(不动系统) 1=开 2=关
pub static OIFACE_SET: AtomicU8 = AtomicU8::new(0);
pub static JOYOSE_GUARD: AtomicBool = AtomicBool::new(false);
pub static IRQ_GUARD: AtomicBool = AtomicBool::new(false);
pub static KSUD_GUARD: AtomicBool = AtomicBool::new(false);

const CONTROL_SH: &str = "./Scripts/control.sh";

static CONTROL_LOCK: Mutex<()> = Mutex::new(());

/// 执行 control.sh：串行化、并发 drain 管道防死锁、stdin 关闭、
/// 独立进程组超时杀整组。返回 (退出码成功, stdout+stderr)
fn control(args: &[&str], timeout_s: u64) -> (bool, String) {
    let _guard = crate::lock_ignore_poison(&CONTROL_LOCK);
    let mut cmd = Command::new("sh");
    cmd.arg(CONTROL_SH)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (false, format!("control.sh 启动失败: {}", e)),
    };
    let pgid = child.id() as i32;
    // drain 线程经 channel 回传：子进程退出但孙进程占着管道时
    // join 会无限堵死（超时只管子进程等待），收取必须限时，
    // 超时丢弃该路输出、线程随管道关闭自行结束
    fn drain<R: Read + Send + 'static>(
        mut r: R,
    ) -> std::sync::mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                match r.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if buf.len() < 256 * 1024 {
                            buf.extend_from_slice(&chunk[..n.min(256 * 1024 - buf.len())]);
                        }
                    }
                }
            }
            let _ = tx.send(buf);
        });
        rx
    }
    let out_rx = child.stdout.take().map(drain);
    let err_rx = child.stderr.take().map(drain);
    let deadline = Instant::now() + Duration::from_secs(timeout_s);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    unsafe { libc::kill(-pgid, libc::SIGKILL) };
                    let _ = child.kill();
                    let _ = child.wait();
                    return (false, "control.sh 执行超时".into());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return (false, format!("control.sh 等待失败: {}", e)),
        }
    };
    // 收取总限时 2 秒：正常管道随子进程退出即 EOF 秒回，
    // 孙进程占管道时不堵 Web 请求线程
    let collect_deadline = Instant::now() + Duration::from_secs(2);
    let mut s = String::new();
    for rx in [out_rx, err_rx].into_iter().flatten() {
        let wait = collect_deadline.saturating_duration_since(Instant::now());
        if let Ok(b) = rx.recv_timeout(wait) {
            s.push_str(&String::from_utf8_lossy(&b));
        }
    }
    (status.success(), s)
}

/// 解析一行 `name k=v k=v` 或纯 `k=v k=v` 为 map
fn parse_kv_line(line: &str) -> HashMap<String, String> {
    line.split_whitespace()
        .filter_map(|tok| tok.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn kv<'a>(m: &'a HashMap<String, String>, k: &str) -> &'a str {
    m.get(k).map(String::as_str).unwrap_or("")
}

/// 从脚本输出提取 error= 行的 detail，无则回退整段输出
fn script_error(out: &str) -> String {
    for line in out.lines() {
        let m = parse_kv_line(line);
        if m.contains_key("error") {
            let detail = kv(&m, "detail");
            return if detail.is_empty() {
                format!("{}: {}", kv(&m, "feature"), kv(&m, "error"))
            } else {
                format!("{} ({})", detail, kv(&m, "error"))
            };
        }
    }
    let t = out.trim();
    if t.is_empty() { "control.sh 执行失败".into() } else { t.to_string() }
}

const CLOUD_NAMES: [(&str, &str, bool); 8] = [
    ("com.oplus.pantanal.ums", "智慧建议服务", false),
    ("com.oplus.metis", "智慧决策服务", false),
    ("com.oplus.aiwidgets", "智慧控件", false),
    ("com.oplus.deepthinker", "智慧能力服务", false),
    ("com.coloros.sceneservice", "智慧数据增强服务", false),
    ("com.oplus.acc.gac", "智慧云加速", false),
    ("com.oplus.cosa", "应用增强服务", true),
    ("com.oplus.games", "游戏助手", true),
];

pub fn features_json() -> Value {
    let (ok, out) = control(&["status"], 30);
    let mut brand = "other".to_string();
    let mut soc = "other".to_string();
    let mut by_name: HashMap<String, HashMap<String, String>> = HashMap::new();
    for line in out.lines() {
        let mut parts = line.splitn(2, ' ');
        let head = parts.next().unwrap_or("");
        if head.starts_with("brand=") {
            let m = parse_kv_line(line);
            brand = kv(&m, "brand").to_string();
            soc = kv(&m, "soc").to_string();
        } else if matches!(head, "oiface" | "joyose" | "irqbalance" | "ksud" | "cloudclean") {
            by_name.insert(head.to_string(), parse_kv_line(line));
        }
    }
    let get = |n: &str| by_name.get(n).cloned().unwrap_or_default();
    let (o, j, i, k, c) = (get("oiface"), get("joyose"), get("irqbalance"), get("ksud"), get("cloudclean"));
    json!({
        "brand": brand,
        "soc": soc,
        "script_ok": ok,
        "oiface": {
            "visible": brand == "oppo",
            "supported": kv(&o, "supported") == "1",
            "set": match OIFACE_SET.load(Ordering::Relaxed) { 1 => json!(true), 2 => json!(false), _ => Value::Null },
            "running": kv(&o, "running") == "1",
            "enabled": kv(&o, "enabled") == "1",
            "prop": kv(&o, "prop"),
        },
        "joyose": {
            "visible": brand == "xiaomi",
            "supported": kv(&j, "supported") == "1",
            "on": JOYOSE_GUARD.load(Ordering::Relaxed),
            "comp_state": if kv(&j, "component").is_empty() { "absent" } else { kv(&j, "component") },
        },
        "irqbalance": {
            "visible": soc == "qualcomm",
            "supported": kv(&i, "supported") == "1",
            "on": IRQ_GUARD.load(Ordering::Relaxed),
            "svc": if kv(&i, "svc") == "none" { "" } else { kv(&i, "svc") },
            "state": if kv(&i, "state").is_empty() { "absent" } else { kv(&i, "state") },
        },
        "ksud": {
            "visible": brand == "oppo",
            "supported": kv(&k, "supported") == "1",
            "on": KSUD_GUARD.load(Ordering::Relaxed),
            "mod_new": if kv(&k, "mod_new").is_empty() { "absent" } else { kv(&k, "mod_new") },
            "mod_common": if kv(&k, "mod_common").is_empty() { "absent" } else { kv(&k, "mod_common") },
        },
        "cloud": {
            "visible": brand == "oppo",
            "supported": kv(&c, "supported") == "1",
            "targets": CLOUD_NAMES.iter().map(|(pkg, name, optional)| json!({
                "pkg": pkg, "name": name, "optional": optional,
            })).collect::<Vec<_>>(),
        },
    })
}

/// 开关执行：调 control.sh，成功后更新内存设置（调用方负责落盘）
pub fn feature_set(name: &str, on: bool) -> Result<(), String> {
    if !matches!(name, "oiface" | "joyose" | "irqbalance" | "ksud") {
        return Err(format!("未知功能: {}", name));
    }
    let (ok, out) = control(&[name, if on { "on" } else { "off" }], 60);
    if !ok {
        return Err(script_error(&out));
    }
    match name {
        "oiface" => OIFACE_SET.store(if on { 1 } else { 2 }, Ordering::Relaxed),
        "joyose" => JOYOSE_GUARD.store(on, Ordering::Relaxed),
        "irqbalance" => IRQ_GUARD.store(on, Ordering::Relaxed),
        "ksud" => KSUD_GUARD.store(on, Ordering::Relaxed),
        _ => unreachable!(),
    }
    Ok(())
}

pub fn cloud_clean(include_cosa: bool, include_games: bool, only: Option<&str>) -> Result<Value, String> {
    let (ok, out) = match only {
        Some(t @ ("cosa" | "games")) => control(&["cloudclean-single", t], 120),
        Some(_) => return Err("未知清理目标".into()),
        None => {
            let mut args = vec!["cloudclean"];
            if include_cosa {
                args.push("cosa");
            }
            if include_games {
                args.push("games");
            }
            control(&args, 180)
        }
    };
    let mut results = Vec::new();
    let mut done = 0usize;
    for line in out.lines() {
        if !line.starts_with("cloudclean ") {
            continue;
        }
        let m = parse_kv_line(line);
        let pkg = kv(&m, "pkg");
        if pkg.is_empty() {
            continue; // 汇总行 done=/failed=
        }
        let name = CLOUD_NAMES
            .iter()
            .find(|(p, _, _)| *p == pkg)
            .map(|(_, n, _)| *n)
            .unwrap_or(pkg);
        let (rok, msg) = match kv(&m, "result") {
            "cleared" => {
                done += 1;
                (true, if kv(&m, "updated") == "1" { "已还原更新并清数据" } else { "已清数据" })
            }
            "absent" => (false, "未安装，跳过"),
            _ => (false, "清理失败"),
        };
        results.push(json!({ "pkg": pkg, "name": name, "ok": rok, "msg": msg }));
    }
    if results.is_empty() {
        return Err(if ok {
            "清理无结果（目标均未安装或脚本无输出）".into()
        } else {
            script_error(&out)
        });
    }
    Ok(json!({ "ok": done > 0, "done": done, "results": results }))
}

/// 开机延迟 apply：joyose/irqbalance 延迟 5 秒，ksud 延迟 10 秒（与脚本约定一致）
pub fn apply_saved_guards() {
    std::thread::sleep(Duration::from_secs(5));
    match OIFACE_SET.load(Ordering::Relaxed) {
        1 => log_apply("oiface", feature_set("oiface", true)),
        2 => log_apply("oiface", feature_set("oiface", false)),
        _ => {}
    }
    if JOYOSE_GUARD.load(Ordering::Relaxed) {
        log_apply("joyose", feature_set("joyose", true));
    }
    if IRQ_GUARD.load(Ordering::Relaxed) {
        log_apply("irqbalance", feature_set("irqbalance", true));
    }
    std::thread::sleep(Duration::from_secs(5));
    if KSUD_GUARD.load(Ordering::Relaxed) {
        log_apply("ksud", feature_set("ksud", true));
    }
    // irqbalance 服务可能在开机 apply 之后才启动并重新均衡中断，
    // 延迟再 apply 一次（幂等）确保停服务+pin 真生效
    std::thread::sleep(Duration::from_secs(25));
    if IRQ_GUARD.load(Ordering::Relaxed) {
        log_apply("irqbalance(boot-recheck)", feature_set("irqbalance", true));
    }
}

fn log_apply(name: &str, r: Result<(), String>) {
    match r {
        Ok(()) => println!("功能开关开机 apply: {} 已生效", name),
        Err(e) => eprintln!("功能开关开机 apply: {} 失败: {}", name, e),
    }
}

