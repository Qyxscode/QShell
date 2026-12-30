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

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tauri::Emitter;

use crate::generic_terminal::generic_manager::GenericStreamManager;
use crate::ssh::{ActiveSession, ChannelCommand, SshManager};

const MCP_PORT: u16 = 47831;

/// 通过 MCP initialize 的 instructions 字段自动下发给 Agent 的用法要点。
/// MCP 客户端（Claude Desktop / Codex / Cursor 等）会在建立会话时把它注入 Agent 上下文，
/// 因此 Agent 不需要额外读取说明文件也能按正确方式调用。
const AGENT_INSTRUCTIONS: &str = "QShell MCP 用法要点：\
1) 先调 list_sessions 看已打开的会话与分屏（pane/pane_position），调 list_hosts 看已保存主机（返回 uid，不返回密码）。\
2) 工具有 9 个：list_sessions、list_hosts、open_session、close_session、exec、write、read_output、update_host、delete_host；不要尝试其它操作名。\
3) exec 只支持 SSH 会话，session_id 可以传真实 id 或分屏槽位 p1~p4；分屏位置：1屏=p1全屏，2屏=左p1右p2，3屏=左p1、右上p2、右下p3，4屏=左上p1、右上p2、左下p3、右下p4。\
4) open_session：传 host_uid 连接已保存主机；或传 host + username（可选 port/password/key_path/passphrase/name/group/save）自动创建并连接。inline SSH 信息默认 save=true 会写入主机列表（默认分组“未分组”），save=false 只临时连接；pane 可指定空闲分屏槽位。仅支持 SSH 主机。\
5) update_host：按 host_uid 修改已保存主机（IP/端口/用户名/密码/名称/分组等，只改传入字段）；改完已有会话不会自动重连，要 close_session 再 open_session(host_uid)。delete_host 按 host_uid 删除主机，不影响已打开的会话。\
6) close_session 后会话 id 失效；用完自己打开的测试会话要关闭；session_id 支持 id 或 p1~p4。\
7) exec 命令在用户当前交互式终端里执行，回显会出现在 output 中；末尾的灰字“[QShell MCP] 完成 · 退出码 N · #tag”是框架加的结束标记，不属于输出，不要解析它。timeout_ms 默认 30000；超时只停止等待，远端命令可能继续运行。\
8) exec 执行期间 QShell 会让该会话对用户输入临时只读，右上角显示“Agent 操作中 · 输入临时锁定”；write 后约 1.5 秒解除，不需要你额外处理。不要依赖或改动终端的只读开关。\
9) 只读模式（MCP 设置）下 exec/write/open_session/close_session/update_host/delete_host 会返回 403；list_sessions/list_hosts/read_output 仍可用。\
10) write 和 read_output 支持所有会话（SSH/telnet/serial/local）；exec 对 non-SSH 会报错，请改用 write + read_output。\
11) 控制类操作尽量用单行、非交互命令；如果用户正在终端里使用 vim/top 或正在输入密码提示，结果可能不可靠，应提醒用户。\
12) 主机信息改动（update_host/delete_host）后 QShell 界面主机列表会自动刷新；一个地址可能有多条不同 uid 的记录，操作前确认 uid 对应哪一条。\
13) 由 open_session 打开的会话如果连接失败或异常断开，QShell 会自动清理该标签，不会留下死标签；需要重试时重新 list_sessions 后 open_session 即可。用户自己手动打开的会话断开后仍保留，可手动回车重连。\
完整说明见 QShell 项目的 MCP-使用说明.md（可选）。";

static SERVER_STARTED: AtomicBool = AtomicBool::new(false);
static ENABLED: AtomicBool = AtomicBool::new(false);
static READ_ONLY: AtomicBool = AtomicBool::new(false);
static LOG_CALLS: AtomicBool = AtomicBool::new(false);

