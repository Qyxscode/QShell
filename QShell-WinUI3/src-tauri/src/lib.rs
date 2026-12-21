mod ssh;
mod config;
mod config_crypto;
mod probe;
mod sftp;
mod port_forward;
mod monitor;
mod backup;
mod traffic;
mod local_fs;
mod keygen;
mod session_log;
#[path = "raw_rlogin_service.rs"]
mod raw_rlogin_service;
#[path = "session_state.rs"]
mod session_state;
#[path = "ftp.rs"]
mod ftp;
#[path = "trace_route.rs"]
mod trace_route;
mod net_tools;
pub mod generic_terminal;
mod mcp;

use ssh::{SshManager, start_ssh_session, write_ssh_session, resize_ssh_session, close_ssh_session, control_ssh_connect};
use generic_terminal::{GenericStreamManager, start_telnet_session, start_serial_session, start_local_shell_session, write_generic_session, resize_generic_session, close_generic_session};
use config::{load_hosts_config, save_hosts_config, is_config_encrypted, unlock_config, set_config_encryption, reset_corrupt_config};
use probe::{
    detect_wol_candidates, ping_once, probe_latency, probe_latency_via_proxy, probe_wol_ip, scan_ports, scan_subnet, scan_subnet_batch,
    tcp_ping_once, wake_on_lan,
};
use traffic::audit_host_traffic;
use sftp::{
    list_sftp_files, sftp_mkdir, sftp_remove, sftp_rename,
    sftp_chmod, sftp_stat, sftp_upload_file, sftp_download_file, sftp_download_dir,
    sftp_home_dir, cancel_sftp_transfer, sftp_sync_directory, reset_sftp_channel
};
use port_forward::{
    PortForwardManager, start_local_forward, stop_local_forward, list_running_forwards,
    RemoteForwardManager, start_remote_forward, stop_remote_forward, list_remote_forwards,
    SocksForwardManager, start_socks_forward, stop_socks_forward, list_socks_forwards,
};
use monitor::fetch_system_metrics;
use local_fs::{list_local_dir, local_roots, local_known_folders, local_path_exists, read_local_image_data_url, local_image_thumbnail};
use keygen::{generate_ssh_key, inspect_ssh_key};
use session_log::{set_session_logging, get_session_logging};
use raw_rlogin_service::{start_raw_tcp_session, start_rlogin_session};
use session_state::{save_session_state, load_session_state, clear_session_state};
use ftp::{FtpManager, ftp_connect, ftp_list, ftp_download, ftp_close, ftp_upload, ftp_remove, ftp_rename, ftp_mkdir};
use trace_route::start_trace_route;
use net_tools::{dns_lookup, whois_lookup};
use mcp::{configure_mcp, set_pane_state, mcp_report_open_result};
use backup::{
    export_local_backup, import_local_backup, test_webdav_connection,
    webdav_upload_backup, webdav_download_backup
};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::Manager;
use tauri_plugin_autostart::ManagerExt as AutostartManagerExt;

#[tauri::command]
fn is_autostart_launch() -> bool {
    std::env::args().any(|arg| arg == "--autostart")
}

#[tauri::command]
fn get_autostart_enabled(app: tauri::AppHandle) -> Result<bool, String> {
    app.autolaunch()
        .is_enabled()
        .map_err(|error| format!("读取开机自启状态失败: {}", error))
}

#[tauri::command]
fn set_autostart_enabled(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    let manager = app.autolaunch();
    if enabled {
        manager
            .enable()
            .map_err(|error| format!("开启开机自启失败: {}", error))
    } else {
        manager
            .disable()
            .map_err(|error| format!("关闭开机自启失败: {}", error))
    }
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

#[tauri::command]
fn read_clipboard_text() -> Result<String, String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    clipboard.get_text().map_err(|e| e.to_string())
}

#[tauri::command]
fn write_clipboard_text(text: String) -> Result<(), String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    clipboard.set_text(text).map_err(|e| e.to_string())
}

