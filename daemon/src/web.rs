use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use crate::apply_affinity::{read_cmdline, task_tids};
use crate::cache::ProcCache;
use crate::config::{
    config_file_for_edit, config_reload_now, resolve_config_path, spec_like,
    CHECK_INTERVAL, CONFIG_FILE, CURRENT_CONFIG, FORCE_RELOAD, PARSE_FAILS,
};
use crate::cpuset::{base_cpuset_name, create_cpuset_dir, parse_cpu_spec, valid_cpuset_name, CpuSet, CpuTopology, DEFAULT_CPUSET_NAME};
use crate::ebpf_mode::ebpf_probe;
use crate::rule_edit::{rule_delete, rule_delete_pkg, rule_rename, rule_upsert, RuleEdit};
use crate::{lock_ignore_poison, EBPF_GAVE_UP, MAX_PKG_LEN, MAX_THREAD_LEN};

pub const WEB_PORT: u16 = 8889;
const INDEX_HTML: &str = include_str!("../web/index.html");

pub static MODE_FORCE: AtomicU8 = AtomicU8::new(0);
pub static WEB_ENABLED: AtomicBool = AtomicBool::new(false);
/// 用户意图是否启用 Web（落盘用）；与 WEB_ENABLED（端口实际已绑定）
/// 分开，绑定重试期间不把设置误存为关闭
pub static WEB_WANTED: AtomicBool = AtomicBool::new(false);

pub static WEB_STATS: Mutex<Option<WebStats>> = Mutex::new(None);

#[derive(Clone)]
pub struct WebStats {
    pub rules: usize,
    pub pkgs: usize,
    pub hit_pkgs: usize,
    pub threads: usize,
    pub ebpf: bool,
    pub uptime: u64,
}

/// 缓存统计
pub fn cache_stats(cache: &ProcCache) -> (usize, usize) {
    let pkgs: HashSet<&str> = cache.tasks.values().map(|e| e.pkg.as_str()).collect();
    (cache.tasks.len(), pkgs.len())
}

/// Web 鉴权 token 文件（模块目录内，0600）。webroot 跳转须带 ?token=<文件内容>，
/// 或请求头 X-AppOpt-Token。守护启动时生成/复用，删文件后重启即轮换。
pub const WEB_TOKEN_FILE: &str = "./runtime/.web_token";
pub static WEB_TOKEN: Mutex<String> = Mutex::new(String::new());

fn token_shape_ok(t: &str) -> bool {
    (32..=128).contains(&t.len())
        && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// 生成/复用 token：已有合法 token 复用（并收紧权限 0600），否则 /dev/urandom 生成 32 字节 hex。
fn web_token_init() -> Option<String> {
    let _ = fs::create_dir_all("./runtime");
    if let Ok(old) = fs::read_to_string(WEB_TOKEN_FILE) {
        let t = old.trim().to_string();
        if token_shape_ok(&t) {
            let _ = fs::set_permissions(WEB_TOKEN_FILE, fs::Permissions::from_mode(0o600));
            return Some(t);
        }
    }
    let mut buf = [0u8; 32];
    fs::File::open("/dev/urandom").ok()?.read_exact(&mut buf).ok()?;
    let token: String = buf.iter().map(|b| format!("{:02x}", b)).collect();
    let tmp = format!("{}.tmp", WEB_TOKEN_FILE);
    let _ = fs::remove_file(&tmp);
    let write = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(format!("{}\n", token).as_bytes())?;
            f.sync_all()
        })
        .and_then(|_| fs::rename(&tmp, WEB_TOKEN_FILE))
        .and_then(|_| {
            if let Ok(d) = fs::File::open("./runtime") {
                let _ = d.sync_all();
            }
            Ok(())
        });
    match write {
        Ok(()) => {
            let _ = fs::set_permissions(WEB_TOKEN_FILE, fs::Permissions::from_mode(0o600));
            Some(token)
        }
        Err(e) => {
            eprintln!("Web: token 文件写入失败 ({})，Web 前端不启用", e);
            None
        }
    }
}

/// 常量时间比较，防时序侧信道
fn token_matches(given: &str) -> bool {
    let expected = lock_ignore_poison(&WEB_TOKEN);
    if expected.is_empty() || given.len() != expected.len() {
        return false;
    }
    given.bytes().zip(expected.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// 启动 web 前端。v254 修守护未运行：旧版 token 生成或端口绑定
/// 失败一次就永久不启用 Web（覆盖安装时旧守护还占着 8889，
/// 新守护绑不上，旧守护退出后端口空了也没人再绑，WebUI 恒报
/// 8889 无响应）。现改为后台线程周期重试直到绑定成功；
/// 监听 accept 连续出错时丢弃 listener 重新绑定。
pub fn web_start() {
    static WEB_STARTING: AtomicBool = AtomicBool::new(false);
    WEB_WANTED.store(true, Ordering::Release);
    if WEB_STARTING.swap(true, Ordering::AcqRel) {
        return;
    }
    thread::spawn(move || {
        static CONNS: AtomicUsize = AtomicUsize::new(0);
        let mut fails: u32 = 0;
        loop {
            // token 生成失败不启用 Web（fail-closed），但周期重试，
            // 不因一次 IO 失败永久无 Web
            let Some(token) = web_token_init() else {
                fails += 1;
                if fails == 1 || fails % 12 == 0 {
                    eprintln!("Web: token 初始化失败，5 秒后重试（第 {} 次）", fails);
                }
                thread::sleep(Duration::from_secs(5));
                continue;
            };
            *lock_ignore_poison(&WEB_TOKEN) = token;
            let listener = match TcpListener::bind(("127.0.0.1", WEB_PORT)) {
                Ok(l) => l,
                Err(e) => {
                    fails += 1;
                    if fails == 1 || fails % 12 == 0 {
                        eprintln!(
                            "Web: 监听 127.0.0.1:{} 失败 ({})，5 秒后重试（第 {} 次）",
                            WEB_PORT, e, fails
                        );
                    }
                    thread::sleep(Duration::from_secs(5));
                    continue;
                }
            };
            fails = 0;
            WEB_ENABLED.store(true, Ordering::Release);
            println!("Web: 前端已启用 http://127.0.0.1:{}/", WEB_PORT);
            let mut accept_errs: u32 = 0;
            loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        accept_errs = 0;
                        // 并发连接上限，未鉴权本地连接不能耗尽线程
                        if CONNS.fetch_add(1, Ordering::Relaxed) >= 32 {
                            CONNS.fetch_sub(1, Ordering::Relaxed);
                            drop(stream);
                            continue;
                        }
                        let spawned = thread::Builder::new().spawn(move || {
                            conn_handle(stream);
                            CONNS.fetch_sub(1, Ordering::Relaxed);
                        });
                        if spawned.is_err() {
                            CONNS.fetch_sub(1, Ordering::Relaxed);
                        }
                    }
                    Err(e) => {
                        accept_errs += 1;
                        if accept_errs >= 10 {
                            eprintln!("Web: accept 连续失败 {} 次 ({})，重新绑定端口", accept_errs, e);
                            break;
                        }
                        thread::sleep(Duration::from_millis(200));
                    }
                }
            }
            WEB_ENABLED.store(false, Ordering::Release);
            thread::sleep(Duration::from_secs(2));
        }
    });
}