/// 前端 AppHandle：MCP 收到「新建/关闭会话」请求时，通过它向前端派发事件，
/// 让会话真正出现在 QShell 的标签/分屏里（不是后台偷偷建一条连接）。
static APP_HANDLE: OnceLock<tauri::AppHandle> = OnceLock::new();

/// 前端执行 openSession 后的回执：按 request_id 等待对应结果。
struct OpenOutcome {
    session_id: String,
    error: Option<String>,
}

static OPEN_RESULTS: OnceLock<Mutex<HashMap<String, OpenOutcome>>> = OnceLock::new();

fn open_results() -> &'static Mutex<HashMap<String, OpenOutcome>> {
    OPEN_RESULTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 由前端调用：报告一次 MCP 触发的建连结果。
#[tauri::command]
pub fn mcp_report_open_result(request_id: String, session_id: String, error: Option<String>) {
    open_results().lock().insert(request_id, OpenOutcome { session_id, error });
}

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

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    for b in buf.iter_mut() {
        *b = rand::random::<u8>();
    }
    buf.iter().map(|b| format!("{:02x}", b)).collect()
}

fn gen_request_id() -> String {
    format!("req-{}", random_hex(8))
}

fn gen_host_uid() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("mcp-{ms:x}-{}", random_hex(4))
}

/// 向前端派发事件（Tauri event）。没有前端句柄时返回错误。
fn emit_to_frontend(event: &str, payload: Value) -> Result<(), String> {
    let app = APP_HANDLE
        .get()
        .ok_or_else(|| "QShell 前端尚未就绪，请稍后重试".to_string())?;
    app.emit(event, payload)
        .map_err(|e| format!("通知前端失败: {e}"))
}

/// 通知前端：Agent 正在向该会话写入原始输入（短时锁定，ttl 后自动解除）。
fn agent_write_activity(sid: &str) {
    let op_id = format!("write-{}", random_hex(4));
    let _ = emit_to_frontend(
        "mcp-session-activity",
        json!({"session_id": sid, "op_id": op_id, "active": true, "ttl_ms": 1500}),
    );
}

/// exec 期间保持前端该会话的“Agent 操作中 · 输入临时锁定”状态，Drop 时解除。
struct AgentBusyGuard {
    sid: String,
    op_id: String,
}

impl AgentBusyGuard {
    fn begin(sid: &str) -> Self {
        let op_id = format!("exec-{}", random_hex(4));
        let _ = emit_to_frontend(
            "mcp-session-activity",
            json!({"session_id": sid, "op_id": op_id, "active": true}),
        );
        Self { sid: sid.to_string(), op_id }
    }
}

impl Drop for AgentBusyGuard {
    fn drop(&mut self) {
        let _ = emit_to_frontend(
            "mcp-session-activity",
            json!({"session_id": self.sid, "op_id": self.op_id, "active": false}),
        );
    }
}

fn config_err(e: String) -> String {
    if e.contains("CONFIG_LOCKED") {
        "配置已加密且尚未解锁，请先在 QShell 中解锁配置".to_string()
    } else if e.contains("CONFIG_CORRUPT") {
        "配置文件已损坏，已暂停写入以保护原有数据".to_string()
    } else {
        e
    }
}

fn load_hosts_config_for_mcp() -> Result<crate::config::AppConfig, String> {
    crate::config::load_hosts_config().map_err(config_err)
}