/// 读取私钥文件内容，供"浏览选择"后直接填入私钥框（内容随配置一起备份，不必再单独保管文件）。
#[tauri::command]
fn read_private_key_text(path: String) -> Result<String, String> {
    let p = std::path::PathBuf::from(&path);
    if !p.is_file() {
        return Err("文件不存在或无权访问".to_string());
    }
    let size = std::fs::metadata(&p).map_err(|e| format!("读取文件失败：{}", e))?.len();
    if size > 256 * 1024 {
        return Err("文件大小超出限制，无法作为私钥载入".to_string());
    }
    let bytes = std::fs::read(&p).map_err(|e| format!("读取文件失败：{}", e))?;
    let text = String::from_utf8(bytes).map_err(|_| "文件编码无法识别，私钥需为文本格式".to_string())?;
    if !text.contains("PRIVATE KEY") {
        return Err("文件内容不符合 PEM 或 OpenSSH 私钥格式".to_string());
    }
    // 统一成 \n，避免 Windows 换行导致解析失败
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}
/// 串口设备信息。USB 转串口（CH340 / CP210x / FTDI / CDC ACM）在 Windows 上都会
/// 映射成 COM 口，这里把 USB 描述符里的厂商/产品名一起带出来，方便用户区分多个同类设备。
#[derive(serde::Serialize)]
struct SerialPortInfo {
    name: String,
    label: String,
    kind: String,
    manufacturer: Option<String>,
    product: Option<String>,
    vid: Option<u16>,
    pid: Option<u16>,
}

#[tauri::command]
fn list_serial_ports() -> Vec<SerialPortInfo> {
    serialport::available_ports()
        .map(|ports| {
            let mut list: Vec<SerialPortInfo> = ports
                .into_iter()
                .map(|p| match &p.port_type {
                    serialport::SerialPortType::UsbPort(info) => {
                        let manufacturer = info.manufacturer.clone();
                        let product = info.product.clone();
                        // 优先显示产品名，其次厂商，都没有就退回通用说法
                        let device_name = product
                            .clone()
                            .or_else(|| manufacturer.clone())
                            .unwrap_or_else(|| "USB 串口设备".to_string());
                        SerialPortInfo {
                            label: format!(
                                "{} — {} ({:04X}:{:04X})",
                                p.port_name, device_name, info.vid, info.pid
                            ),
                            name: p.port_name,
                            kind: "usb".to_string(),
                            manufacturer,
                            product,
                            vid: Some(info.vid),
                            pid: Some(info.pid),
                        }
                    }
                    serialport::SerialPortType::PciPort => SerialPortInfo {
                        label: format!("{} — 主板串口 (PCI)", p.port_name),
                        name: p.port_name,
                        kind: "pci".to_string(),
                        manufacturer: None,
                        product: None,
                        vid: None,
                        pid: None,
                    },
                    serialport::SerialPortType::BluetoothPort => SerialPortInfo {
                        label: format!("{} — 蓝牙串口", p.port_name),
                        name: p.port_name,
                        kind: "bluetooth".to_string(),
                        manufacturer: None,
                        product: None,
                        vid: None,
                        pid: None,
                    },
                    serialport::SerialPortType::Unknown => SerialPortInfo {
                        label: p.port_name.clone(),
                        name: p.port_name,
                        kind: "unknown".to_string(),
                        manufacturer: None,
                        product: None,
                        vid: None,
                        pid: None,
                    },
                })
                .collect();
            list.sort_by(|a, b| a.name.cmp(&b.name));
            list
        })
        .unwrap_or_default()
}

#[tauri::command]
fn set_external_drop_enabled(window: tauri::WebviewWindow, enabled: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Controller4;
        use windows_core::Interface;

        window
            .with_webview(move |webview| {
                if let Ok(controller) = webview.controller().cast::<ICoreWebView2Controller4>() {
                    let _ = unsafe { controller.SetAllowExternalDrop(enabled) };
                }
            })
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(windows))]
    {
        let _ = (&window, enabled);
    }
    Ok(())
}

#[tauri::command]
fn quit_app(app: tauri::AppHandle) {
    app.exit(0);
}