struct Request {
    method: String,
    path: String,
    host: String,
    origin: String,
    fetch_site: String,
    content_type: String,
    token: String,
    body: Vec<u8>,
    keep_alive: bool,
}

fn conn_handle(stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_nodelay(true);
    let mut writer = match stream.try_clone() {
        Ok(w) => w,
        Err(_) => return,
    };
    let mut reader = BufReader::new(stream);
    while let Some(req) = request_read(&mut reader) {
        let close = dispatch(&mut writer, &req);
        if close || !req.keep_alive {
            return;
        }
    }
}

fn request_read(reader: &mut BufReader<TcpStream>) -> Option<Request> {
    // 分块限长读请求头：单行与总头硬上限，总截止防慢滴续命
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut head = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    loop {
        if std::time::Instant::now() >= deadline {
            return None;
        }
        match reader.read(&mut byte) {
            Ok(0) => return None,
            Ok(_) => {}
            Err(_) => return None,
        }
        head.push(byte[0]);
        if head.len() > 8192 {
            return None;
        }
        if head.ends_with(b"\r\n\r\n") || head.ends_with(b"\n\n") {
            break;
        }
        // 单行上限
        let line_len = head.iter().rposition(|&b| b == b'\n')
            .map(|i| head.len() - i - 1).unwrap_or(head.len());
        if line_len > 2048 {
            return None;
        }
    }

    let head_str = String::from_utf8_lossy(&head);
    let mut lines = head_str.lines();
    let mut parts = lines.next()?.split_whitespace();
    let method = parts.next()?.to_string();
    let raw_path = parts.next()?;
    let (path, query) = match raw_path.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (raw_path.to_string(), String::new()),
    };
    let mut token = query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == "token")
        .map(|(_, v)| v.to_string())
        .unwrap_or_default();
    let version = parts.next().unwrap_or("HTTP/1.1").to_string();

    let (mut host, mut origin, mut site, mut ctype, mut len) =
        (String::new(), String::new(), String::new(), String::new(), 0usize);
    let mut conn = String::new();
    for h in lines {
        let Some((k, v)) = h.split_once(':') else { continue };
        let v = v.trim();
        match k.trim().to_ascii_lowercase().as_str() {
            "host" => host = v.to_ascii_lowercase(),
            "origin" => origin = v.to_ascii_lowercase(),
            "sec-fetch-site" => site = v.to_ascii_lowercase(),
            "content-type" => ctype = v.to_ascii_lowercase(),
            "content-length" => len = v.parse().unwrap_or(usize::MAX),
            "connection" => conn = v.to_ascii_lowercase(),
            // header token 优先于 query；值不做大小写折叠
            "x-appopt-token" => token = v.to_string(),
            "transfer-encoding" => return None, // 拒绝 chunked
            _ => {}
        }
    }
    if len > 16384 {
        return None;
    }

    // 请求体慢滴防护：与请求头共用整体截止，逐块读并把 socket
    // 超时收紧到剩余时间。旧版 read_exact 每块重置 5 秒超时，
    // 1 字节/4 秒滴满 16KB 能占连接线程十几小时。
    let body_deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut body = vec![0u8; len];
    let mut filled = 0usize;
    while filled < len {
        let remain = body_deadline.saturating_duration_since(std::time::Instant::now());
        if remain.is_zero() {
            return None;
        }
        let _ = reader.get_ref().set_read_timeout(Some(remain));
        match reader.read(&mut body[filled..]) {
            Ok(0) => return None,
            Ok(n) => filled += n,
            Err(_) => return None,
        }
    }
    let _ = reader.get_ref().set_read_timeout(Some(Duration::from_secs(5)));
    let keep_alive = if version == "HTTP/1.0" {
        conn.contains("keep-alive")
    } else {
        !conn.contains("close")
    };
    Some(Request {
        method,
        path,
        host,
        origin,
        fetch_site: site,
        content_type: ctype,
        token,
        body,
        keep_alive,
    })
}

fn resp_send(out: &mut TcpStream, status: u16, ctype: &str, body: &[u8], close: bool) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        204 => "No Content",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: X-AppOpt-Token, Content-Type\r\nAccess-Control-Max-Age: 600\r\nConnection: {}\r\n\r\n",
        status,
        reason,
        ctype,
        body.len(),
        if close { "close" } else { "keep-alive" }
    );
    let _ = out.write_all(head.as_bytes());
    let _ = out.write_all(body);
    let _ = out.flush();
}

