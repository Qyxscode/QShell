//! MCP（Model Context Protocol）本机接口。
//!
//! 结构分两层：
//! 1. QShell 主进程在启用「MCP 接口」后，监听 127.0.0.1:<port>，对外提供本机 HTTP 接口，
//!    可以列举会话、写入数据、读取输出、执行命令（用哨兵标记判断结束）。
//! 2. `QShell.exe --mcp` 是一个独立的 stdio 桥接进程：Agent 按 MCP 协议通过 stdin/stdout
//!    和它通信，它把工具调用转发给主进程的本机接口。
//!
//! 鉴权：主进程把随机 token 写到 `%APPDATA%/QShell/mcp.json`，桥接进程读同一个文件。
//! 端口也写在这个文件里。

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::generic_terminal::generic_manager::GenericStreamManager;
use crate::ssh::{ActiveSession, ChannelCommand, SshManager};

const MCP_PORT: u16 = 47831;

static SERVER_STARTED: AtomicBool = AtomicBool::new(false);
static ENABLED: AtomicBool = AtomicBool::new(false);
static READ_ONLY: AtomicBool = AtomicBool::new(false);
static LOG_CALLS: AtomicBool = AtomicBool::new(false);

/// 前端分屏状态：布局、当前活动会话、各槽位（p1~p4）对应的会话 id。
/// 前端在切屏 / 切标签 / 开关会话时通过 `set_pane_state` 同步，供 list_sessions 与 p1~p4 别名使用。
#[derive(Default, Clone)]
struct PaneState {
    layout: u8,
    active: String,
    panes: HashMap<String, String>,
}

static PANE_STATE: OnceLock<Mutex<PaneState>> = OnceLock::new();

fn pane_state() -> &'static Mutex<PaneState> {
    PANE_STATE.get_or_init(|| Mutex::new(PaneState::default()))
}

/// 由前端调用：同步当前分屏布局与会话映射。
#[tauri::command(rename_all = "snake_case")]
pub fn set_pane_state(layout: u8, active: String, panes: HashMap<String, String>) {
    let mut state = pane_state().lock();
    *state = PaneState { layout, active, panes };
}

/// 把 `p1`~`p4` 这类分屏槽位别名解析成真实会话 id。
fn resolve_session_id(raw: &str) -> String {
    let key = raw.trim();
    let is_pane_alias = key.len() == 2
        && key.starts_with('p')
        && matches!(key.as_bytes()[1], b'1'..=b'4');
    if !is_pane_alias {
        return raw.to_string();
    }
    let state = pane_state().lock();
    if state.layout <= 1 {
        return if key == "p1" { state.active.clone() } else { raw.to_string() };
    }
    state.panes.get(key).cloned().unwrap_or_else(|| raw.to_string())
}

/// 分屏槽位对应的界面位置描述（与 App.vue 的 paneGridArea 一致）。
fn pane_position(layout: u8, pane: &str) -> Option<&'static str> {
    match (layout, pane) {
        (1, "p1") => Some("全屏"),
        (2, "p1") => Some("左"),
        (2, "p2") => Some("右"),
        (3, "p1") => Some("左"),
        (3, "p2") => Some("右上"),
        (3, "p3") => Some("右下"),
        (4, "p1") => Some("左上"),
        (4, "p2") => Some("右上"),
        (4, "p3") => Some("左下"),
        (4, "p4") => Some("右下"),
        _ => None,
    }
}

/// 某会话当前所在的屏位：单屏布局下只有活动会话算“可见”（其余会话在后台标签里，返回 None）。
fn pane_of_session(sid: &str, state: &PaneState) -> Option<String> {
    if state.layout <= 1 {
        return if state.active == sid { Some("p1".to_string()) } else { None };
    }
    state.panes.iter().find(|(_, v)| v.as_str() == sid).map(|(k, _)| k.clone())
}

/// 每个会话保留的输出环形缓冲。
struct OutBuf {
    chunks: VecDeque<(u64, String)>,
    next_seq: u64,
    bytes: usize,
}

const MAX_BUF_BYTES: usize = 256 * 1024;

static OUTPUT_BUFFERS: OnceLock<Mutex<HashMap<String, OutBuf>>> = OnceLock::new();

fn buffers() -> &'static Mutex<HashMap<String, OutBuf>> {
    OUTPUT_BUFFERS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 会话 IO 线程收到输出时调用：把文本塞进该会话的环形缓冲。
