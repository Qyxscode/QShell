use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

static LOG_ENABLED: AtomicBool = AtomicBool::new(false);

/// 会话日志目录：%APPDATA%\QShell\logs
pub fn log_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("QShell").join("logs")
}

pub fn set_enabled(enabled: bool) {
    LOG_ENABLED.store(enabled, Ordering::SeqCst);
}

pub fn is_enabled() -> bool {
    LOG_ENABLED.load(Ordering::SeqCst)
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    while let Some(&next) = chars.peek() {
                        chars.next();
                        if ('\x40'..='\x7e').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' {
                            if chars.peek() == Some(&'\\') {
                                chars.next();
                            }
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
/// 单个会话日志文件的大小上限：5 MiB
const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
/// 裁剪后保留的最新字节数，留出余量避免每次写入都触发裁剪
const KEEP_LOG_BYTES: usize = 2 * 1024 * 1024;

/// 每个日志文件的近似大小累计值，避免每次写入都做一次文件系统查询。
static LOG_SIZES: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

/// 记录本次写入量，返回是否需要裁剪。首次记账时以磁盘上的真实大小为起点，
/// 这样进程重启后已有的超大日志也能被回收。
fn account_write(path: &Path, key: &str, added: u64) -> bool {
    let mut guard = LOG_SIZES.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    let entry = map
        .entry(key.to_string())
        .or_insert_with(|| std::fs::metadata(path).map(|m| m.len()).unwrap_or(0));
    *entry = entry.saturating_add(added);
    if *entry > MAX_LOG_BYTES {
        *entry = KEEP_LOG_BYTES as u64;
        true
    } else {
        false
    }
}

/// 裁剪日志：丢弃最旧的内容，只保留最后一段完整的行。
fn trim_log(path: &Path) {
    let Ok(data) = std::fs::read(path) else { return };
    let text = String::from_utf8_lossy(&data);
    let total = text.len();
    if total <= KEEP_LOG_BYTES {
        return;
    }
    let mut start = total - KEEP_LOG_BYTES;
    while start < total && !text.is_char_boundary(start) {
        start += 1;
    }
    // 从下一个换行开始保留，避免留下被截断的半行
    let cut = match text[start..].find('\n') {
        Some(idx) => start + idx + 1,
        None => start,
    };
    if cut >= total {
        return;
    }
    let _ = std::fs::write(path, text[cut..].as_bytes());
}

/// 把一段终端输出追加到该会话的日志文件。
pub fn log_chunk(session_id: &str, text: &str) {
    if !is_enabled() || text.is_empty() {
        return;
    }
    let dir = log_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let safe_id: String = session_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let path = dir.join(format!("{}.log", safe_id));
    let plain = strip_ansi(text);
    if account_write(&path, &safe_id, plain.len() as u64) {
        trim_log(&path);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = file.write_all(plain.as_bytes());
    }
}

#[tauri::command]
pub fn set_session_logging(enabled: bool) -> Result<(), String> {
    set_enabled(enabled);
    Ok(())
}

#[tauri::command]
pub fn get_session_logging() -> bool {
    is_enabled()
}