fn dispatch(out: &mut TcpStream, req: &Request) -> bool {
    let port_str = format!(":{}", WEB_PORT);
    let host = req.host.strip_suffix(&port_str).unwrap_or(req.host.as_str());
    // CORS 预检：webroot 五页 WebUI 在管理器 WebView 里跨源 fetch 守护 API，
    // 预检不带 token 值，只回 CORS 头，实际请求仍须 token 鉴权。
    if req.method == "OPTIONS" {
        resp_send(out, 204, "text/plain", b"", !req.keep_alive);
        return !req.keep_alive;
    }
    // Origin 收紧：不再放行 "null"（沙箱 iframe/file 页伪造来源）；同源放行，
    // 跨源仅当请求带合法 token 时放行（webroot 经 exec 桥读 token 文件，
    // 本机其它 App 拿不到 token，CSRF/越权仍被 token 拦住）。
    let self_origin = format!("http://{}:{}", host, WEB_PORT);
    let same_origin = if req.origin.is_empty() {
        matches!(req.fetch_site.as_str(), "" | "none" | "same-origin")
    } else {
        req.origin == self_origin
            && matches!(req.fetch_site.as_str(), "" | "none" | "same-origin")
    };
    let origin_ok = matches!(host, "127.0.0.1" | "localhost")
        && (same_origin || token_matches(&req.token))
        && (req.method != "POST" || req.content_type.starts_with("application/json"));
    if !origin_ok {
        resp_send(out, 403, "application/json", b"{\"ok\":false,\"err\":\"forbidden\"}", true);
        return true;
    }
    // token 鉴权：页面与全部 API 都要求 ?token= 或 X-AppOpt-Token 头，
    // 无 token 的本机 App/网页一律拒绝（防本机其它应用 CSRF/越权改规则）
    if !token_matches(&req.token) {
        if req.method == "GET" && matches!(req.path.as_str(), "/" | "/index.html") {
            resp_send(
                out,
                403,
                "text/html; charset=utf-8",
                "AppOpt Web 需要鉴权 token，请从模块 WebUI 入口打开（跳转链接需带 ?token=）。".as_bytes(),
                true,
            );
        } else {
            resp_send(out, 403, "application/json", b"{\"ok\":false,\"err\":\"unauthorized: missing or bad token\"}", true);
        }
        return true;
    }

    if req.method == "GET" && matches!(req.path.as_str(), "/" | "/index.html") {
        resp_send(out, 200, "text/html; charset=utf-8", INDEX_HTML.as_bytes(), !req.keep_alive);
        return !req.keep_alive;
    }
    let (status, body) = match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/status") => (200, status_json()),
        ("GET", "/api/rules") => (200, rules_json()),
        ("GET", "/api/config") => (200, config_json()),
        ("POST", "/api/rule") => rule_api(req),
        ("POST", "/api/rule/del") => rule_del_api(req),
        ("POST", "/api/rule/rename") => rule_rename_api(req),
        ("POST", "/api/config") => config_set_api(req),
        ("POST", "/api/suggest") => suggest_api(req),
        ("GET", "/api/features") => (200, crate::feature::features_json().to_string()),
        ("POST", "/api/feature") => feature_api(req),
        ("POST", "/api/cloud/clean") => cloud_clean_api(req),
        ("POST", "/api/reload") => {
            settings_reload_apply();
            FORCE_RELOAD.store(true, Ordering::Release);
            // v255: 不可读/解析失败区分透出；不可读时守护已自动
            // 回退同名模块目录候选并更新保存路径，成功回带新路径
            match config_reload_now() {
                Ok(()) => {
                    // 保存路径同步落盘：暂存目录已迁移/消失时，
                    // 正式目录 AppOpt.json 里可能还留着暂存路径
                    settings_save();
                    (200, json!({
                        "ok": true,
                        "config_file": lock_ignore_poison(&CONFIG_FILE).clone(),
                    }).to_string())
                }
                Err(e) => err_json(500, &e),
            }
        }
        _ => err_json(404, "not found"),
    };
    resp_send(out, status, "application/json", body.as_bytes(), !req.keep_alive);
    !req.keep_alive
}

/// 进程/功能开关（oiface/Joyose/irqbalance/ksud），token 鉴权已在 dispatch 统一拦截
fn feature_api(req: &Request) -> (u16, String) {
    let Some(v) = body_obj(req) else {
        return err_json(400, "请求体不是合法 JSON 对象");
    };
    let (Ok(Some(name)), Ok(Some(on))) = (field_str(&v, "name"), field_bool(&v, "on")) else {
        return err_json(400, "缺少 name/on 字段或类型不对");
    };
    match crate::feature::feature_set(name, on) {
        Ok(detail) => {
            if settings_save() {
                (200, json!({ "ok": true, "detail": detail, "features": crate::feature::features_json() }).to_string())
            } else {
                err_json(500, "开关已生效但落盘失败，重启后可能恢复")
            }
        }
        Err(e) => {
            // 执行失败不假报已生效（409 + 真实状态），但用户意图保留：
            // 写回内存并落盘，开机 apply 按保存意图重试（ksud 迟加载、
            // Joyose 未就绪等瞬时失败不因一次失败丢开关）。
            // 内存与落盘同源（settings_save 读同一批原子量），不漂移；
            // features 里 on/set 是意图，running/component/state 等是
            // 脚本回读的真实系统状态，两者不一致即未生效。
            let recorded = crate::feature::feature_record_intent(name, on);
            let msg = if recorded && settings_save() {
                format!("{}；意图已保存供开机重试，当前未生效", e)
            } else if recorded {
                format!("{}；意图已记录但落盘失败，重启后可能丢失，当前未生效", e)
            } else {
                e
            };
            (
                409,
                json!({
                    "ok": false, "err": msg,
                    "features": crate::feature::features_json(),
                })
                .to_string(),
            )
        }
    }
}