pub fn push_output(session_id: &str, text: &str) {
    if text.is_empty() {
        return;
    }
    let mut map = buffers().lock();
    let buf = map.entry(session_id.to_string()).or_insert_with(|| OutBuf {
        chunks: VecDeque::new(),
        next_seq: 1,
        bytes: 0,
    });
    let seq = buf.next_seq;
    buf.next_seq += 1;
    buf.bytes += text.len();
    buf.chunks.push_back((seq, text.to_string()));
    while buf.bytes > MAX_BUF_BYTES && buf.chunks.len() > 1 {
        if let Some((_, old)) = buf.chunks.pop_front() {
            buf.bytes = buf.bytes.saturating_sub(old.len());
        }
    }
}

pub fn clear_output(session_id: &str) {
    buffers().lock().remove(session_id);
}

/// 取某个会话 seq > after 的输出。返回 (text, 当前最大 seq)。
fn read_output(session_id: &str, after_seq: u64) -> (String, u64) {
    let map = buffers().lock();
    if let Some(buf) = map.get(session_id) {
        let mut text = String::new();
        for (seq, chunk) in buf.chunks.iter() {
            if *seq > after_seq {
                text.push_str(chunk);
            }
        }
        (text, buf.next_seq.saturating_sub(1))
    } else {
        (String::new(), after_seq)
    }
}

fn current_seq(session_id: &str) -> u64 {
    buffers()
        .lock()
        .get(session_id)
        .map(|b| b.next_seq.saturating_sub(1))
        .unwrap_or(0)
}

/// 去 ANSI 转义序列和回车，便于 Agent 阅读。
fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    while let Some(&n) = chars.peek() {
                        chars.next();
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(n) = chars.next() {
                        if n == '\x07' {
                            break;
                        }
                        if n == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {
                    chars.next();
                }
            }
            continue;
        }
        if c == '\r' {
            continue;
        }
        out.push(c);
    }
    out
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct McpFile {
    token: String,
    port: u16,
}

fn mcp_file_path() -> std::path::PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("QShell").join("mcp.json")
}

fn ensure_mcp_file() -> Result<McpFile, String> {
    let path = mcp_file_path();
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(f) = serde_json::from_str::<McpFile>(&raw) {
            if !f.token.is_empty() {
                return Ok(f);
            }
        }
    }
    // 生成新 token：24 字节随机数转 hex
    let mut bytes = [0u8; 24];
    for b in bytes.iter_mut() {
        *b = rand::random::<u8>();
    }
    let token: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
    let file = McpFile { token, port: MCP_PORT };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("写入 mcp.json 失败: {e}"))?;
    Ok(file)
}

fn read_mcp_file() -> Option<McpFile> {
    let path = mcp_file_path();
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<McpFile>(&s).ok())
}

