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

/// 输出是否含 error= 行。脚本 err() 恒输出 `error=<码> feature=<名> detail=<说明>`，
/// 但个别路径退出码为 0 也会带 error= 行（假成功），守护不能只信退出码：
/// feature_set / cloud / status 见 error= 行一律按失败处理。
fn has_error_line(out: &str) -> bool {
    out.lines().any(|line| {
        line.split_whitespace().any(|tok| tok.starts_with("error="))
    })
}

/// error= 行点名的 feature 集合（status 逐项 supported 判定用）；
/// 有 error= 行但没点名时返回 None，表示整段输出不可信
fn error_features(out: &str) -> Option<Vec<String>> {
    let mut names = Vec::new();
    let mut unnamed = false;
    for line in out.lines() {
        let m = parse_kv_line(line);
        if m.contains_key("error") {
            let f = kv(&m, "feature");
            if f.is_empty() {
                unnamed = true;
            } else {
                names.push(f.to_string());
            }
        }
    }
    if unnamed { None } else { Some(names) }
}

/// 从脚本输出提取 error= 行的 detail，无则回退整段输出；已知英文码翻中文不原样抛。
/// detail 是 err() 的末字段且常含空格（如 pm 输出），必须取 detail= 到行尾全段，
/// 不能按空格切 token，否则说明被截断只剩第一个词。
fn script_error(out: &str) -> String {
    for line in out.lines() {
        let m = parse_kv_line(line);
        if m.contains_key("error") {
            let detail = line
                .split_once("detail=")
                .map(|(_, d)| d.trim())
                .unwrap_or("");
            if detail.starts_with("pin_failed_rolled_back") {
                return "中断一个都没固定上，已恢复 irqbalance 服务".into();
            }
            if detail == "service_absent" {
                return "本机没有 irqbalance 服务".into();
            }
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

/// features 状态缓存 2 秒：一次开关原本串行跑 3 遍 control status
/// （执行回读+页面刷新+轮询），每遍全量 getprop/pm 探测，开关迟钝；
/// feature_set 成功后失效，执行后首读仍是真状态
static FEATURES_CACHE: Mutex<Option<(Instant, Value)>> = Mutex::new(None);

pub fn features_json() -> Value {
    if let Some((at, v)) = crate::lock_ignore_poison(&FEATURES_CACHE).as_ref() {
        if at.elapsed() < Duration::from_secs(2) {
            return v.clone();
        }
    }
    let v = features_json_fresh();
    *crate::lock_ignore_poison(&FEATURES_CACHE) = Some((Instant::now(), v.clone()));
    v
}

fn features_json_fresh() -> Value {
    let (exit_ok, out) = control(&["status"], 30);
    let mut brand = "other".to_string();
    let mut soc = "other".to_string();
    let mut brand_line_ok = false;
    let mut by_name: HashMap<String, HashMap<String, String>> = HashMap::new();
    for line in out.lines() {
        let mut parts = line.splitn(2, ' ');
        let head = parts.next().unwrap_or("");
        if head.starts_with("brand=") {
            let m = parse_kv_line(line);
            // brand/soc 两键齐且非空才算完整，缺键不拿默认值冒充识别成功
            brand_line_ok = !kv(&m, "brand").is_empty() && !kv(&m, "soc").is_empty();
            if !kv(&m, "brand").is_empty() {
                brand = kv(&m, "brand").to_string();
            }
            if !kv(&m, "soc").is_empty() {
                soc = kv(&m, "soc").to_string();
            }
        } else if matches!(head, "oiface" | "joyose" | "irqbalance" | "ksud" | "cloudclean") {
            by_name.insert(head.to_string(), parse_kv_line(line));
        }
    }
    // status 恒退出 0 不可信：script_ok 须退出码成功、无 error= 行、
    // 且 brand 行 + 五项功能行齐全（supported 值合法）。缺行/残行时
    // script_ok=false，该项 supported=false，不把没探到的报成支持。
    let err_feats = error_features(&out);
    let line_ok = |n: &str| {
        by_name
            .get(n)
            .is_some_and(|m| matches!(kv(m, "supported"), "0" | "1"))
    };
    let complete = brand_line_ok
        && ["oiface", "joyose", "irqbalance", "ksud", "cloudclean"]
            .iter()
            .all(|n| line_ok(n));
    let script_ok = exit_ok && complete && !has_error_line(&out);
    let supported = |n: &str| {
        line_ok(n)
            && kv(&by_name[n], "supported") == "1"
            && match &err_feats {
                // error= 行点名该项（或没点名整段不可信）时不报 supported
                Some(names) => !names.iter().any(|f| f == n),
                None => false,
            }
    };
    let get = |n: &str| by_name.get(n).cloned().unwrap_or_default();
    let (o, j, i, k) = (get("oiface"), get("joyose"), get("irqbalance"), get("ksud"));
    json!({
        "brand": brand,
        "soc": soc,
        "script_ok": script_ok,
        "oiface": {
            "visible": brand == "oppo",
            "supported": supported("oiface"),
            "set": match OIFACE_SET.load(Ordering::Relaxed) { 1 => json!(true), 2 => json!(false), _ => Value::Null },
            "running": kv(&o, "running") == "1",
            "enabled": kv(&o, "enabled") == "1",
            "prop": kv(&o, "prop"),
        },
        "joyose": {
            "visible": brand == "xiaomi",
            "supported": supported("joyose"),
            "on": JOYOSE_GUARD.load(Ordering::Relaxed),
            "comp_state": if kv(&j, "component").is_empty() { "absent" } else { kv(&j, "component") },
        },
        "irqbalance": {
            "visible": soc == "qualcomm",
            "supported": supported("irqbalance"),
            "on": IRQ_GUARD.load(Ordering::Relaxed),
            "svc": if kv(&i, "svc") == "none" { "" } else { kv(&i, "svc") },
            "state": if kv(&i, "state").is_empty() { "absent" } else { kv(&i, "state") },
        },
        "ksud": {
            "visible": brand == "oppo",
            "supported": supported("ksud"),
            "on": KSUD_GUARD.load(Ordering::Relaxed),
            "mod_new": if kv(&k, "mod_new").is_empty() { "absent" } else { kv(&k, "mod_new") },
            "mod_common": if kv(&k, "mod_common").is_empty() { "absent" } else { kv(&k, "mod_common") },
        },
        "cloud": {
            "visible": brand == "oppo",
            "supported": supported("cloudclean"),
            "targets": CLOUD_NAMES.iter().map(|(pkg, name, optional)| json!({
                "pkg": pkg, "name": name, "optional": optional,
            })).collect::<Vec<_>>(),
        },
    })
}

/// 把用户意图写进内存设置并失效状态缓存（不执行脚本、不落盘）。
/// 仅供两处调用：feature_set 真成功后同步内存；Web 层执行失败时
/// 显式保留意图供开机重试（同时返回失败，不假报已生效）。
/// 未知功能返回 false，不写任何设置。
pub fn feature_record_intent(name: &str, on: bool) -> bool {
    match name {
        "oiface" => OIFACE_SET.store(if on { 1 } else { 2 }, Ordering::Relaxed),
        "joyose" => JOYOSE_GUARD.store(on, Ordering::Relaxed),
        "irqbalance" => IRQ_GUARD.store(on, Ordering::Relaxed),
        "ksud" => KSUD_GUARD.store(on, Ordering::Relaxed),
        _ => return false,
    }
    *crate::lock_ignore_poison(&FEATURES_CACHE) = None;
    true
}

/// 开关执行：调 control.sh，真成功后才更新内存设置（调用方负责落盘）；
/// Ok 带脚本输出（如 irqbalance 的 pinned/skipped 计数）供 WebUI 提示。
/// 退出码 0 但输出含 error= 行同样判失败，且不更新内存设置——
/// 旧版只信退出码，假成功会被落盘成已生效、整周期不再重试。
/// 失败时只失效状态缓存（系统可能已被部分改动，下次读真状态），
/// 意图保留与否由调用方决定（Web 层失败也保存意图，开机 apply
/// 的意图本就在内存里、失败不清除）。
pub fn feature_set(name: &str, on: bool) -> Result<String, String> {
    if !matches!(name, "oiface" | "joyose" | "irqbalance" | "ksud") {
        return Err(format!("未知功能: {}", name));
    }
    let (ok, out) = control(&[name, if on { "on" } else { "off" }], 60);
    if !ok || has_error_line(&out) {
        *crate::lock_ignore_poison(&FEATURES_CACHE) = None;
        return Err(script_error(&out));
    }
    feature_record_intent(name, on);
    Ok(out.trim().to_string())
}

pub fn cloud_clean(include_cosa: bool, include_games: bool, only: Option<&str>) -> Result<Value, String> {
    let (ok, out) = match only {
        Some(t @ ("cosa" | "games")) => control(&["cloudclean-single", t], 120),
        // 旧 WebUI 传包名也认，避免参数口径不一致报未知目标
        Some("com.oplus.cosa") => control(&["cloudclean-single", "cosa"], 120),
        Some("com.oplus.games") => control(&["cloudclean-single", "games"], 120),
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
    let mut failed = 0usize;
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
        // 还原系统更新只对游戏助手尝试：脚本 updated=1 成功、0 未成功；
        // updated=failed（显式失败标记）对任何包都算还原失败。
        // 旧版 cleared 一律报 ok，还原失败被「已清数据」掩盖。
        let updated = kv(&m, "updated");
        let restore_failed = updated == "failed"
            || (pkg == "com.oplus.games" && updated != "1");
        let (rok, msg) = match kv(&m, "result") {
            "cleared" if restore_failed => {
                failed += 1;
                (false, "已清数据，但还原更新失败")
            }
            "cleared" => {
                done += 1;
                (true, if updated == "1" { "已还原更新并清数据" } else { "已清数据" })
            }
            "absent" => (false, "未安装，跳过"),
            _ if restore_failed => {
                failed += 1;
                (false, "清理失败，还原更新也失败")
            }
            _ if updated == "1" => {
                failed += 1;
                (false, "已还原更新，但清数据失败")
            }
            _ => {
                failed += 1;
                (false, "清理失败")
            }
        };
        results.push(json!({ "pkg": pkg, "name": name, "ok": rok, "msg": msg }));
    }
    if results.is_empty() {
        // 无逐项结果时退出码 0 也不能假成功：含 error= 行按脚本错误报，
        // 无输出同样报无结果
        return Err(if has_error_line(&out) || !ok {
            script_error(&out)
        } else {
            "清理无结果（目标均未安装或脚本无输出）".into()
        });
    }
    // 有逐项结果时部分失败仍 ok:true，成败看 done/failed/results[].ok，
    // 否则 WebUI 把逐项原因当 API 错误丢弃；但输出含 error= 行是脚本
    // 明确失败（即使退出码 0、即使已有部分结果），顶层判失败并带 err，
    // 逐项结果仍保留在响应里供调用方查看
    if has_error_line(&out) {
        return Ok(json!({
            "ok": false, "err": script_error(&out),
            "done": done, "failed": failed, "results": results,
        }));
    }
    Ok(json!({ "ok": true, "done": done, "failed": failed, "results": results }))
}

/// 内存意图是否仍是 (name, on)：开机重试前复核，用户已改开关时
/// 不拿旧意图覆盖新设置
fn intent_matches(name: &str, on: bool) -> bool {
    match name {
        "oiface" => OIFACE_SET.load(Ordering::Relaxed) == if on { 1 } else { 2 },
        "joyose" => JOYOSE_GUARD.load(Ordering::Relaxed) == on,
        "irqbalance" => IRQ_GUARD.load(Ordering::Relaxed) == on,
        "ksud" => KSUD_GUARD.load(Ordering::Relaxed) == on,
        _ => false,
    }
}

/// 开机 apply 单项：失败有限重试（最多 3 次，间隔 5s→15s 递增），
/// 成功即停。ksud 模块迟加载、Joyose 包未就绪时首试必失败，
/// 旧版只试一次就整周期假开启（内存/落盘是开、系统没生效）。
/// 每次尝试与结果都如实落日志；重试前意图已变则放弃。
fn apply_with_retry(name: &str, on: bool) {
    const BACKOFF_S: [u64; 2] = [5, 15];
    for attempt in 1..=3usize {
        if !intent_matches(name, on) {
            println!(
                "功能开关开机 apply: {} 意图已变更，停止重试（第 {} 次前）",
                name, attempt
            );
            return;
        }
        match feature_set(name, on) {
            Ok(detail) => {
                println!(
                    "功能开关开机 apply: {} 已生效（第 {}/3 次）{}",
                    name, attempt, detail
                );
                return;
            }
            Err(e) => {
                if attempt < 3 {
                    eprintln!(
                        "功能开关开机 apply: {} 第 {}/3 次失败: {}，{} 秒后重试",
                        name, attempt, e, BACKOFF_S[attempt - 1]
                    );
                    std::thread::sleep(Duration::from_secs(BACKOFF_S[attempt - 1]));
                } else {
                    eprintln!(
                        "功能开关开机 apply: {} 失败（已重试 3 次，意图保留待下次开机）: {}",
                        name, e
                    );
                }
            }
        }
    }
}

/// /proc/uptime 首字段（秒）。解析失败返回 None 按非开机窗口处理。
fn parse_uptime_secs(text: &str) -> Option<f64> {
    text.split_whitespace().next()?.parse().ok()
}

fn boot_window() -> bool {
    // 守护在 boot_completed 后启动，此时 uptime 通常 <180 秒，
    // 用户正在解锁/桌面刚稳定；手动重启守护时 uptime 已远超，
    // 不额外延迟功能恢复
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|t| parse_uptime_secs(&t))
        .is_some_and(|up| up < 180.0)
}

/// 开机延迟 apply：开机窗口内 oiface 推迟到守护启动后约 20 秒、
/// Joyose 约 30 秒（旧版 oiface 5 秒即动系统调度服务、Joyose
/// 20 秒禁用调度组件，正撞解锁/桌面稳定期）；非开机窗口
/// （手动重启）保持原 5/20 秒。ksud/irqbalance 随后，
/// irqbalance 延迟复查一次防服务后启动重新均衡。
pub fn apply_saved_guards() {
    let boot = boot_window();
    std::thread::sleep(Duration::from_secs(if boot { 20 } else { 5 }));
    match OIFACE_SET.load(Ordering::Relaxed) {
        1 => apply_with_retry("oiface", true),
        2 => apply_with_retry("oiface", false),
        _ => {}
    }
    std::thread::sleep(Duration::from_secs(if boot { 10 } else { 15 }));
    if JOYOSE_GUARD.load(Ordering::Relaxed) {
        apply_with_retry("joyose", true);
    }
    if IRQ_GUARD.load(Ordering::Relaxed) {
        apply_with_retry("irqbalance", true);
    }
    std::thread::sleep(Duration::from_secs(5));
    if KSUD_GUARD.load(Ordering::Relaxed) {
        apply_with_retry("ksud", true);
    }
    // irqbalance 服务可能在开机 apply 之后才启动并重新均衡中断，
    // 延迟再 apply 一次（幂等）确保停服务+pin 真生效
    std::thread::sleep(Duration::from_secs(25));
    if IRQ_GUARD.load(Ordering::Relaxed) {
        log_apply("irqbalance(boot-recheck)", feature_set("irqbalance", true));
    }
}

fn log_apply(name: &str, r: Result<String, String>) {
    match r {
        Ok(detail) => println!("功能开关开机 apply: {} 已生效 {}", name, detail),
        Err(e) => eprintln!("功能开关开机 apply: {} 失败: {}", name, e),
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_line_detected_regardless_of_exit_code() {
        assert!(has_error_line("error=failed feature=joyose detail=pm_disable rc=1 denied"));
        assert!(!has_error_line("joyose supported=1 brand=xiaomi guard=off component=enabled"));
        assert!(!has_error_line("cloudclean pkg=com.oplus.games result=cleared updated=1"));
    }

    #[test]
    fn script_error_detail_keeps_spaces_to_line_end() {
        let out = "error=failed feature=joyose detail=pm_disable rc=1 Error: component not found in package";
        assert_eq!(
            script_error(out),
            "pm_disable rc=1 Error: component not found in package (failed)"
        );
    }

    #[test]
    fn script_error_known_codes_still_translated() {
        assert_eq!(
            script_error("error=unsupported feature=irqbalance detail=service_absent"),
            "本机没有 irqbalance 服务"
        );
        assert_eq!(
            script_error("error=failed feature=irqbalance detail=pin_failed_rolled_back pinned=0 skipped=3"),
            "中断一个都没固定上，已恢复 irqbalance 服务"
        );
    }

    #[test]
    fn parse_uptime_first_field() {
        assert_eq!(parse_uptime_secs("123.45 678.90\n"), Some(123.45));
        assert_eq!(parse_uptime_secs(""), None);
        assert_eq!(parse_uptime_secs("abc def"), None);
    }

    #[test]
    fn error_features_named_and_unnamed() {
        assert_eq!(
            error_features("error=failed feature=ksud detail=mod_new=loaded"),
            Some(vec!["ksud".to_string()])
        );
        assert_eq!(error_features("error=failed detail=boom"), None);
        assert_eq!(error_features("brand=oppo soc=qualcomm"), Some(vec![]));
    }
}