/// 清理云控（仅欧加系，品牌门控在 feature 层）
fn cloud_clean_api(req: &Request) -> (u16, String) {
    // 空体视为 {}；非空必须是合法 JSON 对象，错类型不假报
    let v = if req.body.is_empty() {
        json!({})
    } else {
        let Some(v) = body_obj(req) else {
            return err_json(400, "请求体不是合法 JSON 对象");
        };
        v
    };
    let (Ok(include_cosa), Ok(include_games), Ok(only)) = (
        field_bool(&v, "include_cosa"),
        field_bool(&v, "include_games"),
        field_str(&v, "only"),
    ) else {
        return err_json(400, "字段类型不对");
    };
    if only.is_some_and(|s| !matches!(s, "cosa" | "games" | "com.oplus.cosa" | "com.oplus.games")) {
        return err_json(400, "未知清理目标");
    }
    match crate::feature::cloud_clean(
        include_cosa.unwrap_or(false),
        include_games.unwrap_or(false),
        only,
    ) {
        Ok(r) => (200, r.to_string()),
        Err(e) => err_json(409, &e),
    }
}

fn err_json(code: u16, msg: &str) -> (u16, String) {
    (code, json!({ "ok": false, "err": msg }).to_string())
}

/// JSON 类型严格校验：字段出现但类型不对必须 400，旧版 as_str/
/// as_bool/as_u64 取不到就当没传，错类型请求假报 ok 且不生效。
/// 返回 Err(()) 表示类型非法；Ok(None) 表示字段缺失。
fn field_str<'a>(v: &'a Value, key: &str) -> Result<Option<&'a str>, ()> {
    match v.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(()),
    }
}
fn field_bool(v: &Value, key: &str) -> Result<Option<bool>, ()> {
    match v.get(key) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(()),
    }
}
fn field_u64(v: &Value, key: &str) -> Result<Option<u64>, ()> {
    match v.get(key) {
        None => Ok(None),
        Some(x) => x.as_u64().map(Some).ok_or(()),
    }
}
/// 请求体必须是 JSON 对象（数组/字符串/数字一律 400）
fn body_obj(req: &Request) -> Option<Value> {
    let v = serde_json::from_slice::<Value>(&req.body).ok()?;
    v.is_object().then_some(v)
}

fn current_cfg() -> Option<std::sync::Arc<crate::config::AppConfig>> {
    lock_ignore_poison(&CURRENT_CONFIG).clone()
}

fn sys_procs() -> u16 {
    let mut info: libc::sysinfo = unsafe { std::mem::zeroed() };
    if unsafe { libc::sysinfo(&mut info) } == 0 {
        info.procs
    } else {
        0
    }
}

/// CPU 集合转语义名
fn spec_name(cpus: &CpuSet, topo: &CpuTopology) -> String {
    if cpus.count() > 0 {
        if *cpus == topo.e_core {
            return "e-core".into();
        }
        if *cpus == topo.p_core {
            return "p-core".into();
        }
        if *cpus == topo.hp_core {
            return "hp-core".into();
        }
        if *cpus == topo.present_cpus {
            return "all-core".into();
        }
    }
    cpus.to_range_string()
}

fn status_json() -> String {
    let stats = lock_ignore_poison(&WEB_STATS).clone();
    let cfg = current_cfg();
    let topo = cfg.as_ref().map(|c| &c.topo);
    let s = stats.unwrap_or(WebStats {
        rules: 0,
        pkgs: 0,
        hit_pkgs: 0,
        threads: 0,
        ebpf: false,
        uptime: 0,
    });
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "mode": if s.ebpf { "ebpf" } else { "proc" },
        "uptime": s.uptime,
        "rules": s.rules,
        "pkgs": s.pkgs,
        "parse_fail": PARSE_FAILS.load(Ordering::Relaxed),
        "hit_pkgs": s.hit_pkgs,
        "threads": s.threads,
        "total_procs": sys_procs(),
        "interval": CHECK_INTERVAL.load(Ordering::Relaxed).max(1),
        "e_core": topo.map(|t| t.e_core.to_range_string()).unwrap_or_default(),
        "p_core": topo.map(|t| t.p_core.to_range_string()).unwrap_or_default(),
        "hp_core": topo.map(|t| t.hp_core.to_range_string()).unwrap_or_default(),
        "all_core": topo.map(|t| t.present_str.clone()).unwrap_or_default(),
        "cores": topo.map(|t| t.present_cpus.count()).unwrap_or(0),
        "cpuset_enabled": topo.is_some_and(|t| t.cpuset_enabled),
        "cpuset_move_ok": crate::cpuset::cpuset_move_ok(),
        "run_mode": if crate::config::RUN_MODE_ASOUL.load(Ordering::Relaxed) { "asoul" } else { "default" },
    })
    .to_string()
}

fn rules_json() -> String {
    let Some(cfg) = current_cfg() else {
        return json!({ "rules": [] }).to_string();
    };
    let mut groups: Vec<serde_json::Value> = Vec::new();
    let mut index: HashMap<&str, usize> = HashMap::new();
    for r in &cfg.rules {
        let gi = *index.entry(r.pkg.as_str()).or_insert_with(|| {
            groups.push(json!({ "pkg": r.pkg, "name": cfg.names.get(&r.pkg).cloned().unwrap_or_default(), "items": [] }));
            groups.len() - 1
        });
        groups[gi]["items"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "thread": r.thread, "spec": format!("{}{}", spec_name(&r.cpus, &cfg.topo), r.mods.suffix()) }));
    }
    json!({ "rules": groups }).to_string()
}