fn log_call(enabled: bool, line: &str) {
    if !enabled {
        return;
    }
    let base = std::env::var_os("APPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("QShell");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("mcp.log"))
    {
        let _ = writeln!(f, "{} {line}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
    }
}

/// 由前端调用：更新 MCP 开关与调试选项，并在首次启用时启动本机服务。
#[tauri::command(rename_all = "snake_case")]
pub fn configure_mcp(
    app: tauri::AppHandle,
    ssh_state: tauri::State<'_, SshManager>,
    generic_state: tauri::State<'_, GenericStreamManager>,
    enabled: bool,
    read_only: bool,
    log_calls: bool,
) -> Result<(), String> {
    let _ = ensure_mcp_file()?;
    ENABLED.store(enabled, Ordering::SeqCst);
    READ_ONLY.store(read_only, Ordering::SeqCst);
    LOG_CALLS.store(log_calls, Ordering::SeqCst);

    if enabled && !SERVER_STARTED.swap(true, Ordering::SeqCst) {
        let ssh_sessions = ssh_state.sessions.clone();
        let generic_sessions = generic_state.sessions.clone();
        let _ = app;
        std::thread::spawn(move || {
            if let Err(e) = serve_http(ssh_sessions, generic_sessions) {
                log_call(true, &format!("MCP 服务启动失败: {e}"));
                SERVER_STARTED.store(false, Ordering::SeqCst);
            }
        });
    }
    Ok(())
}

fn serve_http(
    ssh_sessions: Arc<parking_lot::Mutex<HashMap<String, ActiveSession>>>,
    generic_sessions: Arc<parking_lot::Mutex<HashMap<String, Arc<crate::generic_terminal::generic_session::GenericSession>>>>,
) -> Result<(), String> {
    let file = ensure_mcp_file()?;
    let listener = TcpListener::bind(("127.0.0.1", file.port))
        .map_err(|e| format!("绑定 127.0.0.1:{} 失败: {e}", file.port))?;
    for conn in listener.incoming() {
        let Ok(stream) = conn else { continue };
        let token = file.token.clone();
        let ssh = ssh_sessions.clone();
        let generic = generic_sessions.clone();
        std::thread::spawn(move || {
            let _ = handle_conn(stream, &token, &ssh, &generic);
        });
    }
    Ok(())
}

struct HttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn read_http_request(stream: &mut TcpStream) -> Option<HttpRequest> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end;
    loop {
        match stream.read(&mut buf) {
            Ok(0) => return None,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = find_subslice(&raw, b"\r\n\r\n") {
                    header_end = pos;
                    break;
                }
                if raw.len() > 64 * 1024 {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
    let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let (path, query_str) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target, String::new()),
    };
    let mut query = HashMap::new();
    for pair in query_str.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            query.insert(k.to_string(), v.to_string());
        }
    }
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = raw[header_end + 4..].to_vec();
    while body.len() < content_len {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&buf[..n]),
            Err(_) => break,
        }
    }
    body.truncate(content_len);
    Some(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn send_json(stream: &mut TcpStream, status: u16, value: &Value) {
    let body = value.to_string();
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        503 => "Service Unavailable",
        _ => "OK",
    };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn handle_conn(
    mut stream: TcpStream,
    token: &str,
    ssh_sessions: &Arc<parking_lot::Mutex<HashMap<String, ActiveSession>>>,
    generic_sessions: &Arc<parking_lot::Mutex<HashMap<String, Arc<crate::generic_terminal::generic_session::GenericSession>>>>,
) -> Result<(), String> {
    let req = match read_http_request(&mut stream) {
        Some(r) => r,
        None => return Ok(()),
    };
    if !ENABLED.load(Ordering::SeqCst) {
        send_json(&mut stream, 503, &json!({"ok": false, "error": "MCP 接口未启用"}));
        return Ok(());
    }
    let auth_ok = req
        .headers
        .get("authorization")
        .map(|v| v == &format!("Bearer {token}"))
        .unwrap_or(false);
    if !auth_ok {
        send_json(&mut stream, 401, &json!({"ok": false, "error": "未授权"}));
        return Ok(());
    }
    let log_on = LOG_CALLS.load(Ordering::SeqCst);
    log_call(log_on, &format!("{} {}", req.method, req.path));
    let read_only = READ_ONLY.load(Ordering::SeqCst);

    let segments: Vec<String> = req
        .path
        .trim_matches('/')
        .split('/')
        .map(|s| s.to_string())
        .collect();
    // 支持用 p1~p4 分屏槽位别名代替会话 id
    let mut resolved = segments.clone();
    if resolved.len() >= 2 && resolved[0] == "sessions" {
        resolved[1] = resolve_session_id(&resolved[1]);
    }
    let segs: Vec<&str> = resolved.iter().map(|s| s.as_str()).collect();
    let result: Result<Value, (u16, String)> = match (req.method.as_str(), segs.as_slice()) {
        ("GET", ["sessions"]) => Ok(list_sessions(ssh_sessions, generic_sessions)),
        ("POST", ["sessions", sid, "write"]) => {
            if read_only {
                Err((403, "只读模式已开启".to_string()))
            } else {
                let body: Value = match serde_json::from_slice(&req.body) {
                    Ok(v) => v,
                    Err(_) => {
                        send_json(&mut stream, 400, &json!({"ok": false, "error": "请求体不是合法 JSON"}));
                        return Ok(());
                    }
                };
                let data = match body.get("data").and_then(|v| v.as_str()) {
                    Some(v) => v,
                    None => {
                        send_json(&mut stream, 400, &json!({"ok": false, "error": "缺少 data"}));
                        return Ok(());
                    }
                };
                write_session(ssh_sessions, generic_sessions, sid, data)
                    .map(|_| json!({"ok": true}))
                    .map_err(|e| (400, e))
            }
        }
        ("GET", ["sessions", sid, "output"]) => {
            let after = req
                .query
                .get("after")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            let (text, next) = read_output(sid, after);
            Ok(json!({"ok": true, "output": text, "next_seq": next}))
        }
        ("POST", ["sessions", sid, "exec"]) => {
            if read_only {
                Err((403, "只读模式已开启".to_string()))
            } else {
                let body: Value = match serde_json::from_slice(&req.body) {
                    Ok(v) => v,
                    Err(_) => {
                        send_json(&mut stream, 400, &json!({"ok": false, "error": "请求体不是合法 JSON"}));
                        return Ok(());
                    }
                };
                let command = match body.get("command").and_then(|v| v.as_str()) {
                    Some(v) => v,
                    None => {
                        send_json(&mut stream, 400, &json!({"ok": false, "error": "缺少 command"}));
                        return Ok(());
                    }
                };
                let timeout_ms = body
                    .get("timeout_ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(30_000)
                    .clamp(1_000, 600_000);
                exec_session(ssh_sessions, sid, command, timeout_ms)
                    .map_err(|e| (400, e))
            }
        }
        _ => Err((404, "未找到接口".to_string())),
    };

    match result {
        Ok(v) => send_json(&mut stream, 200, &v),
        Err((status, msg)) => send_json(&mut stream, status, &json!({"ok": false, "error": msg})),
    }
    Ok(())
}

fn list_sessions(
    ssh_sessions: &Arc<parking_lot::Mutex<HashMap<String, ActiveSession>>>,
    generic_sessions: &Arc<parking_lot::Mutex<HashMap<String, Arc<crate::generic_terminal::generic_session::GenericSession>>>>,
) -> Value {
    let state = pane_state().lock();
    let mut list = Vec::new();
    let push = |list: &mut Vec<Value>, id: &str, kind: &str, extra: Value| {
        let pane = pane_of_session(id, &state);
        let pos = pane.as_deref().and_then(|p| pane_position(state.layout, p));
        let mut obj = json!({"id": id, "kind": kind});
        if let Value::Object(fields) = extra {
            for (k, v) in fields {
                obj[k] = v;
            }
        }
        if let Some(p) = &pane {
            if let Value::Object(fields) = &mut obj {
                fields.insert("pane".into(), json!(p));
                fields.insert("pane_position".into(), json!(pos.unwrap_or("")));
            }
        }
        list.push(obj);
    };
    {
        let map = ssh_sessions.lock();
        for (id, act) in map.iter() {
            push(
                &mut list,
                id,
                "ssh",
                json!({
                    "host": act.params.host,
                    "port": act.params.port,
                    "username": act.params.username,
                }),
            );
        }
    }
    {
        let map = generic_sessions.lock();
        for (id, sess) in map.iter() {
            let kind = match sess.protocol {
                crate::generic_terminal::generic_session::ProtocolType::Telnet => "telnet",
                crate::generic_terminal::generic_session::ProtocolType::Serial => "serial",
                crate::generic_terminal::generic_session::ProtocolType::Local => "local",
                crate::generic_terminal::generic_session::ProtocolType::Raw => "raw",
                crate::generic_terminal::generic_session::ProtocolType::Rlogin => "rlogin",
            };
            push(&mut list, id, kind, json!({}));
        }
    }
    let layout = state.layout;
    let active = if state.active.is_empty() { Value::Null } else { json!(state.active) };
    drop(state);
    json!({"ok": true, "layout": layout, "active_session": active, "sessions": list})
}

fn write_session(
    ssh_sessions: &Arc<parking_lot::Mutex<HashMap<String, ActiveSession>>>,
    generic_sessions: &Arc<parking_lot::Mutex<HashMap<String, Arc<crate::generic_terminal::generic_session::GenericSession>>>>,
    sid: &str,
    data: &str,
) -> Result<(), String> {
    let tx = {
        let map = ssh_sessions.lock();
        map.get(sid).map(|a| a.tx.clone())
    };
    if let Some(tx) = tx {
        return tx
            .send(ChannelCommand::Write(data.as_bytes().to_vec()))
            .map_err(|_| "会话已关闭，无法写入".to_string());
    }
    let sess = {
        let map = generic_sessions.lock();
        map.get(sid).cloned()
    };
    if let Some(sess) = sess {
        let mut w = sess.writer.lock();
        w.write_all(data.as_bytes())
            .map_err(|e| format!("写入失败: {e}"))?;
        w.flush().map_err(|e| format!("刷新失败: {e}"))?;
        return Ok(());
    }
    Err("会话不存在".to_string())
}

fn exec_session(
    ssh_sessions: &Arc<parking_lot::Mutex<HashMap<String, ActiveSession>>>,
    sid: &str,
    command: &str,
    timeout_ms: u64,
) -> Result<Value, String> {
    let tx = {
        let map = ssh_sessions.lock();
        map.get(sid).map(|a| a.tx.clone())
    };
    let tx = tx.ok_or_else(|| "会话不存在或不支持执行（仅 SSH 会话支持）".to_string())?;

    // 结束标记：屏幕上显示一行可读的灰字「[QShell MCP] 完成 · 退出码 0 · #xxxx」，
    // 末尾的短随机串只用来确认这一行确实来自本次执行（命令回显里是字面量 %s，不会误匹配）。
    let mut rnd_bytes = [0u8; 4];
    for b in rnd_bytes.iter_mut() {
        *b = rand::random::<u8>();
    }
    let rnd: String = rnd_bytes.iter().map(|b| format!("{:02x}", b)).collect();
    let tag = format!("#{rnd}");
    let wrapped = format!(
        "{command}; printf '\\n\\033[90m[QShell MCP] 完成 · 退出码 %s · {tag}\\033[0m\\n' $?\r"
    );
    let start_seq = current_seq(sid);
    tx.send(ChannelCommand::Write(wrapped.into_bytes()))
        .map_err(|_| "会话已关闭，无法写入".to_string())?;

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let re = regex::Regex::new(&format!(
        r"\[QShell MCP\] 完成 · 退出码 ([0-9]+) · {}",
        regex::escape(&tag)
    ))
    .map_err(|e| format!("构造匹配失败: {e}"))?;
    let mut acc = String::new();
    let mut after = start_seq;
    loop {
        let (chunk, next) = read_output_after(sid, after);
        if !chunk.is_empty() {
            acc.push_str(&chunk);
            after = next;
            if let Some(m) = re.captures(&acc) {
                let exit_code: i64 = m
                    .get(1)
                    .and_then(|x| x.as_str().parse().ok())
                    .unwrap_or(-1);
                let before = &acc[..m.get(0).unwrap().start()];
                return Ok(json!({
                    "ok": true,
                    "output": strip_ansi(before),
                    "exit_code": exit_code,
                    "timed_out": false,
                }));
            }
        }
        if Instant::now() >= deadline {
            return Ok(json!({
                "ok": true,
                "output": strip_ansi(&acc),
                "exit_code": Value::Null,
                "timed_out": true,
            }));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// 取 seq >= after 的新内容。read_output 用的是 > after，这里按需用 > (after-1)。
fn read_output_after(session_id: &str, after_seq: u64) -> (String, u64) {
    read_output(session_id, after_seq)
}

fn parse_exec_timeout(_v: &Value) -> u64 {
    30_000
}

static BRIDGE_JSONRPC_TIMEOUT: Duration = Duration::from_secs(120);

/// `QShell.exe --mcp` 入口：MCP over stdio 桥接进程。
pub fn run_stdio_bridge() -> Result<(), String> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let reader = BufReader::new(stdin.lock());
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        if id.is_none() {
            // 通知（如 notifications/initialized）不回复
            continue;
        }
        let id = id.unwrap();
        let response = match method {
            "initialize" => Ok(json!({
                "protocolVersion": params.get("protocolVersion").and_then(|v| v.as_str()).unwrap_or("2024-11-05"),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "qshell", "version": env!("CARGO_PKG_VERSION") }
            })),
            "tools/list" => Ok(json!({ "tools": tool_definitions() })),
            "tools/call" => call_tool(&params),
            "ping" => Ok(json!({})),
            _ => Err(format!("未知方法: {method}")),
        };
        match response {
            Ok(result) => {
                let out = json!({"jsonrpc": "2.0", "id": id, "result": result});
                let _ = writeln!(stdout, "{}", out);
                let _ = stdout.flush();
            }
            Err(e) => {
                let out = json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": e}});
                let _ = writeln!(stdout, "{}", out);
                let _ = stdout.flush();
            }
        }
    }
    Ok(())
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "list_sessions",
            "description": "列出 QShell 当前打开的终端会话，以及分屏布局、活动会话、每个会话所在屏位（pane/pane_position）",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "exec",
            "description": "在指定 SSH 会话里执行一条命令并等待结束，返回输出与退出码。session_id 可用会话 id 或分屏槽位 p1~p4",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {"type": "string", "description": "会话 id，或分屏槽位 p1~p4"},
                    "command": {"type": "string", "description": "要执行的命令"},
                    "timeout_ms": {"type": "number", "description": "等待超时（毫秒），默认 30000"}
                },
                "required": ["session_id", "command"]
            }
        },
        {
            "name": "write",
            "description": "向指定会话写入原始输入（不含自动换行）。session_id 可用会话 id 或分屏槽位 p1~p4",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {"type": "string"},
                    "data": {"type": "string"}
                },
                "required": ["session_id", "data"]
            }
        },
        {
            "name": "read_output",
            "description": "读取指定会话最近输出（可用 after_seq 做增量）。session_id 可用会话 id 或分屏槽位 p1~p4",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {"type": "string"},
                    "after_seq": {"type": "number"}
                },
                "required": ["session_id"]
            }
        }
    ])
}