#[cfg(windows)]
fn get_embedded_icon_path() -> Option<std::path::PathBuf> {
    let base_dir = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("QShell");
    let _ = std::fs::create_dir_all(&base_dir);
    let target = base_dir.join("app_notification_icon.png");
    let icon_bytes = include_bytes!("../icons/256x256.png");
    if !target.exists() || std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0) != icon_bytes.len() as u64 {
        let _ = std::fs::write(&target, icon_bytes);
    }
    Some(target)
}

#[tauri::command]
fn notify_tray(body: String) -> Result<(), String> {
    #[cfg(windows)]
    {
        use tauri_winrt_notification::{Duration, IconCrop, Sound, Toast};

        let mut toast = Toast::new("QShell")
            .title("QShell")
            .text1(&body)
            .sound(Some(Sound::Default))
            .duration(Duration::Short);

        if let Some(path) = get_embedded_icon_path() {
            toast = toast.icon(&path, IconCrop::Square, "QShell");
        }

        toast
            .show()
            .map_err(|error| format!("发送系统通知失败: {:?}", error))?;

        return Ok(());
    }

    #[cfg(not(windows))]
    {
        let mut notification = notify_rust::Notification::new();
        notification
            .app_id("QShell")
            .summary("QShell")
            .body(&body)
            .sound_name("Default");

        notification
            .show()
            .map(|_| ())
            .map_err(|error| format!("发送系统通知失败: {}", error))
    }
}

#[cfg(windows)]
fn register_notification_app_id() {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if let Ok((key, _)) = hkcu.create_subkey(r"Software\Classes\AppUserModelId\QShell") {
        let _ = key.set_value("DisplayName", &"QShell");
        let _ = key.set_value("ShowInSettings", &1u32);
        if let Some(path) = get_embedded_icon_path() {
            let _ = key.set_value("IconUri", &path.to_string_lossy().to_string());
        } else if let Ok(exe) = std::env::current_exe() {
            let _ = key.set_value("IconUri", &exe.to_string_lossy().to_string());
        }
    }
}

#[cfg(not(windows))]
fn register_notification_app_id() {}

fn setup_tray(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let show_item = MenuItem::with_id(app, "show", "显示主界面", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "退出 QShell", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_item, &quit_item])?;

    let mut builder = TrayIconBuilder::with_id("main-tray")
        .tooltip("QShell")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_main_window(app),
            "quit" => {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.destroy();
                } else {
                    app.exit(0);
                }
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}

#[cfg(windows)]
fn apply_windows_dwm_rounding(window: &tauri::WebviewWindow) {
    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: isize,
            attribute: u32,
            value: *const std::ffi::c_void,
            size: u32,
        ) -> i32;
    }

    if let Ok(hwnd) = window.hwnd() {
        let preference: i32 = 2; // DWMWCP_ROUND (应用 Windows 11 原生圆角)
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd.0 as isize,
                33, // DWMWA_WINDOW_CORNER_PREFERENCE
                &preference as *const i32 as *const std::ffi::c_void,
                std::mem::size_of::<i32>() as u32,
            );
        }
    }
}

#[cfg(windows)]
fn handle_window_resize(window: &tauri::WebviewWindow) {
    apply_windows_dwm_rounding(window);
}

#[cfg(not(windows))]
fn handle_window_resize(_window: &tauri::WebviewWindow) {}

#[tauri::command]
fn apply_window_rounding(window: tauri::WebviewWindow) {
    let _ = window.set_shadow(false);
    #[cfg(windows)]
    apply_windows_dwm_rounding(&window);
}

fn install_crash_logging() {
    use std::io::Write;
    let log_path = std::env::var_os("APPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("QShell")
        .join("crash.log");
    let _ = std::fs::create_dir_all(log_path.parent().unwrap_or(&std::env::temp_dir()));
    std::panic::set_hook(Box::new(move |info| {
        let message = format!(
            "\n[{}] {}\n",
            chrono_like_timestamp(),
            info
        );
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            let _ = file.write_all(message.as_bytes());
            let _ = file.flush();
        }
        eprintln!("{}", message);
    }));
}