/// 名称校验
fn token_ok(s: &str, max: usize) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t.len() < max
        && !t.bytes().any(|b| b < 0x20 || b == 0x7f)
        && !t.contains('#')
        && !t.contains("//")
        && !t.contains(['{', '}', '=', ';', '/', '\\'])
        && !t.chars().any(char::is_whitespace)
}

/// 线程名允许通配符与空格，但禁结构字符
fn thread_ok(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && t.len() < MAX_THREAD_LEN
        && !t.bytes().any(|b| b < 0x20 || b == 0x7f)
        && !t.contains(['{', '}', '#'])
        && !t.contains("//")
}

fn pkg_shape_ok(pkg: &str) -> bool {
    !pkg.contains(['{', '}', '=', ';'])
}

fn rule_api(req: &Request) -> (u16, String) {
    let Some(v) = body_obj(req) else {
        return err_json(400, "请求体不是合法 JSON 对象");
    };
    let (Ok(Some(pkg)), Ok(Some(cpus)), Ok(thread), Ok(app_name)) = (
        field_str(&v, "pkg"),
        field_str(&v, "cpus"),
        field_str(&v, "thread"),
        field_str(&v, "name"),
    ) else {
        return err_json(400, "缺少 pkg/cpus 字段或类型不对");
    };
    let (pkg, cpus) = (pkg.trim(), cpus.trim());
    let thread = thread.map(str::trim).unwrap_or("");
    // 应用名可选：缺省不动旧注释，传空串清除，传值写入行尾 `# 应用名`
    let app_name = app_name.map(str::trim);
    if app_name.is_some_and(|n| {
        n.len() > 64 || n.contains('#') || n.bytes().any(|b| b < 0x20 || b == 0x7f)
    }) {
        return err_json(400, "应用名含有非法字符");
    }
    let Some(cfg) = current_cfg() else {
        return err_json(500, "配置未就绪");
    };
    if !token_ok(pkg, MAX_PKG_LEN) || (!thread.is_empty() && !thread_ok(thread)) {
        return err_json(400, "名称含有非法字符");
    }
    if thread.is_empty() && !pkg_shape_ok(pkg) {
        return err_json(400, "包名含 { 且以 } 结尾时不支持包级规则，可改用线程规则");
    }
    let cpu_part = crate::config::split_mods(cpus).map(|(c, _)| c).unwrap_or("");
    if cpus.is_empty() || cpus.len() >= 96 || !spec_like(cpus)
        || parse_cpu_spec(cpu_part, &cfg.topo).count() == 0
    {
        return err_json(400, "无效的 CPU 规格");
    }

    let file = config_file_for_edit();
    match rule_upsert(&file, pkg, thread, cpus, app_name) {
        RuleEdit::Ok => match config_reload_now() {
            Ok(()) => (200, json!({ "ok": true }).to_string()),
            Err(e) => err_json(500, &format!("规则已写入但{}", e)),
        }
        RuleEdit::Malformed => err_json(409, "配置文件存在未闭合块，请修复后重试"),
        _ => err_json(500, "配置文件写入失败"),
    }
}

fn rule_del_api(req: &Request) -> (u16, String) {
    let Some(v) = body_obj(req) else {
        return err_json(400, "请求体不是合法 JSON 对象");
    };
    let (Ok(Some(pkg)), Ok(thread), Ok(all)) = (
        field_str(&v, "pkg"),
        field_str(&v, "thread"),
        field_bool(&v, "all"),
    ) else {
        return err_json(400, "缺少 pkg 字段或类型不对");
    };
    let pkg = pkg.trim();
    let thread = thread.map(str::trim).unwrap_or("");
    if !token_ok(pkg, MAX_PKG_LEN) || (!thread.is_empty() && !thread_ok(thread)) {
        return err_json(400, "名称含有非法字符");
    }

    let file = config_file_for_edit();
    let result = if all.unwrap_or(false) {
        rule_delete_pkg(&file, pkg)
    } else {
        rule_delete(&file, pkg, thread)
    };
    match result {
        RuleEdit::Ok => match config_reload_now() {
            Ok(()) => (200, json!({ "ok": true }).to_string()),
            Err(e) => err_json(500, &format!("规则已删除但{}", e)),
        }
        RuleEdit::NotFound => err_json(404, "规则不存在"),
        RuleEdit::Conflict => err_json(409, "状态冲突"),
        RuleEdit::Malformed => err_json(409, "配置文件存在未闭合块，请修复后重试"),
        RuleEdit::IoErr => err_json(500, "配置文件写入失败"),
    }
}

fn rule_rename_api(req: &Request) -> (u16, String) {
    let Some(v) = body_obj(req) else {
        return err_json(400, "请求体不是合法 JSON 对象");
    };
    let (Ok(Some(old)), Ok(Some(new))) = (field_str(&v, "old"), field_str(&v, "new")) else {
        return err_json(400, "缺少 old/new 字段或类型不对");
    };
    let (old, new) = (old.trim(), new.trim());
    if !token_ok(old, MAX_PKG_LEN) || !token_ok(new, MAX_PKG_LEN) {
        return err_json(400, "名称含有非法字符");
    }
    if !pkg_shape_ok(new) {
        return err_json(400, "包名含 { 且以 } 结尾时不可作为重命名目标");
    }
    if old == new {
        return (200, json!({ "ok": true }).to_string());
    }

    let file = config_file_for_edit();
    match rule_rename(&file, old, new) {
        RuleEdit::Ok => match config_reload_now() {
            Ok(()) => (200, json!({ "ok": true }).to_string()),
            Err(e) => err_json(500, &format!("规则已重命名但{}", e)),
        }
        RuleEdit::NotFound => err_json(404, "原包名不存在"),
        RuleEdit::Conflict => err_json(409, "目标包名已存在规则"),
        RuleEdit::Malformed => err_json(409, "配置文件存在未闭合块，请修复后重试"),
        RuleEdit::IoErr => err_json(500, "配置文件写入失败"),
    }
}