fn pick_str<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(|x| x.as_str()) {
            let s = s.trim();
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

fn opt_str(v: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(|x| x.as_str()) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn host_public_summary(h: &crate::config::HostItem, group: &str) -> Value {
    let protocol = h.protocol.clone().unwrap_or_else(|| "ssh".to_string());
    json!({
        "uid": h.uid,
        "name": h.name,
        "group": group,
        "protocol": protocol,
        "host": h.host,
        "alt_hosts": h.alt_hosts,
        "port": h.port,
        "username": h.user,
        "has_password": h.pwd.as_deref().map(|p| !p.is_empty()).unwrap_or(false),
        "has_key": h.key_path.as_deref().map(|p| !p.trim().is_empty()).unwrap_or(false),
        "use_agent": h.use_agent.unwrap_or(false),
        "proxy_host": h.proxy_host,
        "proxy_port": h.proxy_port,
        "proxy_user": h.proxy_user,
    })
}

/// 列出已保存主机：设备列表的分组 + 主机管理里的卡片，按 uid 去重，不返回密码等敏感字段。
fn list_hosts_json() -> Result<Value, String> {
    let cfg = load_hosts_config_for_mcp()?;
    let mut hosts = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for g in &cfg.devices {
        for h in &g.hosts {
            let key = h
                .uid
                .clone()
                .unwrap_or_else(|| format!("{}|{}|{}", h.host, h.port, h.user));
            if !seen.insert(key) {
                continue;
            }
            hosts.push(host_public_summary(h, &g.group));
        }
    }
    for h in &cfg.managed_hosts {
        let key = h
            .uid
            .clone()
            .unwrap_or_else(|| format!("{}|{}|{}", h.host, h.port, h.user));
        if !seen.insert(key) {
            continue;
        }
        hosts.push(host_public_summary(h, "主机管理"));
    }
    Ok(json!({"ok": true, "hosts": hosts}))
}

fn find_saved_host(cfg: &crate::config::AppConfig, uid: &str) -> Option<crate::config::HostItem> {
    for g in &cfg.devices {
        if let Some(h) = g.hosts.iter().find(|h| h.uid.as_deref() == Some(uid)) {
            return Some(h.clone());
        }
    }
    cfg.managed_hosts
        .iter()
        .find(|h| h.uid.as_deref() == Some(uid))
        .cloned()
}

fn build_inline_host(body: &Value) -> Result<crate::config::HostItem, String> {
    let host = pick_str(body, &["host"]).ok_or_else(|| "缺少 host（主机地址）".to_string())?;
    let user = pick_str(body, &["username", "user"])
        .ok_or_else(|| "缺少 username（登录用户名）".to_string())?;
    let port_u64 = body.get("port").and_then(|x| x.as_u64()).unwrap_or(22);
    if port_u64 == 0 || port_u64 > 65535 {
        return Err("port 必须在 1~65535 之间".to_string());
    }
    let name = pick_str(body, &["name"]).unwrap_or(host);
    let mut obj = json!({
        "uid": gen_host_uid(),
        "name": name,
        "protocol": "ssh",
        "host": host,
        "port": port_u64,
        "user": user,
    });
    if let Some(p) = opt_str(body, &["password", "pwd"]) {
        obj["pwd"] = json!(p);
    }
    if let Some(p) = opt_str(body, &["key_path", "private_key"]) {
        obj["key_path"] = json!(p);
    }
    if let Some(p) = opt_str(body, &["passphrase"]) {
        obj["passphrase"] = json!(p);
    }
    if let Some(p) = opt_str(body, &["term_type"]) {
        obj["term_type"] = json!(p);
    }
    if let Some(p) = opt_str(body, &["file_protocol"]) {
        obj["file_protocol"] = json!(p);
    }
    if let Some(arr) = body.get("alt_hosts").and_then(|x| x.as_array()) {
        let list: Vec<Value> = arr
            .iter()
            .filter_map(|x| x.as_str().map(|s| json!(s.trim())))
            .filter(|v| v.as_str().map(|s| !s.is_empty()).unwrap_or(false))
            .collect();
        if !list.is_empty() {
            obj["alt_hosts"] = Value::Array(list);
        }
    }
    if let Some(b) = body.get("use_agent").and_then(|x| x.as_bool()) {
        obj["use_agent"] = json!(b);
    }
    if let Some(p) = opt_str(body, &["proxy_host"]) {
        obj["proxy_host"] = json!(p);
    }
    if let Some(p) = body.get("proxy_port").and_then(|x| x.as_u64()) {
        if p > 0 && p <= 65535 {
            obj["proxy_port"] = json!(p as u16);
        }
    }
    if let Some(p) = opt_str(body, &["proxy_user"]) {
        obj["proxy_user"] = json!(p);
    }
    if let Some(p) = opt_str(body, &["proxy_pwd", "proxy_password"]) {
        obj["proxy_pwd"] = json!(p);
    }
    if let Some(p) = opt_str(body, &["proxy_key"]) {
        obj["proxy_key"] = json!(p);
    }
    if let Some(p) = opt_str(body, &["proxy_passphrase"]) {
        obj["proxy_passphrase"] = json!(p);
    }
    serde_json::from_value::<crate::config::HostItem>(obj)
        .map_err(|e| format!("构造主机配置失败: {e}"))
}

fn append_host_to_config(host: &crate::config::HostItem, group: &str) -> Result<(), String> {
    let mut cfg = load_hosts_config_for_mcp()?;
    let group = if group.trim().is_empty() { "未分组" } else { group.trim() };
    if let Some(g) = cfg.devices.iter_mut().find(|g| g.group == group) {
        g.hosts.push(host.clone());
    } else {
        cfg.devices.push(crate::config::DeviceGroup {
            group: group.to_string(),
            is_standalone_host: None,
            hosts: vec![host.clone()],
        });
    }
    crate::config::save_hosts_config(cfg).map_err(config_err)
}

fn take_host_by_uid(
    cfg: &mut crate::config::AppConfig,
    uid: &str,
) -> Option<(crate::config::HostItem, Option<String>)> {
    for g in cfg.devices.iter_mut() {
        if let Some(pos) = g.hosts.iter().position(|h| h.uid.as_deref() == Some(uid)) {
            let host = g.hosts.remove(pos);
            return Some((host, Some(g.group.clone())));
        }
    }
    if let Some(pos) = cfg.managed_hosts.iter().position(|h| h.uid.as_deref() == Some(uid)) {
        let host = cfg.managed_hosts.remove(pos);
        return Some((host, None));
    }
    None
}

fn apply_host_patch(host: &mut crate::config::HostItem, body: &Value) -> Result<(), (u16, String)> {
    if let Some(v) = pick_str(body, &["name"]) {
        host.name = v.to_string();
    }
    if let Some(v) = pick_str(body, &["host"]) {
        host.host = v.to_string();
    }
    if let Some(p) = body.get("port").and_then(|x| x.as_u64()) {
        if p == 0 || p > 65535 {
            return Err((400, "port 必须在 1~65535 之间".to_string()));
        }
        host.port = p as u32;
    }
    if let Some(v) = pick_str(body, &["username", "user"]) {
        host.user = v.to_string();
    }
    if let Some(v) = opt_str(body, &["password", "pwd"]) {
        host.pwd = Some(v);
    }
    if let Some(v) = opt_str(body, &["key_path", "private_key"]) {
        host.key_path = Some(v);
    }
    if let Some(v) = opt_str(body, &["passphrase"]) {
        host.passphrase = Some(v);
    }
    if let Some(v) = opt_str(body, &["term_type"]) {
        host.term_type = Some(v);
    }
    if let Some(v) = opt_str(body, &["file_protocol"]) {
        host.file_protocol = Some(v);
    }
    if let Some(b) = body.get("use_agent").and_then(|x| x.as_bool()) {
        host.use_agent = Some(b);
    }
    if let Some(arr) = body.get("alt_hosts").and_then(|x| x.as_array()) {
        let list: Vec<String> = arr
            .iter()
            .filter_map(|x| x.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        host.alt_hosts = if list.is_empty() { None } else { Some(list) };
    }
    if let Some(v) = opt_str(body, &["proxy_host"]) {
        host.proxy_host = Some(v);
    }
    if let Some(p) = body.get("proxy_port").and_then(|x| x.as_u64()) {
        if p == 0 || p > 65535 {
            return Err((400, "proxy_port 必须在 1~65535 之间".to_string()));
        }
        host.proxy_port = Some(p as u16);
    }
    if let Some(v) = opt_str(body, &["proxy_user"]) {
        host.proxy_user = Some(v);
    }
    if let Some(v) = opt_str(body, &["proxy_pwd", "proxy_password"]) {
        host.proxy_pwd = Some(v);
    }
    if let Some(v) = opt_str(body, &["proxy_key"]) {
        host.proxy_key = Some(v);
    }
    if let Some(v) = opt_str(body, &["proxy_passphrase"]) {
        host.proxy_passphrase = Some(v);
    }
    Ok(())
}

/// 更新已保存主机：按 host_uid 定位，只改传入的字段；传 group 会把主机移动到该分组。
fn handle_update_host(body: &Value) -> Result<Value, (u16, String)> {
    let uid = pick_str(body, &["host_uid"])
        .ok_or_else(|| (400, "缺少 host_uid（要修改的主机 uid，来自 list_hosts）".to_string()))?
        .to_string();
    let mut cfg = load_hosts_config_for_mcp().map_err(|e| (400, e))?;
    let Some((mut host, from_group)) = take_host_by_uid(&mut cfg, &uid) else {
        return Err((400, format!("主机列表中没有 uid 为 {uid} 的主机")));
    };
    apply_host_patch(&mut host, body)?;
    let group = pick_str(body, &["group"])
        .map(|s| s.to_string())
        .or(from_group);
    let group_label;
    if let Some(grp) = group {
        if let Some(g) = cfg.devices.iter_mut().find(|g| g.group == grp) {
            g.hosts.push(host.clone());
        } else {
            cfg.devices.push(crate::config::DeviceGroup {
                group: grp.clone(),
                is_standalone_host: None,
                hosts: vec![host.clone()],
            });
        }
        group_label = grp;
    } else {
        cfg.managed_hosts.push(host.clone());
        group_label = "主机管理".to_string();
    }
    crate::config::save_hosts_config(cfg).map_err(|e| (400, config_err(e)))?;
    let _ = emit_to_frontend("mcp-hosts-changed", json!({}));
    let summary = host_public_summary(&host, &group_label);
    Ok(json!({"ok": true, "updated": true, "host": summary}))
}

/// 删除已保存主机：按 uid 从设备列表与主机管理里移除，同地址其它 uid 的记录不受影响。
fn handle_delete_host(body: &Value) -> Result<Value, (u16, String)> {
    let uid = pick_str(body, &["host_uid"])
        .ok_or_else(|| (400, "缺少 host_uid（要删除的主机 uid，来自 list_hosts）".to_string()))?
        .to_string();
    let mut cfg = load_hosts_config_for_mcp().map_err(|e| (400, e))?;
    let mut removed = 0usize;
    for g in cfg.devices.iter_mut() {
        let before = g.hosts.len();
        g.hosts.retain(|h| h.uid.as_deref() != Some(uid.as_str()));
        removed += before - g.hosts.len();
    }
    let before = cfg.managed_hosts.len();
    cfg.managed_hosts.retain(|h| h.uid.as_deref() != Some(uid.as_str()));
    removed += before - cfg.managed_hosts.len();
    if removed == 0 {
        return Err((400, format!("主机列表中没有 uid 为 {uid} 的主机")));
    }
    crate::config::save_hosts_config(cfg).map_err(|e| (400, config_err(e)))?;
    let _ = emit_to_frontend("mcp-hosts-changed", json!({}));
    Ok(json!({"ok": true, "deleted": true, "host_uid": uid, "removed": removed}))
}

/// 处理 open_session：用已保存主机 uid，或直接给出的 SSH 信息新建会话并连接。
fn handle_open_session(
    ssh_sessions: &Arc<Mutex<HashMap<String, ActiveSession>>>,
    body: Value,
) -> Result<Value, (u16, String)> {
    let request_id = gen_request_id();
    let host_item: crate::config::HostItem;
    let saved: bool;

    if let Some(uid) = pick_str(&body, &["host_uid"]) {
        let cfg = load_hosts_config_for_mcp().map_err(|e| (400, e))?;
        host_item = find_saved_host(&cfg, uid)
            .ok_or_else(|| (400, format!("主机列表中没有 uid 为 {uid} 的主机")))?;
        saved = false;
    } else if pick_str(&body, &["host"]).is_some() {
        host_item = build_inline_host(&body).map_err(|e| (400, e))?;
        let save = body.get("save").and_then(|x| x.as_bool()).unwrap_or(true);
        if save {
            let group = pick_str(&body, &["group"]).unwrap_or("未分组").to_string();
            append_host_to_config(&host_item, &group).map_err(|e| (400, e))?;
            let _ = emit_to_frontend("mcp-hosts-changed", json!({}));
        }
        saved = save;
    } else {
        return Err((
            400,
            "缺少 host_uid 或 host：请提供已保存主机的 uid，或直接给出 host（以及 username、password 等）"
                .to_string(),
        ));
    }

    let protocol = host_item
        .protocol
        .clone()
        .unwrap_or_else(|| "ssh".to_string());
    if protocol != "ssh" {
        return Err((
            400,
            format!("open_session 目前仅支持 SSH 主机（该主机协议为 {protocol}）"),
        ));
    }

    let pane_req = pick_str(&body, &["pane"]).map(|s| s.to_string());
    if let Some(p) = &pane_req {
        if !matches!(p.as_str(), "p1" | "p2" | "p3" | "p4") {
            return Err((400, "pane 必须是 p1~p4 之一".to_string()));
        }
        let occupied = {
            let st = pane_state().lock();
            if st.layout <= 1 {
                p == "p1" && !st.active.is_empty()
            } else {
                st.panes.get(p).map(|s| !s.is_empty()).unwrap_or(false)
            }
        };
        if occupied {
            return Err((
                400,
                format!("分屏槽位 {p} 已被占用；请改用空闲槽位，或不传 pane 让它自动分配"),
            ));
        }
    }

    // 注册占位，避免前端回执比注册先到
    let _ = open_results().lock().remove(&request_id);
    emit_to_frontend(
        "mcp-open-session",
        json!({
            "request_id": request_id,
            "host": host_item,
            "pane": pane_req,
        }),
    )
    .map_err(|e| (400, e))?;

    let deadline = Instant::now() + Duration::from_secs(45);
    let outcome = loop {
        if let Some(r) = open_results().lock().remove(&request_id) {
            break Some(r);
        }
        if Instant::now() >= deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(30));
    };
    let Some(outcome) = outcome else {
        return Err((
            400,
            "等待前端创建会话超时（连接可能失败或主窗口无响应）".to_string(),
        ));
    };
    let OpenOutcome { session_id, error } = outcome;
    if let Some(err) = error {
        return Err((400, format!("创建会话失败: {err}")));
    }
    if session_id.is_empty() || !ssh_sessions.lock().contains_key(&session_id) {
        return Err((400, "会话未能建立，请查看 QShell 窗口中的连接提示".to_string()));
    }
    let sid = session_id;

    // 等前端把新的分屏状态同步过来（最多约 1 秒）
    let mut pane: Option<String> = None;
    let mut position: Option<&'static str> = None;
    for _ in 0..20 {
        {
            let st = pane_state().lock();
            pane = pane_of_session(&sid, &st);
            position = pane.as_deref().and_then(|p| pane_position(st.layout, p));
        }
        if pane.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let (host_addr, port, username) = {
        let map = ssh_sessions.lock();
        match map.get(&sid) {
            Some(a) => (a.params.host.clone(), a.params.port as u32, a.params.username.clone()),
            None => (host_item.host.clone(), host_item.port as u32, host_item.user.clone()),
        }
    };
    Ok(json!({
        "ok": true,
        "session_id": sid,
        "name": host_item.name,
        "host": host_addr,
        "port": port,
        "username": username,
        "pane": pane,
        "pane_position": position,
        "saved": saved,
    }))
}

fn handle_close_session(
    ssh_sessions: &Arc<Mutex<HashMap<String, ActiveSession>>>,
    generic_sessions: &Arc<Mutex<HashMap<String, Arc<crate::generic_terminal::generic_session::GenericSession>>>>,
    sid: &str,
) -> Result<Value, (u16, String)> {
    let ssh_exists = { ssh_sessions.lock().contains_key(sid) };
    let generic_exists = { generic_sessions.lock().contains_key(sid) };
    if !ssh_exists && !generic_exists {
        return Err((400, "会话不存在".to_string()));
    }
    emit_to_frontend("mcp-close-session", json!({"session_id": sid}))
        .map_err(|e| (400, e))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let ssh_gone = { !ssh_sessions.lock().contains_key(sid) };
        let generic_gone = { !generic_sessions.lock().contains_key(sid) };
        if ssh_gone && generic_gone {
            return Ok(json!({"ok": true, "closed_session_id": sid}));
        }
        if Instant::now() >= deadline {
            return Err((400, "关闭会话超时（前端未响应）".to_string()));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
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
    let _ = APP_HANDLE.set(app.clone());
    ENABLED.store(enabled, Ordering::SeqCst);
    READ_ONLY.store(read_only, Ordering::SeqCst);
    LOG_CALLS.store(log_calls, Ordering::SeqCst);

    if enabled && !SERVER_STARTED.swap(true, Ordering::SeqCst) {
        let ssh_sessions = ssh_state.sessions.clone();
        let generic_sessions = generic_state.sessions.clone();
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
        ("GET", ["hosts"]) => list_hosts_json().map_err(|e| (400, e)),
        ("POST", ["hosts", "update"]) | ("POST", ["hosts", "delete"]) => {
            let is_delete = segs.get(1).copied() == Some("delete");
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
                if is_delete {
                    handle_delete_host(&body)
                } else {
                    handle_update_host(&body)
                }
            }
        }
        ("POST", ["sessions", "open"]) => {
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
                handle_open_session(ssh_sessions, body)
            }
        }
        ("POST", ["sessions", sid, "close"]) => {
            if read_only {
                Err((403, "只读模式已开启".to_string()))
            } else {
                handle_close_session(ssh_sessions, generic_sessions, sid)
            }
        }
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
        tx.send(ChannelCommand::Write(data.as_bytes().to_vec()))
            .map_err(|_| "会话已关闭，无法写入".to_string())?;
        agent_write_activity(sid);
        return Ok(());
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
        agent_write_activity(sid);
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
    let _agent_busy = AgentBusyGuard::begin(sid);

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
                "serverInfo": { "name": "qshell", "version": env!("CARGO_PKG_VERSION") },
                "instructions": AGENT_INSTRUCTIONS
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
            "name": "list_hosts",
            "description": "列出 QShell 已保存的主机（设备列表与主机管理，不返回密码/私钥），返回每台的 uid、名称、分组、地址、端口、用户名等；可用 uid 让 open_session / update_host / delete_host 定位",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "update_host",
            "description": "修改已保存主机的信息（按 host_uid 定位，只修改传入的字段）：改 IP/端口/用户名/密码/名称/分组/私钥路径/代理等；传 group 可移动到对应分组。修改后不自动断开已有会话，需 close_session 再 open_session(host_uid) 用新信息重连",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "host_uid": {"type": "string", "description": "要修改的主机 uid（来自 list_hosts）"},
                    "name": {"type": "string"},
                    "host": {"type": "string", "description": "新的主机地址"},
                    "port": {"type": "number"},
                    "username": {"type": "string"},
                    "password": {"type": "string"},
                    "key_path": {"type": "string"},
                    "passphrase": {"type": "string"},
                    "group": {"type": "string", "description": "移动到该分组（可选）"},
                    "alt_hosts": {"type": "array", "items": {"type": "string"}},
                    "use_agent": {"type": "boolean"},
                    "proxy_host": {"type": "string"},
                    "proxy_port": {"type": "number"},
                    "proxy_user": {"type": "string"},
                    "proxy_pwd": {"type": "string"},
                    "proxy_key": {"type": "string"},
                    "proxy_passphrase": {"type": "string"}
                },
                "required": ["host_uid"]
            }
        },
        {
            "name": "delete_host",
            "description": "按 host_uid 从已保存主机列表中删除主机（设备列表与主机管理中同 uid 的条目）；不影响已经打开的会话；同地址但不同 uid 的记录不受影响",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "host_uid": {"type": "string", "description": "要删除的主机 uid（来自 list_hosts）"}
                },
                "required": ["host_uid"]
            }
        },
        {
            "name": "open_session",
            "description": "新建并连接一个 SSH 会话。传 host_uid 可连接已保存主机；或直接传 host + username（可选 password、key_path、passphrase、port、proxy_*）自动创建并连接。直接给 SSH 信息时默认会把主机保存进主机列表（save=false 可只临时连接）。pane 可指定空闲分屏槽位 p1~p4",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "host_uid": {"type": "string", "description": "已保存主机的 uid（来自 list_hosts）"},
                    "host": {"type": "string", "description": "SSH 主机地址"},
                    "port": {"type": "number", "description": "端口，默认 22"},
                    "username": {"type": "string", "description": "登录用户名"},
                    "password": {"type": "string", "description": "登录密码（可选）"},
                    "key_path": {"type": "string", "description": "私钥文件路径（可选）"},
                    "passphrase": {"type": "string", "description": "私钥口令（可选）"},
                    "name": {"type": "string", "description": "主机显示名（可选，默认用 host）"},
                    "group": {"type": "string", "description": "保存到的分组（可选，默认“未分组”）"},
                    "save": {"type": "boolean", "description": "直接给 SSH 信息时是否保存到主机列表，默认 true"},
                    "pane": {"type": "string", "description": "空闲分屏槽位 p1~p4（可选）"}
                }
            }
        },
        {
            "name": "close_session",
            "description": "关闭指定会话（session_id 可用会话 id 或分屏槽位 p1~p4）",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {"type": "string", "description": "会话 id 或分屏槽位 p1~p4"}
                },
                "required": ["session_id"]
            }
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
        "list_hosts" => {
            let resp = client
                .get(format!("{base}hosts"))
                .bearer_auth(&cfg.token)
                .send()
                .map_err(|e| format!("连接 QShell MCP 接口失败: {e}"))?;
            resp.json::<Value>().map_err(|e| e.to_string())
        }
        "update_host" => {
            let resp = client
                .post(format!("{base}hosts/update"))
                .bearer_auth(&cfg.token)
                .json(&args)
                .send()
                .map_err(|e| format!("连接 QShell MCP 接口失败: {e}"))?;
            resp.json::<Value>().map_err(|e| e.to_string())
        }
        "delete_host" => {
            let uid = args.get("host_uid").and_then(|v| v.as_str()).unwrap_or("");
            let resp = client
                .post(format!("{base}hosts/delete"))
                .bearer_auth(&cfg.token)
                .json(&json!({"host_uid": uid}))
                .send()
                .map_err(|e| format!("连接 QShell MCP 接口失败: {e}"))?;
            resp.json::<Value>().map_err(|e| e.to_string())
        }
        "open_session" => {
            let resp = client
                .post(format!("{base}sessions/open"))
                .bearer_auth(&cfg.token)
                .json(&args)
                .send()
                .map_err(|e| format!("连接 QShell MCP 接口失败: {e}"))?;
            resp.json::<Value>().map_err(|e| e.to_string())
        }
        "close_session" => {
            let sid = args
                .get("session_id")
                .or_else(|| args.get("pane"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let resp = client
                .post(format!("{base}sessions/{sid}/close"))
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