#[cfg(windows)]
fn install_native_crash_handler() {
    use std::os::windows::io::AsRawHandle;
    #[link(name = "dbghelp")]
    unsafe extern "system" {
        fn MiniDumpWriteDump(
            process: isize,
            process_id: u32,
            file: isize,
            dump_type: u32,
            exception_param: *mut std::ffi::c_void,
            user_stream_param: *mut std::ffi::c_void,
            callback_param: *mut std::ffi::c_void,
        ) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetCurrentProcessId() -> u32;
        fn SetUnhandledExceptionFilter(
            filter: Option<unsafe extern "system" fn(*mut std::ffi::c_void) -> i32>,
        ) -> *mut std::ffi::c_void;
    }

    unsafe extern "system" fn crash_filter(info: *mut std::ffi::c_void) -> i32 {
        let base = std::env::var_os("APPDATA")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("QShell");
        let _ = std::fs::create_dir_all(&base);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let dump_path = base.join(format!("crash-{}.dmp", stamp));
        if let Ok(file) = std::fs::File::create(&dump_path) {
            unsafe {
                let _ = MiniDumpWriteDump(
                    GetCurrentProcess(),
                    GetCurrentProcessId(),
                    file.as_raw_handle() as isize,
                    2,
                    info,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
            }
        }
        let _ = std::fs::write(base.join("crash.flag"), dump_path.to_string_lossy().as_bytes());
        let _ = std::fs::write(
            base.join("crash-native.log"),
            format!("[{}] unhandled exception, dump: {}\n", chrono_like_timestamp(), dump_path.display()),
        );
        0
    }

    unsafe {
        let _ = SetUnhandledExceptionFilter(Some(crash_filter));
    }
}

#[cfg(not(windows))]
fn install_native_crash_handler() {}

#[cfg(windows)]
fn spawn_watchdog() {
    use std::process::Command;
    if let Ok(exe) = std::env::current_exe() {
        let _ = Command::new(exe)
            .arg("--watchdog")
            .arg(std::process::id().to_string())
            .spawn();
    }
}

#[cfg(not(windows))]
fn spawn_watchdog() {}

#[cfg(windows)]
fn run_watchdog(parent_pid: u32) {
    use std::process::Command;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, process_id: u32) -> isize;
        fn WaitForSingleObject(handle: isize, milliseconds: u32) -> u32;
        fn GetExitCodeProcess(handle: isize, code: *mut u32) -> i32;
        fn CloseHandle(handle: isize) -> i32;
    }
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const INFINITE: u32 = 0xFFFF_FFFF;
    let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, parent_pid) };
    if handle == 0 {
        return;
    }
    let mut code: u32 = 0;
    unsafe {
        let _ = WaitForSingleObject(handle, INFINITE);
        let _ = GetExitCodeProcess(handle, &mut code);
        let _ = CloseHandle(handle);
    }
    if code == 0 {
        return;
    }
    let base = std::env::var_os("APPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("QShell");
    let flag = base.join("crash.flag");
    if !flag.exists() {
        return;
    }
    let _ = std::fs::remove_file(flag);
    std::thread::sleep(std::time::Duration::from_millis(900));
    if let Ok(exe) = std::env::current_exe() {
        let _ = Command::new(exe).arg("--autostart").spawn();
    }
}

#[cfg(not(windows))]
fn run_watchdog(_parent_pid: u32) {}