/// 输入建议
fn suggest_api(req: &Request) -> (u16, String) {
    let Some(v) = body_obj(req) else {
        return err_json(400, "请求体不是合法 JSON 对象");
    };
    let (Ok(q), Ok(pkg)) = (field_str(&v, "q"), field_str(&v, "pkg")) else {
        return err_json(400, "字段类型不对");
    };
    let q = q.map(str::trim).unwrap_or("");
    if q.len() > 64 {
        return err_json(400, "q 过长");
    }
    let list: Vec<String> = match pkg.map(str::trim).filter(|p| !p.is_empty()) {
        None => suggest_pkgs(q).into_iter().map(|(n, _)| n).collect(),
        Some(pkg) => {
            if !token_ok(pkg, MAX_PKG_LEN) {
                return err_json(400, "名称含有非法字符");
            }
            suggest_threads(pkg, q).into_iter().map(|(n, _)| n).collect()
        }
    };
    (200, json!({ "ok": true, "list": list }).to_string())
}

/// 枚举包名
fn installed_pkgs() -> Vec<String> {
    fs::read_dir("/data/data")
        .map(|dirs| {
            dirs.flatten()
                .map(|d| d.file_name().to_string_lossy().into_owned())
                .filter(|n| n.contains('.') && !n.starts_with('.'))
                .collect()
        })
        .unwrap_or_default()
}

fn for_each_pid(mut f: impl FnMut(i32)) {
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            if let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() {
                f(pid);
            }
        }
    }
}

/// 排序键
fn rank_top(counts: BTreeMap<String, usize>, lq: &str) -> Vec<(String, usize)> {
    let mut ranked: Vec<(u8, Reverse<usize>, String)> = counts
        .into_iter()
        .filter_map(|(n, c)| {
            let ln = n.to_ascii_lowercase();
            let r = if ln.starts_with(lq) { 0 } else if ln.contains(lq) { 1 } else { 2 };
            (r < 2).then_some((r, Reverse(c), n))
        })
        .collect();
    ranked.sort_unstable();
    ranked.truncate(20);
    ranked.into_iter().map(|(_, Reverse(c), n)| (n, c)).collect()
}

fn suggest_pkgs(q: &str) -> Vec<(String, usize)> {
    let mut counts: BTreeMap<String, usize> =
        installed_pkgs().into_iter().map(|p| (p, 0)).collect();
    for_each_pid(|pid| {
        if let Some(name) = read_cmdline(pid).filter(|n| n.contains('.')) {
            *counts.entry(name).or_insert(0) += 1;
        }
    });
    rank_top(counts, &q.to_ascii_lowercase())
}

fn thread_comm(pid: i32, tid: i32) -> Option<String> {
    let s = fs::read_to_string(format!("/proc/{}/task/{}/comm", pid, tid)).ok()?;
    let name = s.trim_end_matches(['\0', '\n']).trim();
    (!name.is_empty()).then(|| name.to_string())
}

fn suggest_threads(pkg: &str, q: &str) -> Vec<(String, usize)> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for_each_pid(|pid| {
        if read_cmdline(pid).as_deref() == Some(pkg) {
            for tid in task_tids(pid).unwrap_or_default() {
                if let Some(comm) = thread_comm(pid, tid) {
                    *counts.entry(comm).or_insert(0) += 1;
                }
            }
        }
    });
    rank_top(counts, &q.to_ascii_lowercase())
}

fn config_json() -> String {
    let stats = lock_ignore_poison(&WEB_STATS).clone();
    let cfg = current_cfg();
    json!({
        "mode": MODE_FORCE.load(Ordering::Relaxed),
        "mode_active": if stats.is_some_and(|s| s.ebpf) { "ebpf" } else { "proc" },
        "ebpf_available": ebpf_probe(),
        "interval": CHECK_INTERVAL.load(Ordering::Relaxed).max(1),
        "cpuset_name": base_cpuset_name(),
        "config_file": lock_ignore_poison(&CONFIG_FILE).clone(),
        "cpuset_enabled": cfg.is_some_and(|c| c.topo.cpuset_enabled),
        "cpuset_move_ok": crate::cpuset::cpuset_move_ok(),
        "run_mode": if crate::config::RUN_MODE_ASOUL.load(Ordering::Relaxed) { "asoul" } else { "default" },
    })
    .to_string()
}