fn call_tool(params: &Value) -> Result<Value, String> {
    let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(json!({}));
    let cfg = read_mcp_file().ok_or_else(|| "MCP 配置不存在，请在 QShell 设置中开启 MCP 接口".to_string())?;
    let base = format!("http://127.0.0.1:{}/", cfg.port);
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(120_000))
        .build()
        .map_err(|e| e.to_string())?;

    let result: Result<Value, String> = match name {
        "list_sessions" => {
            let resp = client
                .get(format!("{base}sessions"))
                .bearer_auth(&cfg.token)
                .send()
                .map_err(|e| format!("连接 QShell MCP 接口失败: {e}"))?;
            resp.json::<Value>().map_err(|e| e.to_string())
        }
        "exec" => {
            let sid = args.get("session_id").and_then(|v| v.as_str()).unwrap_or("");
            let command = args.get("command").and_then(|v| v.as_str()).unwrap_or("");
            let timeout_ms = args.get("timeout_ms").and_then(|v| v.as_u64()).unwrap_or(30_000);
            let resp = client
                .post(format!("{base}sessions/{sid}/exec"))
                .bearer_auth(&cfg.token)
                .json(&json!({"command": command, "timeout_ms": timeout_ms}))
                .send()
                .map_err(|e| format!("连接 QShell MCP 接口失败: {e}"))?;
            resp.json::<Value>().map_err(|e| e.to_string())
        }
        "write" => {
            let sid = args.get("session_id").and_then(|v| v.as_str()).unwrap_or("");
            let data = args.get("data").and_then(|v| v.as_str()).unwrap_or("");
            let resp = client
                .post(format!("{base}sessions/{sid}/write"))
                .bearer_auth(&cfg.token)
                .json(&json!({"data": data}))
                .send()
                .map_err(|e| format!("连接 QShell MCP 接口失败: {e}"))?;
            resp.json::<Value>().map_err(|e| e.to_string())
        }
        "read_output" => {
            let sid = args.get("session_id").and_then(|v| v.as_str()).unwrap_or("");
            let after = args.get("after_seq").and_then(|v| v.as_u64()).unwrap_or(0);
            let resp = client
                .get(format!("{base}sessions/{sid}/output?after={after}"))
                .bearer_auth(&cfg.token)
                .send()
                .map_err(|e| format!("连接 QShell MCP 接口失败: {e}"))?;
            resp.json::<Value>().map_err(|e| e.to_string())
        }
        other => Err(format!("未知工具: {other}")),
    };

    match result {
        Ok(v) => {
            let text = serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string());
            let is_error = v.get("ok").and_then(|x| x.as_bool()) == Some(false);
            Ok(json!({
                "content": [{"type": "text", "text": text}],
                "isError": is_error
            }))
        }
        Err(e) => Ok(json!({
            "content": [{"type": "text", "text": e}],
            "isError": true
        })),
    }
}

const _: () = {
    // 让未使用的常量在编译期被引用，避免告警
    let _ = BRIDGE_JSONRPC_TIMEOUT;
    let _ = parse_exec_timeout;
};