fn chrono_like_timestamp() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}.{:03}", now.as_secs(), now.subsec_millis())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(|v| v == "--watchdog").unwrap_or(false) {
        if let Some(pid) = args.get(2).and_then(|v| v.parse::<u32>().ok()) {
            run_watchdog(pid);
        }
        return;
    }
    // `--mcp`：MCP over stdio 桥接进程，不启动 GUI、不走单实例检查。
    if args.get(1).map(|v| v == "--mcp").unwrap_or(false) {
        if let Err(e) = mcp::run_stdio_bridge() {
            eprintln!("MCP 桥接退出: {e}");
        }
        return;
    }

    install_crash_logging();
    install_native_crash_handler();
    spawn_watchdog();
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--autostart"]),
        ))
        .plugin(
            tauri_plugin_snap_layout::init()
                .button_id("snap-btn")
                .cursor(tauri_plugin_snap_layout::SnapCursor::Hand)
                .build(),
        )
        .manage(SshManager::new())
        .manage(GenericStreamManager::new())
        .manage(PortForwardManager::new())
        .manage(RemoteForwardManager::new())
        .manage(SocksForwardManager::new())
        .manage(FtpManager::new())
        .setup(|app| {
            register_notification_app_id();
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_shadow(false);
                let _ = window.set_min_size(Some(tauri::LogicalSize::new(1080.0, 640.0)));
                #[cfg(windows)]
                apply_windows_dwm_rounding(&window);
            }
            if let Err(error) = setup_tray(app) {
                eprintln!("系统托盘初始化失败: {}", error);
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::Resized(_) = event {
                if let Some(webview) = window.app_handle().get_webview_window(window.label()) {
                    handle_window_resize(&webview);
                }
            }
            if let tauri::WindowEvent::Destroyed = event {
                if window.label() == "main" {
                    window.app_handle().exit(0);
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            start_ssh_session,
            control_ssh_connect,
            write_ssh_session,
            resize_ssh_session,
            close_ssh_session,
            start_local_forward,
            start_remote_forward,
            stop_remote_forward,
            list_remote_forwards,
            start_socks_forward,
            stop_socks_forward,
            list_socks_forwards,
            stop_local_forward,
            list_running_forwards,
            load_hosts_config,
            save_hosts_config,
            is_config_encrypted,
            unlock_config,
            set_config_encryption,
            reset_corrupt_config,
            probe_latency,
            probe_latency_via_proxy,
            ping_once,
            tcp_ping_once,
            scan_ports,
            scan_subnet,
            scan_subnet_batch,
            wake_on_lan,
            detect_wol_candidates,
            probe_wol_ip,
            whois_lookup,
            dns_lookup,
            list_sftp_files,
            sftp_home_dir,
            sftp_mkdir,
            sftp_remove,
            sftp_rename,
            sftp_chmod,
            sftp_stat,
            sftp_upload_file,
            sftp_download_file,
            sftp_download_dir,
            cancel_sftp_transfer,
            reset_sftp_channel,
            sftp_sync_directory,
            apply_window_rounding,
            list_local_dir,
            local_roots,
            local_known_folders,
            local_path_exists,
            read_local_image_data_url,
            local_image_thumbnail,
            generate_ssh_key,
            inspect_ssh_key,
            set_session_logging,
            start_raw_tcp_session,
            start_rlogin_session,
            save_session_state,
            load_session_state,
            clear_session_state,
            ftp_connect,
            ftp_list,
            ftp_download,
            ftp_close,
            ftp_upload,
            ftp_remove,
            ftp_rename,
            ftp_mkdir,
            start_trace_route,
            get_session_logging,
            fetch_system_metrics,
            audit_host_traffic,
            quit_app,
            list_serial_ports,
            read_clipboard_text,
            write_clipboard_text,
            read_private_key_text,
            set_external_drop_enabled,
            start_telnet_session,
            start_serial_session,
            start_local_shell_session,
            write_generic_session,
            resize_generic_session,
            close_generic_session,
            notify_tray,
            is_autostart_launch,
            get_autostart_enabled,
            set_autostart_enabled,
            export_local_backup,
            import_local_backup,
            test_webdav_connection,
            webdav_upload_backup,
            webdav_download_backup,
            configure_mcp,
            set_pane_state,
            mcp_report_open_result
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn test_embedded_icon_path() {
        let path = get_embedded_icon_path();
        assert!(path.is_some());
        let p = path.unwrap();
        assert!(p.exists());
    }

    #[test]
    #[cfg(windows)]
    // 会真实弹出系统通知，CI / 无人值守环境不要跑
    #[ignore = "需要桌面通知环境，默认跳过"]
    fn test_notify_toast() {
        let res = notify_tray("QShell 已隐藏到系统托盘，点击托盘图标可重新打开。".into());
        assert!(res.is_ok(), "Notification failed: {:?}", res);
    }
}