fn config_set_api(req: &Request) -> (u16, String) {
    let Some(v) = body_obj(req) else {
        return err_json(400, "请求体不是合法 JSON 对象");
    };
    let (Ok(mode), Ok(run_mode), Ok(interval), Ok(name), Ok(path)) = (
        field_u64(&v, "mode"),
        field_str(&v, "run_mode"),
        field_u64(&v, "interval"),
        field_str(&v, "cpuset_name"),
        field_str(&v, "config_file"),
    ) else {
        return err_json(400, "字段类型不对");
    };
    // 先完整校验全部字段，任一非法不产生副作用
    if run_mode.is_some_and(|m| !matches!(m, "default" | "asoul" | "daily")) {
        return err_json(400, "无效的运行模式");
    }
    if mode.is_some_and(|m| m > 2) {
        return err_json(400, "无效的工作模式");
    }
    if interval.is_some_and(|n| !(1..=3600).contains(&n)) {
        return err_json(400, "间隔需在 1-3600 秒之间");
    }
    if name.is_some_and(|n| !valid_name(n)) {
        return err_json(400, "无效的 cpuset 目录名");
    }
    let resolved_path = match path {
        Some(p) => match resolve_config_path(p) {
            Some(r) => Some(r),
            None => return err_json(400, "配置文件路径必须位于模块根目录 .conf 文件"),
        },
        None => None,
    };
    if let Some(m) = run_mode {
        crate::config::RUN_MODE_ASOUL.store(m != "default", Ordering::Relaxed);
        FORCE_RELOAD.store(true, Ordering::Release);
    }

    if let Some(m) = mode {
        MODE_FORCE.store(m as u8, Ordering::Relaxed);
        // 用户主动切回 eBPF 方向时清除放弃标记允许重试
        if m != 2 {
            EBPF_GAVE_UP.store(false, Ordering::Relaxed);
        }
    }
    if let Some(n) = interval {
        CHECK_INTERVAL.store(n, Ordering::Relaxed);
    }
    if let Some(n) = name {
        if let Some(cfg) = current_cfg()
            && cfg.topo.cpuset_enabled
            && !create_cpuset_dir(&format!("/dev/cpuset/{}", n), &cfg.topo.present_str, &cfg.topo.mems_str)
        {
            return err_json(500, "cpuset 组创建失败，未切换");
        }
        crate::cpuset::set_base_cpuset(n);
        FORCE_RELOAD.store(true, Ordering::Release);
    }
    if let Some(p) = &resolved_path {
        if std::fs::metadata(p).is_err()
            && std::fs::write(p, "# 规则编写与使用说明请参考 http://AppOpt.suto.top\n\n").is_err()
        {
            return err_json(500, "配置文件创建失败，未切换");
        }
        *lock_ignore_poison(&CONFIG_FILE) = p.clone();
        FORCE_RELOAD.store(true, Ordering::Release);
    }

    if settings_save() {
        (200, json!({ "ok": true }).to_string())
    } else {
        err_json(500, "设置已生效但落盘失败，重启后可能恢复")
    }
}

pub const SETTINGS_FILE: &str = "./AppOpt.json";

/// 设置文件实际路径：cwd 正常时恒为 ./AppOpt.json（暂存目录运行
/// 时设置随暂存迁移，不写旧正式目录）；cwd 已删除（暂存目录被
/// 管理器迁移/清理而守护还活着）时改走配置所在模块目录/
/// 固定模块目录下已存在的 AppOpt.json，避免重载把设置读成
/// 默认值、保存写进已删除目录。
pub fn settings_file_path() -> String {
    if std::env::current_dir().is_ok() {
        return SETTINGS_FILE.to_string();
    }
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    let cfg = lock_ignore_poison(&CONFIG_FILE).clone();
    if let Some(parent) = std::path::Path::new(&cfg).parent() {
        // 配置所在目录的正式/暂存对应目录也查（cwd 已删除时
        // 设置文件可能只在对应目录里，限本模块 id）
        if parent.file_name().is_some_and(|n| n == "AppOpt_Jixin") {
            if let Some(cp) = crate::config::counterpart_module_dir(parent) {
                dirs.push(cp);
            }
        }
        dirs.push(parent.to_path_buf());
    }
    dirs.push(std::path::PathBuf::from(crate::config::MODULE_DIR_CANONICAL));
    dirs.push(std::path::PathBuf::from(crate::config::MODULE_DIR_STAGING));
    for d in &dirs {
        let cand = d.join("AppOpt.json");
        if cand.is_file() {
            return cand.to_string_lossy().into_owned();
        }
    }
    for d in &dirs {
        if d.is_dir() {
            return d.join("AppOpt.json").to_string_lossy().into_owned();
        }
    }
    format!("{}/AppOpt.json", crate::config::MODULE_DIR_CANONICAL)
}

static SAVE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone)]
pub struct Settings {
    pub web_enable: bool,
    pub mode: u8,
    pub check_interval: u64,
    pub cpuset_name: String,
    pub config_file: String,
    pub oiface: Option<bool>,
    pub joyose_guard: bool,
    pub irqbalance_guard: bool,
    pub ksud_guard: bool,
    /// "default" | "asoul"（旧值 "daily" 读入时归一为 "asoul"）
    pub run_mode: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            web_enable: false,
            mode: 0,
            check_interval: 2,
            cpuset_name: DEFAULT_CPUSET_NAME.to_string(),
            config_file: "./applist.conf".to_string(),
            oiface: None,
            joyose_guard: false,
            irqbalance_guard: false,
            ksud_guard: false,
            run_mode: "default".to_string(),
        }
    }
}

fn valid_name(s: &str) -> bool {
    valid_cpuset_name(s)
}

/// config_file 校验并规范化（模块目录内），供设置文件加载复用
fn valid_path(s: &str) -> Option<String> {
    resolve_config_path(s)
}

impl Settings {
    fn from_json(v: &Value) -> Self {
        let d = Settings::default();
        Self {
            web_enable: v["web_enable"].as_bool().unwrap_or(d.web_enable),
            mode: v["mode"].as_u64().unwrap_or(d.mode as u64).min(2) as u8,
            check_interval: v["check_interval"]
                .as_u64()
                .unwrap_or(d.check_interval)
                .clamp(1, 3600),
            cpuset_name: v["cpuset_name"]
                .as_str()
                .filter(|s| valid_name(s))
                .unwrap_or(&d.cpuset_name)
                .to_string(),
            config_file: v["config_file"]
                .as_str()
                .and_then(valid_path)
                .unwrap_or_else(|| {
                    // 旧设置指向模块目录外/非法路径时回退默认（规范化后存回）
                    valid_path(&d.config_file).unwrap_or_else(|| d.config_file.clone())
                }),
            oiface: v["oiface"].as_bool(),
            joyose_guard: v["joyose_guard"].as_bool().unwrap_or(false),
            irqbalance_guard: v["irqbalance_guard"].as_bool().unwrap_or(false),
            ksud_guard: v["ksud_guard"].as_bool().unwrap_or(false),
            run_mode: match v["run_mode"].as_str() {
                Some("asoul") | Some("daily") => "asoul".to_string(),
                _ => "default".to_string(),
            },
        }
    }

    fn to_value(&self) -> Value {
        json!({
            "web_enable": self.web_enable,
            "mode": self.mode,
            "check_interval": self.check_interval,
            "cpuset_name": self.cpuset_name,
            "config_file": self.config_file,
            "oiface": self.oiface,
            "joyose_guard": self.joyose_guard,
            "irqbalance_guard": self.irqbalance_guard,
            "ksud_guard": self.ksud_guard,
            "run_mode": self.run_mode,
        })
    }

    fn save(&self, path: &str) -> bool {
        let json = serde_json::to_string_pretty(&self.to_value()).unwrap_or_default();
        let tmp = format!("{}.tmp", path);
        let res = (|| -> std::io::Result<()> {
            let mut f = fs::OpenOptions::new()
                .write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
            f.write_all(format!("{}\n", json).as_bytes())?;
            f.sync_all()?;
            drop(f);
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
            fs::rename(&tmp, path)?;
            if let Some(parent) = std::path::Path::new(path).parent() {
                if let Ok(d) = fs::File::open(parent) {
                    let _ = d.sync_all();
                }
            }
            Ok(())
        })();
        if let Err(e) = res {
            eprintln!("警告: 设置写入 {} 失败: {}", path, e);
            false
        } else {
            true
        }
    }
}

pub fn settings_load(path: &str) -> Settings {
    let resolved;
    let path = if path == SETTINGS_FILE {
        resolved = settings_file_path();
        resolved.as_str()
    } else {
        path
    };
    match fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(v) => Settings::from_json(&v),
            Err(e) => {
                eprintln!("警告: {} 已损坏({})，使用默认设置", path, e);
                Settings::default()
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let d = Settings::default();
            d.save(path);
            println!("设置文件不存在，已写入默认设置: {}", path);
            d
        }
        Err(e) => {
            eprintln!("警告: 读取 {} 失败({})，使用默认设置", path, e);
            Settings::default()
        }
    }
}

pub fn settings_save() -> bool {
    // 快照与落盘同锁，旧快照不覆盖新设置
    let _guard = lock_ignore_poison(&SAVE_LOCK);
    // 先单独取 config_file 并释放锁：临时 guard 若写在结构体
    // 字面量里，生命周期会延长到整句结束，settings_file_path
    // 再锁 CONFIG_FILE 时自死锁（cwd 已删除走候选路径时触发）。
    let config_file = lock_ignore_poison(&CONFIG_FILE).clone();
    let save_path = settings_file_path();
    Settings {
        web_enable: WEB_WANTED.load(Ordering::Relaxed),
        mode: MODE_FORCE.load(Ordering::Relaxed),
        check_interval: CHECK_INTERVAL.load(Ordering::Relaxed).max(1),
        cpuset_name: base_cpuset_name(),
        config_file,
        oiface: match crate::feature::OIFACE_SET.load(Ordering::Relaxed) {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        },
        joyose_guard: crate::feature::JOYOSE_GUARD.load(Ordering::Relaxed),
        irqbalance_guard: crate::feature::IRQ_GUARD.load(Ordering::Relaxed),
        ksud_guard: crate::feature::KSUD_GUARD.load(Ordering::Relaxed),
        run_mode: if crate::config::RUN_MODE_ASOUL.load(Ordering::Relaxed) {
            "asoul".to_string()
        } else {
            "default".to_string()
        },
    }
    .save(&save_path)
}

/// 重读 AppOpt.json 进内存并 apply 开关（导入备份后 /api/reload 调用；
/// 旧版只重载规则，导入的开关不生效还会被下一次落盘覆盖）
pub fn settings_reload_apply() {
    let st = settings_load(SETTINGS_FILE);
    let prev_oiface = crate::feature::OIFACE_SET.load(Ordering::Relaxed);
    let prev_joyose = crate::feature::JOYOSE_GUARD.load(Ordering::Relaxed);
    let prev_irq = crate::feature::IRQ_GUARD.load(Ordering::Relaxed);
    let prev_ksud = crate::feature::KSUD_GUARD.load(Ordering::Relaxed);
    CHECK_INTERVAL.store(st.check_interval, Ordering::Release);
    MODE_FORCE.store(st.mode, Ordering::Release);
    crate::feature::OIFACE_SET.store(
        match st.oiface { Some(true) => 1, Some(false) => 2, None => 0 },
        Ordering::Release,
    );
    crate::feature::JOYOSE_GUARD.store(st.joyose_guard, Ordering::Release);
    crate::feature::IRQ_GUARD.store(st.irqbalance_guard, Ordering::Release);
    crate::feature::KSUD_GUARD.store(st.ksud_guard, Ordering::Release);
    crate::config::RUN_MODE_ASOUL.store(st.run_mode == "asoul", Ordering::Release);
    // 只 apply 与内存不同的项，普通 reload 不误动开关。
    // 意图已先写入内存原子量，feature_set 失败不清除（保留待开机
    // apply 重试），但失败必须落日志，不静默假生效
    thread::spawn(move || {
        let apply = |name: &str, on: bool| {
            if let Err(e) = crate::feature::feature_set(name, on) {
                eprintln!("设置重载 apply: {} 失败（意图保留）: {}", name, e);
            }
        };
        if let Some(on) = st.oiface {
            if prev_oiface != if on { 1 } else { 2 } {
                apply("oiface", on);
            }
        }
        if prev_joyose != st.joyose_guard {
            apply("joyose", st.joyose_guard);
        }
        if prev_irq != st.irqbalance_guard {
            apply("irqbalance", st.irqbalance_guard);
        }
        if st.ksud_guard && !prev_ksud {
            apply("ksud", true);
        }
    });
}
