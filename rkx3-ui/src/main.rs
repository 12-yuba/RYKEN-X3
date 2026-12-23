#![cfg_attr(windows, windows_subsystem = "windows")]

//! RYKEN-X3 桌面界面（Slint + 软件渲染器）
//!
//! 五页界面、软件渲染曲线、带到达时钟的收流和后台流式记录导出。
//!
//! 线程模型：
//! ```text
//! 读线程（rkx3-hid） → channel → 主线程定时器（40 ms）→ Session::on_report → 更新 UI 属性
//! ```
//! Slint 的属性只能在主线程改，所以 UI 更新与协议解析都放在主线程定时器里做。

slint::include_modules!();

mod plot;
mod export;
pub mod capture;
mod diagnostics;
mod message_detail;
mod native_dialog;

use plot::Series;

use std::cell::RefCell;
use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant};
use chrono::Timelike;

#[cfg(windows)]
struct HidWriteCompletion {
    command: u8,
    result: Result<usize, String>,
}

#[cfg(windows)]
const HID_WRITE_QUEUE_CAPACITY: usize = 128;

#[cfg(windows)]
fn frame_to_hid_report(frame: &[u8]) -> Vec<u8> {
    let mut report = vec![0u8; rkx3_hid::REPORT_LEN];
    let n = frame.len().min(64);
    report[1..1 + n].copy_from_slice(&frame[..n]);
    report
}

#[cfg(windows)]
fn spawn_hid_write_worker<F>(
    write: F,
) -> (
    std::sync::mpsc::SyncSender<Vec<u8>>,
    std::sync::mpsc::Receiver<HidWriteCompletion>,
) where
    F: Fn(&[u8]) -> Result<usize, String> + Send + 'static,
{
    let (tx, commands) = std::sync::mpsc::sync_channel::<Vec<u8>>(HID_WRITE_QUEUE_CAPACITY);
    let (completion_tx, completions) = std::sync::mpsc::channel::<HidWriteCompletion>();
    std::thread::Builder::new()
        .name("rkx3-hid-write".into())
        .spawn(move || {
            while let Ok(report) = commands.recv() {
                let command = report.get(3).copied().unwrap_or(0);
                let result = write(&report);
                if completion_tx.send(HidWriteCompletion { command, result }).is_err() {
                    break;
                }
            }
        })
        .expect("创建 HID 写线程失败");
    (tx, completions)
}

#[cfg(windows)]
fn spawn_hid_writer(
    hid: Arc<rkx3_hid::Hid>,
) -> (
    std::sync::mpsc::SyncSender<Vec<u8>>,
    std::sync::mpsc::Receiver<HidWriteCompletion>,
) {
    spawn_hid_write_worker(move |report| hid.write(report).map_err(|error| error.to_string()))
}

fn tier_adjustment_defaults(tier: &rkx3_core::tier::TierRow) -> Option<(i32, i32)> {
    if !tier.adj { return None; }
    let vmin = if tier.vmin == 0 { tier.v } else { tier.vmin };
    let vmax = if tier.vmax == 0 { tier.v } else { tier.vmax };
    let imin = if tier.imin == 0 { tier.i } else { tier.imin };
    let imax = if tier.imax == 0 { tier.i } else { tier.imax };
    Some((
        tier.v.clamp(vmin, vmax).min(i32::MAX as u32) as i32,
        tier.i.clamp(imin, imax).min(i32::MAX as u32) as i32,
    ))
}

fn fixed_tier_selection_frame(decoy: &rkx3_app::DecState, index: usize) -> Option<Vec<u8>> {
    if decoy.tiers.get(index)?.adj { return None; }
    decoy.select(index)
}

fn tier_adjustment_values(
    tier: &rkx3_core::tier::TierRow,
    requested_mv: i32,
    requested_ma: i32,
) -> Option<(u16, u16)> {
    if !tier.adj || requested_mv < 0 || requested_ma < 0 { return None; }
    let vmin = if tier.vmin == 0 { tier.v } else { tier.vmin };
    let vmax = if tier.vmax == 0 { tier.v } else { tier.vmax };
    if vmax < vmin { return None; }
    let vs = tier.vs.max(1);
    let raw_v = (requested_mv as u32).clamp(vmin, vmax);
    let rounded_v = vmin + ((raw_v - vmin + vs / 2) / vs) * vs;
    let v = if rounded_v > vmax { vmin + ((vmax - vmin) / vs) * vs } else { rounded_v };
    let mut imin = if tier.imin == 0 { tier.i } else { tier.imin };
    let mut imax = if tier.imax == 0 { tier.i } else { tier.imax };
    let current_limit = rkx3_core::tier::imax_at(tier, v);
    if current_limit > 0 { imax = imax.min(current_limit); }
    imin = imin.min(imax);
    if tier.no_i || tier.i_flat {
        return Some((v.min(u16::MAX as u32) as u16, tier.i.min(u16::MAX as u32) as u16));
    }
    if imax < imin { return None; }
    let is = tier.is.max(1);
    let raw_i = (requested_ma as u32).clamp(imin, imax);
    let rounded_i = imin + ((raw_i - imin + is / 2) / is) * is;
    let i = if rounded_i > imax { imin + ((imax - imin) / is) * is } else { rounded_i };
    Some((v.min(u16::MAX as u32) as u16, i.min(u16::MAX as u32) as u16))
}

fn parse_adjustment_texts(mv: &str, ma: &str, fixed_current: Option<i32>) -> Option<(i32, i32)> {
    let v = mv.trim().parse::<i32>().ok()?;
    let i = match fixed_current { Some(i) => i, None => ma.trim().parse::<i32>().ok()? };
    if v < 0 || i < 0 { return None; }
    Some((v, i))
}

fn tier_selection_allowed(st: &LinkState) -> bool {
    st.connected() && st.session.dec.running
}

use slint::{ComponentHandle, ModelRc, VecModel};
use rkx3_app::{Event, Phase, Session, SessionConfig};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

const MAX_RPD_IO_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const APP_VERSION_DISPLAY: &str = "0.1.2";
// 用户明确要求：捕获到的报文全部保留用于查看/导出，不再按 800 条裁剪历史。
// 成品版首次启动必须设置一个默认导出目录，供报文、曲线和检测图片导出使用。
const ENFORCE_FIRST_RUN_EXPORT_DIR: bool = true;

/// 仅 --preview-message 使用：给无设备的 UI 布局验收一条含 7 个 PDO 的
/// Source_Capabilities，复现详情内容高于视口时是否可滚动而不是被压扁。
fn preview_message_item() -> MessageItem {
    let summary = "PD 3.x · Source · 7 DO · DR1 · P1 5.00V / 3.00A · P2 9.00V / 3.00A · P3 15.00V / 3.00A · P4 20.00V / 5.00A · P5 PPS 5.00–11.00V / 5.00A · P6 PPS 5.00–16.00V / 5.00A · P7 PPS 4.50–21.00V / 5.00A";
    let hex = "55 20 3E E0 A1 20 32 01 64 1E 00 64 2E C8 00 8C 00 0A 2E C8 00 8D 00 10 48 00 2A 00 01 F4 0A 00 02 88 13 00 01 A0 01 88 13 00 01 96 2C 85 13 00 01 96 2C 85 13 00";
    MessageItem {
        number: "44".into(), elapsed: "00:02.502".into(), protocol: "PD".into(),
        name: "Source_Capabilities".into(), short_name: "Source_Capabilities".into(),
        tint: message_tint("Source_Capabilities"),
        sop: "SOP".into(), message_id: "1".into(), direction: "Source".into(),
        direction_label: "Source".into(), revision: "PD 3.x".into(), extended: "否".into(),
        voltage: "5.135V".into(), current: "0.000A".into(),
        detail: format!("{summary} · [CRC16 OK] {hex}").into(),
        crc: "CRC16 OK".into(), bytes: hex.into(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptureExportKind { PdRpd, PdCsv, CaptureCsv }

fn export_settings_path() -> Option<std::path::PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from)
        .map(|dir| dir.join("RYKEN-X3").join("export-settings.txt"))
}

fn read_export_dir_from_text(text: &str) -> Option<std::path::PathBuf> {
    text.lines().find_map(|line| line.trim().strip_prefix("export_dir="))
        .map(str::trim).filter(|value| !value.is_empty()).map(std::path::PathBuf::from)
}

fn load_default_export_dir() -> Option<std::path::PathBuf> {
    export_settings_path().and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| read_export_dir_from_text(&text)).filter(|dir| dir.is_dir())
}

fn save_default_export_dir(dir: &std::path::Path) {
    if let Some(path) = export_settings_path() {
        if let Some(parent) = path.parent() { let _ = std::fs::create_dir_all(parent); }
        let _ = std::fs::write(path, format!("export_dir={}\n", dir.display()));
    }
}

fn suggested_default_export_dir() -> std::path::PathBuf {
    std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from)
        .map(|dir| dir.join("RYKEN-X3").join("exports"))
        .unwrap_or_else(|| std::env::temp_dir().join("RYKEN-X3"))
}

fn canonical_path_key(path: &std::path::Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    resolved.to_string_lossy().replace('/', "\\").to_ascii_lowercase()
}

fn path_is_on_or_under_dir(candidate: &str, root: &str) -> bool {
    let candidate = candidate.trim_end_matches('\\');
    let root = root.trim_end_matches('\\');
    !root.is_empty() && (candidate == root
        || candidate.strip_prefix(root).is_some_and(|rest| rest.starts_with('\\')))
}

/// 选择默认导出目录前的保护：拒绝系统/程序目录、盘符根目录，并做真实写入探测。
fn validate_default_export_dir(dir: &std::path::Path) -> Result<(), String> {
    let key = canonical_path_key(dir);
    if key.is_empty() { return Err("导出目录路径为空，请选择其他文件夹。".into()); }
    let stripped = key.strip_prefix("\\\\?\\").unwrap_or(&key);
    if !stripped.contains('\\') {
        return Err("不允许直接使用磁盘根目录，请选择其他文件夹。".into());
    }
    let mut protected = Vec::new();
    for variable in ["WINDIR", "SystemRoot", "ProgramFiles", "ProgramFiles(x86)", "ProgramData"] {
        if let Some(root) = std::env::var_os(variable) {
            protected.push(canonical_path_key(std::path::Path::new(&root)));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() { protected.push(canonical_path_key(parent)); }
    }
    if protected.iter().any(|root| path_is_on_or_under_dir(&key, root)) {
        return Err("不能选择 Windows 系统目录、程序安装目录或磁盘根目录，请选择其他文件夹。".into());
    }
    if std::fs::create_dir_all(dir).is_err() {
        return Err(format!("无法创建或访问目录：{}。请选择其他文件夹。", dir.display()));
    }
    if first_writable_export_dir(vec![dir.to_path_buf()]).is_none() {
        return Err(format!("该目录不可写：{}。请选择其他文件夹。", dir.display()));
    }
    Ok(())
}

/// 文件名里的测试内容：替换 Windows 非法字符，去首尾点/空格，限制长度。
fn sanitize_export_name(input: &str) -> String {
    let mut cleaned: String = input.trim().chars()
        .map(|ch| if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') { '_' } else { ch })
        .collect();
    cleaned = cleaned.trim_matches(|ch| ch == '.' || ch == ' ').to_string();
    if cleaned.is_empty() { "未命名".into() } else { cleaned.chars().take(60).collect() }
}

fn named_capture_file(prefix: &str, stamp: &str, name: &str, ext: &str) -> String {
    format!("{prefix}-{stamp}-{}.{}", sanitize_export_name(name), ext)
}

fn normalize_sample_interval_ms(ms: u64) -> u64 {
    match ms { 5 | 10 | 20 | 100 | 1000 => ms, _ => 0 }
}

fn available_export_path(dir: &std::path::Path, filename: &str) -> std::path::PathBuf {
    let candidate = dir.join(filename);
    if !candidate.exists() { return candidate; }
    let path = std::path::Path::new(filename);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(filename);
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    for n in 2..1000 {
        let next = dir.join(if ext.is_empty() { format!("{stem}-{n}") } else { format!("{stem}-{n}.{ext}") });
        if !next.exists() { return next; }
    }
    candidate
}

#[cfg(windows)]
fn acquire_single_instance() -> Option<windows_sys::Win32::Foundation::HANDLE> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    use windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW;
    let name: Vec<u16> = "Local\\RYKEN-X3-Capture-Single-Instance\0".encode_utf16().collect();
    for _ in 0..10 {
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() { return None; }
        if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS { return Some(handle); }
        unsafe { CloseHandle(handle); }

        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot.is_null() { break; }
        let current_pid = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcessId() };
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut killed = false;
        let mut saw_process = false;
        let mut has_entry = unsafe { Process32FirstW(snapshot, &mut entry) != 0 };
        while has_entry {
            let end = entry.szExeFile.iter().position(|ch| *ch == 0).unwrap_or(entry.szExeFile.len());
            let process_name = String::from_utf16_lossy(&entry.szExeFile[..end]);
            if entry.th32ProcessID != current_pid && process_name.eq_ignore_ascii_case("RYKEN-X3.exe") {
                saw_process = true;
                let process = unsafe { OpenProcess(PROCESS_TERMINATE, 0, entry.th32ProcessID) };
                if !process.is_null() {
                    unsafe { TerminateProcess(process, 1); CloseHandle(process); }
                    killed = true;
                }
            }
            has_entry = unsafe { Process32NextW(snapshot, &mut entry) != 0 };
        }
        unsafe { CloseHandle(snapshot); }
        if !killed {
            if !saw_process {
                // 互斥锁存在但系统进程列表没有 RYKEN-X3：按残留锁恢复启动，
                // 不再把用户挡在“已经在运行”提示上。
                let recovery_name = format!("Local\\RYKEN-X3-Capture-Recovery-{}\0", current_pid);
                let recovery_name: Vec<u16> = recovery_name.encode_utf16().collect();
                let recovery = unsafe { CreateMutexW(std::ptr::null(), 0, recovery_name.as_ptr()) };
                if !recovery.is_null() { return Some(recovery); }
            }
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    let text: Vec<u16> = "RYKEN 仍有进程无法结束。\r\n\r\n请在任务管理器中结束 RYKEN-X3.exe 后再打开。\0".encode_utf16().collect();
    let caption: Vec<u16> = "RYKEN\0".encode_utf16().collect();
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), 0x40 | 0x00010000); }
    None
}

fn removal_prompt_due(enabled: bool, last_date: &str, today: &str) -> bool {
    enabled && last_date != today
}

/// 进入协议诱骗/协议检测页。移除设备提示绑定在页签入口，但每天只首次提醒；
/// 关闭提示后不自动执行任何动作，用户再自行点击“开始诱骗/开始检测”。
fn enter_protocol_tab(ui: &MainWindow, st: &mut LinkState, idx: i32) {
    ui.set_tab(idx);
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    if (idx == 1 || idx == 3)
        && removal_prompt_due(st.safety_prompt_enabled, &st.removal_prompt_date, &today)
    {
        st.removal_prompt_date = today;
        if let Err(error) = save_persisted_settings(st) {
            eprintln!("保存每日提醒日期失败：{error}");
        }
        ui.set_pre_use_prompt_open(true);
    }
}

fn open_det_emarker_confirm(ui: &MainWindow, st: &mut LinkState, purpose: DetEmarkerPrompt) {
    st.det_emarker_prompt = Some(purpose);
    st.det_emarker_input.clear();
    st.det_emarker_none_checked = false;
    st.det_emarker_note.clear();
    let (title, action) = match purpose {
        DetEmarkerPrompt::ExportImage => ("导出图片前 · eMarker 二次确认", "确认并导出"),
    };
    ui.set_det_emarker_confirm_title(title.into());
    ui.set_det_emarker_confirm_action(action.into());
    ui.set_det_emarker_confirm_input("".into());
    ui.set_det_emarker_confirm_none(false);
    ui.set_det_emarker_confirm_note("".into());
    ui.set_det_emarker_confirm_open(true);
}

fn close_det_emarker_confirm(ui: &MainWindow, st: &mut LinkState) {
    st.det_emarker_prompt = None;
    st.det_emarker_input.clear();
    st.det_emarker_none_checked = false;
    st.det_emarker_note.clear();
    ui.set_det_emarker_confirm_note("".into());
    ui.set_det_emarker_confirm_input("".into());
    ui.set_det_emarker_confirm_none(false);
    ui.set_det_emarker_confirm_open(false);
}

/// 返回 true 表示现在立刻退出事件循环（无未保存记录）；false 表示正在保存后退出（或等待已有导出结束）。
/// 供标题栏 X 使用，不再提供最小化/记住选择设置。
fn prepare_direct_close(st: &mut LinkState, close_pending: &Rc<Cell<bool>>, close_exported: &Rc<Cell<bool>>) -> bool {
    if st.export_busy {
        st.session.rec.stop();
        st.export_note = "正在等待当前导出完成，随后保存剩余记录并退出…".into();
        close_pending.set(true);
        // 当前导出完成后仍需为剩余记录再保存一次；不能直接用旧的 last_export_ok 退出。
        close_exported.set(false);
        return false;
    }
    if st.session.rec.points.is_empty() {
        if let Some(window) = st.curve_import_window.take() { let _ = window.hide(); }
        return true;
    }
    st.session.rec.stop();
    st.export_note = "正在保存记录，完成后关闭窗口…".into();
    close_pending.set(true);
    close_exported.set(false);
    false
}

fn main() -> Result<(), slint::PlatformError> {
    // Export tests keep the real records on disk, then decode and verify every row.
    if let Some((stress, dir)) = export_self_test_args() {
        if let Err(error) = selftest_export(stress, &dir) {
            eprintln!("Export self-test failed: {error}");
            std::process::exit(1);
        }
        return Ok(());
    }
    // 无界面自检：跑真机 3 秒 → 渲染曲线 → 统计彩色像素
    // 用途：证明「设备 → 会话 → 记录 → 渲染」这条链路真的产出了曲线（CI/远程排障可用）
    if std::env::args().any(|a| a == "--selftest-chart") {
        return selftest_chart();
    }

    // Windows HID allows multiple handles, but each report goes to only one reader;
    // two RYKEN-X3 instances steal packets from each other and leave holes in capture.
    #[cfg(windows)]
    let _instance_lock = match acquire_single_instance() {
        Some(handle) => handle,
        None => return Ok(()),
    };

    let ui = MainWindow::new()?;
    // Root Window 不再固定宽高（否则 Slint 的 min==max 约束会把 OS 窗口设为
    // 不可调整大小，Windows 最大化/贴靠/分屏全部失效）；提供初始尺寸后启动最大化，
    // 避免高分辨率/高 DPI 屏幕上窗口只占工作区的一部分。
    ui.window().set_size(slint::LogicalSize { width: 1280.0, height: 820.0 });
    ui.window().set_maximized(true);
    ui.window().request_redraw();
    ui.set_status("未连接".into());
    ui.set_ver(format!("v{APP_VERSION_DISPLAY}").into());

    let state = Rc::new(RefCell::new(LinkState::new()));
    if let Some(saved) = load_persisted_settings() {
        let mut st = state.borrow_mut();
        st.plot_options.visible = saved.visible;
        st.plot_options.multipliers = saved.multipliers;
        st.plot_options.fill_power = saved.fill_power;
        st.plot_options.scale = saved.scale.clamp(0.5, 4.0);
        st.det_mode = saved.det_mode.clamp(1, 4);
        st.det_emarker_index = saved.det_emarker_index.unwrap_or(if saved.det_emarker { 1 } else { 0 }).min(6);
        st.det_emarker = st.det_emarker_index != 0;
        st.det_power_bank = saved.det_power_bank;
        st.det_auto_pe = saved.det_auto_pe;
        st.safety_prompt_enabled = saved.safety_prompt_enabled;
        st.removal_prompt_date = saved.removal_prompt_date;
        st.export_dir_confirmed = saved.export_dir_confirmed;
        st.sample_ms = normalize_sample_interval_ms(saved.sample_ms);
        st.session.rec.sample_ms = st.sample_ms;
        if let Some(dir) = saved.export_dir.map(std::path::PathBuf::from).filter(|dir| dir.is_dir()) {
            st.default_export_dir = Some(dir);
        }
    }
    ui.set_sample_ms(state.borrow().sample_ms as i32);
    // 旧版 export-settings.txt 只在用户确认过目录后才会写入；有它说明不是首次设置。
    if let Some(dir) = load_default_export_dir() {
        let mut st = state.borrow_mut();
        if st.default_export_dir.is_none() { st.default_export_dir = Some(dir); }
        st.export_dir_confirmed = true;
    }
    ui.set_safety_prompt_enabled(state.borrow().safety_prompt_enabled);
    let run_args: Vec<String> = std::env::args().collect();
    let option = |name: &str| run_args.iter().position(|a| a == name).and_then(|i| run_args.get(i + 1)).cloned();
    let acceptance_seconds = option("--run-seconds").and_then(|s| s.parse::<u64>().ok());
    // 成品首次启动必须指定默认导出目录；无人值守验收/预览模式仍使用临时回退目录。
    let initial_export_dir = state.borrow().default_export_dir.clone();
    let export_dir_confirmed = state.borrow().export_dir_confirmed && initial_export_dir.is_some();
    let fallback_export_dir = suggested_default_export_dir();
    let effective_export_dir = initial_export_dir.clone().unwrap_or_else(|| fallback_export_dir.clone());
    state.borrow_mut().default_export_dir = Some(effective_export_dir.clone());
    let shown_export_dir = effective_export_dir.display().to_string();
    ui.set_export_dir_current(shown_export_dir.clone().into());
    ui.set_export_name_default_dir(shown_export_dir.into());
    let automated_preview = acceptance_seconds.is_some()
        || run_args.iter().any(|arg| arg == "--preview-message" || arg == "--preview-curve");
    ui.set_export_dir_setup_open(ENFORCE_FIRST_RUN_EXPORT_DIR && !export_dir_confirmed && !automated_preview);
    // UI 布局验收：预填一条多 PDO 的广播报文并直接打开“报文分析”页。
    if run_args.iter().any(|arg| arg == "--preview-message") {
        let mut st = state.borrow_mut();
        st.messages.push_back(preview_message_item());
        st.selected_message_number = "44".into();
        st.message_version = st.message_version.wrapping_add(1);
        drop(st);
        ui.set_tab(2);
    }
    // 无设备验收：--preview-curve <CSV/RDB> 在启动后走与导入按钮相同的独立窗口路径。
    if let Some(path) = option("--preview-curve") {
        let path = std::path::PathBuf::from(path);
        let name = path.file_name().map(|part| part.to_string_lossy().into_owned()).unwrap_or_default();
        match import_curve_file(&path) {
            Ok(points) => {
                let mut st = state.borrow_mut();
                st.curve_import_pending_name = name;
                st.pending_imported_curve = Some(points);
            }
            Err(error) => eprintln!("preview curve import failed: {error}"),
        }
    }
    if let Some(path) = option("--sequence-gaps") {
        let mut file = std::fs::File::create(path).expect("创建序号缺口日志失败");
        use std::io::Write;
        writeln!(file, "elapsed_ms,previous,current,step,missing,read_interval_ms,pump_delay_ms").expect("写入序号缺口表头失败");
        state.borrow_mut().sequence_gap_log = Some(file);
    }
    let telemetry = option("--telemetry").map(|path| {
        let mut file = std::fs::File::create(path).expect("创建验收日志失败");
        use std::io::Write;
        writeln!(file, "elapsed_ms,frames,dropped,crc_bad,retained_points,saved_points,recording,trimmed,export_busy").unwrap();
        file
    });
    let telemetry = Rc::new(RefCell::new((telemetry, 0u64)));
    let acceptance_started = Rc::new(Cell::new(false));
    let acceptance_exported = Rc::new(Cell::new(false));
    let close_pending = Rc::new(Cell::new(false));
    let close_exported = Rc::new(Cell::new(false));
    {
        let ui_weak = ui.as_weak();
        let close_pending = close_pending.clone();
        ui.window().on_close_requested(move || {
            if close_pending.get() {
                // A save is in progress; the timer will exit when it finishes.
                return slint::CloseRequestResponse::KeepWindowShown;
            }
            if let Some(ui) = ui_weak.upgrade() {
                // 从任务栏关闭最小化窗口时先把窗口拉回来，否则确认框会画在看不见的窗口里。
                ui.window().set_minimized(false);
                ui.set_exit_dialog_open(true);
            }
            slint::CloseRequestResponse::KeepWindowShown
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_exit_dialog_cancel(move || {
            if let Some(ui) = ui_weak.upgrade() { ui.set_exit_dialog_open(false); }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_exit_dialog_minimize(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_exit_dialog_open(false);
                ui.window().set_minimized(true);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let close_pending = close_pending.clone();
        let close_exported = close_exported.clone();
        ui.on_exit_dialog_exit(move || {
            let mut st = state.borrow_mut();
            if close_pending.get() { return; }
            st.stop_protocol_tasks_on_exit();
            let Some(ui) = ui_weak.upgrade() else { return; };
            ui.set_exit_dialog_open(false);
            if prepare_direct_close(&mut st, &close_pending, &close_exported) {
                let _ = ui.window().hide();
                let _ = slint::quit_event_loop();
            }
        });
    }

    // 默认自动发现并连接设备；纯 UI 调试可显式传 --no-device。
    #[cfg(windows)]
    {
        let st = state.clone();
        if !std::env::args().any(|arg| arg == "--no-device") {
            let mut st = st.borrow_mut();
            st.auto_connect_enabled = true;
            match st.try_open() {
                DeviceOpen::Streaming => {
                    st.begin();
                    ui.set_status("连接中…".into());
                }
                DeviceOpen::Iap => {
                    st.session.mark_iap();
                    ui.set_status("IAP 模式".into());
                }
                DeviceOpen::Unavailable => {}
            }
        }
    }

    // 协议名（core 里的唯一来源，别在 UI 里另抄一份）
    let proto_names: Vec<slint::SharedString> = rkx3_core::DEC_NAMES[1..]
        .iter()
        .map(|s| (*s).into())
        .collect();
    ui.set_proto_names(ModelRc::new(VecModel::from(proto_names)));

    // 页签：未通过首次安全授权时，点击协议诱骗 / 协议检测卡片先弹首次使用确认。
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_tab_clicked(move |idx| {
            let mut st = state.borrow_mut();
            if idx == 1 || idx == 3 {
                let sn = st.session.info.as_ref().filter(|info| info.crc_ok).map(|info| info.sn.clone()).unwrap_or_default();
                if sn.is_empty() {
                    // A first-use safety acknowledgement is SN-bound; without a
                    // connected device and valid INFO, opening it can only confuse
                    // the user into thinking the license file was lost.
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_status("未连接设备：可查看协议页；连接并读取 INFO 后才需要安全确认。".into());
                        ui.set_tab(idx);
                    }
                    return;
                }
                if !license_matches_sn(&sn) {
                    st.safety_pending = if idx == 1 { 11 } else { 12 };
                    if let Some(ui) = ui_weak.upgrade() {
                        set_safety_context(&ui, &sn);
                        ui.set_safety_requires_text(true);
                        ui.set_safety_title("首次使用确认".into());
                        ui.set_safety_notice(rkx3_app::safety::GATE_NOTICE.into());
                        ui.set_safety_error(if sn.is_empty() { "请先连接并读取设备 INFO。".into() } else { "首次使用请抄写完整安全声明，并在末尾追加 SN + HHmm。".into() });
                        ui.set_safety_input("".into());
                        ui.set_safety_open(true);
                    }
                    return;
                }
            }
            if let Some(ui) = ui_weak.upgrade() {
                if idx == 1 || idx == 3 {
                    enter_protocol_tab(&ui, &mut st, idx);
                } else {
                    ui.set_tab(idx);
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_pre_use_prompt_close(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_pre_use_prompt_open(false);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_safety_prompt_toggle(move |enabled| {
            let mut st = state.borrow_mut();
            st.safety_prompt_enabled = enabled;
            let _ = save_persisted_settings(&st);
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_safety_prompt_enabled(enabled);
            }
        });
    }
    {
        let state = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_advanced_lock(move || {
            let mut st = state.borrow_mut();
            st.diagnostics.lock();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_advanced_unlocked(false);
                ui.set_advanced_input("".into());
                ui.set_operation_log("".into());
                ui.set_runtime_log("".into());
            }
        });
    }

    // 诱骗：切协议
    {
        let state = state.clone();
        ui.on_proto_picked(move |p| {
            let mut st = state.borrow_mut();
            let next_proto = (p as u8).clamp(1, 13);
            st.switch_decoy_protocol(next_proto);
            st.sync_decoy = true;
        });
    }

    // 诱骗：开关
    {
        let state = state.clone();
        ui.on_decoy_toggle(move || {
            state.borrow_mut().toggle_decoy();
        });
    }

    // 诱骗：选档
    {
        let state = state.clone();
        ui.on_release_decoy(move || {
            let mut st = state.borrow_mut();
            if !st.session.dec.running || !st.connected() {
                st.session.dec.note = "当前没有运行中的诱骗。".into();
                st.sync_decoy = true;
                return;
            }
            let command = st.session.dec.dec_frame(false);
            st.session.outbox.push(command);
            if st.flush_outbox() {
                st.session.dec.set_running(false);
                st.session.dec.note = "诱骗停止请求已发送；其他并行任务继续运行。".into();
            }
            st.sync_decoy = true;
        });
    }

    // 诱骗：选档
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_tier_picked(move |idx| {
            let mut st = state.borrow_mut();
            if !tier_selection_allowed(&st) || !st.session.dec.tiers_owned() { return; }
            if let Some(tier) = st.session.dec.tiers.get(idx as usize).cloned() {
                if let Some((v, i)) = tier_adjustment_defaults(&tier) {
                    st.selected_decoy_tier = idx as i32;
                    st.decoy_adjust_v = v;
                    st.decoy_adjust_i = i;
                } else {
                    st.selected_decoy_tier = idx as i32;
                    if let Some(frame) = fixed_tier_selection_frame(&st.session.dec, idx as usize) {
                        st.session.outbox.push(frame);
                        st.flush_outbox();
                    }
                }
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_decoy_selected_tier(st.selected_decoy_tier);
                ui.set_decoy_adjust_v(st.decoy_adjust_v);
                ui.set_decoy_adjust_i(st.decoy_adjust_i);
                ui.set_decoy_adjust_v_text(st.decoy_adjust_v.to_string().into());
                ui.set_decoy_adjust_i_text(st.decoy_adjust_i.to_string().into());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_adjust_slide_picked(move |axis, value| {
            let mut st = state.borrow_mut();
            if axis == 0 { st.decoy_adjust_v = value; } else if axis == 1 { st.decoy_adjust_i = value; }
            if let Some(ui) = ui_weak.upgrade() {
                if axis == 0 {
                    ui.set_decoy_adjust_v(st.decoy_adjust_v);
                    ui.set_decoy_adjust_v_text(st.decoy_adjust_v.to_string().into());
                } else if axis == 1 {
                    ui.set_decoy_adjust_i(st.decoy_adjust_i);
                    ui.set_decoy_adjust_i_text(st.decoy_adjust_i.to_string().into());
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_adjust_text_picked(move |axis, value| {
            let mut st = state.borrow_mut();
            if let Ok(parsed) = value.parse::<i32>() {
                if axis == 0 { st.decoy_adjust_v = parsed; } else if axis == 1 { st.decoy_adjust_i = parsed; }
            }
            if let Some(ui) = ui_weak.upgrade() {
                if axis == 0 { ui.set_decoy_adjust_v(st.decoy_adjust_v); }
                else if axis == 1 { ui.set_decoy_adjust_i(st.decoy_adjust_i); }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_adjust_picked(move |idx, requested_mv, requested_ma| {
            let mut st = state.borrow_mut();
            let Some(tier) = st.session.dec.tiers.get(idx as usize).cloned() else { return };
            if !tier_selection_allowed(&st) || !st.session.dec.tiers_owned() || idx != st.selected_decoy_tier { return; }
            let parsed = if tier.no_i {
                parse_adjustment_texts(&requested_mv, "", Some(st.decoy_adjust_i))
            } else {
                parse_adjustment_texts(&requested_mv, &requested_ma, None)
            };
            let values = parsed.and_then(|(v, i)| tier_adjustment_values(&tier, v, i));
            let Some((mv, ma)) = values else {
                st.session.dec.note = "输入无效：电压/电流需为非负整数，未下发。".into();
                return;
            };
            if let Some(frame) = st.session.dec.select_adj(idx as usize, mv, ma) {
                st.session.outbox.push(frame);
                st.flush_outbox();
                st.selected_decoy_tier = idx;
                st.decoy_adjust_v = mv as i32;
                st.decoy_adjust_i = ma as i32;
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_decoy_adjust_v(mv as i32);
                    ui.set_decoy_adjust_i(ma as i32);
                    ui.set_decoy_adjust_v_text(mv.to_string().into());
                    ui.set_decoy_adjust_i_text(ma.to_string().into());
                }
            }
        });
    }

    // 检测：模式
    {
        let state = state.clone();
        ui.on_det_mode_picked(move |m| {
            let mut st = state.borrow_mut();
            st.det_mode = m.clamp(1, 4) as u8;
            let _ = save_persisted_settings(&st);
        });
    }
    {
        let state = state.clone();
        ui.on_det_emarker_picked(move |marker| {
            let mut st = state.borrow_mut();
            let options = st.emarker_options();
            st.det_emarker_index = options.get(marker.max(0) as usize).map(|(index, _)| *index).unwrap_or(0);
            st.det_emarker = st.det_emarker_index != 0;
            let _ = save_persisted_settings(&st);
        });
    }
    {
        let state = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_det_emarker_confirm_input_edited(move |text| {
            let mut st = state.borrow_mut();
            st.det_emarker_input = text.to_string();
            if !normalize_emarker_input(&st.det_emarker_input).is_empty() && st.det_emarker_none_checked {
                st.det_emarker_none_checked = false;
                if let Some(ui) = ui_weak.upgrade() { ui.set_det_emarker_confirm_none(false); }
            }
            if !st.det_emarker_note.is_empty() {
                st.det_emarker_note.clear();
                if let Some(ui) = ui_weak.upgrade() { ui.set_det_emarker_confirm_note("".into()); }
            }
        });
    }
    {
        let state = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_det_emarker_confirm_none_toggled(move |checked| {
            let mut st = state.borrow_mut();
            st.det_emarker_none_checked = checked;
            if checked {
                // 输入框与“确认无 eMarker”二选一。
                st.det_emarker_input.clear();
                if let Some(ui) = ui_weak.upgrade() { ui.set_det_emarker_confirm_input("".into()); }
            }
            if !st.det_emarker_note.is_empty() {
                st.det_emarker_note.clear();
                if let Some(ui) = ui_weak.upgrade() { ui.set_det_emarker_confirm_note("".into()); }
            }
        });
    }
    {
        let state = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_det_emarker_confirm_cancel(move || {
            let Some(ui) = ui_weak.upgrade() else { return; };
            let mut st = state.borrow_mut();
            close_det_emarker_confirm(&ui, &mut st);
        });
    }
    {
        let state = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_det_emarker_confirm_submit(move || {
            let Some(ui) = ui_weak.upgrade() else { return; };
            let mut st = state.borrow_mut();
            if st.det_emarker_prompt.is_none() { return; }
            let input = ui.get_det_emarker_confirm_input().to_string();
            let confirmed_none = ui.get_det_emarker_confirm_none();
            let label = match resolve_emarker_confirmation(&input, confirmed_none) {
                Ok(label) => label,
                Err(message) => {
                    st.det_emarker_note = message.clone();
                    ui.set_det_emarker_confirm_note(message.into());
                    return;
                }
            };
            close_det_emarker_confirm(&ui, &mut st);
            if let Some(run) = st.det_run.as_mut() {
                // 只补 eMarker 字段，其余仍是“开始检测时”的快照。
                run.emarker_text = label;
            } else {
                st.det_run = Some(st.detection_image_settings(label));
            }
            let settings = st.det_run.clone().expect("detection settings snapshot");
            drop(st);
            run_detection_export(&state, &ui_weak, settings);
        });
    }

    // 检测参数：只影响下一次检测，运行期间冻结。
    {
        let state = state.clone();
        ui.on_det_options_picked(move |bank, pe| {
            let mut st = state.borrow_mut();
            if !st.session.det.running {
                st.det_power_bank = bank;
                st.det_auto_pe = pe;
                let _ = save_persisted_settings(&st);
            }
        });
    }

    // 检测：开关
    {
        let state = state.clone();
        ui.on_det_toggle(move || {
            let mut st = state.borrow_mut();
            if !st.connected() || st.session.det.running {
                st.toggle_detection();
                return;
            }
            // eMarker 二次确认只在导出图片时做，只测不导出不打扰。
            // 开始检测只保存设置快照；NO eMarker 的快照暂存空描述，导出前再确认。
            let label = st.emarker_label(st.det_emarker_index);
            st.begin_detection_with_emarker(label);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_safety_cancel(move || {
            let mut st = state.borrow_mut();
            st.safety_pending = 0;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_safety_input("".into());
                ui.set_safety_error("".into());
                ui.set_safety_open(false);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_safety_submit(move || {
            let Some(ui) = ui_weak.upgrade() else { return; };
            let input = ui.get_safety_input().to_string();
            let mut st = state.borrow_mut();
            let pending = st.safety_pending;
            if pending != 11 && pending != 12 { return; }
            let bypass = is_debug_bypass(&input);
            let sn = st.session.info.as_ref().filter(|info| info.crc_ok).map(|info| info.sn.clone()).unwrap_or_default();
            if !bypass {
                if sn.is_empty() {
                    ui.set_safety_error("请先连接并读取有效的设备 SN。".into());
                    return;
                }
                let now = chrono::Local::now();
                let candidates = rkx3_app::safety::time_candidates(now.hour(), now.minute(), rkx3_app::safety::GATE_TOLERANCE_MIN);
                let result = rkx3_app::safety::verify_gate1(&input, &sn, &candidates);
                if !result.ok {
                    ui.set_safety_error(result.msg.into());
                    return;
                }
                if let Err(error) = save_license(&sn) {
                    ui.set_safety_error(error.into());
                    return;
                }
            }
            st.safety_pending = 0;
            ui.set_safety_input("".into());
            ui.set_safety_error("".into());
            ui.set_safety_open(false);
            // 首次授权通过后进入对应页面；移除设备提示在页签入口按每天首次规则提醒。
            let target = if pending == 11 { 1 } else { 3 };
            enter_protocol_tab(&ui, &mut st, target);
        });
    }
    {
        let state = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_det_export_image(move || {
            let mut st = state.borrow_mut();
            let detected = st.session.det.tiles.len();
            if detected == 0 {
                st.det_export_note = "还没有有效检测结果，完成检测后可导出图片。".into();
                return;
            }
            if st.det_run.is_none() {
                let label = st.emarker_label(st.det_emarker_index);
                st.det_run = Some(st.detection_image_settings(label));
            }
            let needs_confirmation = st.det_run.as_ref().is_some_and(detection_needs_emarker_confirmation);
            if needs_confirmation {
                // NO eMarker 只有在导出图片时才要求二次验证；只测不导出不打扰。
                if let Some(ui) = ui_weak.upgrade() {
                    open_det_emarker_confirm(&ui, &mut st, DetEmarkerPrompt::ExportImage);
                }
                return;
            }
            let settings = st.det_run.clone().expect("detection settings snapshot");
            drop(st);
            run_detection_export(&state, &ui_weak, settings);
        });
    }
    {
        let state = state.clone();
        ui.on_det_tile_picked(move |key| {
            let mut st = state.borrow_mut();
            st.det_detail_open = true;
            st.det_detail_key = key.to_string();
            st.det_detail_note.clear();
            if key == "pd" {
                if !st.connected() {
                    st.det_detail_note = "设备未连接，无法查询 PD 档位。".into();
                } else if st.session.det.pd_len.is_none() {
                    st.det_detail_note = "设备未提供档位数量（缺少检测汇总 0x0E）。".into();
                } else if st.det_detail_query_pending {
                    st.det_detail_note = "PD 档位查询中…".into();
                } else {
                    st.det_detail_note = "正在向测试仪查询 PD 电压/电流档位…".into();
                    st.begin_pd_detail_query();
                }
            }
        });
    }
    {
        let state = state.clone();
        ui.on_det_detail_close(move || {
            let mut st = state.borrow_mut();
            st.det_detail_open = false;
            st.det_detail_key.clear();
        });
    }
    {
        let state = state.clone();
        ui.on_offline_list(move || state.borrow_mut().request_offline_list());
    }
    {
        let state = state.clone();
        ui.on_offline_fetch(move |index| state.borrow_mut().request_offline_file(index));
    }

    // 设置：记录采样间隔
    {
        let state = state.clone();
        ui.on_sample_picked(move |ms| {
            let mut st = state.borrow_mut();
            let ms = normalize_sample_interval_ms(ms as u64);
            st.sample_ms = ms;
            let _ = save_persisted_settings(&st);
            let label = if ms == 0 { "原生 Max".to_string() } else { format!("{} SPS", 1000 / ms) };
            if !st.session.rec.recording && st.session.rec.points.is_empty() {
                st.session.rec.sample_ms = ms;
                st.export_note = format!("记录采样间隔已设为 {label}");
            } else {
                st.export_note = format!("下一次开始新记录使用 {label}；当前记录间隔保持不变。");
            }
        });
    }

    // 设置：导出 CSV（后台流式写盘，不阻塞实时帧泵）
    {
        let state = state.clone();
        ui.on_export_csv(move || {
            let initial_dir = default_export_directory().ok();
            let filename = format!("RYKEN-X3-{}.csv", chrono::Local::now().format("%Y%m%d-%H%M%S"));
            match native_dialog::save("导出曲线 CSV", &filename, native_dialog::CSV_FILTER, "csv", initial_dir.as_deref()) {
                Ok(Some(mut path)) => {
                    if !path.extension().and_then(|value| value.to_str()).is_some_and(|value| value.eq_ignore_ascii_case("csv")) {
                        path.set_extension("csv");
                    }
                    let mut st = state.borrow_mut();
                    st.record_file_action("选择导出曲线 CSV", path.clone());
                    st.queue_export(vec![export::Format::Csv], false, false, Some(path));
                }
                Ok(None) => {}
                Err(error) => state.borrow_mut().export_note = format!("无法打开 CSV 保存对话框：{error}"),
            }
        });
    }

    // 设置：导出 RDB
    {
        let state = state.clone();
        ui.on_export_rdb(move || {
            let initial_dir = default_export_directory().ok();
            let filename = format!("RYKEN-X3-{}.rdb", chrono::Local::now().format("%Y%m%d-%H%M%S"));
            match native_dialog::save("导出曲线 RDB", &filename, native_dialog::RDB_FILTER, "rdb", initial_dir.as_deref()) {
                Ok(Some(mut path)) => {
                    if !path.extension().and_then(|value| value.to_str()).is_some_and(|value| value.eq_ignore_ascii_case("rdb")) {
                        path.set_extension("rdb");
                    }
                    let mut st = state.borrow_mut();
                    st.record_file_action("选择导出曲线 RDB", path.clone());
                    st.queue_export(vec![export::Format::Rdb], false, false, Some(path));
                }
                Ok(None) => {}
                Err(error) => state.borrow_mut().export_note = format!("无法打开 RDB 保存对话框：{error}"),
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_curve_import(move || {
            let Some(ui) = ui_weak.upgrade() else { return; };
            let previous = std::path::PathBuf::from(ui.get_curve_import_path().to_string());
            let initial_dir = previous.parent().filter(|parent| parent.is_dir()).map(|parent| parent.to_path_buf());
            match native_dialog::open("导入曲线", native_dialog::CURVE_FILTER, initial_dir.as_deref()) {
                Ok(Some(path)) => {
                    let text = path.to_string_lossy().into_owned();
                    ui.set_curve_import_path(text.clone().into());
                    let mut st = state.borrow_mut();
                    st.record_file_action("选择导入曲线", path.clone());
                    st.queue_curve_import(text);
                }
                Ok(None) => {}
                Err(error) => state.borrow_mut().curve_import_note = format!("无法打开文件选择对话框：{error}"),
            }
        });
    }

    // PDO 查询：单次开闸查询；仅本次打开的闸门由查询流程负责自动关闭。
    {
        let state = state.clone();
        ui.on_pdo_query(move || {
            let mut st = state.borrow_mut();
            if st.pdo_query_busy { return; }
            if !st.connected() {
                st.pdo_note = "未连接设备，无法查询 PDO。".into();
                st.pdo_window_open = true;
                return;
            }
            let now_ms = st.now();
            st.pdo_window_open = true;
            st.pdo_table = None;
            st.pdo_note = "正在等待设备 0x17 回包；超时会自动关闭本次打开的闸门。".into();
            st.pdo_query_busy = true;
            st.pdo_query_pending = true;
            st.pdo_gate_owned = !st.capture_on || st.capture_mode != 0;
            st.pdo_deadline_ms = now_ms.saturating_add(2200);
            st.pdo_close_gate_at_ms = None;
            if st.pdo_gate_owned {
                st.session.outbox.push(rkx3_core::frames::gate_on(0));
                if !st.flush_outbox() {
                    st.pdo_query_pending = false;
                    st.pdo_close_gate_at_ms = Some(now_ms);
                    st.pdo_note = format!("开闸命令发送状态不确定；正在重试关闸。{}", st.capture_note);
                    return;
                }
            }
            st.session.outbox.push(rkx3_core::frames::pdo_query());
            if !st.flush_outbox() {
                st.pdo_query_pending = false;
                if st.pdo_gate_owned {
                    st.pdo_close_gate_at_ms = Some(now_ms);
                    st.pdo_note = format!("查询命令发送失败；正在关闭本次打开的闸门。{}", st.capture_note);
                } else {
                    st.pdo_query_busy = false;
                    st.pdo_note = st.capture_note.clone();
                }
            }
        });
    }
    {
        let state = state.clone();
        ui.on_pdo_close(move || state.borrow_mut().pdo_window_open = false);
    }

    // 协议分析：监听开关独立于实时测量记录。
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_capture_toggle(move || {
            let mut st = state.borrow_mut();
            if st.capture_on {
                let mode = st.capture_mode;
                let shared_pd_user = mode == 0 && (st.session.det.running || st.pdo_query_busy);
                if !shared_pd_user {
                    st.session.outbox.push(rkx3_core::frames::gate_off_for(mode));
                }
                if st.flush_outbox() {
                    st.capture_on = false;
                    st.session.measurement_watchdog_paused = false;
                    st.extended_assembler.clear();
                    st.capture_note = if shared_pd_user {
                        "已停止本地报文收集；其他并行任务继续运行，共用的 PD 上报保持开启。".into()
                    } else {
                        "停止监听请求已发送；其他设备任务继续运行。列表保留，等待设备响应。".into()
                    };
                    if st.queue_measurement_resume() { st.flush_outbox(); }
                }
            } else if !st.connected() {
                st.capture_note = "请先连接设备，再开始抓包。".into();
            } else if st.rpd_busy {
                st.capture_note = "文件操作正在进行，请稍候。".into();
            } else {
                let mode = st.capture_mode;
                st.session.outbox.push(rkx3_core::frames::gate_on(mode));
                if st.flush_outbox() {
                    st.capture_on = true;
                    st.session.measurement_watchdog_paused = true;
                    st.pd_rx_30_reports = 0;
                    st.pd_rx_30_decoded = 0;
                    st.pd_rx_30_rejected = 0;
                    st.pd_rx_30_reject_samples = 0;
                    st.extended_assembler.clear();
                    st.capture_started_ms = st.now();
                    st.capture_note = format!("{} 监听请求已发送；等待设备响应。",
                        ["PD", "UFCS", "SVOOC（实验）", "SCP（实验）"][mode as usize]);
                }
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_capturing(st.capture_on);
                ui.set_capture_note(st.capture_note.clone().into());
                ui.set_offline_note(st.offline_note.clone().into());
                ui.set_offline_enabled(st.connected());
                if st.offline_version != st.last_offline_version {
                    st.last_offline_version = st.offline_version;
                    let items = st.offline_files.iter().map(|file| OfflineFileItem {
                        name: file.name.clone().into(),
                        details: format!("{} 点 · {} ms/点 · {:.2} h", file.points, file.interval_ms,
                            file.points as f64 * file.interval_ms as f64 / 3_600_000.0).into(),
                    }).collect::<Vec<_>>();
                    ui.set_offline_files(ModelRc::new(VecModel::from(items)));
                }
            }
        });
    }
    {
        let state = state.clone();
        ui.on_metric_picked(move |metric| state.borrow_mut().select_metric(metric));
    }
    {
        let state = state.clone();
        ui.on_metric_double_clicked(move |_metric| state.borrow_mut().clear_metric_marker());
    }
    {
        let state = state.clone();
        ui.on_plot_pointer(move |action, x| state.borrow_mut().plot_pointer(action, x));
    }
    {
        let state = state.clone();
        ui.on_data_line_pointer(move |action, x| state.borrow_mut().data_line_pointer(action, x));
    }
    {
        let state = state.clone();
        ui.on_plot_scroll(move |x, delta| {
            let mut st = state.borrow_mut();
            st.plot_scroll(x, delta);
            let _ = save_persisted_settings(&st);
        });
    }
    {
        let state = state.clone();
        ui.on_plot_reset(move || {
            let mut st = state.borrow_mut();
            st.reset_plot();
        });
    }
    {
        let state = state.clone();
        ui.on_measurement_toggle(move || state.borrow_mut().toggle_measurement());
    }
    {
        let state = state.clone();
        ui.on_measurement_dialog_close(move || {
            state.borrow_mut().measurement_dialog_open = false;
        });
    }
    {
        let state = state.clone();
        ui.on_plot_toggle(move |index| {
            let mut st = state.borrow_mut();
            if (0..6).contains(&index) {
                st.plot_options.visible[index as usize] = !st.plot_options.visible[index as usize];
            } else if index == 6 { st.plot_options.fill_power = !st.plot_options.fill_power; }
            let _ = save_persisted_settings(&st);
        });
    }
    {
        let state = state.clone();
        ui.on_plot_axis(move |index, delta| {
            let mut st = state.borrow_mut();
            if let Some(value) = st.plot_options.multipliers.get_mut(index as usize) {
                *value = ((*value + delta) * 100.0).round().clamp(100.0, 400.0) / 100.0;
            }
            let _ = save_persisted_settings(&st);
        });
    }
    {
        let state = state.clone();
        ui.on_overview_pointer(move |action, x| state.borrow_mut().overview_pointer(action, x));
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_capture_clear(move || {
            let mut st = state.borrow_mut();
            st.clear_capture_history();
            st.capture_note = "抓包列表和 PD 导出记录已清空。".into();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_capture_note(st.capture_note.clone().into());
                ui.set_selected_message_number("".into());
                ui.set_selected_message_detail("".into());
                ui.set_selected_message_title("".into());
                ui.set_selected_message_fields(ModelRc::new(VecModel::from(Vec::<DetDetailItem>::new())));
                ui.set_selected_message_rows(ModelRc::new(VecModel::from(Vec::<MessageDetailRow>::new())));
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_message_picked(move |number| {
            let mut st = state.borrow_mut();
            let number = number.to_string();
            if st.messages.iter().any(|message| message.number.as_str() == number) {
                st.selected_message_number = number.clone();
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_selected_message_number(number.into());
                    ui.set_selected_message_detail(st.selected_message_detail().into());
                    ui.set_selected_message_title(st.selected_message_title().into());
                    ui.set_selected_message_fields(ModelRc::new(VecModel::from(st.selected_message_fields())));
                    ui.set_selected_message_rows(ModelRc::new(VecModel::from(st.selected_message_rows())));
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_rpd_export(move || {
            let Some(ui) = ui_weak.upgrade() else { return; };
            let mut st = state.borrow_mut();
            if st.capture_mode != 0 { st.capture_note = "仅 PD 抓包可导出为 .rpd。".into(); return; }
            if st.rpd_busy || st.curve_import_busy || st.export_busy { st.capture_note = "文件操作正在进行，请稍候。".into(); return; }
            if st.pd_records.is_empty() { st.capture_note = "没有可导出的 PD 记录。".into(); return; }
            let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
            st.pending_capture_export = Some(CaptureExportKind::PdRpd);
            let dir = st.default_export_dir.clone().or_else(load_default_export_dir).unwrap_or_else(suggested_default_export_dir);
            ui.set_export_name_prefix("PD".into());
            ui.set_export_name_ext("rpd".into());
            ui.set_export_name_stamp(stamp.into());
            ui.set_export_name_input("".into());
            ui.set_export_name_note("".into());
            ui.set_export_name_default_dir(dir.display().to_string().into());
            ui.set_export_name_open(true);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_pd_csv_export(move || {
            let Some(ui) = ui_weak.upgrade() else { return; };
            let mut st = state.borrow_mut();
            if st.rpd_busy || st.curve_import_busy || st.export_busy { st.capture_note = "文件操作正在进行，请稍候。".into(); return; }
            let (kind, prefix) = match st.capture_mode {
                0 if st.pd_records.is_empty() => { st.capture_note = "没有可导出的 PD 记录。".into(); return; }
                0 => (CaptureExportKind::PdCsv, "PD"),
                1 if st.messages.is_empty() => { st.capture_note = "没有可导出的抓包报文。".into(); return; }
                1 => (CaptureExportKind::CaptureCsv, "UFCS"),
                2 if st.messages.is_empty() => { st.capture_note = "没有可导出的抓包报文。".into(); return; }
                2 => (CaptureExportKind::CaptureCsv, "SVOOC"),
                _ if st.messages.is_empty() => { st.capture_note = "没有可导出的抓包报文。".into(); return; }
                _ => (CaptureExportKind::CaptureCsv, "SCP"),
            };
            let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
            st.pending_capture_export = Some(kind);
            let dir = st.default_export_dir.clone().or_else(load_default_export_dir).unwrap_or_else(suggested_default_export_dir);
            ui.set_export_name_prefix(prefix.into());
            ui.set_export_name_ext("csv".into());
            ui.set_export_name_stamp(stamp.into());
            ui.set_export_name_input("".into());
            ui.set_export_name_note("".into());
            ui.set_export_name_default_dir(dir.display().to_string().into());
            ui.set_export_name_open(true);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_export_name_cancel(move || {
            let Some(ui) = ui_weak.upgrade() else { return; };
            state.borrow_mut().pending_capture_export = None;
            ui.set_export_name_open(false);
            ui.set_export_name_note("".into());
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_export_name_save_default(move || {
            let Some(ui) = ui_weak.upgrade() else { return; };
            let name = ui.get_export_name_input().to_string();
            if name.trim().is_empty() {
                ui.set_export_name_note("请先填写测试内容或设备名称（例如：小米120瓦）。".into());
                return;
            }
            let Some(kind) = state.borrow().pending_capture_export else { return; };
            let prefix = ui.get_export_name_prefix().to_string();
            let ext = ui.get_export_name_ext().to_string();
            let stamp = ui.get_export_name_stamp().to_string();
            let filename = named_capture_file(&prefix, &stamp, &name, &ext);
            let mut st = state.borrow_mut();
            let Some(dir) = st.default_export_dir.clone().or_else(load_default_export_dir) else {
                ui.set_export_name_note("尚未设置默认导出目录；请用“选择保存位置…”或重启后设置。".into());
                return;
            };
            if let Err(error) = std::fs::create_dir_all(&dir) {
                ui.set_export_name_note(format!("默认导出目录不可用：{error}").into());
                return;
            }
            let path = available_export_path(&dir, &filename);
            st.record_file_action("选择导出抓包文件", path.clone());
            match kind { CaptureExportKind::PdRpd => st.queue_rpd_export(path), _ => st.queue_pd_csv_export(path) }
            st.pending_capture_export = None;
            let note = st.capture_note.clone();
            ui.set_export_name_open(false);
            ui.set_capture_note(note.into());
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_export_name_save_as(move || {
            let Some(ui) = ui_weak.upgrade() else { return; };
            let name = ui.get_export_name_input().to_string();
            if name.trim().is_empty() {
                ui.set_export_name_note("请先填写测试内容或设备名称（例如：小米120瓦）。".into());
                return;
            }
            let Some(kind) = state.borrow().pending_capture_export else { return; };
            let prefix = ui.get_export_name_prefix().to_string();
            let ext = ui.get_export_name_ext().to_string();
            let stamp = ui.get_export_name_stamp().to_string();
            let filename = named_capture_file(&prefix, &stamp, &name, &ext);
            let initial = state.borrow().default_export_dir.clone().or_else(load_default_export_dir).unwrap_or_else(suggested_default_export_dir);
            let (title, filter) = match kind {
                CaptureExportKind::PdRpd => ("导出 PD 抓包 RPD", native_dialog::RPD_FILTER),
                CaptureExportKind::PdCsv => ("导出 PD 抓包 CSV", native_dialog::PD_CSV_FILTER),
                CaptureExportKind::CaptureCsv => ("导出抓包报文 CSV（UFCS 等）", native_dialog::CAPTURE_CSV_FILTER),
            };
            match native_dialog::save(title, &filename, filter, &ext, Some(initial.as_path())) {
                Ok(Some(mut path)) => {
                    if !path.extension().and_then(|value| value.to_str()).is_some_and(|value| value.eq_ignore_ascii_case(&ext)) {
                        path.set_extension(&ext);
                    }
                    let mut st = state.borrow_mut();
                    st.record_file_action("选择导出抓包文件", path.clone());
                    match kind { CaptureExportKind::PdRpd => st.queue_rpd_export(path), _ => st.queue_pd_csv_export(path) }
                    st.pending_capture_export = None;
                    let note = st.capture_note.clone();
                    ui.set_export_name_open(false);
                    ui.set_capture_note(note.into());
                }
                Ok(None) => {}
                Err(error) => ui.set_export_name_note(format!("无法打开保存对话框：{error}").into()),
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_export_dir_choose(move || {
            let Some(ui) = ui_weak.upgrade() else { return; };
            let was_setup = ui.get_export_dir_setup_open();
            ui.set_export_dir_note("".into());
            match native_dialog::pick_folder("选择默认导出目录") {
                Ok(Some(dir)) => {
                    if let Err(error) = validate_default_export_dir(&dir) {
                        ui.set_export_dir_note(error.into());
                        return;
                    }
                    let mut st = state.borrow_mut();
                    st.default_export_dir = Some(dir.clone());
                    st.export_dir_confirmed = true;
                    save_default_export_dir(&dir);
                    if let Err(error) = save_persisted_settings(&st) {
                        ui.set_export_dir_note(format!("默认导出目录选择成功，但设置保存失败：{error}").into());
                        return;
                    }
                    drop(st);
                    let text = dir.display().to_string();
                    ui.set_export_dir_current(text.clone().into());
                    ui.set_export_name_default_dir(text.into());
                    ui.set_export_dir_note("".into());
                    ui.set_export_dir_setup_open(false);
                }
                Ok(None) => ui.set_export_dir_note(if was_setup {
                    "尚未选择目录；请选择文件夹，或点“使用默认目录”。".into()
                } else {
                    "未更改默认导出目录。".into()
                }),
                Err(error) => ui.set_export_dir_note(format!("无法选择文件夹：{error}").into()),
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_export_dir_use_default(move || {
            let Some(ui) = ui_weak.upgrade() else { return; };
            let dir = suggested_default_export_dir();
            if let Err(error) = validate_default_export_dir(&dir) {
                ui.set_export_dir_note(error.into());
                return;
            }
            let mut st = state.borrow_mut();
            st.default_export_dir = Some(dir.clone());
            st.export_dir_confirmed = true;
            save_default_export_dir(&dir);
            if let Err(error) = save_persisted_settings(&st) {
                ui.set_export_dir_note(format!("默认目录选择成功，但设置保存失败：{error}").into());
                return;
            }
            drop(st);
            let text = dir.display().to_string();
            ui.set_export_dir_current(text.clone().into());
            ui.set_export_name_default_dir(text.into());
            ui.set_export_dir_note("".into());
            ui.set_export_dir_setup_open(false);
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_rpd_import(move |typed| {
            let previous = std::path::PathBuf::from(typed.to_string());
            let initial_dir = previous.parent().filter(|parent| parent.is_dir()).map(|parent| parent.to_path_buf());
            match native_dialog::open("导入 RPD 报文", native_dialog::RPD_FILTER, initial_dir.as_deref()) {
                Ok(Some(path)) => {
                    let text = path.to_string_lossy().into_owned();
                    let mut st = state.borrow_mut();
                    st.record_file_action("选择导入 RPD 报文", path.clone());
                    st.queue_rpd_import(text.clone());
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_rpd_path(text.into());
                        ui.set_capture_note(st.capture_note.clone().into());
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    let mut st = state.borrow_mut();
                    st.capture_note = format!("无法打开 RPD 文件选择对话框：{error}");
                    if let Some(ui) = ui_weak.upgrade() { ui.set_capture_note(st.capture_note.clone().into()); }
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_pd_csv_import(move |typed| {
            let previous = std::path::PathBuf::from(typed.to_string());
            let initial_dir = previous.parent().filter(|parent| parent.is_dir()).map(|parent| parent.to_path_buf());
            match native_dialog::open("导入 PD 报文 CSV", native_dialog::PD_CSV_FILTER, initial_dir.as_deref()) {
                Ok(Some(path)) => {
                    let text = path.to_string_lossy().into_owned();
                    let mut st = state.borrow_mut();
                    st.record_file_action("选择导入 PD 报文 CSV", path.clone());
                    st.queue_pd_csv_import(text.clone());
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_rpd_path(text.into());
                        ui.set_capture_note(st.capture_note.clone().into());
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    let mut st = state.borrow_mut();
                    st.capture_note = format!("无法打开 PD CSV 文件选择对话框：{error}");
                    if let Some(ui) = ui_weak.upgrade() { ui.set_capture_note(st.capture_note.clone().into()); }
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_hide_good_crc_changed(move |hidden| {
            let mut st = state.borrow_mut();
            st.hide_good_crc = hidden;
            st.message_version = st.message_version.wrapping_add(1);
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_hide_good_crc(hidden);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_capture_mode_picked(move |mode| {
            let mut st = state.borrow_mut();
            let was_capturing = st.capture_on;
            st.set_capture_mode(mode.clamp(0, 3) as u8);
            st.capture_note = format!("{}；{}。", match st.capture_mode {
                0 => "PD：外层 CRC16 校验",
                1 => "UFCS：按 UFCS CRC-8 和帧结构校验",
                2 => "SVOOC 原始模式为实验性解析，CRC 错误帧会标记",
                _ => "SCP 原始模式为实验性解析，CRC 错误帧会标记",
            }, if was_capturing { "已切换列表解码；设备监听保持运行" } else { "监听当前已停止" });
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_capture_mode(st.capture_mode as i32);
                ui.set_capture_note(st.capture_note.clone().into());
                ui.set_selected_message_number("".into());
                ui.set_selected_message_detail("".into());
                ui.set_selected_message_title("".into());
                ui.set_selected_message_fields(ModelRc::new(VecModel::from(Vec::<DetDetailItem>::new())));
                ui.set_selected_message_rows(ModelRc::new(VecModel::from(Vec::<MessageDetailRow>::new())));
            }
        });
    }

    // 测试用：--autoconnect 自动连接并开始记录（无人值守测内存/长跑）
    let auto = std::env::args().any(|a| a == "--autoconnect");
    if auto {
        let mut st = state.borrow_mut();
        st.begin();
        let now = st.now();
        st.session.rec.sample_ms = st.sample_ms;
        st.session.rec.start(now);
        ui.set_recording(true);
    }

    {
        let state = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_advanced_unlock(move || {
            let Some(ui) = ui_weak.upgrade() else { return; };
            let input = ui.get_advanced_input().to_string();
            let mut st = state.borrow_mut();
            let sn = st.session.info.as_ref().filter(|i| i.crc_ok).map(|i| i.sn.clone());
            if is_debug_bypass(&input) {
                st.diagnostics.unlock_debug();
            } else {
                st.diagnostics.unlock(&input, sn.as_deref());
            }
            ui.set_advanced_input("".into());
            ui.set_advanced_unlocked(st.advanced_unlocked());
        });
    }
    {
        let state = state.clone();
        ui.on_operation_log_copy(move || state.borrow_mut().copy_log(false));
    }
    {
        let state = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_operation_log_clear(move || {
            let mut st = state.borrow_mut();
            if st.advanced_unlocked() { st.diagnostics.clear(false); }
            if let Some(ui) = ui_weak.upgrade() { ui.set_operation_log("".into()); }
        });
    }
    {
        let state = state.clone();
        ui.on_runtime_log_copy(move || state.borrow_mut().copy_log(true));
    }
    {
        let state = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_runtime_log_clear(move || {
            let mut st = state.borrow_mut();
            if st.advanced_unlocked() { st.diagnostics.clear(true); }
            if let Some(ui) = ui_weak.upgrade() { ui.set_runtime_log("".into()); }
        });
    }
    {
        let state = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_file_action_open(move |index| {
            let path = state.borrow().file_actions.get(index as usize).map(|entry| entry.path.clone());
            let Some(path) = path else { return; };
            if let Err(error) = native_dialog::reveal_in_explorer(&path) {
                if let Some(ui) = ui_weak.upgrade() { ui.set_export_note(error.into()); }
            }
        });
    }

    // 顶栏按钮
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let acceptance_mode = acceptance_seconds.is_some();
        ui.on_connect_clicked(move || {
            if acceptance_mode { return; }
            let mut st = state.borrow_mut();
            st.diagnostics.operation("用户发起设备连接");
            #[cfg(windows)]
            {
                // 用户点“连接设备”时强制释放旧读线程/句柄并重新枚举。这样设备
                // 拔插、重启或读线程退出后不会卡在“已连接 0 Hz”而无法恢复。
                if st.hid.is_some() {
                    st.release_hid();
                    st.diagnostics.operation("重新打开设备句柄");
                }
                match st.try_open() {
                    DeviceOpen::Streaming => st.begin(),
                    DeviceOpen::Iap => st.session.mark_iap(),
                    DeviceOpen::Unavailable => {
                        st.session.phase = Phase::Disconnected;
                        st.diagnostics.operation("连接失败：未找到可用 RYKEN 设备");
                        if let Some(ui) = ui_weak.upgrade() { ui.set_status("未连接（未找到设备）".into()); }
                        return;
                    }
                }
            }
            #[cfg(not(windows))]
            st.begin();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_status(if st.session.phase == Phase::Iap { "IAP 模式" } else { "连接中…" }.into());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let acceptance_mode = acceptance_seconds.is_some();
        ui.on_record_clicked(move || {
            if acceptance_mode { return; }
            let mut st = state.borrow_mut();
            if st.session.rec.recording {
                st.diagnostics.operation("用户停止实时记录");
                st.session.rec.stop();
                st.export_note = "记录已停止；请在设置页导出，开始新记录前会自动保存上一段。".into();
            } else if st.curve_import_busy || st.rpd_busy || st.export_busy {
                st.export_note = "文件操作完成前不能开始新记录。".into();
            } else if st.session.rec.points.is_empty() {
                st.diagnostics.operation("用户开始实时记录");
                let now = st.now();
                st.session.rec.sample_ms = st.sample_ms;
                st.session.rec.start(now);
                st.reset_plot();
                st.plot_follow_all = false;
                st.saved_points = 0;
                st.capacity_stopped = false;
                st.export_note = "开始新记录。".into();
            } else if !st.start_pending {
            st.queue_export(vec![export::Format::Rdb, export::Format::Csv], true, false, None);
            }
            let rec = st.session.rec.recording;
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_recording(rec);
            }
        });
    }

    // 主循环定时器：拉数据 + 刷新界面
    // ★ 时钟必须只有一处：统一用 LinkState::started，否则记录起点与采样时刻会错位。
    let timer = slint::Timer::default();
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let telemetry = telemetry.clone();
        let acceptance_started = acceptance_started.clone();
        let acceptance_exported = acceptance_exported.clone();
        let close_pending = close_pending.clone();
        let close_exported = close_exported.clone();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(40),
            move || {
                let mut st = state.borrow_mut();
                let now_ms = st.now();
                #[cfg(windows)]
                if st.take_auto_connect_retry(now_ms) {
                    match st.try_open() {
                        DeviceOpen::Streaming => st.begin(),
                        DeviceOpen::Iap => st.session.mark_iap(),
                        DeviceOpen::Unavailable => {}
                    }
                }
                st.pump(now_ms);
                if now_ms >= st.log_refresh_at_ms {
                    st.log_refresh_at_ms = now_ms.saturating_add(150);
                    if let Some(ui) = ui_weak.upgrade() { ui.set_advanced_unlocked(st.advanced_unlocked()); }
                    if !st.advanced_unlocked() {
                        st.last_log_version = u64::MAX;
                        if let Some(ui) = ui_weak.upgrade() { ui.set_operation_log("".into()); ui.set_runtime_log("".into()); }
                    } else if st.last_log_version != st.diagnostics.version {
                        st.last_log_version = st.diagnostics.version;
                        let unlocked = st.advanced_unlocked();
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.set_advanced_unlocked(unlocked);
                            ui.set_operation_log(if unlocked { st.diagnostics.text(false).into() } else { "".into() });
                            ui.set_runtime_log(if unlocked { st.diagnostics.text(true).into() } else { "".into() });
                        }
                    }
                }
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_file_actions(ModelRc::new(VecModel::from(st.file_actions.iter().map(|entry| FileActionItem {
                        title: entry.title.clone().into(),
                        path: entry.path.display().to_string().into(),
                    }).collect::<Vec<_>>())));
                }
                st.poll_export_results(now_ms);
                st.poll_rpd_results();
                st.process_pending_imported_curve();
                ui_weak.upgrade().map(|ui| {
                    ui.set_curve_import_busy(st.curve_import_busy);
                    ui.set_curve_import_note(st.curve_import_note.clone().into());
                });
                if close_pending.get() && !st.export_busy {
                    // A queued "save then start" may have completed this tick.
                    st.session.rec.stop();
                    st.start_pending = false;
                    if !close_exported.get() {
                        if st.session.rec.points.is_empty() {
                            eprintln!("close after save: {}", st.export_note);
                            if let Some(window) = st.curve_import_window.take() { let _ = window.hide(); }
                            let _ = slint::quit_event_loop();
                        } else if st.queue_export(vec![export::Format::Rdb, export::Format::Csv], false, false, None) {
                            close_exported.set(true);
                            st.export_note = "正在保存记录，完成后关闭窗口…".into();
                        } else {
                            st.export_note = "正在准备保存记录后退出，请稍候…".into();
                        }
                    } else if st.last_export_ok {
                        eprintln!("close after save: {}", st.export_note);
                        if let Some(window) = st.curve_import_window.take() { let _ = window.hide(); }
                        let _ = slint::quit_event_loop();
                    } else {
                        close_pending.set(false);
                        close_exported.set(false);
                        st.export_note = format!("自动保存失败，已取消退出：{}。请处理后再试。", st.export_note);
                        eprintln!("close after save error: {}", st.export_note);
                        // 不再无提示退出：保留窗口与记录，等用户处理保存失败后重试。
                    }
                }
                st.maybe_rotate(now_ms);
                {
                    let mut log = telemetry.borrow_mut();
                    if now_ms >= log.1 {
                        if let Some(file) = log.0.as_mut() {
                            use std::io::Write;
                            let _ = writeln!(file, "{},{},{},{},{},{},{},{},{}", now_ms,
                                st.session.stats.meas_frames, st.session.stats.dropped, st.session.stats.crc_bad,
                                st.session.rec.points.len(), st.saved_points, st.session.rec.recording,
                                st.session.rec.trimmed, st.export_busy);
                            let _ = file.flush();
                        }
                        log.1 = now_ms + 10_000;
                    }
                }
                if acceptance_seconds.is_some_and(|seconds| now_ms >= seconds.saturating_mul(1000))
                    && !acceptance_started.get()
                {
                    acceptance_started.set(true);
                    st.session.rec.stop();
                }
                if acceptance_started.get() && !st.export_busy && !acceptance_exported.get() {
                    acceptance_exported.set(true);
                    if !st.session.rec.points.is_empty() {
                    st.queue_export(vec![export::Format::Rdb, export::Format::Csv], false, false, None);
                    }
                }
                if acceptance_exported.get() && !st.export_busy {
                    eprintln!("acceptance final: {}", st.export_note);
                    eprintln!("acceptance totals: elapsed_ms={} frames={} dropped={} crc_bad={} retained={} archived={} trimmed={}",
                        now_ms, st.session.stats.meas_frames, st.session.stats.dropped, st.session.stats.crc_bad,
                        st.session.rec.points.len(), st.saved_points, st.session.rec.trimmed);
                    let _ = slint::quit_event_loop();
                }

                let Some(ui) = ui_weak.upgrade() else { return };
                if let Some(m) = st.session.last.clone() {
                    ui.set_vbus(format!("{:.3}", m.vbus).into());
                    ui.set_ibus(format!("{:.3}", m.ibus).into());
                    ui.set_pwr(format!("{:.2}", m.power).into());
                    ui.set_dp_voltage(format!("{:.2}", m.dp).into());
                    ui.set_dm_voltage(format!("{:.2}", m.dm).into());
                    ui.set_cc1_voltage(format!("{:.2}", m.cc1).into());
                    ui.set_cc2_voltage(format!("{:.2}", m.cc2).into());
                    ui.set_cc_status(cc_judge(m.cc1, m.cc2).into());
                    ui.set_cc_updated(format!("实时 · {}", format_elapsed_x86(st.summary_recorder().elapsed_seconds())).into());
                    ui.set_usb_lines(format!("D+ {:.2} V   D− {:.2} V\nCC1 {:.2} V   CC2 {:.2} V",
                        m.dp, m.dm, m.cc1, m.cc2).into());
                }
                let (wh, ah) = {
                    let summary = st.summary_recorder();
                    (summary.energy_wh(), summary.points.last().map(|p| p.ah).unwrap_or(0.0))
                };
                ui.set_energy(format!("{:.2}", wh).into());
                ui.set_capacity(format!("{:.4}", ah).into());
                ui.set_rate(format!("{:.0} Hz", st.hz(now_ms)).into());

                // 曲线：按控件**物理像素**渲染（逻辑尺寸 × DPI 缩放）。
                // 若布局还没报上尺寸（首帧），用窗口尺寸兜底，避免渲染成 64×64 再被拉伸。
                let scale = ui.window().scale_factor() as f32;
                st.plot_options.scale = scale;
                let (mut lw, mut lh) = (ui.get_plot_w(), ui.get_plot_h());
                if lw < 100.0 || lh < 100.0 {
                    let sz = ui.window().size();
                    lw = sz.width as f32 / scale - 48.0;
                    lh = sz.height as f32 / scale - 300.0;
                }
                let pw = ((lw * scale).round() as usize).clamp(128, 4096);
                let ph = ((lh * scale).round() as usize).clamp(64, 2160);
                st.plot_width_px = pw;
                st.plot_options.selected_average = if st.selected_metric == 3 { st.session.rec.average_power_w() } else { None };
                if let Some((label, color)) = st.metric_marker_label() {
                    st.plot_options.marker_label = label;
                    st.plot_options.marker_color = Some(color);
                } else {
                    st.plot_options.marker_label.clear();
                    st.plot_options.marker_color = None;
                }
                let (chart_image, axis_tops) = st.chart_image(pw, ph);
                ui.set_chart(chart_image);
                ui.set_plot_axis_info(plot::axis_footer(&axis_tops).into());
                let (dw, dh) = (ui.get_data_line_chart_w(), ui.get_data_line_chart_h());
                let (dw, dh) = (if dw >= 64.0 { dw } else { 420.0 }, if dh >= 32.0 { dh } else { 60.0 });
                let dpw = ((dw * scale).round() as usize).clamp(64, 4096);
                let dph = ((dh * scale).round() as usize).clamp(32, 512);
                st.data_line_width_px = dpw;
        ui.set_data_line_chart(st.data_line_chart_image(dpw, dph));
                ui.set_data_line_hover(if st.mini_hover_active { st.data_line_hover_text() } else { String::new() }.into());
                let (mut ow, mut oh) = (ui.get_overview_w(), ui.get_overview_h());
                if ow < 32.0 || oh < 16.0 { ow = lw; oh = 56.0; }
                let owpx = ((ow * scale).round() as usize).clamp(64, 4096);
                let ohpx = ((oh * scale).round() as usize).clamp(16, 256);
                st.overview_width_px = owpx;
                ui.set_overview(st.overview_image(owpx, ohpx));
                let has_data = st.session.rec.points.len() >= 2;
                ui.set_has_data(has_data);
                ui.set_selected_metric(st.selected_metric);
                let rec = st.summary_recorder();
                let metric = |value: Option<(f32, f64)>| match value {
                    Some((v, t)) => (format!("{:.2}", v), format!("@{}", format_elapsed(t))),
                    None => ("—".to_string(), String::new()),
                };
                let (max_v, max_v_t) = metric(rec.max_voltage);
                let (max_i, max_i_t) = metric(rec.max_current);
                let (peak_p, peak_p_t) = metric(rec.peak_power);
                ui.set_max_voltage(max_v.into());
                ui.set_max_voltage_time(max_v_t.into());
                ui.set_max_current(max_i.into());
                ui.set_max_current_time(max_i_t.into());
                ui.set_stat_peak_power(peak_p.into());
                ui.set_stat_peak_power_time(peak_p_t.into());
                ui.set_average_power(rec.average_power_w().map(|w| format!("{:.2}", w)).unwrap_or_else(|| "—".into()).into());
                ui.set_average_power_time(if rec.points.is_empty() { String::new() } else { format_elapsed(rec.elapsed_seconds()) }.into());
                ui.set_total_energy(if rec.points.is_empty() { "—".into() } else { format!("{:.2}", rec.energy_wh()).into() });
                ui.set_total_energy_time(if rec.points.is_empty() { String::new() } else { format!("@{}", format_elapsed(rec.elapsed_seconds())) }.into());
                ui.set_total_capacity(if rec.points.is_empty() { "—".into() } else { format!("{:.4}", rec.points.last().map(|p| p.ah).unwrap_or(0.0)).into() });
                ui.set_total_capacity_time(if rec.points.is_empty() { String::new().into() } else { format!("@{}", format_elapsed(rec.elapsed_seconds())).into() });
                ui.set_plot_tooltip(if st.mini_hover_active { String::new() } else { st.plot_tooltip() }.into());
                ui.set_plot_selection(st.plot_selection().into());
                ui.set_curve_import_busy(st.curve_import_busy);
                ui.set_curve_import_note(st.curve_import_note.clone().into());
                ui.set_measurement_active(st.measurement_active);
                ui.set_measurement_summary(st.measurement_summary.clone().into());
                ui.set_measurement_dialog_open(st.measurement_dialog_open);
                let has_temperature = st.session.last.as_ref().is_some_and(|sample| sample.temp.is_finite() && sample.temp != 10000.0);
                if !has_temperature { st.plot_options.visible[5] = false; }
                ui.set_has_temperature(has_temperature);
                if st.measurement_dialog_open {
                    if let (Some(a), Some(b)) = (st.measurement_a_index, st.measurement_b_index) {
                        let (range, count, duration, energy, capacity, average_power, rows) =
                            measurement_details(&st.session.rec.points, a, b);
                        ui.set_measurement_range(range.into());
                        ui.set_measurement_count(count.into());
                        ui.set_measurement_duration(duration.into());
                        ui.set_measurement_energy(energy.into());
                        ui.set_measurement_capacity(capacity.into());
                        ui.set_measurement_average_power(average_power.into());
                        ui.set_measurement_rows(ModelRc::new(VecModel::from(rows)));
                    }
                }
                ui.set_plot_multipliers(ModelRc::new(VecModel::from(st.plot_options.multipliers.iter()
                    .map(|value| slint::SharedString::from(format!("{value:.2}"))).collect::<Vec<_>>())));
                ui.set_empty_hint(
                    if st.session.rec.recording && st.session.rec.points.is_empty() {
                        "已开始记录，等待数据…"
                    } else if st.session.phase == Phase::Streaming {
                        "点「开始记录」后曲线从这里开始"
                    } else { "未连接 —— 点「连接设备」" }.into(),
                );

                // 信息带：让「在收数据」这件事有据可查（空载时数值全是 0，光看 KPI 看不出来）
                let m = st.session.last.clone();
                let st_ref = &st.session.stats;
                let temperature = match m.as_ref().map(|sample| sample.temp) {
                    Some(value) if value == 10000.0 => "—".to_string(),
                    Some(value) if value.is_finite() => format!("{value:.0}℃"),
                    _ => "—".to_string(),
                };
                ui.set_info(
                    format!(
                        "帧 {} · 丢帧 {} ({:.3}%) · CRC 错 {} · CC1 {:.2}V · CC2 {:.2}V · 温度 {}",
                        st_ref.meas_frames,
                        st_ref.dropped,
                        st_ref.drop_rate() * 100.0,
                        st_ref.crc_bad,
                        m.as_ref().map(|x| x.cc1).unwrap_or(0.0),
                        m.as_ref().map(|x| x.cc2).unwrap_or(0.0),
                        temperature,
                    )
                    .into(),
                );
                let s = match st.session.phase {
                    Phase::Streaming if st.hz_now <= 0.0 => "已连接 · 等待数据",
                    Phase::Streaming => "已连接",
                    Phase::NeedInfo => "连接中…",
                    Phase::Iap => "IAP 模式",
                    Phase::Disconnected => "未连接",
                };
                ui.set_status(s.into());
                ui.set_recording(st.session.rec.recording);
                ui.set_sample_ms(st.sample_ms as i32);
                ui.set_point_count(st.session.rec.points.len() as i32);
                ui.set_export_note(st.export_note.clone().into());
                let info = st.session.info.as_ref();
                ui.set_device_sn(info.map(|i| i.sn.as_str()).filter(|s| !s.is_empty()).unwrap_or("—").into());
                ui.set_device_model(st.device_model().into());
                ui.set_device_start_params(info.and_then(|i| i.start_params)
                    .map(|(a, b)| format!("{:02X} {:02X}", a, b)).unwrap_or_else(|| "—".into()).into());
                ui.set_device_info_crc(info.map(|i| if i.crc_ok { "通过" } else { "失败" }).unwrap_or("尚未读取").into());
                ui.set_device_info_raw(info.map(|i| i.raw.iter().map(|b| format!("{:02X}", b)).collect::<Vec<_>>().join(" "))
                    .unwrap_or_else(|| "—".into()).into());
                ui.set_device_firmware(info.and_then(|i| i.software_version())
                    .unwrap_or_else(|| "—".into()).into());
                ui.set_device_hardware(info.and_then(|i| i.hardware_version())
                    .unwrap_or_else(|| "—".into()).into());
                let phase = match st.session.phase {
                    Phase::Streaming => "已连接并接收数据",
                    Phase::NeedInfo => "正在读取设备信息",
                    Phase::Iap => "设备处于 IAP 模式",
                    Phase::Disconnected => "未连接",
                };
                ui.set_session_phase(phase.into());
                ui.set_total_frames(st.session.stats.total_frames.to_string().into());
                ui.set_measurement_frames(st.session.stats.meas_frames.to_string().into());
                ui.set_dropped_frames(st.session.stats.dropped.to_string().into());
                ui.set_bad_crc_frames(st.session.stats.crc_bad.to_string().into());
                if st.session.stats.meas_frames == 0 {
                    ui.set_voltage_range("—".into());
                    ui.set_current_range("—".into());
                    ui.set_peak_power("—".into());
                } else {
                    ui.set_voltage_range(format!("{:.3}–{:.3} V", st.session.stats.v_min, st.session.stats.v_max).into());
                    ui.set_current_range(format!("{:.3}–{:.3} A", st.session.stats.i_min, st.session.stats.i_max).into());
                    ui.set_peak_power(format!("{:.2} W", st.session.stats.p_max).into());
                }
                ui.set_session_warnings(st.session.warnings.iter().rev().take(8).cloned().collect::<Vec<_>>()
                    .into_iter().rev().collect::<Vec<_>>().join("\n").into());

                // 诱骗页：档位表变化时才重建模型（避免每 40ms 重建整个列表）
                let sig = (
                    st.session.dec.proto,
                    st.session.dec.round,
                    st.session.dec.tiers.len(),
                );
                let tiers_changed = st.session.dec.tiers != st.last_decoy_tiers;
                ui.set_proto(st.session.dec.proto as i32);
                ui.set_decoy_on(st.session.dec.running);
                ui.set_decoy_note(st.session.dec.note.clone().into());
                let max_w = st.session.dec.tiers.iter().map(|tier| tier.w).fold(0.0f32, f32::max);
                ui.set_decoy_max_power(if max_w > 0.0 { format!("MAX {:.0} W", max_w).into() } else { "".into() });
                // 检测页
                ui.set_det_mode(st.det_mode as i32);
                ui.set_det_power_bank(st.det_power_bank);
                ui.set_det_auto_pe(st.det_auto_pe);
                ui.set_det_on(st.session.det.running);
                ui.set_det_done(st.session.det.done);
                ui.set_det_export_enabled(!st.session.det.tiles.is_empty());
                ui.set_det_export_note(st.det_export_note.clone().into());
                let dnote = if st.session.det.running {
                    "检测中…".to_string()
                } else if st.session.det.done {
                    format!("检测完成（{} 项结果）", st.session.det.tiles.len())
                } else if st.session.det.tiles.is_empty() {
                    if !st.emarker_query_note.is_empty() { st.emarker_query_note.clone() }
                    else { "点「开始检测」读取对端协议能力".to_string() }
                } else {
                    st.session.det.notes.join("；")
                };
                ui.set_det_note(dnote.into());
                ui.set_det_detail_open(st.det_detail_open);
                if st.det_detail_open {
                    let key = st.det_detail_key.as_str();
                    let title = st.session.det.tiles.get(key).map(|tile| tile.name.as_str()).unwrap_or(key);
                    ui.set_det_detail_title(title.into());
                    let mut rows = detection_detail_rows(&st.session.det, key);
                    if rows.is_empty() && !(key == "pd" && st.det_detail_query_pending) {
                        rows.push(DetDetailItem { label: "说明".into(), value: "该协议只报检测到，无额外字段".into() });
                    }
                    let note = if key == "pd" && st.det_detail_query_pending {
                        "正在查询，等待设备档位回包…".to_string()
                    } else if !st.det_detail_note.is_empty() {
                        st.det_detail_note.clone()
                    } else if key == "pd" {
                        st.session.det.pd_detail_note.clone()
                    } else { String::new() };
                    ui.set_det_detail_note(note.into());
                    ui.set_det_detail_items(ModelRc::new(VecModel::from(rows)));
                }
                let dsig = (st.session.det.tiles.len() as u64)
                    | ((st.session.det.done as u64) << 32)
                    | ((st.sync_det as u64) << 40);
                if dsig != st.last_det_sig {
                    st.last_det_sig = dsig;
                    st.sync_det = false;
                    let tiles = st.det_tiles();
                    let split = tiles.len().min(12);
                    let mut left = tiles;
                    let right = left.split_off(split);
                    ui.set_det_left(ModelRc::new(VecModel::from(left)));
                    ui.set_det_right(ModelRc::new(VecModel::from(right)));
                }
                let emarker_options = st.emarker_options();
                let selected_emarker = emarker_options.iter().position(|(index, _)| *index == st.det_emarker_index).unwrap_or(0);
                if st.last_emarker_ui_options != emarker_options {
                    st.last_emarker_ui_options = emarker_options.clone();
                    ui.set_det_emarker_model(ModelRc::new(VecModel::from(
                        emarker_options.iter().map(|(_, name)| name.clone().into()).collect::<Vec<_>>(),
                    )));
                }
                if st.last_emarker_ui_index != Some(selected_emarker as i32) {
                    st.last_emarker_ui_index = Some(selected_emarker as i32);
                    ui.set_det_emarker(selected_emarker as i32);
                }

                if st.message_version != st.last_message_version {
                    st.last_message_version = st.message_version;
                    ui.set_messages(ModelRc::new(VecModel::from(
                        st.messages.iter().filter(|m| !(st.hide_good_crc && m.name == "GoodCRC"))
                            .cloned().collect::<Vec<_>>(),
                    )));
                    ui.set_selected_message_number(st.selected_message_number.clone().into());
                    ui.set_selected_message_detail(st.selected_message_detail().into());
                    ui.set_selected_message_title(st.selected_message_title().into());
                    ui.set_selected_message_fields(ModelRc::new(VecModel::from(st.selected_message_fields())));
                    ui.set_selected_message_rows(ModelRc::new(VecModel::from(st.selected_message_rows())));
                }
                ui.set_capturing(st.capture_on);
                ui.set_capture_mode(st.capture_mode as i32);
                ui.set_hide_good_crc(st.hide_good_crc);
                ui.set_capture_note(st.capture_note.clone().into());
                ui.set_pdo_open(st.pdo_window_open);
                ui.set_pdo_querying(st.pdo_query_busy);
                ui.set_pdo_can_query(st.connected() && !st.pdo_query_busy);
                ui.set_pdo_note(st.pdo_note.clone().into());
                if st.pdo_table != st.last_pdo_table {
                    st.last_pdo_table = st.pdo_table.clone();
                    if let Some(table) = &st.pdo_table {
                        let entries = table.entries.iter().map(|entry| PdoItem {
                            tag: entry.tag.clone().into(),
                            summary: entry.summary.clone().into(),
                            watts: if entry.watts > 0.0 { format!("{:.2} W", entry.watts).into() } else { "—".into() },
                        }).collect::<Vec<_>>();
                        ui.set_pdo_items(ModelRc::new(VecModel::from(entries)));
                        ui.set_pdo_summary(format!("FIX {} · PPS {} · SPR AVS {} · EPR {} · AVS {}",
                            table.fixed_count, table.pps_count, table.spr_avs_count, table.epr_fixed_count, table.avs_count).into());
                        ui.set_pdo_raw(table.raw_hex.clone().into());
                    } else {
                        ui.set_pdo_items(ModelRc::new(VecModel::from(Vec::<PdoItem>::new())));
                        ui.set_pdo_summary("".into());
                        ui.set_pdo_raw("".into());
                    }
                }

                if sig != st.last_decoy_sig || tiers_changed {
                    st.last_decoy_sig = sig;
                    st.last_decoy_tiers = st.session.dec.tiers.clone();
                    if tiers_changed {
                        // x86：换轮次/收到新档位表会清空旧选中，不能把旧索引亮在新档位上。
                        st.selected_decoy_tier = -1;
                        ui.set_decoy_selected_tier(-1);
                    }
                    let items: Vec<TierItem> = st
                        .session
                        .dec
                        .tiers
                        .iter()
                        .enumerate()
                        .map(|(index, t)| TierItem {
                            index: index as i32,
                            tag: t.tag.clone().into(),
                            volt: if t.adj {
                                format!("{:.2}–{:.2} V", t.vmin as f64 / 1000.0, t.vmax as f64 / 1000.0).into()
                            } else { format!("{:.2} V", t.v as f32 / 1000.0).into() },
                            curr: format!("{:.2} A", t.i as f32 / 1000.0).into(),
                            watt: format!("{:.1} W", t.w).into(),
                            adj: t.adj,
                            vmin: t.vmin.min(i32::MAX as u32) as i32,
                            vmax: t.vmax.min(i32::MAX as u32) as i32,
                            imin: t.imin.min(i32::MAX as u32) as i32,
                            imax: t.imax.min(i32::MAX as u32) as i32,
                            no_current: t.no_i || t.i_flat,
                            voltage_range: if t.vmin > 0 && t.vmax > 0 {
                                format!("{:.2}–{:.2} V", t.vmin as f64 / 1000.0, t.vmax as f64 / 1000.0).into()
                            } else { "".into() },
                            current_range: if t.i_flat || t.no_i {
                                format!("{:.2} A", t.i as f64 / 1000.0).into()
                            } else if t.imin > 0 && t.imax > 0 {
                                format!("{:.2}–{:.2} A", t.imin as f64 / 1000.0, t.imax as f64 / 1000.0).into()
                            } else { format!("{:.2} A", t.i as f64 / 1000.0).into() },
                        })
                        .collect();
                    let fixed: Vec<_> = items.iter().filter(|t| !t.adj).cloned().collect();
                    let adjustable: Vec<_> = items.iter().filter(|t| t.adj && !t.tag.starts_with("AVS")).cloned().collect();
                    let avs: Vec<_> = items.iter().filter(|t| t.adj && t.tag.starts_with("AVS")).cloned().collect();
                    ui.set_fixed_left(ModelRc::new(VecModel::from(fixed.iter().step_by(2).cloned().collect::<Vec<_>>())));
                    ui.set_fixed_right(ModelRc::new(VecModel::from(fixed.iter().skip(1).step_by(2).cloned().collect::<Vec<_>>())));
                    ui.set_adjustable_left(ModelRc::new(VecModel::from(adjustable.iter().step_by(2).cloned().collect::<Vec<_>>())));
                    ui.set_adjustable_right(ModelRc::new(VecModel::from(adjustable.iter().skip(1).step_by(2).cloned().collect::<Vec<_>>())));
                    ui.set_avs_left(ModelRc::new(VecModel::from(avs.iter().step_by(2).cloned().collect::<Vec<_>>())));
                    ui.set_avs_right(ModelRc::new(VecModel::from(avs.iter().skip(1).step_by(2).cloned().collect::<Vec<_>>())));
                    ui.set_tiers(ModelRc::new(VecModel::from(items)));
                    ui.set_fixed_tier_count(fixed.len() as i32);
                    ui.set_adjustable_tier_count(adjustable.len() as i32);
                    ui.set_avs_tier_count(avs.len() as i32);
                    if st.selected_decoy_tier < 0 || st.selected_decoy_tier as usize >= st.session.dec.tiers.len() {
                        st.selected_decoy_tier = -1;
                        ui.set_decoy_selected_tier(-1);
                    }
                }
            },
        );
    }

    let r = ui.run();
    state.borrow_mut().shutdown();
    r
}

fn persistent_export_dir() -> Option<std::path::PathBuf> {
    load_persisted_settings()
        .and_then(|settings| settings.export_dir)
        .map(std::path::PathBuf::from)
        .filter(|dir| dir.is_dir())
}

fn default_export_directory() -> Result<std::path::PathBuf, String> {
    let args: Vec<String> = std::env::args().collect();
    if let Some(index) = args.iter().position(|arg| arg == "--export-dir") {
        return args.get(index + 1).map(std::path::PathBuf::from).ok_or("--export-dir 缺少目录".into());
    }
    if let Some(saved) = persistent_export_dir().or_else(load_default_export_dir) {
        if let Some(dir) = first_writable_export_dir(vec![saved]) { return Ok(dir); }
    }
    // 自动保存（开始新一轮记录前/轮转/关闭前）不再因为 Documents 重定向或
    // 拒绝访问而卡住新一轮开始：先探测目录真能创建文件，失败则依次回退到
    // LocalAppData、程序目录、临时目录。手动“导出”仍弹原生另存为对话框。
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Some(profile) = std::env::var_os("USERPROFILE").map(std::path::PathBuf::from) {
        candidates.push(profile.join("Documents").join("RYKEN-X3"));
        candidates.push(profile.join("Desktop").join("RYKEN-X3"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from) {
        candidates.push(local.join("RYKEN-X3").join("exports"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() { candidates.push(parent.join("RYKEN-X3-Exports")); }
    }
    candidates.push(std::env::temp_dir().join("RYKEN-X3"));
    first_writable_export_dir(candidates)
        .ok_or_else(|| "找不到可写导出目录（已尝试文档/桌面/LocalAppData/程序目录/临时目录）".into())
}

fn first_writable_export_dir(candidates: Vec<std::path::PathBuf>) -> Option<std::path::PathBuf> {
    for dir in candidates {
        if std::fs::create_dir_all(&dir).is_err() { continue; }
        let probe = dir.join(format!(".ryken-write-check-{}", std::process::id()));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
            Ok(_) => { let _ = std::fs::remove_file(&probe); return Some(dir); }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Some(dir),
            Err(_) => {}
        }
    }
    None
}

/// 图片导出优先写入用户在“文档”里容易找到的位置；当目录受权限或重定向
/// 策略限制时，继续尝试桌面、本地应用数据和程序所在目录。
fn detection_export_directories() -> Vec<std::path::PathBuf> {
    let args: Vec<String> = std::env::args().collect();
    if let Some(index) = args.iter().position(|arg| arg == "--export-dir") {
        if let Some(path) = args.get(index + 1) { return vec![std::path::PathBuf::from(path)]; }
    }
    let mut directories = Vec::new();
    if let Some(profile) = std::env::var_os("USERPROFILE").map(std::path::PathBuf::from) {
        directories.push(profile.join("Documents").join("RYKEN-X3"));
        directories.push(profile.join("Desktop").join("RYKEN-X3"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from) {
        directories.push(local.join("RYKEN-X3").join("exports"));
    }
    if let Some(temp) = std::env::var_os("TEMP").or_else(|| std::env::var_os("TMP")).map(std::path::PathBuf::from) {
        directories.push(temp.join("RYKEN-X3"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            directories.push(parent.join("RYKEN-X3-Exports"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        directories.push(cwd.join("RYKEN-X3-Exports"));
    }
    // 用户在首次启动时确认的默认导出目录优先级最高，检测图片也写到这里。
    if let Some(saved) = persistent_export_dir().or_else(load_default_export_dir) {
        directories.retain(|dir| dir != &saved);
        directories.insert(0, saved);
    }
    directories.dedup();
    directories
}

#[derive(Clone, Debug)]
struct DetectionImageTile {
    name: String,
    rgb: (u8, u8, u8),
    detected: bool,
    /// x86 瀑布流卡片正文：行内字段/分组标题；未检测块为空。
    lines: Vec<DetectionImageLine>,
}

#[derive(Clone, Debug)]
struct DetectionImageLine {
    header: bool,
    text: String,
}

#[derive(Clone, Debug)]
struct DetectionImageSettings {
    mode: u8,
    emarker: u8,
    power_bank: bool,
    auto_pe: bool,
    /// 本次检测最终确认并写入图片的 eMarker 描述。
    /// `NO eMarker（已确认）` / `<手动填写>（手动填写）` / `zimi 50V 5A (IN)`.
    emarker_text: String,
    /// 本次检测对应的设备版本；未知时写“未识别”，不能猜成标准版。
    device_model: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DetEmarkerPrompt {
    ExportImage,
}

fn detection_device_label(model: &str) -> &str {
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed.starts_with('—') || trimmed.contains("等待测量帧") {
        "未识别"
    } else {
        trimmed
    }
}

const EMARKER_MANUAL_MAX_CHARS: usize = 30;

fn normalize_emarker_input(input: &str) -> String {
    input.chars().filter(|ch| !ch.is_control()).collect::<String>().trim().to_string()
}

fn emarker_manual_text(input: &str) -> Option<String> {
    let text = normalize_emarker_input(input);
    if text.is_empty() || text.chars().count() > EMARKER_MANUAL_MAX_CHARS { return None; }
    Some(format!("{text}（手动填写）"))
}

fn resolve_emarker_confirmation(input: &str, confirmed_no_emarker: bool) -> Result<String, String> {
    let text = normalize_emarker_input(input);
    if !text.is_empty() && confirmed_no_emarker {
        return Err("输入框和“确认没有使用 eMarker”只能二选一。".into());
    }
    if !text.is_empty() {
        return emarker_manual_text(&text).ok_or_else(|| {
            format!("eMarker 信息最多 {EMARKER_MANUAL_MAX_CHARS} 个字符。")
        });
    }
    if confirmed_no_emarker {
        Ok("NO eMarker（已确认）".into())
    } else {
        Err("请填写 eMarker 信息，或勾选确认本次确实没有使用 eMarker。".into())
    }
}

fn detection_needs_emarker_confirmation(settings: &DetectionImageSettings) -> bool {
    settings.emarker == 0 && settings.emarker_text.trim().is_empty()
}

fn detection_image_headers(settings: &DetectionImageSettings, stamp: &str) -> (String, String) {
    let mode = match settings.mode { 2 => "PD3.0&PD3.2", 3 => "PD3.1", 4 => "私有PPS", _ => "自动" };
    let emarker = if settings.emarker_text.trim().is_empty() {
        if settings.emarker == 1 { "zimi 50V 5A (IN)" } else { "NO eMarker" }
    } else {
        settings.emarker_text.trim()
    };
    (format!("{stamp} · PD 模式：{mode}"),
     format!("设备：{} · eMarker：{emarker} · 充电宝：{} · 自动 PE：{}",
         detection_device_label(&settings.device_model),
         if settings.power_bank { "开" } else { "关" }, if settings.auto_pe { "开" } else { "关" }))
}

fn normalized_detection_line(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_whitespace() && !"·・,，、/|()".contains(*ch))
        .flat_map(char::to_lowercase).collect()
}

fn push_detection_line(lines: &mut Vec<DetectionImageLine>, seen: &mut Vec<String>, text: &str) {
    let text = text.trim();
    if text.is_empty() { return; }
    let normalized = normalized_detection_line(text);
    if normalized.is_empty() { return; }
    let duplicate = seen.iter().any(|existing| existing == &normalized
        || (normalized.chars().count() >= 4 && existing.chars().count() >= 4
            && (existing.contains(&normalized) || normalized.contains(existing))));
    if duplicate { return; }
    seen.push(normalized);
    lines.push(DetectionImageLine { header: false, text: text.to_string() });
}

fn detection_tile_lines(state: &LinkState, key: &str, value: &str) -> Vec<DetectionImageLine> {
    if !state.session.det.tiles.contains_key(key) { return Vec::new(); }
    let mut lines = Vec::new();
    let mut seen = Vec::new();
    for part in value.split('\n') { push_detection_line(&mut lines, &mut seen, part); }
    if key == "pd" {
        for row in detection_detail_rows(&state.session.det, "pd") {
            if row.value.is_empty() {
                lines.push(DetectionImageLine { header: true, text: row.label.to_string() });
            } else {
                push_detection_line(&mut lines, &mut seen, &format!("{} {}", row.label, row.value));
            }
        }
    } else if let Some(tile) = state.session.det.tiles.get(key) {
        // 对应 x86 linesOf 的非 PD 分支：`label value` 或仅 value。
        for (label, value) in &tile.rows {
            let text = if label.is_empty() { value.clone() } else { format!("{label} {value}") };
            push_detection_line(&mut lines, &mut seen, &text);
        }
    }
    lines.truncate(20);
    lines
}

fn detection_image_tiles(state: &LinkState) -> Vec<DetectionImageTile> {
    let mut tiles = rkx3_app::detect::DET_TILES.iter().map(|(key, name, color)| {
        let mut rgb = color.split(',').map(|part| part.trim().parse::<u8>().unwrap_or(160));
        let result = state.session.det.tiles.get(*key);
        let value = result.map(|tile| tile.val.clone()).unwrap_or_default();
        let display_name = result.map(|tile| tile.name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| (*name).to_string());
        DetectionImageTile {
            name: display_name,
            rgb: (rgb.next().unwrap_or(160), rgb.next().unwrap_or(160), rgb.next().unwrap_or(160)),
            detected: result.is_some(),
            lines: detection_tile_lines(state, key, &value),
        }
    }).collect::<Vec<_>>();
    for (key, result) in &state.session.det.tiles {
        if !rkx3_app::detect::DET_TILES.iter().any(|(known, _, _)| known == key) {
            tiles.push(DetectionImageTile { name: result.name.clone(),
                rgb: (140, 147, 163), detected: true, lines: detection_tile_lines(state, key, &result.val) });
        }
    }
    tiles
}

fn detection_font() -> Result<ab_glyph::FontArc, String> {
    // msyh.ttc 的第 0 面是 Microsoft YaHei，第 1 面是 Microsoft YaHei UI；
    // 主界面在 Windows 上用的是系统 UI 字体，因此导出优先取第 1 面。
    #[cfg(windows)]
    let candidates = {
        let root = std::env::var_os("WINDIR").map(std::path::PathBuf::from).unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
        vec![
            (root.join("Fonts/msyh.ttc"), 1u32),
            (root.join("Fonts/msyh.ttc"), 0u32),
            (root.join("Fonts/msyhbd.ttc"), 1u32),
            (root.join("Fonts/simhei.ttf"), 0u32),
            (root.join("Fonts/segoeui.ttf"), 0u32),
            (root.join("Fonts/arial.ttf"), 0u32),
        ]
    };
    #[cfg(not(windows))]
    let candidates = vec![
        (std::path::PathBuf::from("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"), 0u32),
        (std::path::PathBuf::from("/usr/share/fonts/truetype/liberation2/LiberationSans-Regular.ttf"), 0u32),
    ];
    for (path, index) in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            if let Ok(font) = ab_glyph::FontVec::try_from_vec_and_index(bytes, index) {
                return Ok(ab_glyph::FontArc::new(font));
            }
        }
    }
    Err("未找到系统 Microsoft YaHei UI / Segoe UI 字体".into())
}

fn blend_detection_pixel(pixels: &mut [u8], width: usize, x: i32, y: i32, rgb: (u8, u8, u8), alpha: f32) {
    if x < 0 || y < 0 || x as usize >= width { return; }
    let at = (y as usize * width + x as usize) * 4;
    if at + 3 >= pixels.len() { return; }
    let a = alpha.clamp(0.0, 1.0);
    for (offset, source) in [rgb.0, rgb.1, rgb.2].into_iter().enumerate() {
        pixels[at + offset] = (source as f32 * a + pixels[at + offset] as f32 * (1.0 - a)).round() as u8;
    }
    pixels[at + 3] = 255;
}

fn fill_detection_rect(pixels: &mut [u8], width: usize, height: usize, x: usize, y: usize, w: usize, h: usize, rgb: (u8,u8,u8), alpha: f32) {
    for py in y..y.saturating_add(h).min(height) {
        for px in x..x.saturating_add(w).min(width) {
            blend_detection_pixel(pixels, width, px as i32, py as i32, rgb, alpha);
        }
    }
}

fn draw_detection_text(pixels: &mut [u8], width: usize, height: usize, font: &ab_glyph::FontArc,
    text: &str, x: i32, y: i32, size: f32, color: (u8,u8,u8), max_x: i32) {
    use ab_glyph::{Font, PxScale, ScaleFont};
    let scaled = font.as_scaled(PxScale::from(size));
    let mut pen_x = x as f32;
    for ch in text.chars() {
        let id = scaled.glyph_id(ch);
        let advance = scaled.h_advance(id).max(size * 0.25);
        if pen_x + advance > max_x as f32 { break; }
        let mut glyph = scaled.scaled_glyph(ch);
        glyph.position = ab_glyph::point(pen_x, y as f32 + scaled.ascent());
        if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            outlined.draw(|gx, gy, coverage| {
                let px = bounds.min.x.floor() as i32 + gx as i32;
                let py = bounds.min.y.floor() as i32 + gy as i32;
                if px >= 0 && py >= 0 && py < height as i32 {
                    blend_detection_pixel(pixels, width, px, py, color, coverage);
                }
            });
        }
        pen_x += advance;
    }
}

fn mixed_detection_color(bg: (u8, u8, u8), fg: (u8, u8, u8), alpha: f32) -> (u8, u8, u8) {
    let a = alpha.clamp(0.0, 1.0);
    (((fg.0 as f32 * a) + bg.0 as f32 * (1.0 - a)).round() as u8,
     ((fg.1 as f32 * a) + bg.1 as f32 * (1.0 - a)).round() as u8,
     ((fg.2 as f32 * a) + bg.2 as f32 * (1.0 - a)).round() as u8)
}

/// 导出图片的协议整卡纯色：每个协议针对性选一个莫奈系纯色，不做 alpha 混色。
fn detection_tile_accent(name: &str, source: (u8, u8, u8)) -> (u8, u8, u8) {
    match name {
        // 这些莫奈系中深色与白字的对比度都在约 4.5:1 以上。
        "PD 3.0" | "PD 3.1" | "PD 3.2" => (47, 79, 72),     // 松石墨绿（推荐）
        "QC2.0" => (100, 112, 44),                          // 橄榄黄绿
        "QC3.0" => (108, 120, 46),                          // 黄绿
        "QC3+" => (111, 123, 45),                           // 浅橄榄黄绿
        "QC4+" => (95, 105, 42),                            // 深橄榄绿
        "QC5" => (105, 110, 40),                            // 苔黄绿
        "UFCS" => (40, 105, 98),                            // 青绿
        "VFC" => (42, 62, 94),                              // 暗蓝
        "SCP" => (139, 63, 78),                             // 深玫红
        "FCP" => (141, 69, 92),                             // 深玫红
        "AFC" => (48, 79, 96),                              // 深青蓝
        "SVOOC" => (58, 105, 64),                           // 绿色
        "TFCP" => (79, 114, 104),                           // 灰青绿
        "PE1.1" => (98, 102, 106),                          // 灰
        "PE2.0" => (109, 103, 96),                          // 暖灰
        "DCP" => (92, 97, 99),                              // 灰
        "Apple 2.4A" => (99, 103, 95),                      // 灰绿
        _ if name.starts_with("PD") => (47, 79, 72),
        _ if name.starts_with("QC") => (100, 112, 44),
        _ => mixed_detection_color(source, (124, 148, 126), 0.6),
    }
}

fn detection_xiaomi_line(text: &str) -> bool {
    text.contains("MiPPS") || text.contains("MIPPS") || text.contains("小米")
        || text.trim_start().starts_with("MI ")
}

fn measure_detection_text(font: &ab_glyph::FontArc, text: &str, size: f32) -> f32 {
    use ab_glyph::{Font, PxScale, ScaleFont};
    let scaled = font.as_scaled(PxScale::from(size));
    text.chars().map(|ch| scaled.h_advance(scaled.glyph_id(ch)).max(size * 0.25)).sum()
}

fn fill_rounded_detection_rect(pixels: &mut [u8], width: usize, height: usize,
    x: f32, y: f32, w: f32, h: f32, radius: f32, rgb: (u8, u8, u8), alpha: f32) {
    if w <= 0.0 || h <= 0.0 { return; }
    let r = radius.max(0.0).min(w / 2.0).min(h / 2.0);
    let x0 = x.floor().max(0.0) as usize;
    let y0 = y.floor().max(0.0) as usize;
    let x1 = (x + w).ceil().min(width as f32).max(0.0) as usize;
    let y1 = (y + h).ceil().min(height as f32).max(0.0) as usize;
    for py in y0..y1 {
        for px in x0..x1 {
            let cx = px as f32 + 0.5;
            let cy = py as f32 + 0.5;
            let dx = (x + r - cx).max(cx - (x + w - r)).max(0.0);
            let dy = (y + r - cy).max(cy - (y + h - r)).max(0.0);
            if dx * dx + dy * dy <= r * r + 0.01 {
                blend_detection_pixel(pixels, width, px as i32, py as i32, rgb, alpha);
            }
        }
    }
}

/// x86 `detExportImg`：按各卡片详情行数动态排高，三列瀑布流；抬头写
/// PD 检测模式、eMarker、充电宝、自动 PE，卡片内写实际档位/字段。
fn render_detection_png(tiles: &[DetectionImageTile], settings: DetectionImageSettings) -> Result<Vec<u8>, String> {
    if tiles.is_empty() || !tiles.iter().any(|tile| tile.detected) { return Err("没有检测结果".into()); }
    let font = detection_font()?;
    const S: f32 = 3.0;
    const BG: (u8, u8, u8) = (236, 231, 220);       // 暖灰纸底：衬托象牙白卡片
    const INK: (u8, u8, u8) = (38, 48, 47);         // 深墨绿灰
    const MUTED: (u8, u8, u8) = (106, 115, 107);
    const RULE: (u8, u8, u8) = (211, 203, 188);
    const XIAOMI_ORANGE: (u8, u8, u8) = (184, 86, 52); // 莫奈陶土橙：保留小米橙识别，降饱和不抢紫底
    let width = 840 * 3usize;
    let margin = 20.0 * S;
    let gap = 12.0 * S;
    let col_w = (width as f32 - margin * 2.0 - gap * 2.0) / 3.0;
    let head_h = 104.0 * S;
    let title_h = 26.0 * S;
    let line_h = 15.0 * S;
    let header_h = 16.0 * S;
    let pad_top = 6.0 * S;
    let pad_bottom = 11.0 * S;
    let heights: Vec<f32> = tiles.iter().map(|tile| {
        tile.lines.iter().map(|line| if line.header { header_h } else { line_h }).sum::<f32>()
            + pad_top + title_h + pad_bottom
    }).collect();
    let mut col_y = [head_h; 3];
    let mut placements = Vec::with_capacity(tiles.len());
    for height in &heights {
        let col = (0..3).min_by(|&a, &b| col_y[a].total_cmp(&col_y[b])).unwrap_or(0);
        placements.push((col, col_y[col]));
        col_y[col] += *height + gap;
    }
    let height = ((col_y.iter().cloned().fold(head_h, f32::max) - gap + 12.0 * S).ceil() as usize).max(64);
    let mut pixels = vec![0u8; width * height * 4];
    for px in pixels.chunks_exact_mut(4) { px.copy_from_slice(&[BG.0, BG.1, BG.2, 255]); }

    let margin_i = margin.round() as i32;
    let max_header_x = (width as f32 - margin).round() as i32;
    let brand_accent = (47, 79, 72);
    fill_rounded_detection_rect(&mut pixels, width, height, margin, 34.0 * S,
        4.0 * S, 22.0 * S, 2.0 * S, brand_accent, 1.0);
    draw_detection_text(&mut pixels, width, height, &font, "RYKEN · 协议检测",
        (margin + 14.0 * S) as i32, (34.0 * S) as i32, 20.0 * S, INK, max_header_x);
    let (mode_line, option_line) = detection_image_headers(&settings,
        &chrono::Local::now().format("%Y-%m-%d %H:%M").to_string());
    draw_detection_text(&mut pixels, width, height, &font, &mode_line, margin_i, (58.0 * S) as i32,
        13.0 * S, MUTED, max_header_x);
    draw_detection_text(&mut pixels, width, height, &font, &option_line, margin_i, (78.0 * S) as i32,
        13.0 * S, MUTED, max_header_x);
    let detected_count = tiles.iter().filter(|tile| tile.detected).count();
    let count_text = format!("已检出 {} / {} 项", detected_count, tiles.len());
    let count_width = measure_detection_text(&font, &count_text, 13.0 * S);
    let count_x = (width as f32 - margin - count_width).max(margin).round() as i32;
    draw_detection_text(&mut pixels, width, height, &font, &count_text, count_x, (58.0 * S) as i32,
        13.0 * S, MUTED, max_header_x + 4);

    for (index, tile) in tiles.iter().enumerate() {
        let (col, y) = placements[index];
        let x = margin + col as f32 * (col_w + gap);
        let card_h = heights[index];
        let (r, g, b) = detection_tile_accent(&tile.name, tile.rgb);
        let active = tile.detected;
        if active {
            // 协议纯色块放大到整张卡片、与外框同大；字体统一白色。
            fill_rounded_detection_rect(&mut pixels, width, height, x, y, col_w, card_h, 8.0 * S, (r, g, b), 1.0);
        } else {
            // 未检出协议整体置灰：灰白卡片 + 灰边。
            fill_rounded_detection_rect(&mut pixels, width, height, x, y, col_w, card_h, 8.0 * S, (211, 209, 203), 1.0);
            fill_rounded_detection_rect(&mut pixels, width, height, x + 1.0 * S, y + 1.0 * S,
                col_w - 2.0 * S, card_h - 2.0 * S, 7.0 * S, (242, 240, 234), 1.0);
        }
        let title_color = if active { (255, 255, 255) } else { (148, 146, 139) };
        draw_detection_text(&mut pixels, width, height, &font, &tile.name,
            (x + 11.0 * S) as i32, (y + pad_top + 16.0 * S) as i32, 13.0 * S, title_color,
            (x + col_w - 11.0 * S) as i32);
        let content_top = y + pad_top + title_h;

        // 计算每行顶部位置：小米/MiPPS 相关行下面叠一层小米橙（只覆盖这些行）。
        let mut line_starts = Vec::with_capacity(tile.lines.len());
        let mut cursor = content_top;
        for line in &tile.lines {
            line_starts.push(cursor);
            cursor += if line.header { header_h } else { line_h };
        }
        if active {
            let mut i = 0;
            while i < tile.lines.len() {
                if !detection_xiaomi_line(&tile.lines[i].text) { i += 1; continue; }
                let start = i;
                while i < tile.lines.len() && detection_xiaomi_line(&tile.lines[i].text) { i += 1; }
                // 上沿要落在上一行文字底部之后，不能压住上一行（4.0S 会切到上一行）。
                let top = line_starts[start] + 8.0 * S;
                let bottom = if i < tile.lines.len() { line_starts[i] } else { cursor } + 8.0 * S;
                fill_rounded_detection_rect(&mut pixels, width, height, x + 6.0 * S, top,
                    col_w - 12.0 * S, bottom - top, 5.0 * S, XIAOMI_ORANGE, 1.0);
            }
        }

        let mut yy = content_top;
        for line in &tile.lines {
            if line.header {
                let sx = (x + 11.0 * S).max(0.0) as usize;
                let sy = (yy + 5.0 * S).max(0.0) as usize;
                fill_detection_rect(&mut pixels, width, height, sx, sy,
                    ((col_w - 22.0 * S).max(1.0)) as usize, (1.0 * S).max(1.0) as usize,
                    if active { (255, 255, 255) } else { RULE }, if active { 0.24 } else { 0.82 });
                draw_detection_text(&mut pixels, width, height, &font, &line.text,
                    (x + 11.0 * S) as i32, (yy + header_h - 1.0 * S) as i32, 10.0 * S,
                    if active { (255, 255, 255) } else { MUTED },
                    (x + col_w - 11.0 * S) as i32);
                yy += header_h;
                continue;
            }
            let color = if active { (255, 255, 255) } else { INK };
            draw_detection_text(&mut pixels, width, height, &font, &line.text,
                (x + 11.0 * S) as i32, (yy + 11.0 * S) as i32, 11.0 * S, color,
                (x + col_w - 11.0 * S) as i32);
            yy += line_h;
        }
    }

    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, width as u32, height as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| format!("PNG header: {e}"))?;
    writer.write_image_data(&pixels).map_err(|e| format!("PNG data: {e}"))?;
    drop(writer);
    Ok(bytes)
}

fn write_detection_png(directory: &std::path::Path, tiles: &[DetectionImageTile], settings: DetectionImageSettings) -> Result<std::path::PathBuf, String> {
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};
    let bytes = render_detection_png(tiles, settings)?;
    fs::create_dir_all(directory).map_err(|e| format!("创建文档导出目录失败：{e}"))?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    for suffix in 0..1000u16 {
        let name = if suffix == 0 { format!("RYKEN-X3-PD-DET-{}-{:03}.png", now.as_secs(), now.subsec_millis()) }
            else { format!("RYKEN-X3-PD-DET-{}-{:03}-{}.png", now.as_secs(), now.subsec_millis(), suffix) };
        let final_path = directory.join(name);
        let mut file = match OpenOptions::new().write(true).create_new(true).open(&final_path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("创建检测图片失败：{e}")),
        };
        // An image export does not need durable-fsync guarantees; sync failures
        // on redirected/virtual folders must not report an otherwise complete
        // PNG as failed.
        let write = (|| { file.write_all(&bytes)?; let _ = file.sync_all(); Ok::<(), std::io::Error>(()) })();
        drop(file);
        if let Err(e) = write {
            let _ = fs::remove_file(&final_path);
            return Err(format!("写入检测图片失败：{e}"));
        }
        return Ok(final_path);
    }
    Err("无法生成唯一的检测图片文件名".into())
}

fn export_detection_png(tiles: &[DetectionImageTile], settings: DetectionImageSettings) -> Result<std::path::PathBuf, String> {
    let directories = detection_export_directories();
    if directories.is_empty() { return Err("没有可用的图片导出目录".into()); }
    let mut errors = Vec::new();
    for directory in directories {
        match write_detection_png(&directory, tiles, settings.clone()) {
            Ok(path) => return Ok(path),
            Err(error) => errors.push(format!("{}：{error}", directory.display())),
        }
    }
    Err(format!("所有导出目录均写入失败（{}）", errors.join("；")))
}

/// 用检测时快照生成导出图片并回写界面提示；不再读取当前下拉框。
fn run_detection_export(state: &Rc<RefCell<LinkState>>, ui_weak: &slint::Weak<MainWindow>, mut settings: DetectionImageSettings) {
    let mut st = state.borrow_mut();
    let tiles = detection_image_tiles(&st);
    if tiles.is_empty() { return; }
    // 设备型号是设备的稳定属性；开始检测时还没收到测量帧的话，导出前补一次。
    if detection_device_label(&settings.device_model) == "未识别" {
        let now_model = st.device_model().to_string();
        if detection_device_label(&now_model) != "未识别" { settings.device_model = now_model; }
    }
    st.det_export_note = "正在生成检测结果图片…".into();
    drop(st);
    let result = export_detection_png(&tiles, settings);
    if let Some(ui) = ui_weak.upgrade() {
        let note = match result {
            Ok(path) => {
                state.borrow_mut().record_file_action("导出检测结果图片", path.clone());
                format!("检测结果图片已导出：{}", path.display())
            },
            Err(error) => format!("图片导出失败：{error}"),
        };
        state.borrow_mut().det_export_note = note.clone();
        ui.set_det_export_note(note.into());
    }
}

fn write_offline_csv(directory: &std::path::Path, file_info: &rkx3_app::offline::OfflineFile, raw: &[u8]) -> Result<std::path::PathBuf, String> {
    use std::io::{BufWriter, Write};
    use std::fs::{self, OpenOptions};
    use std::time::{SystemTime, UNIX_EPOCH};
    if raw.len() % 4 != 0 { return Err("离线文件长度不是 4 字节采样点的整数倍".into()); }
    // The firmware's directory count can be approximate because of its 11-byte
    // item stride; the transfer terminator and complete 4-byte records are authoritative.
    if file_info.interval_ms == 0 { return Err("采样间隔必须大于 0 ms".into()); }
    fs::create_dir_all(directory).map_err(|e| format!("创建文档导出目录失败：{e}"))?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let temp = directory.join(format!(".RYKEN-X3-OFFLINE-{}-{}.csv.tmp", now.as_secs(), now.subsec_nanos()));
    let file = OpenOptions::new().write(true).create_new(true).open(&temp).map_err(|e| format!("创建离线 CSV 临时文件失败：{e}"))?;
    let write_result = (|| -> Result<(), String> {
        let mut out = BufWriter::new(file);
        out.write_all("\u{FEFF}时间,相对时间(s),电压(V),电流(A),功率(W),累计电量(Ah),累计能量(Wh),温度(℃),D+(V),D-(V),CC1(V),CC2(V),手机电量\r\n".as_bytes())
            .map_err(|e| format!("写入离线 CSV 表头失败：{e}"))?;
        let mut ah = 0.0f64;
        let mut wh = 0.0f64;
        let dt_h = file_info.interval_ms as f64 / 3_600_000.0;
        let mut previous: Option<(f64, f64)> = None;
        for (index, sample) in raw.chunks_exact(4).enumerate() {
            let mv = u16::from_be_bytes([sample[0], sample[1]]);
            let ma = u16::from_be_bytes([sample[2], sample[3]]);
            let v = (mv != u16::MAX).then_some(mv as f64 / 1000.0);
            let i = (ma != u16::MAX).then_some(ma as f64 / 1000.0);
            if let Some((pv, pi)) = previous { ah += pi * dt_h; wh += pv * pi * dt_h; }
            if let (Some(v), Some(i)) = (v, i) { previous = Some((v, i)); } else { previous = None; }
            let t = index as f64 * file_info.interval_ms as f64 / 1000.0;
            let power = match (v, i) { (Some(v), Some(i)) => format!("{:.3}", v * i), _ => String::new() };
            let row = format!("{},{:.3},{},{},{},{:.5},{:.5},,,,,,\r\n", rkx3_core::record::fmt_time(t), t,
                v.map(|v| format!("{v:.4}")).unwrap_or_default(), i.map(|i| format!("{i:.4}")).unwrap_or_default(), power, ah, wh);
            out.write_all(row.as_bytes()).map_err(|e| format!("写入离线 CSV 失败：{e}"))?;
        }
        out.flush().map_err(|e| format!("刷新离线 CSV 失败：{e}"))?;
        out.get_ref().sync_all().map_err(|e| format!("同步离线 CSV 失败：{e}"))?;
        Ok(())
    })();
    if let Err(error) = write_result { let _ = fs::remove_file(&temp); return Err(error); }
    let safe_name = file_info.name.chars().filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '_').collect::<String>();
    let safe_name = if safe_name.is_empty() { "record" } else { &safe_name };
    for suffix in 0..1000u16 {
        let name = if suffix == 0 { format!("RYKEN-X3-OFFLINE-{safe_name}-{}-{:03}.csv", now.as_secs(), now.subsec_millis()) }
            else { format!("RYKEN-X3-OFFLINE-{safe_name}-{}-{:03}-{suffix}.csv", now.as_secs(), now.subsec_millis()) };
        let final_path = directory.join(name);
        match fs::hard_link(&temp, &final_path) {
            Ok(()) => { let _ = fs::remove_file(&temp); return Ok(final_path); }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => { let _ = fs::remove_file(&temp); return Err(format!("安全发布离线 CSV 失败：{e}")); }
        }
    }
    let _ = fs::remove_file(&temp);
    Err("无法生成唯一的离线 CSV 文件名".into())
}

fn read_rpd(path: &std::path::Path) -> Result<rkx3_core::protocol_record::Document, String> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|e| format!("打开文件失败：{e}"))?;
    let size = file.metadata().map_err(|e| format!("读取文件信息失败：{e}"))?.len();
    if size == 0 || size > MAX_RPD_IO_BYTES { return Err(format!("文件大小须为 1 至 {} MiB", MAX_RPD_IO_BYTES / 1024 / 1024)); }
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(MAX_RPD_IO_BYTES + 1).read_to_end(&mut bytes).map_err(|e| format!("读取文件失败：{e}"))?;
    if bytes.len() as u64 > MAX_RPD_IO_BYTES { return Err("文件超过 64 MiB 上限".into()); }
    rkx3_core::protocol_record::decode_rpd(&bytes)
}

fn read_pd_csv(path: &std::path::Path) -> Result<rkx3_core::protocol_record::Document, String> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|e| format!("打开 CSV 失败：{e}"))?;
    let size = file.metadata().map_err(|e| format!("读取 CSV 文件信息失败：{e}"))?.len();
    if size == 0 || size > MAX_RPD_IO_BYTES { return Err("CSV 文件须为 1 至 64 MiB".into()); }
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(MAX_RPD_IO_BYTES + 1).read_to_end(&mut bytes).map_err(|e| format!("读取 CSV 失败：{e}"))?;
    if bytes.len() as u64 > MAX_RPD_IO_BYTES { return Err("CSV 超过 64 MiB 上限".into()); }
    let records = capture::decode_pd_csv(&bytes)?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    Ok(rkx3_core::protocol_record::Document { created_at: iso_utc(now.as_secs()), records })
}

#[allow(dead_code)] // 旧自动命名导出的参考实现；PD 界面现统一走原生另存为路径。
fn write_rpd(directory: &std::path::Path, records: &[rkx3_core::protocol_record::Record]) -> Result<std::path::PathBuf, String> {
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};
    if records.is_empty() { return Err("没有可导出的 PD 记录".into()); }
    fs::create_dir_all(directory).map_err(|e| format!("创建文档导出目录失败：{e}"))?;
    // Bound the codec's full-document allocation before formatting: each payload byte
    // needs at most four JSON bytes (three decimal digits plus separator), plus row overhead.
    let estimated = records.iter().try_fold(256usize, |total, record| {
        total.checked_add(record.protocol_data.len().saturating_mul(4))?.checked_add(192)
    }).ok_or("RPD size estimate overflow")?;
    if estimated > rkx3_core::protocol_record::MAX_RPD_BYTES {
        return Err(format!("预计编码超过 codec 的 {} MiB 文件上限", rkx3_core::protocol_record::MAX_RPD_BYTES / 1024 / 1024));
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let document = rkx3_core::protocol_record::Document { created_at: iso_utc(now.as_secs()), records: records.to_vec() };
    let bytes = rkx3_core::protocol_record::encode_rpd(&document)?;
    if bytes.len() as u64 > MAX_RPD_IO_BYTES { return Err("编码结果超过 64 MiB 上限".into()); }
    let temp = directory.join(format!(".RYKEN-X3-{}-{}.rpd.tmp", now.as_secs(), now.subsec_nanos()));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&temp).map_err(|e| format!("创建临时文件失败：{e}"))?;
    let write_result = (|| { file.write_all(&bytes)?; file.sync_all()?; Ok::<(), std::io::Error>(()) })();
    drop(file);
    if let Err(error) = write_result { let _ = fs::remove_file(&temp); return Err(format!("写入临时文件失败：{error}")); }
    let stamp = now.as_secs();
    for suffix in 0..1000u16 {
        let name = if suffix == 0 { format!("RYKEN-X3-{}-{:03}.rpd", stamp, now.subsec_millis()) }
            else { format!("RYKEN-X3-{}-{:03}-{}.rpd", stamp, now.subsec_millis(), suffix) };
        let final_path = directory.join(name);
        match fs::hard_link(&temp, &final_path) {
            Ok(()) => { let _ = fs::remove_file(&temp); return Ok(final_path); }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => { let _ = fs::remove_file(&temp); return Err(format!("安全发布 .rpd 文件失败：{e}")); }
        }
    }
    let _ = fs::remove_file(&temp);
    Err("无法生成唯一的 .rpd 文件名".into())
}

#[allow(dead_code)] // 旧自动命名导出的参考实现；PD 界面现统一走原生另存为路径。
fn write_pd_csv(directory: &std::path::Path, records: &[rkx3_core::protocol_record::Record]) -> Result<std::path::PathBuf, String> {
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};
    let bytes = capture::encode_pd_csv(records)?;
    fs::create_dir_all(directory).map_err(|e| format!("创建文档导出目录失败：{e}"))?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let temp = directory.join(format!(".RYKEN-X3-{}-{}.csv.tmp", now.as_secs(), now.subsec_nanos()));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&temp).map_err(|e| format!("创建 CSV 临时文件失败：{e}"))?;
    let result = (|| { file.write_all(&bytes)?; file.sync_all()?; Ok::<(), std::io::Error>(()) })();
    drop(file);
    if let Err(e) = result { let _ = fs::remove_file(&temp); return Err(format!("写入 CSV 失败：{e}")); }
    for suffix in 0..1000u16 {
        let name = if suffix == 0 { format!("RYKEN-X3-PD-{}-{:03}.csv", now.as_secs(), now.subsec_millis()) }
            else { format!("RYKEN-X3-PD-{}-{:03}-{}.csv", now.as_secs(), now.subsec_millis(), suffix) };
        let final_path = directory.join(name);
        match fs::hard_link(&temp, &final_path) {
            Ok(()) => { let _ = fs::remove_file(&temp); return Ok(final_path); }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => { let _ = fs::remove_file(&temp); return Err(format!("安全发布 CSV 文件失败：{e}")); }
        }
    }
    let _ = fs::remove_file(&temp);
    Err("无法生成唯一的 PD CSV 文件名".into())
}

/// 写用户通过系统“另存为”选定的确切路径（同目录临时文件，成功后替换）。
fn write_named_bytes(path: &std::path::Path, bytes: &[u8]) -> Result<std::path::PathBuf, String> {
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};
    let directory = path.parent().filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    fs::create_dir_all(directory).map_err(|e| format!("创建目标目录失败：{e}"))?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let temp = directory.join(format!(".RYKEN-X3-{}-{}.tmp", now.as_secs(), now.subsec_nanos()));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&temp)
        .map_err(|e| format!("创建临时文件失败：{e}"))?;
    let write_result = (|| { file.write_all(bytes)?; let _ = file.sync_all(); Ok::<(), std::io::Error>(()) })();
    drop(file);
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(format!("写入目标文件失败：{error}"));
    }
    if path.exists() {
        if let Err(error) = fs::remove_file(path) {
            let _ = fs::remove_file(&temp);
            return Err(format!("覆盖目标文件失败：{error}"));
        }
    }
    match fs::rename(&temp, path) {
        Ok(()) => Ok(path.to_path_buf()),
        Err(error) => { let _ = fs::remove_file(&temp); Err(format!("保存到目标文件失败：{error}")) }
    }
}

fn write_rpd_to(path: &std::path::Path, records: &[rkx3_core::protocol_record::Record]) -> Result<std::path::PathBuf, String> {
    use std::time::{SystemTime, UNIX_EPOCH};
    if records.is_empty() { return Err("没有可导出的 PD 记录".into()); }
    let estimated = records.iter().try_fold(256usize, |total, record| {
        total.checked_add(record.protocol_data.len().saturating_mul(4))?.checked_add(192)
    }).ok_or("RPD size estimate overflow")?;
    if estimated > rkx3_core::protocol_record::MAX_RPD_BYTES {
        return Err(format!("预计编码超过 codec 的 {} MiB 文件上限", rkx3_core::protocol_record::MAX_RPD_BYTES / 1024 / 1024));
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let document = rkx3_core::protocol_record::Document { created_at: iso_utc(now.as_secs()), records: records.to_vec() };
    let bytes = rkx3_core::protocol_record::encode_rpd(&document)?;
    if bytes.len() as u64 > MAX_RPD_IO_BYTES { return Err("编码结果超过 64 MiB 上限".into()); }
    write_named_bytes(path, &bytes)
}

fn write_pd_csv_to(path: &std::path::Path, records: &[rkx3_core::protocol_record::Record]) -> Result<std::path::PathBuf, String> {
    let bytes = capture::encode_pd_csv(records)?;
    write_named_bytes(path, &bytes)
}

fn write_capture_messages_csv(path: &std::path::Path, rows: &[CaptureCsvRow]) -> Result<std::path::PathBuf, String> {
    use std::fmt::Write as _;
    if rows.is_empty() { return Err("没有可导出的抓包报文".into()); }
    fn cell(value: &str) -> String {
        if value.bytes().any(|b| matches!(b, b',' | b'"' | b'\r' | b'\n')) {
            format!("\"{}\"", value.replace('"', "\"\""))
        } else { value.to_string() }
    }
    let mut out = String::with_capacity(rows.len().saturating_mul(160).saturating_add(256));
    out.push('\u{FEFF}');
    out.push_str("序号,协议,SOP,报文,消息ID,方向,耗时,VBUS(V),IBUS(A),CRC,解析,整帧\r\n");
    for row in rows {
        let _ = write!(out, "{},{},{},{},{},{},{},{},{},{},{},{}\r\n",
            cell(&row.number), cell(&row.protocol), cell(&row.sop), cell(&row.name),
            cell(&row.message_id), cell(&row.direction), cell(&row.elapsed),
            cell(&row.voltage), cell(&row.current), cell(&row.crc), cell(&row.detail), cell(&row.bytes));
    }
    write_named_bytes(path, out.as_bytes())
}

fn iso_utc(unix_seconds: u64) -> String {
    let days = (unix_seconds / 86_400) as i64;
    let day_seconds = unix_seconds % 86_400;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", year, month, day,
        day_seconds / 3600, (day_seconds / 60) % 60, day_seconds % 60)
}

fn imported_message(number: usize, record: &rkx3_core::protocol_record::Record) -> MessageItem {
    let protocol_hex = record.protocol_data.iter().map(|b| format!("{:02X}", b)).collect::<Vec<_>>().join(" ");
    let sop = record.protocol_data.first().map(|b| format!("0x{:02X}", b)).unwrap_or_else(|| "—".into());
    MessageItem {
        number: number.to_string().into(), elapsed: rkx3_core::protocol_record::format_time(record.time_ms).into(),
        protocol: "PD".into(), name: "导入 PD 报文".into(), short_name: "导入 PD 报文".into(), sop: sop.into(), message_id: "—".into(),
        tint: message_tint("导入 PD 报文"),
        direction: "—".into(), direction_label: "—".into(),
        revision: "—".into(), extended: "未知".into(),
        voltage: format!("{:.3}V", record.voltage).into(), current: format!("{:.3}A", record.current).into(),
        detail: format!("{} bytes · .rpd", record.protocol_data.len()).into(), crc: "导入".into(), bytes: protocol_hex.into(),
    }
}

/// 旧版分析页列表的报文缩写（详情始终显示完整名称）。
fn short_pd_name(name: &str) -> &str {
    match name {
        "GoodCRC" => "GoodCRC", "GotoMin" => "GotoMin", "Accept" => "Accept",
        "Reject" => "Reject", "Ping" => "Ping", "PS_RDY" => "PS_RDY",
        "Get_Source_Cap" => "Get_SrcCap", "Get_Sink_Cap" => "Get_SnkCap",
        "DR_Swap" => "DR_Swap", "PR_Swap" => "PR_Swap", "VCONN_Swap" => "VCN_Swap",
        "Wait" => "Wait", "Soft_Reset" => "Soft_Rst", "Not_Supported" => "NotSupp",
        "Get_Source_Cap_Extended" => "Get_SrcCapExt", "Get_Status" => "Get_Status",
        "FR_Swap" => "FR_Swap", "Get_PPS_Status" => "Get_PPSSt",
        "Get_Country_Codes" => "Get_CtyCd", "Get_Sink_Cap_Extended" => "Get_SnkCapExt",
        "Get_Source_Info" => "Get_SrcInfo", "Get_Revision" => "Get_Rev",
        "Get_Manufacturer_Info" => "Get_MfInfo", "Source_Capabilities" => "SrcCap",
        "Request" => "Request", "BIST" => "BIST", "Sink_Capabilities" => "SnkCap",
        "Battery_Status" => "BatStat", "Alert" => "Alert", "Get_Country_Info" => "Get_CtyInfo",
        "Enter_USB" => "EnterUSB", "EPR_Request" => "EPR_Req", "EPR_Mode" => "EPR_Mode",
        "Source_Info" => "Src_Info", "Revision" => "Revision", "Vendor_Defined" => "VendorDef",
        "Source_Capabilities_Extended" => "SrcCapExt", "Status" => "Status",
        "Get_Battery_Cap" => "Get_BatCap", "Get_Battery_Status" => "Get_BatSt",
        "Battery_Capabilities" => "BatCap", "Manufacturer_Info" => "Mf_Info",
        "Security_Request" => "Sec_Req", "Security_Response" => "Sec_Rsp",
        "Firmware_Update_Request" => "FW_UpdReq", "Firmware_Update_Response" => "FW_UpdRsp",
        "PPS_Status" => "PPS_Status", "Country_Info" => "Cty_Info", "Country_Codes" => "Cty_Codes",
        "Sink_Capabilities_Extended" => "SnkCapExt", "Extended_Control" => "Ext_Ctrl",
        "EPR_Source_Capabilities" => "EPR_SrcCap", "EPR_Sink_Capabilities" => "EPR_SnkCap",
        "Vendor_Defined_Extended" => "VendDefExt",
        other => other,
    }
}

/// 同一条报文类型在列表中始终使用同一种颜色，避免 Request / Accept / PS_RDY 等混在一起。
fn message_tint(name: &str) -> slint::Color {
    let fixed = match name {
        "Request" | "EPR_Request" => Some(0x2563ebu32),
        "Accept" => Some(0xdc2626),
        "PS_RDY" => Some(0x16a34a),
        "Source_Capabilities" | "EPR_Source_Capabilities" => Some(0x7c3aed),
        "Sink_Capabilities" | "EPR_Sink_Capabilities" => Some(0x0e7490),
        "Vendor_Defined" | "Vendor_Defined_Extended" => Some(0x0f766e),
        "Reject" | "Not_Supported" => Some(0xb91c1c),
        "Wait" => Some(0xb45309),
        _ => None,
    };
    let rgb = fixed.unwrap_or_else(|| {
        let mut hash: u32 = 2166136261;
        for byte in name.bytes() {
            hash ^= u32::from(byte);
            hash = hash.wrapping_mul(16777619);
        }
        const PALETTE: [u32; 10] = [
            0x2563eb, 0x0f766e, 0x7c3aed, 0xb45309, 0xbe185d,
            0x4d7c0f, 0x4338ca, 0x9a3412, 0x047857, 0x86198f,
        ];
        PALETTE[(hash as usize) % PALETTE.len()]
    });
    slint::Color::from_rgb_u8((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

fn direction_display(direction: &str) -> &str {
    match direction {
        "Source" | "Cable plug" => "SRC→SNK",
        "Sink" | "Port" => "SNK→SRC",
        other => other,
    }
}

/// 检测结果详情行：按 Windows x86 `detDetailRows2` / `pdDetailGroups`
/// 的规范顺序分组：Fix → SPRAVS → PPS → MiPPS → EPR → AVS。
fn detection_detail_rows(det: &rkx3_app::detect::Detect, key: &str) -> Vec<DetDetailItem> {
    let mut rows = Vec::new();
    let item = |label: &str, value: String| DetDetailItem { label: label.into(), value: value.into() };
    if key != "pd" {
        if let Some(tile) = det.tiles.get(key) {
            rows.extend(tile.rows.iter().map(|(label, value)| item(label, value.clone())));
        }
        return rows;
    }
    let power = det.pd_power.unwrap_or_default();
    let rated = [("PD", power.pdo), ("PPS", power.pps), ("SPRAVS", power.spravs)]
        .into_iter().filter(|(_, w)| *w > 0).map(|(name, w)| format!("{name} {w}W"))
        .collect::<Vec<_>>().join(" · ");
    if !rated.is_empty() { rows.push(item("功率档位", rated)); }
    let pick = |prefix: &str| det.pd_rows.iter()
        .filter(|(label, _)| label.starts_with(prefix)).cloned().collect::<Vec<_>>();
    let groups: [(&str, Vec<(String, String)>); 6] = [
        ("固定档 Fix（≤20V）", pick("Fix")),
        ("SPR AVS（PD3.2 可调）", pick("SPRAVS")),
        ("可调 PPS", pick("PPS")),
        ("MiPPS（小米私有 PPS）", pick("MIPPS")),
        ("EPR 扩展功率", pick("EPR")),
        ("AVS 可调电压", pick("AVS")),
    ];
    for (heading, list) in groups {
        if list.is_empty() { continue; }
        rows.push(item(heading, String::new()));
        for (label, value) in list {
            let shown = if let Some(suffix) = label.strip_prefix("MIPPS") { format!("MiPPS{suffix}") }
                else if label == "SPRAVS" { "SPRAVS（PD3.2）".to_string() } else { label };
            rows.push(item(&shown, value));
        }
    }
    if power.mipps > 0 { rows.push(item("MiPPS 总功率", format!("{}W", power.mipps))); }
    let ea = [("EPR", power.epr), ("AVS", power.avs)].into_iter()
        .filter(|(_, w)| *w > 0).map(|(name, w)| format!("{name} {w}W"))
        .collect::<Vec<_>>().join(" · ");
    if !ea.is_empty() { rows.push(item("EPR / AVS 功率", ea)); }
    rows
}

fn export_self_test_args() -> Option<(bool, std::path::PathBuf)> {
    let mut args = std::env::args().skip(1);
    let mode = args.next()?;
    let stress = match mode.as_str() {
        "--selftest-export" => false,
        "--stress-export" => true,
        _ => return None,
    };
    args.next().map(|p| (stress, std::path::PathBuf::from(p)))
}

/// 发布验收：真机采集三秒后导出并读回；压力模式保留完整记录与导出快照，
/// 由外部进程采样峰值内存。不对 60 万点 RDB 构建 JSON AST 以免污染导出内存测试。
fn selftest_export(stress: bool, dir: &std::path::Path) -> Result<(), String> {
    let mut st = LinkState::new();
    if stress {
        st.session.rec.points = (0..600_000).map(|n| rkx3_app::Point {
            t: n as f64 * 0.004,
            v: 4.95, i: 0.96, p: 4.752,
            ah: n as f32 * 0.96 / 900_000.0,
            wh: n as f32 * 4.752 / 900_000.0,
            temp: 38.0, dp: 2.66, dm: 2.61, cc1: 0.45, cc2: 0.13,
            phone_power: 78.0,
        }).collect();
    } else {
        #[cfg(windows)]
        let _ = st.try_open();
        st.begin();
        st.session.rec.start(st.now());
        let end = Instant::now();
        while end.elapsed() < Duration::from_secs(3) {
            st.pump(st.now());
            std::thread::sleep(Duration::from_millis(5));
        }
        st.session.rec.stop();
        st.shutdown();
    }
    if st.session.rec.points.is_empty() { return Err("未采集到有效记录点".into()); }
    let snapshot = st.session.rec.points.clone();
    let count = snapshot.len();
    if !stress {
        let min_t = snapshot.first().map(|p| p.t).unwrap_or(0.0);
        let max_t = snapshot.last().map(|p| p.t).unwrap_or(min_t);
        let rate = if max_t > min_t {
            (count - 1) as f64 / (max_t - min_t)
        } else {
            0.0
        };
        println!("live capture: points={count}, span={:.3}s, rate~{:.1}Hz, CRC errors={}",
            max_t - min_t, rate, st.session.stats.crc_bad);
        if count < 300 || rate < 150.0 { return Err("真机采样数或帧率低于导出验收阈值".into()); }
        if st.session.stats.crc_bad != 0 { return Err("真机收流出现 CRC 错误".into()); }
    }
    let started = Instant::now();
    println!("export validation: points={count}, point_bytes={}, snapshot_bytes={}",
        std::mem::size_of::<rkx3_app::Point>(), count * std::mem::size_of::<rkx3_app::Point>());
    let rdb = export::write_record(dir, &snapshot, 0, export::Format::Rdb)?;
    let csv = export::write_record(dir, &snapshot, 0, export::Format::Csv)?;
    if !stress {
        let rb = rkx3_core::record::decode_rdb(&std::fs::read(&rdb).map_err(|e| e.to_string())?)?;
        let cb = rkx3_core::record::decode_csv(&std::fs::read_to_string(&csv).map_err(|e| e.to_string())?)?;
        if rb.len() != count || cb.len() != count {
            return Err("导出前后点数不一致".into());
        }
        if rb.len() != count || cb.len() != count { return Err("导出文件点数异常".into()); }
        for (idx, point) in snapshot.iter().enumerate() {
            for sample in [&rb[idx], &cb[idx]] {
              for (a, b) in [(sample.t as f32, (point.t - snapshot[0].t) as f32), (sample.v, point.v), (sample.i, point.i),
                (sample.p, point.p), (sample.ah, point.ah), (sample.e, point.wh), (sample.temp.unwrap_or(0.0), point.temp),
                (sample.dp, point.dp), (sample.dm, point.dm),
                (sample.cc1, point.cc1), (sample.cc2, point.cc2),
                (sample.phone_power, point.phone_power)] {
                if (a - b).abs() > 0.001 { return Err(format!("第 {idx} 点往返不一致：读取 {a}，期望 {b}")); }
              }
            }
        }
    }
    println!("RDB: {} ({} bytes)", rdb.display(), std::fs::metadata(&rdb).map_err(|e| e.to_string())?.len());
    println!("CSV: {} ({} bytes)", csv.display(), std::fs::metadata(&csv).map_err(|e| e.to_string())?.len());
    println!("export validation PASS: elapsed={:.3}s, retained_points={}", started.elapsed().as_secs_f64(), st.session.rec.points.len());
    Ok(())
}

/// 无界面自检：真机收流 3 秒 → 渲染 → 统计像素。返回 PlatformError 以便复用 main 的签名。
fn selftest_chart() -> Result<(), slint::PlatformError> {
    let mut st = LinkState::new();
    #[cfg(windows)]
    let _ = st.try_open();
    st.begin();
    let t0 = Instant::now();
    st.session.rec.start(st.now());
    while t0.elapsed() < Duration::from_secs(3) {
        let n = st.now();
        st.pump(n);
        std::thread::sleep(Duration::from_millis(5));
    }
    let pts = &st.session.rec.points;
    println!("采集点数 = {}", pts.len());
    if pts.is_empty() {
        println!("✗ 没采到点（设备未连接？）");
        return Ok(());
    }

    let mk = |f: fn(&rkx3_app::Point) -> f32, c: slint::Rgb8Pixel| Series {
        color: c,
        points: pts,
        value: f,
    };
    let series = vec![
        mk(|p| p.v, slint::Rgb8Pixel { r: 22, g: 163, b: 74 }),
        mk(|p| p.i, slint::Rgb8Pixel { r: 37, g: 99, b: 235 }),
        mk(|p| p.p, slint::Rgb8Pixel { r: 220, g: 38, b: 38 }),
        mk(|p| p.wh, slint::Rgb8Pixel { r: 15, g: 157, b: 143 }),
    ];
    let mut options = plot::PlotOptions::default();
    options.visible = [true, true, true, true, false, false];
    let last_t = pts.last().map(|p| p.t as f32).unwrap_or(0.0);
    let tmax = last_t.max(30.0);
    // 自检按 2× 分辨率渲染，模拟高分屏
    let buf = plot::render_with_options(2320, 1040, &series, tmax - 30.0, tmax, false, None, None, None, None, &options);
    // 单独渲染电压曲线，用来量「连续与否」—— 多条线叠加时后画的会盖住先画的
    let voltage_only = vec![Series {
        color: slint::Rgb8Pixel { r: 22, g: 163, b: 74 },
        points: pts,
        value: |p| p.v,
    }];
    let voltage_options = plot::PlotOptions { visible: [true, false, false, false, false, false], ..plot::PlotOptions::default() };
    let gbuf = plot::render_with_options(2320, 1040, &voltage_only, tmax - 30.0, tmax, false, None, None, None, None, &voltage_options);
    let s = buf.as_slice();
    let mut green = 0usize;
    let mut blue = 0usize;
    let mut red = 0usize;
    let mut teal = 0usize;
    for px in s {
        if px.r < 80 && px.g > 120 && px.b < 120 {
            green += 1;
        }
        if px.b > 180 && px.r < 90 {
            blue += 1;
        }
        if px.r > 180 && px.g < 100 && px.b < 100 {
            red += 1;
        }
        if px.r < 80 && px.g > 100 && px.b > 100 {
            teal += 1;
        }
    }
    println!("像素统计：绿(V)={} 蓝(A)={} 红(W)={} 青(Wh)={}", green, blue, red, teal);

    // ★ 连续性检查：散点状曲线会有大量「空列」，连续线不会。
    //   对每个系列统计「首末着色列之间，有多少列完全没有该颜色」。
    let w = gbuf.width() as usize;
    let h = gbuf.height() as usize;
    let is_green = |px: &slint::Rgb8Pixel| px.r < 80 && px.g > 120 && px.b < 120;
    let mut cols = vec![false; w];
    for y in 0..h {
        for x in 0..w {
            if is_green(&gbuf.as_slice()[y * w + x]) {
                cols[x] = true;
            }
        }
    }
    let first = cols.iter().position(|&b| b).unwrap_or(0);
    let last = cols.iter().rposition(|&b| b).unwrap_or(0);
    let span = last.saturating_sub(first) + 1;
    let filled = cols[first..=last].iter().filter(|&&b| b).count();
    let ratio = if span > 0 { filled as f64 / span as f64 } else { 0.0 };
    println!(
        "电压曲线连续性：{}/{} 列有像素（{:.1}%；散点状会明显偏低）",
        filled,
        span,
        ratio * 100.0
    );

    let ok = green > 50 && blue > 50 && red > 50 && teal > 50 && ratio > 0.95;
    println!(
        "{}",
        if ok {
            "✅ 四条叠加曲线都画出来了，且电压曲线连续（无散点）"
        } else if ratio <= 0.95 {
            "✗ 曲线不连续 —— 仍是散点状"
        } else {
            "✗ 有曲线没画出来"
        }
    );
    Ok(())
}

/// 与设备的连接状态
struct LinkState {
    session: Session,
    diagnostics: diagnostics::Diagnostics,
    file_actions: Vec<FileActionEntry>,
    last_log_version: u64,
    log_refresh_at_ms: u64,
    report_log_at_ms: u64,
    #[cfg(windows)]
    hid: Option<Arc<rkx3_hid::Hid>>,
    #[cfg(windows)]
    rx: Option<std::sync::mpsc::Receiver<rkx3_hid::TimestampedReport>>,
    #[cfg(windows)]
    write_tx: Option<std::sync::mpsc::SyncSender<Vec<u8>>>,
    #[cfg(windows)]
    write_rx: Option<std::sync::mpsc::Receiver<HidWriteCompletion>>,
    #[cfg(windows)]
    pending_hid_writes: usize,
    #[cfg(windows)]
    stop: Option<Arc<AtomicBool>>,
    started: Instant,
    auto_connect_enabled: bool,
    auto_connect_retry_at_ms: u64,
    /// 平滑后的帧率
    hz_now: f64,
    hz_ms: u64,
    hz_frames: u64,
    /// 诱骗页档位表的最近一次签名，用来判断要不要重建模型
    last_decoy_sig: (u8, u32, usize),
    last_decoy_tiers: Vec<rkx3_core::tier::TierRow>,
    selected_decoy_tier: i32,
    decoy_adjust_v: i32,
    decoy_adjust_i: i32,
    /// 置位后立即刷新一次诱骗页
    sync_decoy: bool,
    /// 检测模式（1=自动 2=PD3.0&3.2 3=PD3.1 4=私有PPS）
    det_mode: u8,
    det_emarker: bool,
    det_emarker_index: u8,
    emarker_entries: std::collections::BTreeMap<u8, String>,
    emarker_query_started: bool,
    emarker_query_done: bool,
    emarker_query_deadline_ms: u64,
    emarker_query_retry_at_ms: Option<u64>,
    emarker_query_total: u8,
    emarker_query_extended: bool,
    emarker_query_note: String,
    last_emarker_ui_options: Vec<(u8, String)>,
    last_emarker_ui_index: Option<i32>,
    det_power_bank: bool,
    det_auto_pe: bool,
    /// 显式停止检测后延迟恢复测量流，避免设备在启动/停止命令紧邻时卡在任务切换。
    det_resume_at_ms: Option<u64>,
    sync_det: bool,
    last_det_sig: u64,
    det_export_note: String,
    /// 最近一次成功开始的检测所用配置快照；导出只读这个，不读当前下拉框。
    det_run: Option<DetectionImageSettings>,
    /// NO eMarker 二次确认弹窗的当前目的；None 表示弹窗未打开。
    det_emarker_prompt: Option<DetEmarkerPrompt>,
    det_emarker_input: String,
    det_emarker_none_checked: bool,
    det_emarker_note: String,
    det_detail_open: bool,
    det_detail_key: String,
    det_detail_note: String,
    det_detail_query_pending: bool,
    det_detail_query_tries: u8,
    det_pd_auto_query_started: bool,
    det_detail_deadline_ms: u64,
    det_detail_gate_owned: bool,
    messages: VecDeque<MessageItem>,
    message_version: u64,
    last_message_version: u64,
    selected_message_number: String,
    capture_on: bool,
    hide_good_crc: bool,
    capture_note: String,
    pending_capture_export: Option<CaptureExportKind>,
    default_export_dir: Option<std::path::PathBuf>,
    export_dir_confirmed: bool,
    capture_mode: u8,
    capture_started_ms: u64,
    pd_rx_30_reports: u64,
    pd_rx_30_decoded: u64,
    pd_rx_30_rejected: u64,
    pd_rx_30_reject_samples: u8,
    pdo_window_open: bool,
    pdo_query_busy: bool,
    pdo_query_pending: bool,
    pdo_gate_owned: bool,
    pdo_deadline_ms: u64,
    pdo_close_gate_at_ms: Option<u64>,
    pdo_note: String,
    pdo_table: Option<rkx3_core::pdo_table::PdoTable>,
    last_pdo_table: Option<rkx3_core::pdo_table::PdoTable>,
    capture_seq: u64,
    extended_assembler: capture::ExtendedAssembler,
    sequence_gap_log: Option<std::fs::File>,
    last_measurement_arrival_ms: Option<u64>,
    pd_records: Vec<Arc<rkx3_core::protocol_record::Record>>,
    rpd_tx: Sender<RpdRequest>,
    rpd_rx: Receiver<RpdResult>,
    rpd_busy: bool,
    offline_files: Vec<rkx3_app::offline::OfflineFile>,
    offline_list_total: Option<usize>,
    offline_list_deadline_ms: u64,
    offline_transfer_file: Option<rkx3_app::offline::OfflineFile>,
    offline_transfer: Option<rkx3_app::offline::FileTransfer>,
    offline_transfer_deadline_ms: u64,
    offline_export_busy: bool,
    offline_note: String,
    offline_version: u64,
    last_offline_version: u64,
    curve_import_busy: bool,
    curve_import_note: String,
    curve_import_pending_name: String,
    curve_import_window: Option<CurveImportWindow>,
    pending_imported_curve: Option<Vec<rkx3_app::Point>>,
    sample_ms: u64,
    export_note: String,
    export_tx: Sender<ExportRequest>,
    export_rx: Receiver<ExportResult>,
    start_pending: bool,
    export_busy: bool,
    capacity_stopped: bool,
    last_export_ok: bool,
    rotate_retry_at_ms: u64,
    saved_points: usize,
    selected_metric: i32,
    plot_view: Option<(f64, f64)>,
    /// x86「复位视图/缩放」后的全量跟随；默认只跟随最近 60 秒。
    plot_follow_all: bool,
    plot_hover_t: Option<f64>,
    data_line_hover_t: Option<f64>,
    mini_hover_active: bool,
    plot_marker_t: Option<f64>,
    data_line_width_px: usize,
    plot_drag: Option<(f32, f64, f64)>,
    measurement_active: bool,
    measurement_a_index: Option<usize>,
    measurement_b_index: Option<usize>,
    measurement_drag: Option<u8>,
    measurement_summary: String,
    measurement_dialog_open: bool,
    plot_width_px: usize,
    overview_width_px: usize,
    /// Windows x86 全范围节选条拖动：(0 左边缘 / 1 右边缘 / 2 框内, 起始 x, 起始 a, 起始 b)
    overview_drag: Option<(u8, f32, f64, f64)>,
    plot_options: plot::PlotOptions,
    safety_pending: u8,
    safety_prompt_enabled: bool,
    /// 最近一次显示“移除端口设备”每日提醒的本地日期（YYYY-MM-DD）。
    removal_prompt_date: String,
}

struct ExportRequest {
    points: Vec<rkx3_app::Point>,
    sample_ms: u64,
    formats: Vec<export::Format>,
    start_after: bool,
    rotate_through_t: Option<f64>,
    point_count: usize,
    destination: Option<std::path::PathBuf>,
}

struct ExportResult {
    result: Result<Vec<std::path::PathBuf>, String>,
    start_after: bool,
    rotate_through_t: Option<f64>,
    point_count: usize,
    warning: Option<String>,
}

struct FileActionEntry {
    title: String,
    path: std::path::PathBuf,
}

#[derive(Clone)]
struct CaptureCsvRow {
    number: String, protocol: String, sop: String, name: String, message_id: String,
    direction: String, elapsed: String, voltage: String, current: String,
    crc: String, detail: String, bytes: String,
}

enum RpdRequest {
    Export { records: Vec<Arc<rkx3_core::protocol_record::Record>>, destination: std::path::PathBuf },
    ExportCsv { records: Vec<Arc<rkx3_core::protocol_record::Record>>, destination: std::path::PathBuf },
    ExportMessagesCsv { rows: Vec<CaptureCsvRow>, destination: std::path::PathBuf },
    Import { path: std::path::PathBuf },
    ImportCsv { path: std::path::PathBuf },
    ImportCurve { path: std::path::PathBuf },
    OfflineCsv { file: rkx3_app::offline::OfflineFile, bytes: Vec<u8>, directory: std::path::PathBuf },
}

enum RpdResult {
    Export(Result<(std::path::PathBuf, usize), String>),
    ExportCsv(Result<(std::path::PathBuf, usize), String>),
    ExportMessagesCsv(Result<(std::path::PathBuf, usize), String>),
    Import(Result<rkx3_core::protocol_record::Document, String>),
    ImportCsv(Result<rkx3_core::protocol_record::Document, String>),
    ImportCurve(Result<Vec<rkx3_app::Point>, String>),
    OfflineCsv(Result<std::path::PathBuf, String>),
}

fn import_curve_file(path: &std::path::Path) -> Result<Vec<rkx3_app::Point>, String> {
    use std::io::Read;
    let extension = path.extension().and_then(std::ffi::OsStr::to_str).unwrap_or("").to_ascii_lowercase();
    let limit = match extension.as_str() {
        "rdb" => rkx3_core::record::MAX_RDB_BYTES,
        "csv" => rkx3_core::record::MAX_CSV_BYTES,
        _ => return Err("曲线导入仅支持 .csv 或 .rdb 文件".into()),
    };
    let file = std::fs::File::open(path).map_err(|e| format!("无法打开文件：{e}"))?;
    let size = file.metadata().map_err(|e| format!("无法读取文件属性：{e}"))?.len();
    if size > limit as u64 { return Err(format!("文件超过导入上限（{} MiB）", limit / 1024 / 1024)); }
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(limit as u64 + 1).read_to_end(&mut bytes).map_err(|e| format!("读取文件失败：{e}"))?;
    if bytes.len() > limit { return Err(format!("文件超过导入上限（{} MiB）", limit / 1024 / 1024)); }
    import_curve_bytes(&extension, &bytes)
}

fn import_curve_bytes(extension: &str, bytes: &[u8]) -> Result<Vec<rkx3_app::Point>, String> {
    let samples = match extension.to_ascii_lowercase().as_str() {
        "rdb" => rkx3_core::record::decode_rdb(bytes)?,
        "csv" => rkx3_core::record::decode_csv(std::str::from_utf8(bytes).map_err(|e| e.to_string())?)?,
        _ => return Err("曲线导入仅支持 .csv 或 .rdb 文件".into()),
    };
    let mut previous = None;
    let mut points = Vec::with_capacity(samples.len());
    for (index, sample) in samples.into_iter().enumerate() {
        if !sample.t.is_finite() || sample.t < 0.0 || previous.map_or(false, |t| sample.t < t)
            || !sample.v.is_finite() || !sample.i.is_finite() || !sample.p.is_finite()
            || !sample.ah.is_finite() || !sample.e.is_finite() || !sample.temp.map_or(true, f32::is_finite)
            || !sample.dp.is_finite() || !sample.dm.is_finite() || !sample.cc1.is_finite()
            || !sample.cc2.is_finite() || !sample.phone_power.is_finite() {
            return Err(format!("第 {} 个采样点包含无效值或时间顺序错误", index + 1));
        }
        previous = Some(sample.t);
        points.push(rkx3_app::Point {
            t: sample.t, v: sample.v, i: sample.i, p: sample.p, ah: sample.ah, wh: sample.e,
            temp: sample.temp.unwrap_or(0.0), dp: sample.dp, dm: sample.dm, cc1: sample.cc1,
            cc2: sample.cc2, phone_power: sample.phone_power,
        });
    }
    if points.is_empty() { return Err("文件中没有可导入的曲线采样点".into()); }
    Ok(points)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceOpen {
    Unavailable,
    Streaming,
    Iap,
}

fn point_voltage(p: &rkx3_app::Point) -> f32 { p.v }
fn point_current(p: &rkx3_app::Point) -> f32 { p.i }
fn point_power(p: &rkx3_app::Point) -> f32 { p.p }
fn point_energy(p: &rkx3_app::Point) -> f32 { p.wh }
fn point_ah(p: &rkx3_app::Point) -> f32 { p.ah }
fn point_temp(p: &rkx3_app::Point) -> f32 {
    // Non-Pro RKX3 reports 10000 as a "no temperature sensor" sentinel.
    if p.temp == 10000.0 { f32::NAN } else { p.temp }
}

/// INFO 帧本身没有型号字段；按用户给出的设备温度判据识别：
/// 正常温度读数 = RYKEN-X3 Pro；固定哨兵 10000 = RKX3（非 Pro）。
fn device_model_from_temperature(temp: Option<f32>) -> &'static str {
    match temp {
        Some(value) if value == 10000.0 => "RKX3（非 Pro）",
        Some(value) if value.is_finite() => "RYKEN-X3 Pro",
        _ => "—（等待测量帧）",
    }
}

/// 本机调试解锁码：用于反复安装、卸载测试时跳过安全确认和高级设置验证。
const DEBUG_BYPASS_CODE: &str = "susu3482473735";

fn is_debug_bypass(input: &str) -> bool {
    input.trim() == DEBUG_BYPASS_CODE
}

fn license_path() -> Option<std::path::PathBuf> {
    std::env::var_os("APPDATA").map(|root| std::path::PathBuf::from(root).join("RYKEN-X3").join("license.txt"))
}

fn license_matches_sn(sn: &str) -> bool {
    let Some(path) = license_path() else { return false; };
    let Ok(saved) = std::fs::read_to_string(path) else { return false; };
    rkx3_app::safety::norm_sn(saved.trim()) == rkx3_app::safety::norm_sn(sn)
}

fn save_license(sn: &str) -> Result<(), String> {
    let Some(path) = license_path() else { return Err("无法确定用户授权目录".into()); };
    let Some(parent) = path.parent() else { return Err("无法创建用户授权目录".into()); };
    std::fs::create_dir_all(parent).map_err(|e| format!("创建授权目录失败：{e}"))?;
    std::fs::write(path, rkx3_app::safety::norm_sn(sn)).map_err(|e| format!("保存授权失败：{e}"))
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct PersistedSettings {
    visible: [bool; 6],
    multipliers: [f32; 6],
    fill_power: bool,
    scale: f32,
    #[serde(default)]
    sample_ms: u64,
    export_dir: Option<String>,
    #[serde(default)]
    export_dir_confirmed: bool,
    #[serde(default = "default_detection_mode")]
    det_mode: u8,
    #[serde(default)]
    det_emarker: bool,
    #[serde(default)]
    det_emarker_index: Option<u8>,
    #[serde(default)]
    det_power_bank: bool,
    #[serde(default = "default_auto_pe")]
    det_auto_pe: bool,
    #[serde(default = "default_safety_prompt_enabled")]
    safety_prompt_enabled: bool,
    #[serde(default)]
    removal_prompt_date: String,
}

fn default_detection_mode() -> u8 { 1 }
fn default_auto_pe() -> bool { true }
fn default_safety_prompt_enabled() -> bool { true }

fn settings_path() -> Option<std::path::PathBuf> {
    std::env::var_os("APPDATA").map(|root| std::path::PathBuf::from(root).join("RYKEN-X3").join("settings.json"))
}

fn load_persisted_settings() -> Option<PersistedSettings> {
    let path = settings_path()?;
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_settings_file_verified(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    let Some(parent) = path.parent() else { return Err("设置文件路径无效".into()); };
    std::fs::create_dir_all(parent).map_err(|error| format!("创建设置目录失败：{error}"))?;
    let filename = path.file_name().and_then(|name| name.to_str()).unwrap_or("settings.json");
    let temp = parent.join(format!(".{filename}.{}.tmp", std::process::id()));
    let write_result = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("写入设置文件失败：{error}"));
    }
    let read_back = match std::fs::read(&temp) {
        Ok(value) => value,
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            return Err(format!("读取设置临时文件失败：{error}"));
        }
    };
    if read_back != bytes {
        let _ = std::fs::remove_file(&temp);
        return Err("设置文件写入后校验失败（读回内容不一致）".into());
    }
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("替换设置文件失败：{error}"));
    }
    match std::fs::read(path) {
        Ok(after_replace) if after_replace == bytes => Ok(()),
        Ok(_) => Err("设置文件替换后校验失败（读回内容不一致）".into()),
        Err(error) => Err(format!("设置文件替换后读取失败：{error}")),
    }
}

fn save_persisted_settings(state: &LinkState) -> Result<(), String> {
    let path = settings_path().ok_or_else(|| "找不到设置目录（APPDATA）".to_string())?;
    let settings = PersistedSettings {
        visible: state.plot_options.visible,
        multipliers: state.plot_options.multipliers,
        fill_power: state.plot_options.fill_power,
        scale: state.plot_options.scale,
        sample_ms: state.sample_ms,
        export_dir: state.default_export_dir.as_ref().map(|dir| dir.to_string_lossy().into_owned()),
        export_dir_confirmed: state.export_dir_confirmed,
        det_mode: state.det_mode,
        det_emarker: state.det_emarker,
        det_emarker_index: Some(state.det_emarker_index),
        det_power_bank: state.det_power_bank,
        det_auto_pe: state.det_auto_pe,
        safety_prompt_enabled: state.safety_prompt_enabled,
        removal_prompt_date: state.removal_prompt_date.clone(),
    };
    let text = serde_json::to_vec_pretty(&settings).map_err(|error| format!("设置序列化失败：{error}"))?;
    write_settings_file_verified(&path, &text)
}

fn set_safety_context(ui: &MainWindow, sn: &str) {
    let now = chrono::Local::now();
    ui.set_safety_sn(sn.into());
    ui.set_safety_time(format!("{:02}{:02}", now.hour(), now.minute()).into());
}

fn detail_units(text: &str) -> usize {
    text.chars().map(|ch| if ch.is_ascii() { 1 } else { 2 }).sum()
}

fn detail_label_width(text: &str) -> i32 {
    ((detail_units(text) * 6 + 4).clamp(46, 220)) as i32
}

fn format_elapsed(seconds: f64) -> String {
    let whole = seconds.max(0.0) as u64;
    let hours = whole / 3600;
    let minutes = (whole % 3600) / 60;
    let seconds = whole % 60;
    if hours > 0 { format!("{}:{:02}:{:02}", hours, minutes, seconds) }
    else { format!("{}:{:02}", minutes, seconds) }
}

/// Windows x86 fmtT：截断到整秒，`[H:]MM:SS`。
fn format_elapsed_x86(seconds: f64) -> String {
    let seconds = seconds.max(0.0).floor() as u64;
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let seconds = seconds % 60;
    if hours > 0 { format!("{hours}:{minutes:02}:{seconds:02}") }
    else { format!("{minutes:02}:{seconds:02}") }
}

/// Windows x86 fmtV 的数值位数。
fn format_value_x86(value: f32) -> String {
    let magnitude = value.abs();
    let digits = if magnitude >= 1000.0 { 0 } else if magnitude >= 100.0 { 1 }
        else if magnitude >= 0.1 { 2 } else { 3 };
    format!("{value:.*}", digits)
}

fn measurement_report(points: &[rkx3_app::Point], a: usize, b: usize) -> String {
    if points.is_empty() { return "没有可测量的记录点。".into(); }
    let ia = a.min(b).min(points.len() - 1);
    let ib = a.max(b).min(points.len() - 1);
    let p0 = &points[a.min(points.len() - 1)];
    let p1 = &points[b.min(points.len() - 1)];
    let first = &points[ia];
    let last = &points[ib];
    let duration = (last.t - first.t).max(0.0);
    let dwh = last.wh - first.wh;
    let dma = (last.ah - first.ah) * 1000.0;
    let dwh_display = if dwh.is_finite() && dwh >= 0.0 { format!("{dwh:.3}") } else { "—".into() };
    let dma_display = if dma.is_finite() && dma >= 0.0 { format!("{dma:.1}") } else { "—".into() };
    let average_power = if duration.is_finite() && duration > 0.0 && dwh.is_finite() && dwh >= 0.0 {
        format!("{:.1}", dwh as f64 / (duration / 3600.0))
    } else { "—".into() };
    let stat = |get: fn(&rkx3_app::Point) -> f32| {
        let (sum, max, count) = points[ia..=ib].iter().map(get).filter(|v| v.is_finite())
            .fold((0.0f64, f32::NEG_INFINITY, 0usize), |(sum, max, n), v| (sum + v as f64, max.max(v), n + 1));
        if count == 0 { return "—".to_string(); }
        let avg = sum / count as f64;
        format!("{avg:.2}/{max:.2}")
    };
    format!("P0 {}，P1 {} · 时间顺序 {} → {} · {} 点 · Δt {:.1}s · ΔWh {} · ΔmAh {} · 平均功率 {}W   V均/峰 {}  I均/峰 {}  P均/峰 {}  温度均/峰 {}℃",
        format_elapsed(p0.t), format_elapsed(p1.t), format_elapsed(first.t), format_elapsed(last.t), ib - ia + 1, duration, dwh_display, dma_display, average_power,
        stat(|p| p.v), stat(|p| p.i), stat(|p| p.p), stat(point_temp))
}

fn measurement_details(points: &[rkx3_app::Point], a: usize, b: usize) ->
    (String, String, String, String, String, String, Vec<MeasurementRow>) {
    if points.is_empty() {
        return (String::new(), String::new(), "—".into(), "—".into(), "—".into(), "—".into(), Vec::new());
    }
    let a = a.min(points.len() - 1);
    let b = b.min(points.len() - 1);
    let start = &points[a];
    let end = &points[b];
    let lo = a.min(b);
    let hi = a.max(b);
    let first = &points[lo];
    let last = &points[hi];
    let duration = (last.t - first.t).abs();
    let dwh = (end.wh - start.wh).abs();
    let dah = (end.ah - start.ah).abs() * 1000.0;
    let avg_power = if duration > 0.0 && dwh.is_finite() { dwh as f64 / (duration / 3600.0) } else { f64::NAN };
    let fmt = |value: f32| if value.is_finite() { format!("{value:.2}") } else { "—".into() };
    let fmt_temp = |value: f32| if value.is_finite() && value != 10000.0 { format!("{value:.2}") } else { "—".into() };
    let row = |name: &str, get: fn(&rkx3_app::Point) -> f32, temperature: bool| {
        let values = points[lo..=hi].iter().map(get).filter(|value| value.is_finite() && (!temperature || *value != 10000.0))
            .collect::<Vec<_>>();
        let average = if values.is_empty() { "—".into() } else { format!("{:.2}", values.iter().map(|v| *v as f64).sum::<f64>() / values.len() as f64) };
        let maximum = values.iter().copied().reduce(f32::max).map(|value| format!("{value:.2}")).unwrap_or_else(|| "—".into());
        MeasurementRow { name: name.into(), start: if temperature { fmt_temp(get(start)) } else { fmt(get(start)) }.into(),
            end: if temperature { fmt_temp(get(end)) } else { fmt(get(end)) }.into(), average: average.into(), maximum: maximum.into() }
    };
    let range = format!("{} → {}", format_elapsed_x86(start.t), format_elapsed_x86(end.t));
    let count = format!("{} 点", hi - lo + 1);
    let duration = if duration < 60.0 { format!("{duration:.1} s") } else { format_elapsed_x86(duration) };
    let energy = if dwh.is_finite() { format!("{dwh:.3} Wh") } else { "—".into() };
    let capacity = if dah.is_finite() { format!("{dah:.1} mAh") } else { "—".into() };
    let average_power = if avg_power.is_finite() { format!("{avg_power:.1} W") } else { "—".into() };
    let rows = vec![
        row("电压 V", |point| point.v, false),
        row("电流 A", |point| point.i, false),
        row("功率 W", |point| point.p, false),
        row("温度 °C", point_temp, true),
    ];
    (range, count, duration, energy, capacity, average_power, rows)
}

/// Same CC Rp-voltage estimate and wording as the x86 data-line detail modal.
fn cc_judge(c1: f32, c2: f32) -> String {
    let voltage = c1.max(c2);
    let side = if c1 >= c2 { "CC1" } else { "CC2" };
    let state = if voltage < 0.08 { "CC 未连接（线缆没插 / 设备未通信）" }
        else if voltage < 0.25 { "Sink · 默认 USB（500 mA）" }
        else if voltage < 0.55 { "Sink · 1.5 A 档" }
        else if voltage < 1.00 { "Sink · 3 A 档" }
        else if voltage < 1.85 { "Source · 3 A 档" }
        else if voltage < 2.80 { "Source · 1.5 A 档" }
        else { "Source · 默认 USB（500 mA）" };
    if voltage < 0.08 {
        state.to_string()
    } else {
        format!("{state}　·　{side} 有效（{}）", if side == "CC1" { "正向插入" } else { "反向插入" })
    }
}

fn imported_curve_summary(points: &[rkx3_app::Point], name: &str) -> String {
    let first = points.first().map(|point| point.t).unwrap_or(0.0);
    let last = points.last().map(|point| point.t).unwrap_or(first);
    let max_voltage = points.iter().map(|point| point.v).filter(|value| value.is_finite()).fold(f32::NEG_INFINITY, f32::max);
    let peak_power = points.iter().map(|point| point.p).filter(|value| value.is_finite()).fold(f32::NEG_INFINITY, f32::max);
    let peak = if max_voltage.is_finite() { format!("{max_voltage:.2} V") } else { "—".into() };
    let power = if peak_power.is_finite() { format!("{peak_power:.2} W") } else { "—".into() };
    format!("{name} · {} 点 · 时长 {} · 最高电压 {peak} · 峰值功率 {power}", points.len(),
        format_elapsed_x86((last - first).max(0.0)))
}

fn imported_curve_image(points: &[rkx3_app::Point], options: &plot::PlotOptions, width: usize, height: usize) -> slint::Image {
    let series = vec![
        Series { color: slint::Rgb8Pixel { r: 22, g: 163, b: 74 }, points, value: point_voltage },
        Series { color: slint::Rgb8Pixel { r: 37, g: 99, b: 235 }, points, value: point_current },
        Series { color: slint::Rgb8Pixel { r: 220, g: 38, b: 38 }, points, value: point_power },
        Series { color: slint::Rgb8Pixel { r: 15, g: 157, b: 143 }, points, value: point_energy },
        Series { color: slint::Rgb8Pixel { r: 124, g: 58, b: 237 }, points, value: point_ah },
        Series { color: slint::Rgb8Pixel { r: 217, g: 119, b: 6 }, points, value: point_temp },
    ];
    let tmin = points.first().map(|point| point.t).unwrap_or(0.0) as f32;
    let mut tmax = points.last().map(|point| point.t).unwrap_or(tmin as f64) as f32;
    if !tmax.is_finite() || tmax <= tmin { tmax = tmin + 1.0; }
    let (buffer, _) = plot::render_with_options_and_axes(width, height, &series, tmin, tmax,
        points.is_empty(), None, None, None, None, options);
    slint::Image::from_rgb8(buffer)
}

/// 独立导入窗口按与 1120×620 渲染图相同的绘图区/时间范围，把鼠标归一化 x 换成时间。
fn imported_curve_time_at(points: &[rkx3_app::Point], options: &plot::PlotOptions,
    width: usize, normalized_x: f32) -> Option<f32> {
    if points.is_empty() || !normalized_x.is_finite() { return None; }
    let tmin = points.first()?.t as f32;
    let mut tmax = points.last()?.t as f32;
    if !tmax.is_finite() || tmax <= tmin { tmax = tmin + 1.0; }
    let (left, right) = plot::plot_x_bounds_for(width, options.scale, &options.visible);
    let px = normalized_x.clamp(0.0, 1.0) * width as f32;
    if px < left as f32 || px > right as f32 || right <= left { return None; }
    Some(tmin + (px - left as f32) / (right - left) as f32 * (tmax - tmin))
}

fn imported_curve_detail(points: &[rkx3_app::Point], t: f32) -> String {
    if points.is_empty() { return String::new(); }
    let at = points.partition_point(|p| p.t < t as f64).min(points.len() - 1);
    let idx = if at > 0 && (points[at - 1].t - t as f64).abs() < (points[at].t - t as f64).abs() { at - 1 } else { at };
    let p = &points[idx];
    let temperature = if p.temp == 10000.0 { "—".to_string() } else { format!("{:.1} ℃", p.temp) };
    format!("{}  电压 {:.3} V  电流 {:.3} A  功率 {:.2} W  容量 {:.4} Ah  能量 {:.4} Wh  温度 {}\nD+ {:.2} V  D− {:.2} V  CC1 {:.2} V  CC2 {:.2} V  手机电量 {:.0}%",
        format_elapsed_x86(p.t), p.v, p.i, p.p, p.ah, p.wh, temperature, p.dp, p.dm, p.cc1, p.cc2, p.phone_power)
}

impl LinkState {
    fn device_model(&self) -> &'static str {
        device_model_from_temperature(self.session.last.as_ref().map(|sample| sample.temp))
    }

    fn emarker_options(&self) -> Vec<(u8, String)> {
        let mut items = vec![(0, "NO eMarker".to_string()), (1, "zimi 50V 5A (IN)".to_string())];
        items.extend(self.emarker_entries.iter()
            // HID inventory indices are 1-based and do not include the two
            // host-side choices. DET index 1 is reserved for the built-in
            // zimi profile, so dynamic entries are sent as HID index + 1.
            .filter(|(index, _)| **index >= 1 && **index < 6)
            .map(|(hid_index, name)| (*hid_index + 1, name.clone())));
        items
    }

    fn emarker_label(&self, det_index: u8) -> String {
        match det_index {
            0 => String::new(),
            1 => "zimi 50V 5A (IN)".into(),
            2..=6 => {
                let hid_index = det_index - 1;
                self.emarker_entries.get(&hid_index).cloned()
                    .unwrap_or_else(|| format!("eMarker HID index {}（设备条目未重新读取）", hid_index))
            }
            _ => format!("eMarker index {}（超出支持范围）", det_index),
        }
    }

    fn start_emarker_query(&mut self, now_ms: u64) -> bool {
        if !self.connected() || self.session.phase != Phase::Streaming || self.capture_on
            || self.session.det.running || self.session.dec.running || self.pdo_query_busy
            || self.det_detail_query_pending || self.emarker_query_retry_at_ms.is_some() {
            return false;
        }
        self.emarker_entries.clear();
        self.emarker_query_total = 0;
        // Do not silently turn a missing dynamic choice into another eMarker.
        // The selection is validated against the new inventory at query end.
        self.emarker_query_started = true;
        self.emarker_query_done = false;
        self.emarker_query_note = "正在查询设备 eMarker…".into();
        self.emarker_query_deadline_ms = now_ms.saturating_add(1200);
        self.emarker_query_retry_at_ms = Some(now_ms.saturating_add(600));
        self.emarker_query_extended = false;
        self.session.outbox.push(rkx3_core::frames::gate_on(0));
        self.session.outbox.push(rkx3_core::frames::em_query());
        self.diagnostics.run("开始设备 eMarker 查询：GATE on(PD) → 0F 01，600ms 后补发");
        self.flush_outbox()
    }

    fn accept_emarker_report(&mut self, info: rkx3_core::emarker::EmarkerInfo) {
        self.emarker_query_total = self.emarker_query_total.max(info.total);
        if info.index < 6 {
            self.emarker_entries.insert(info.index, info.name.clone());
            self.emarker_query_note = format!("设备 eMarker HID index {}/{}：{}（检测选择编号 {}）",
                info.index, info.total, info.name, info.index + 1);
        } else {
            self.emarker_query_note = format!("设备报告 {} 个 eMarker；HID index {} 超出当前可映射范围", info.total, info.index);
        }
        self.diagnostics.run(&format!("RX 0F total={} index={} name={} raw={}", info.total, info.index, info.name,
            info.raw.iter().map(|byte| format!("{byte:02X}")).collect::<Vec<_>>().join(" ")));
    }

    /// The current dynamic selection is valid only while its HID entry exists
    /// in the latest inventory. Never silently replace a removed choice with
    /// the built-in zimi profile: that would make UI and wire state disagree.
    fn drop_missing_emarker_selection(&mut self) -> bool {
        let selected = self.det_emarker_index;
        if selected > 1 && !self.emarker_entries.contains_key(&(selected - 1)) {
            self.det_emarker_index = 0;
            self.det_emarker = false;
            self.diagnostics.run(&format!(
                "eMarker 选择失效：DET index {} 已不在最新设备列表，已重置为 NO eMarker",
                selected
            ));
            true
        } else {
            false
        }
    }

    /// Firmware `0x14` has no eMarker field. The firmware command handler only
    /// writes its eMarker selection (`g_20004b3b`) in the `0x10` branch, and
    /// eMarker identity handling reads that saved value. Therefore, before a
    /// direct decoy start, briefly use the normal detection command to write
    /// the selected index and immediately cancel it with `0x0F 00`, then let
    /// the caller send `0x14`. Only do this when no detection/capture/PD query
    /// is currently using that shared state.
    fn queue_decoy_emarker_preflight(&mut self) -> bool {
        if self.session.phase != Phase::Streaming
            || self.capture_on
            || self.session.det.running
            || self.pdo_query_busy
            || self.det_detail_query_pending
            || self.emarker_query_retry_at_ms.is_some()
            || (self.emarker_query_started && !self.emarker_query_done)
        {
            return false;
        }
        self.drop_missing_emarker_selection();
        self.session.outbox.push(rkx3_core::frames::det(
            self.det_mode,
            self.det_emarker_index,
            self.det_power_bank,
            self.det_auto_pe,
        ));
        self.session.outbox.push(rkx3_core::frames::em_stop());
        self.diagnostics.run(&format!(
            "诱骗前写入 eMarker：0x10 DET index {} ({}) → 0x0F 00 取消检测 → 0x14 开始诱骗",
            self.det_emarker_index,
            self.emarker_label(self.det_emarker_index),
        ));
        true
    }

    fn tick_emarker_query(&mut self, now_ms: u64) {
        if !self.emarker_query_started || self.emarker_query_done { return; }
        if self.session.phase != Phase::Streaming {
            self.emarker_query_done = true;
            self.emarker_query_retry_at_ms = None;
            self.emarker_query_note = "设备已断开，eMarker 查询取消".into();
            return;
        }
        if let Some(retry_at) = self.emarker_query_retry_at_ms {
            if now_ms >= retry_at {
                self.emarker_query_retry_at_ms = None;
                self.session.outbox.push(rkx3_core::frames::em_query());
                self.diagnostics.run("eMarker 查询 600ms 补发 0F 01");
                self.flush_outbox();
            }
        }
        if now_ms >= self.emarker_query_deadline_ms {
            // The first 0F report announces the total; individual entries may
            // arrive after the original 1.2 s window (e.g. 2 of 3). Never
            // report a partially-read list as complete: keep the gate open a
            // little longer and ask again once. The total gate window is then
            // at most 2.0 s, within the documented 1.2–2.5 s bound.
            let got = self.emarker_entries.len() as u8;
            if self.emarker_query_total > got && !self.emarker_query_extended {
                self.emarker_query_extended = true;
                self.emarker_query_deadline_ms = now_ms.saturating_add(800);
                self.emarker_query_retry_at_ms = Some(now_ms);
                self.emarker_query_note = format!(
                    "设备 eMarker 已读取 {got}/{} 项，继续补发查询…",
                    self.emarker_query_total
                );
                self.diagnostics.run(&format!(
                    "eMarker 列表未读全 {got}/{}，延长 800ms 并再次发送 0F 01",
                    self.emarker_query_total
                ));
                return;
            }
            self.emarker_query_done = true;
            self.emarker_query_retry_at_ms = None;
            self.session.outbox.push(rkx3_core::frames::gate_off());
            self.det_resume_at_ms = Some(now_ms.saturating_add(300));
            if self.emarker_entries.is_empty() {
                let cleared = self.drop_missing_emarker_selection();
                self.emarker_query_note = if cleared {
                    "eMarker 未读取成功，原动态选择已清除并重置为 NO eMarker；请重试".into()
                } else {
                    "未读取到设备 eMarker（不代表 NO eMarker；保留默认选项）".into()
                };
                self.diagnostics.run("eMarker 查询超时：未收到有效 0F 上报；已排队关闸和恢复测量");
            } else {
                let cleared = self.drop_missing_emarker_selection();
                self.emarker_query_note = if cleared {
                    format!("设备 eMarker 已读取 {}/{} 项；原动态选择已不在列表，已重置为 NO eMarker，请重新选择",
                        self.emarker_entries.len(), self.emarker_query_total)
                } else {
                    format!("设备 eMarker 已读取 {}/{} 项", self.emarker_entries.len(), self.emarker_query_total)
                };
                if self.emarker_query_total > got {
                    self.emarker_query_note = format!(
                        "设备 eMarker 只读到 {got}/{} 项（未读全；可断开重连后再读）",
                        self.emarker_query_total
                    );
                }
                self.diagnostics.run(&self.emarker_query_note.clone());
            }
            self.flush_outbox();
        }
    }

    fn detection_image_settings(&self, emarker_text: String) -> DetectionImageSettings {
        DetectionImageSettings {
            mode: self.det_mode,
            emarker: self.det_emarker_index,
            power_bank: self.det_power_bank,
            auto_pe: self.det_auto_pe,
            emarker_text,
            device_model: self.device_model().to_string(),
        }
    }

    /// 启动检测并保存“开始检测时”的配置快照；导出只使用这份快照。
    fn begin_detection_with_emarker(&mut self, emarker_text: String) {
        self.det_run = None;
        self.toggle_detection();
        if self.session.det.running {
            self.det_run = Some(self.detection_image_settings(emarker_text));
        }
    }

    /// 曲线/导出只画本次记录；未开始记录时，顶部卡片改为显示独立实时统计。
    fn summary_recorder(&self) -> &rkx3_app::Recorder {
        if self.session.rec.recording || !self.session.rec.points.is_empty() {
            &self.session.rec
        } else {
            &self.session.live
        }
    }

    /// 诱骗运行中只允许“先停旧协议，再切协议”，且停止帧发送失败时保持原状态。
    /// 协议检测会与诱骗冲突：开始检测前，先把设备从诱骗模式切回普通测量流。
    /// 只排队停止帧并清掉旧档位；调用方需 flush 成功后才启动检测。
    fn stop_decoy_for_detection(&mut self) -> bool {
        if !self.session.dec.running { return true; }
        let stop = self.session.dec.dec_frame(false);
        self.session.outbox.push(stop);
        self.session.dec.note = "协议检测开始前已停止诱骗。".into();
        self.selected_decoy_tier = -1;
        self.sync_decoy = true;
        true
    }

    fn switch_decoy_protocol(&mut self, next_proto: u8) {
        let next_proto = next_proto.clamp(1, 13);
        if self.session.dec.proto == next_proto { return; }
        let was_running = self.session.dec.running;
        if was_running {
            let stop = rkx3_core::frames::dec(false, self.session.dec.proto);
            self.session.outbox.push(stop);
            if !self.flush_outbox() {
                self.session.dec.note = "停止旧协议诱骗失败；协议未切换。".into();
                return;
            }
            self.session.dec.set_running(false);
        }
        self.session.dec.switch_proto(next_proto);
        if was_running {
            self.session.dec.note = "旧协议诱骗已停止；已切换协议，请重新开始。".into();
        }
        self.selected_decoy_tier = -1;
    }

    fn toggle_decoy(&mut self) {
        if !self.connected() {
            self.session.dec.note = "未连接设备；请先连接后再开始协议诱骗。".into();
            self.sync_decoy = true;
            return;
        }
        let on = !self.session.dec.running;
        if on {
            // eMarker 查询结束或检测停止后有一个 300ms 的延迟 START。
            // 用户若在这段时间立刻点开始诱骗，这个稍后触发的 START 会在
            // 0x14 之后插入测量流启动，打断刚设置的 eMarker/诱骗状态。
            // Decoy 开始后由停止诱骗路径负责恢复测量，所以这里取消它。
            if self.det_resume_at_ms.take().is_some() {
                self.diagnostics.run("开始诱骗：已取消 eMarker 查询/检测后的延迟 START，避免打断 0x14/eMarker 状态");
            }
            if !self.queue_decoy_emarker_preflight() {
                self.diagnostics.run(
                    "未重设诱骗 eMarker：检测/抓包/PD 查询占用中或 eMarker 查询未结束；诱骗将沿用设备上一次选择",
                );
            }
        }
        let f = self.session.dec.dec_frame(on);
        self.session.outbox.push(f);
        if self.flush_outbox() && !on {
            self.queue_measurement_resume();
            self.flush_outbox();
        }
        self.sync_decoy = true;
    }

    fn toggle_detection(&mut self) {
        if !self.connected() {
            self.session.det.notes = vec!["未连接设备；请先连接后再开始协议测试。".into()];
            self.sync_det = true;
            return;
        }
        if !self.session.det.running && self.emarker_query_started && !self.emarker_query_done {
            self.session.det.notes = vec!["正在读取设备 eMarker，请稍候片刻再开始检测。".into()];
            self.sync_det = true;
            return;
        }
        let mode = self.det_mode;
        let bank = self.det_power_bank;
        let pe = self.det_auto_pe;
        let emarker = self.det_emarker_index;
        let starting = !self.session.det.running;
        if starting {
            self.det_resume_at_ms = None;
            self.det_detail_open = false;
            self.det_detail_key.clear();
            self.det_detail_note.clear();
            self.det_detail_query_pending = false;
            self.det_detail_query_tries = 0;
            self.det_pd_auto_query_started = false;
            self.det_detail_gate_owned = false;
            self.det_export_note.clear();
            if self.session.dec.running {
                self.stop_decoy_for_detection();
                if !self.flush_outbox() {
                    self.session.dec.note = "开始协议测试前停止诱骗失败；测试未启动。".into();
                    self.sync_decoy = true;
                    self.sync_det = true;
                    return;
                }
                self.queue_measurement_resume();
                self.flush_outbox();
                self.sync_decoy = true;
            }
        }
        let f = if self.session.det.running { self.session.det.stop() } else { Some(self.session.det.begin(mode, emarker, bank, pe)) };
        if let Some(f) = f {
            if !self.session.det.running {
                self.diagnostics.run(&format!("检测参数：PD mode={}，eMarker index={} ({})，充电宝={}，自动PE={}",
                    mode, emarker, self.emarker_label(emarker), bank as u8, pe as u8));
            }
            self.session.outbox.push(f);
            if !self.session.det.running {
                self.det_resume_at_ms = Some(self.now().saturating_add(300));
            }
            self.flush_outbox();
        }
        self.sync_det = true;
    }

    fn tick_detection_resume(&mut self, now_ms: u64) {
        let Some(resume_at) = self.det_resume_at_ms else { return; };
        if now_ms < resume_at { return; }
        self.det_resume_at_ms = None;
        if !self.session.det.running && self.queue_measurement_resume() {
            self.flush_outbox();
        }
    }

    fn begin_pd_detail_query(&mut self) {
        self.session.det.pd_rows.clear();
        self.session.det.pd_detail_note.clear();
        self.det_detail_query_pending = true;
        self.det_detail_query_tries = 1;
        self.det_pd_auto_query_started = true;
        self.det_detail_deadline_ms = self.now().saturating_add(300);
        if !self.session.det.running {
            // An active PD capture already owns the listener. Never close it
            // after this one-shot details query completes.
            self.det_detail_gate_owned = !(self.capture_on && self.capture_mode == 0);
            if self.det_detail_gate_owned {
                self.session.outbox.push(rkx3_core::frames::gate_on(0));
            }
        }
        self.session.outbox.push(rkx3_core::frames::det_query());
        self.flush_outbox();
    }

    fn tick_pd_detail_query(&mut self, now_ms: u64) {
        if !self.det_detail_query_pending || now_ms < self.det_detail_deadline_ms { return; }
        if self.det_detail_query_tries < 3 {
            self.det_detail_query_tries += 1;
            self.det_detail_deadline_ms = now_ms.saturating_add(300);
            self.session.outbox.push(rkx3_core::frames::det_query());
            self.flush_outbox();
        } else {
            self.det_detail_query_pending = false;
            self.det_detail_note = "未收到 PD 档位回包；请重新点开 PD 结果重试。".into();
            self.release_pd_detail_gate();
        }
    }

    fn release_pd_detail_gate(&mut self) {
        if !self.det_detail_gate_owned { return; }
        self.det_detail_gate_owned = false;
        // Detection or PD capture now owns the listener; do not close it.
        if !self.session.det.running && !(self.capture_on && self.capture_mode == 0) {
            self.session.outbox.push(rkx3_core::frames::gate_off_for(0));
        }
    }

    fn advanced_unlocked(&self) -> bool {
        if self.diagnostics.debug_unlocked() { return true; }
        let sn = self.session.info.as_ref().filter(|i| i.crc_ok).map(|i| i.sn.as_str());
        self.session.phase == Phase::Streaming && self.diagnostics.unlocked(sn)
    }

    fn copy_log(&mut self, runtime: bool) {
        if !self.advanced_unlocked() { return; }
        let text = self.diagnostics.copy_text(runtime);
        let result = arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text));
        self.diagnostics.run(match result {
            Ok(()) => if runtime { "已复制运行日志" } else { "已复制操作记录" },
            Err(_) => "日志复制失败：剪贴板不可用",
        });
    }

    fn take_auto_connect_retry(&mut self, now_ms: u64) -> bool {
        if !self.auto_connect_enabled || self.hid.is_some() || now_ms < self.auto_connect_retry_at_ms {
            return false;
        }
        self.auto_connect_retry_at_ms = now_ms.saturating_add(2000);
        true
    }

    fn connected(&self) -> bool {
        #[cfg(windows)]
        { self.hid.is_some() }
        #[cfg(not(windows))]
        { false }
    }

    fn queue_measurement_resume(&mut self) -> bool {
        let now_ms = self.now();
        if self.session.resume_measurements(now_ms) {
            self.diagnostics.run("临时协议操作结束：已按当前 INFO 参数排入 START 恢复测量流");
            return true;
        }
        if self.connected() && self.session.request_info_recovery(now_ms) {
            self.diagnostics.run("缺少可信 START 参数：已请求 INFO，收到有效参数后恢复测量流");
            return true;
        }
        self.diagnostics.run("未排入测量流恢复：会话未就绪或设备未连接；保留看门狗状态");
        false
    }

    fn request_offline_list(&mut self) {
        if !self.connected() { self.offline_note = "设备未连接，无法读取离线记录".into(); return; }
        if self.offline_transfer.is_some() { self.offline_note = "离线文件正在接收，请稍候".into(); return; }
        self.offline_files.clear();
        self.offline_list_total = None;
        self.offline_version = self.offline_version.wrapping_add(1);
        self.offline_list_deadline_ms = self.now().saturating_add(3200);
        self.offline_note = "正在读取设备 data/ 文件列表…".into();
        self.session.outbox.push(rkx3_app::offline::request_list());
        if !self.flush_outbox() {
            self.offline_list_deadline_ms = 0;
            self.offline_note = "离线文件列表命令发送失败".into();
        }
    }

    fn request_offline_file(&mut self, index: i32) {
        if self.offline_transfer.is_some() || self.offline_export_busy { return; }
        let Some(file) = self.offline_files.get(index.max(0) as usize).cloned() else {
            self.offline_note = "所选离线文件已不存在，请刷新列表".into(); return;
        };
        let Ok(frame) = rkx3_app::offline::request_file(&file.name) else {
            self.offline_note = format!("设备文件名无效：{}", file.name); return;
        };
        match rkx3_app::offline::FileTransfer::new(&file) {
            Ok(transfer) => self.offline_transfer = Some(transfer),
            Err(error) => { self.offline_note = error; return; }
        }
        self.offline_transfer_file = Some(file.clone());
        self.offline_transfer_deadline_ms = self.now().saturating_add(8000);
        self.offline_note = format!("正在读取 {}：0 / {} 点", file.name, file.points);
        self.session.outbox.push(frame);
        if !self.flush_outbox() {
            self.offline_transfer = None;
            self.offline_transfer_file = None;
            self.offline_note = "离线文件读取命令发送失败".into();
        }
    }

    fn handle_offline_report(&mut self, report: &[u8], now_ms: u64) -> bool {
        if let Some(list) = rkx3_app::offline::decode_list_report(report) {
            if self.offline_list_deadline_ms == 0 { return true; }
            if !list.crc_ok {
                self.offline_note = "离线文件列表 CRC 错误，未提交该数据".into();
                return true;
            }
            self.offline_list_total = Some(list.total);
            for file in list.files {
                if !self.offline_files.iter().any(|existing| existing.name == file.name) {
                    self.offline_files.push(file);
                }
            }
            if self.offline_files.len() >= list.total {
                self.offline_list_deadline_ms = 0;
                self.offline_note = format!("设备离线文件：{} 个", self.offline_files.len());
            } else {
                self.offline_note = format!("已读取 {} / {} 个离线文件", self.offline_files.len(), list.total);
            }
            self.offline_version = self.offline_version.wrapping_add(1);
            self.diagnostics.operation(&format!("读取设备离线目录：{} 个文件", self.offline_files.len()));
            return true;
        }
        let Some(packet) = rkx3_app::offline::decode_data_report(report) else { return false; };
        let Some(transfer) = self.offline_transfer.as_mut() else {
            self.session.outbox.push(rkx3_app::offline::acknowledge());
            self.flush_outbox();
            return true;
        };
        let progress = transfer.accept(packet);
        self.offline_transfer_deadline_ms = now_ms.saturating_add(8000);
        self.session.outbox.push(rkx3_app::offline::acknowledge());
        if progress.complete {
            self.flush_outbox();
            let file = self.offline_transfer_file.take();
            let transfer = self.offline_transfer.take();
            if let (Some(file), Some(transfer)) = (file, transfer) {
                match transfer.into_bytes(&file) {
                    Ok(bytes) => match default_export_directory() {
                        Ok(directory) => match self.rpd_tx.send(RpdRequest::OfflineCsv { file: file.clone(), bytes, directory }) {
                            Ok(()) => {
                                self.rpd_busy = true;
                                self.offline_export_busy = true;
                                self.offline_note = format!("{} 接收完成，正在后台导出 CSV…", file.name);
                            }
                            Err(error) => self.offline_note = format!("后台导出线程不可用：{error}"),
                        },
                        Err(error) => self.offline_note = error,
                    },
                    Err(error) => self.offline_note = format!("离线文件校验失败：{error}"),
                }
            }
        } else {
            let name = self.offline_transfer_file.as_ref().map(|f| f.name.as_str()).unwrap_or("离线文件");
            let total = self.offline_transfer_file.as_ref().map(|f| f.points as usize * 4).unwrap_or(0);
            self.offline_note = format!("正在接收 {}：{} / {} KB · 包号跳变 {} · CRC 错误 {}",
                name, progress.received_bytes / 1024, total / 1024, progress.sequence_gaps, progress.crc_bad_packets);
        }
        true
    }

    fn tick_offline(&mut self, now_ms: u64) {
        if self.offline_list_deadline_ms != 0 && now_ms >= self.offline_list_deadline_ms {
            self.offline_list_deadline_ms = 0;
            self.offline_note = format!("离线目录读取超时；收到 {} / {} 个文件", self.offline_files.len(), self.offline_list_total.unwrap_or(0));
            self.offline_version = self.offline_version.wrapping_add(1);
        }
        if self.offline_transfer.is_some() && now_ms >= self.offline_transfer_deadline_ms {
            let transfer = self.offline_transfer.take();
            let file = self.offline_transfer_file.take();
            if let (Some(transfer), Some(file)) = (transfer, file) {
                self.offline_note = format!("离线文件 {} 接收超时：{} 字节，序号跳变 {}，CRC 错误 {}；拒绝导出不完整数据",
                    file.name, transfer.progress().received_bytes, transfer.progress().sequence_gaps, transfer.progress().crc_bad_packets);
                self.diagnostics.operation(&self.offline_note);
            }
        }
    }

    fn new() -> LinkState {
        let (export_tx, export_jobs) = mpsc::channel::<ExportRequest>();
        let (export_results, export_rx) = mpsc::channel::<ExportResult>();
        let (rpd_tx, rpd_jobs) = mpsc::channel::<RpdRequest>();
        let (rpd_results, rpd_rx) = mpsc::channel::<RpdResult>();
        std::thread::Builder::new().name("rkx3-rpd-io".into()).spawn(move || {
            while let Ok(job) = rpd_jobs.recv() {
                let result = match job {
                    RpdRequest::Export { records, destination } => {
                        let count = records.len();
                        let records = records.iter().map(|record| (**record).clone()).collect::<Vec<_>>();
                        RpdResult::Export(write_rpd_to(&destination, &records).map(|path| (path, count)))
                    },
                    RpdRequest::ExportCsv { records, destination } => {
                        let count = records.len();
                        let records = records.iter().map(|record| (**record).clone()).collect::<Vec<_>>();
                        RpdResult::ExportCsv(write_pd_csv_to(&destination, &records).map(|path| (path, count)))
                    },
                    RpdRequest::ExportMessagesCsv { rows, destination } => {
                        let count = rows.len();
                        RpdResult::ExportMessagesCsv(write_capture_messages_csv(&destination, &rows).map(|path| (path, count)))
                    },
                    RpdRequest::Import { path } => RpdResult::Import(read_rpd(&path)),
                    RpdRequest::ImportCsv { path } => RpdResult::ImportCsv(read_pd_csv(&path)),
                    RpdRequest::ImportCurve { path } => RpdResult::ImportCurve(import_curve_file(&path)),
                    RpdRequest::OfflineCsv { file, bytes, directory } =>
                        RpdResult::OfflineCsv(write_offline_csv(&directory, &file, &bytes)),
                };
                if rpd_results.send(result).is_err() { break; }
            }
        }).expect("无法启动 RPD 文件线程");
        std::thread::Builder::new()
            .name("rkx3-export".into())
            .spawn(move || {
                while let Ok(job) = export_jobs.recv() {
                    let mut warning = None;
                    let canonical_rdb = job.formats.first() == Some(&export::Format::Rdb);
                    let result = (|| {
                        let mut paths = Vec::with_capacity(job.formats.len());
                        for format in job.formats {
                            let result = if let Some(destination) = job.destination.as_ref() {
                                export::write_record_to(destination, &job.points, job.sample_ms, format)
                            } else {
                                let dir = default_export_directory()?;
                                export::write_record(&dir, &job.points, job.sample_ms, format)
                            };
                            match result {
                                Ok(path) => paths.push(path),
                                Err(error) if canonical_rdb && !paths.is_empty() && format == export::Format::Csv => {
                                    // RDB preserves all channels and is the canonical segment.
                                    // Avoid repeatedly publishing duplicate RDBs if only CSV fails.
                                    warning = Some(format!("RDB 已安全保存；CSV 另存失败：{error}"));
                                    break;
                                }
                                Err(error) => return Err(error),
                            }
                        }
                        Ok(paths)
                    })();
                    if export_results.send(ExportResult {
                        result, start_after: job.start_after,
                        rotate_through_t: job.rotate_through_t, point_count: job.point_count, warning,
                    }).is_err() {
                        break;
                    }
                }
            })
            .expect("无法启动记录导出线程");
        let mut session = Session::new(SessionConfig::default(), 600_000, 0);
        // 首次打开诱骗页必须显示有效协议选项（x86 默认 PD2.0-3.0）。
        // DecState::default().proto == 0 会让首次 pump 把 ComboBox 清空。
        session.dec.proto = 1;
        LinkState {
            session,
            diagnostics: diagnostics::Diagnostics::default(),
            file_actions: Vec::new(),
            last_log_version: u64::MAX,
            log_refresh_at_ms: 0,
            report_log_at_ms: 0,
            #[cfg(windows)]
            hid: None,
            #[cfg(windows)]
            rx: None,
            #[cfg(windows)]
            write_tx: None,
            #[cfg(windows)]
            write_rx: None,
            #[cfg(windows)]
            pending_hid_writes: 0,
            #[cfg(windows)]
            stop: None,
            started: Instant::now(),
            auto_connect_enabled: false,
            auto_connect_retry_at_ms: 0,
            hz_now: 0.0,
            hz_ms: 0,
            hz_frames: 0,
            last_decoy_sig: (u8::MAX, u32::MAX, usize::MAX),
            last_decoy_tiers: Vec::new(),
            selected_decoy_tier: -1,
            decoy_adjust_v: 5000,
            decoy_adjust_i: 1000,
            sync_decoy: false,
            det_mode: 1,
            det_emarker: false,
            det_emarker_index: 0,
            emarker_entries: std::collections::BTreeMap::new(),
            emarker_query_started: false,
            emarker_query_done: false,
            emarker_query_deadline_ms: 0,
            emarker_query_retry_at_ms: None,
            emarker_query_total: 0,
            emarker_query_extended: false,
            emarker_query_note: "未读取设备 eMarker 信息".into(),
            last_emarker_ui_options: Vec::new(),
            last_emarker_ui_index: None,
            det_power_bank: false,
            det_auto_pe: true,
            det_resume_at_ms: None,
            sync_det: false,
            last_det_sig: u64::MAX,
            det_export_note: String::new(),
            det_run: None,
            det_emarker_prompt: None,
            det_emarker_input: String::new(),
            det_emarker_none_checked: false,
            det_emarker_note: String::new(),
            det_detail_open: false,
            det_detail_key: String::new(),
            det_detail_note: String::new(),
            det_detail_query_pending: false,
            det_detail_query_tries: 0,
            det_pd_auto_query_started: false,
            det_detail_deadline_ms: 0,
            det_detail_gate_owned: false,
            messages: VecDeque::with_capacity(100),
            message_version: 0,
            last_message_version: u64::MAX,
            selected_message_number: String::new(),
            capture_on: false,
            hide_good_crc: true,
            capture_note: "PD 抓包默认关闭；实时测量不进入此列表。".into(),
            pending_capture_export: None,
            default_export_dir: None,
            export_dir_confirmed: false,
            capture_mode: 0,
            capture_started_ms: 0,
            pd_rx_30_reports: 0,
            pd_rx_30_decoded: 0,
            pd_rx_30_rejected: 0,
            pd_rx_30_reject_samples: 0,
            pdo_window_open: false,
            pdo_query_busy: false,
            pdo_query_pending: false,
            pdo_gate_owned: false,
            pdo_deadline_ms: 0,
            pdo_close_gate_at_ms: None,
            pdo_note: "查询 PD 协议档位表。".into(),
            pdo_table: None,
            last_pdo_table: None,
            capture_seq: 0,
            extended_assembler: capture::ExtendedAssembler::default(),
            sequence_gap_log: None,
            last_measurement_arrival_ms: None,
            pd_records: Vec::new(),
            rpd_tx,
            rpd_rx,
            rpd_busy: false,
            offline_files: Vec::new(),
            offline_list_total: None,
            offline_list_deadline_ms: 0,
            offline_transfer_file: None,
            offline_transfer: None,
            offline_transfer_deadline_ms: 0,
            offline_export_busy: false,
            offline_note: "读取设备 data/ 文件目录".into(),
            offline_version: 0,
            last_offline_version: u64::MAX,
            curve_import_busy: false,
            curve_import_note: "CSV/RDB；最多 256 MiB".into(),
            curve_import_pending_name: String::new(),
            curve_import_window: None,
            pending_imported_curve: None,
            sample_ms: 0,
            export_note: "导出目录：文档\\RYKEN-X3".into(),
            export_tx,
            export_rx,
            start_pending: false,
            export_busy: false,
            capacity_stopped: false,
            last_export_ok: false,
            rotate_retry_at_ms: 0,
            saved_points: 0,
            selected_metric: -1,
            plot_view: None,
            plot_follow_all: false,
            plot_hover_t: None,
            data_line_hover_t: None,
            mini_hover_active: false,
            plot_marker_t: None,
            data_line_width_px: 420,
            plot_drag: None,
            measurement_active: false,
            measurement_a_index: None,
            measurement_b_index: None,
            measurement_drag: None,
            measurement_summary: String::new(),
            measurement_dialog_open: false,
            plot_width_px: 1280,
            overview_width_px: 1000,
            overview_drag: None,
            plot_options: plot::PlotOptions::default(),
            safety_pending: 0,
            safety_prompt_enabled: true,
            removal_prompt_date: String::new(),
        }
    }

    fn maybe_rotate(&mut self, now_ms: u64) {
        if self.session.rec.recording && self.session.rec.points.len() >= 500_000
            && !self.export_busy && now_ms >= self.rotate_retry_at_ms {
            self.queue_export(vec![export::Format::Rdb, export::Format::Csv], false, true, None);
        }
    }

    fn record_file_action(&mut self, title: impl Into<String>, path: std::path::PathBuf) {
        let title = title.into();
        self.file_actions.insert(0, FileActionEntry { title: title.clone(), path: path.clone() });
        self.file_actions.truncate(40);
        let message = format!("{}：{}", title, path.display());
        self.diagnostics.operation(&message);
    }

    fn protect_recording_capacity(&mut self) {
        if self.session.rec.recording && self.session.rec.points.len() >= self.session.rec.cap {
            self.session.rec.stop();
            self.capacity_stopped = true;
            self.export_note = "自动保存未及时完成，记录已在容量上限停止；原点全部保留，请导出后重新开始。".into();
        }
    }

    fn queue_export(&mut self, formats: Vec<export::Format>, start_after: bool, auto_rotate: bool,
        destination: Option<std::path::PathBuf>) -> bool {
        if self.session.rec.points.is_empty() {
            self.export_note = "当前没有记录点可导出。".into();
            return false;
        }
        if self.start_pending {
            return false;
        }
        if self.export_busy || self.curve_import_busy || self.rpd_busy {
            self.export_note = "已有导出任务正在运行，请稍候。".into();
            return false;
        }
        // Keep the newest 10,000 points in memory for the live chart. The saved
        // prefix is removed only after the full-fidelity RDB is safely published.
        let end = if auto_rotate { self.session.rec.points.len().saturating_sub(10_000) }
            else { self.session.rec.points.len() };
        let points = self.session.rec.points[..end].to_vec();
        let rotate_through_t = if auto_rotate { points.last().map(|p| p.t) } else { None };
        let job = ExportRequest {
            point_count: points.len(),
            rotate_through_t,
            points,
            sample_ms: self.session.rec.sample_ms,
            formats,
            start_after,
            destination,
        };
        match self.export_tx.send(job) {
            Ok(()) => {
                self.last_export_ok = false;
                self.start_pending = start_after;
                self.export_busy = true;
                self.export_note = if start_after {
                    "正在后台保存上一段记录；保存成功后才开始新记录…".into()
                } else {
                    "正在后台导出；实时采样继续运行…".into()
                };
                if auto_rotate {
                    self.export_note = "正在自动保存记录分段；实时采样继续…".into();
                }
                true
            }
            Err(e) => {
                self.export_note = format!("无法启动导出：{}", e);
                false
            }
        }
    }

    fn queue_rpd_export(&mut self, destination: std::path::PathBuf) {
        if self.capture_mode != 0 {
            self.capture_note = "仅 PD 抓包可导出为 .rpd。".into();
            return;
        }
        if self.rpd_busy || self.curve_import_busy || self.export_busy { self.capture_note = "文件操作正在进行，请稍候。".into(); return; }
        if self.pd_records.is_empty() { self.capture_note = "没有可导出的 PD 记录。".into(); return; }
        let records = self.pd_records.clone();
        match self.rpd_tx.send(RpdRequest::Export { records, destination }) {
            Ok(()) => { self.rpd_busy = true; self.capture_note = "正在后台导出 .rpd（包含屏蔽显示的 GoodCRC）…".into(); }
            Err(error) => self.capture_note = format!("无法启动 RPD 导出：{error}"),
        }
    }

    fn queue_pd_csv_export(&mut self, destination: std::path::PathBuf) {
        if self.rpd_busy || self.curve_import_busy || self.export_busy { self.capture_note = "文件操作正在进行，请稍候。".into(); return; }
        if self.capture_mode != 0 {
            // UFCS/SVOOC/SCP 抓包走通用报文 CSV，不再回答“仅支持 PD”。
            if self.messages.is_empty() { self.capture_note = "没有可导出的抓包报文。".into(); return; }
            let rows: Vec<CaptureCsvRow> = self.messages.iter().map(|m| CaptureCsvRow {
                number: m.number.to_string(), protocol: m.protocol.to_string(), sop: m.sop.to_string(),
                name: m.name.to_string(), message_id: m.message_id.to_string(), direction: m.direction.to_string(),
                elapsed: m.elapsed.to_string(), voltage: m.voltage.to_string(), current: m.current.to_string(),
                crc: m.crc.to_string(), detail: m.detail.to_string(), bytes: m.bytes.to_string(),
            }).collect();
            let count = rows.len();
            match self.rpd_tx.send(RpdRequest::ExportMessagesCsv { rows, destination }) {
                Ok(()) => { self.rpd_busy = true; self.capture_note = format!("正在后台导出 {count} 条抓包报文 CSV（含解析与整帧）…"); }
                Err(error) => self.capture_note = format!("无法启动抓包 CSV 导出：{error}"),
            }
            return;
        }
        if self.pd_records.is_empty() { self.capture_note = "没有可导出的 PD 记录。".into(); return; }
        let records = self.pd_records.clone();
        match self.rpd_tx.send(RpdRequest::ExportCsv { records, destination }) {
            Ok(()) => { self.rpd_busy = true; self.capture_note = "正在后台导出 PD CSV（包含屏蔽显示的 GoodCRC）…".into(); }
            Err(error) => self.capture_note = format!("无法启动 CSV 导出：{error}"),
        }
    }

    fn queue_rpd_import(&mut self, path: String) {
        let path = path.trim();
        if path.is_empty() { self.capture_note = "请输入要导入的 .rpd 文件完整路径。".into(); return; }
        if self.capture_on { self.capture_note = "请先停止抓包，再导入 RPD 文件。".into(); return; }
        if self.rpd_busy || self.curve_import_busy || self.export_busy { self.capture_note = "文件操作正在进行，请稍候。".into(); return; }
        match self.rpd_tx.send(RpdRequest::Import { path: path.into() }) {
            Ok(()) => { self.rpd_busy = true; self.capture_note = "正在后台读取并校验 .rpd；完成前现有记录保持不变。".into(); }
            Err(error) => self.capture_note = format!("无法启动 RPD 导入：{error}"),
        }
    }

    fn queue_pd_csv_import(&mut self, path: String) {
        let path = path.trim();
        if path.is_empty() { self.capture_note = "请输入要导入的 PD CSV 文件完整路径。".into(); return; }
        if self.capture_on { self.capture_note = "请先停止抓包，再导入 CSV。".into(); return; }
        if self.rpd_busy || self.curve_import_busy || self.export_busy { self.capture_note = "文件操作正在进行，请稍候。".into(); return; }
        match self.rpd_tx.send(RpdRequest::ImportCsv { path: path.into() }) {
            Ok(()) => { self.rpd_busy = true; self.capture_note = "正在后台读取并校验 PD CSV；完成前现有记录保持不变。".into(); }
            Err(error) => self.capture_note = format!("无法启动 CSV 导入：{error}"),
        }
    }

    fn set_capture_mode(&mut self, mode: u8) {
        self.capture_mode = mode.min(3);
        self.messages.clear();
        self.selected_message_number.clear();
        self.pd_records.clear();
        self.capture_seq = 0;
        self.extended_assembler.clear();
        self.capture_started_ms = if self.capture_on { self.now() } else { 0 };
        self.message_version = self.message_version.wrapping_add(1);
    }

    /// “清空”必须同时把显示序号归零；否则清掉 1–12 后再抓包，顶部从 13 开始，
    /// 看起来像前 12 条被藏起来。清空后这次抓包从 #1 重新编号并重开计时基准。
    fn clear_capture_history(&mut self) {
        self.messages.clear();
        self.selected_message_number.clear();
        self.pd_records.clear();
        self.extended_assembler.clear();
        self.capture_seq = 0;
        self.capture_started_ms = if self.capture_on { self.now() } else { 0 };
        self.message_version = self.message_version.wrapping_add(1);
    }

    fn commit_pd_document(&mut self, document: rkx3_core::protocol_record::Document, format: &str) {
        self.pd_records = document.records.into_iter().map(Arc::new).collect();
        self.capture_mode = 0;
        self.capture_seq = 0;
        self.extended_assembler.clear();
        self.messages = self.pd_records.iter()
            .enumerate().map(|(i, record)| imported_message(i + 1, record)).collect();
        self.capture_seq = self.pd_records.len() as u64;
        self.message_version = self.message_version.wrapping_add(1);
        self.capture_note = format!("已导入 {} 条 PD {} 记录（界面显示最新 {} 条）。", self.pd_records.len(), format, self.messages.len());
    }

    fn queue_curve_import(&mut self, input_path: String) {
        let path_text = input_path.trim();
        let path = std::path::PathBuf::from(path_text);
        if path_text.is_empty() {
            self.curve_import_note = "请输入完整文件路径。".into(); return;
        }
        if self.session.rec.recording {
            self.curve_import_note = "请先停止当前记录，再导入曲线。".into(); return;
        }
        if self.capture_on {
            self.curve_import_note = "请先停止报文抓包，再导入曲线。".into(); return;
        }
        if self.rpd_busy || self.curve_import_busy || self.export_busy {
            self.curve_import_note = "文件操作正在进行，请稍候。".into(); return;
        }
        match self.rpd_tx.send(RpdRequest::ImportCurve { path }) {
            Ok(()) => {
                self.curve_import_pending_name = path_text.rsplit(['\\', '/']).next().unwrap_or(path_text).to_string();
                self.rpd_busy = true;
                self.curve_import_busy = true;
                self.curve_import_note = "正在后台读取并校验；完成前当前曲线保持不变。".into();
            }
            Err(error) => self.curve_import_note = format!("无法启动曲线导入：{error}"),
        }
    }

    /// 在独立 Slint 窗口中展示导入曲线；不修改主窗口的实时/记录数据。
    fn open_imported_curve_window(&mut self, points: Vec<rkx3_app::Point>) -> Result<(), String> {
        let name = if self.curve_import_pending_name.is_empty() {
            "导入曲线".to_string()
        } else {
            std::mem::take(&mut self.curve_import_pending_name)
        };
        let window = if let Some(window) = self.curve_import_window.as_ref() {
            window.clone_strong()
        } else {
            let window = CurveImportWindow::new().map_err(|error| format!("创建独立曲线窗口失败：{error}"))?;
            let weak = window.as_weak();
            window.on_close_requested(move || {
                if let Some(window) = weak.upgrade() { let _ = window.hide(); }
            });
            let weak = window.as_weak();
            window.window().on_close_requested(move || {
                if let Some(window) = weak.upgrade() { let _ = window.hide(); }
                slint::CloseRequestResponse::KeepWindowShown
            });
            window.window().set_size(slint::LogicalSize { width: 1120.0, height: 720.0 });
            self.curve_import_window = Some(window.clone_strong());
            window
        };
        let options = plot::PlotOptions { scale: 1.0, selected_average: None,
            marker_label: String::new(), marker_color: None, ..self.plot_options.clone() };
        let points = Rc::new(points);
        window.set_window_title(format!("RYKEN · 导入曲线 — {name}").into());
        window.set_summary(imported_curve_summary(&points, &name).into());
        window.set_chart(imported_curve_image(&points, &options, 1120, 620));
        window.set_selected_data("".into());
        window.set_cursor_x(0.0);
        window.set_cursor_visible(false);
        {
            let points = points.clone();
            let window = window.as_weak();
            window.upgrade().unwrap().on_curve_pointer(move |normalized_x| {
                let Some(window) = window.upgrade() else { return; };
                if let Some(t) = imported_curve_time_at(&points, &options, 1120, normalized_x) {
                    window.set_selected_data(imported_curve_detail(&points, t).into());
                } else {
                    window.set_selected_data("".into());
                    window.set_cursor_visible(false);
                }
            });
        }
        window.show().map_err(|error| format!("显示独立曲线窗口失败：{error}"))?;
        Ok(())
    }

    fn process_pending_imported_curve(&mut self) {
        let Some(points) = self.pending_imported_curve.take() else { return; };
        let count = points.len();
        self.curve_import_note = match self.open_imported_curve_window(points) {
            Ok(()) => format!("已导入 {count} 点；已在独立窗口显示，主窗口曲线和记录保持不变。"),
            Err(error) => format!("导入完成但无法打开独立窗口：{error}"),
        };
    }

    fn poll_rpd_results(&mut self) {
        loop {
            match self.rpd_rx.try_recv() {
                Ok(RpdResult::Export(Ok((path, count)))) => {
                    self.rpd_busy = false;
                    self.capture_note = format!("已导出 {} 条 PD 记录（包含屏蔽显示的 GoodCRC）：{}", count, path.display());
                    self.record_file_action("导出 PD 抓包 RPD", path);
                }
                Ok(RpdResult::Export(Err(error))) => { self.rpd_busy = false; self.capture_note = format!("RPD 导出失败：{error}"); }
                Ok(RpdResult::ExportCsv(Ok((path, count)))) => {
                    self.rpd_busy = false;
                    self.capture_note = format!("已导出 {count} 条 PD 报文 CSV（包含屏蔽显示的 GoodCRC）：{}", path.display());
                    self.record_file_action("导出 PD 报文 CSV", path);
                }
                Ok(RpdResult::ExportCsv(Err(error))) => { self.rpd_busy = false; self.capture_note = format!("PD CSV 导出失败：{error}"); }
                Ok(RpdResult::ExportMessagesCsv(Ok((path, count)))) => {
                    self.rpd_busy = false;
                    self.capture_note = format!("已导出 {count} 条抓包报文 CSV（含协议解析与整帧）：{}", path.display());
                    self.record_file_action("导出抓包报文 CSV", path);
                }
                Ok(RpdResult::ExportMessagesCsv(Err(error))) => {
                    self.rpd_busy = false;
                    self.capture_note = format!("抓包 CSV 导出失败：{error}");
                }
                Ok(RpdResult::Import(Ok(document))) => {
                    self.rpd_busy = false;
                    // Commit only after the worker has fully decoded and validated every record.
                    self.commit_pd_document(document, "RPD");
                }
                Ok(RpdResult::Import(Err(error))) => { self.rpd_busy = false; self.capture_note = format!("RPD 导入失败，现有记录未更改：{error}"); }
                Ok(RpdResult::ImportCsv(Ok(document))) => {
                    self.rpd_busy = false;
                    self.commit_pd_document(document, "CSV");
                }
                Ok(RpdResult::ImportCsv(Err(error))) => { self.rpd_busy = false; self.capture_note = format!("CSV 导入失败，现有记录未更改：{error}"); }
                Ok(RpdResult::ImportCurve(Ok(points))) => {
                    self.rpd_busy = false;
                    self.curve_import_busy = false;
                    let count = points.len();
                    self.pending_imported_curve = Some(points);
                    self.curve_import_note = format!("已读取 {count} 点；正在打开独立曲线窗口…（主窗口曲线保持不变）");
                }
                Ok(RpdResult::ImportCurve(Err(error))) => {
                    self.rpd_busy = false;
                    self.curve_import_busy = false;
                    self.curve_import_note = format!("导入失败，当前曲线未更改：{error}");
                }
                Ok(RpdResult::OfflineCsv(Ok(path))) => {
                    self.rpd_busy = false;
                    self.offline_export_busy = false;
                    self.offline_note = format!("离线记录 CSV 已导出：{}", path.display());
                    self.record_file_action("导出离线记录 CSV", path.clone());
                    self.diagnostics.operation(&self.offline_note);
                }
                Ok(RpdResult::OfflineCsv(Err(error))) => {
                    self.rpd_busy = false;
                    self.offline_export_busy = false;
                    self.offline_note = format!("离线记录 CSV 导出失败：{error}");
                    self.diagnostics.operation(&self.offline_note);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.rpd_busy = false;
                    self.curve_import_busy = false;
                    self.curve_import_note = "文件线程已退出，当前曲线未更改。".into();
                    self.capture_note = "RPD 文件线程已退出。".into();
                    break;
                }
            }
        }
    }

    fn poll_export_results(&mut self, now_ms: u64) {
        loop {
            match self.export_rx.try_recv() {
                Ok(done) => {
                    self.start_pending = false;
                    self.export_busy = false;
                    match done.result {
                        Ok(paths) => {
                            self.last_export_ok = true;
                            for path in &paths {
                                self.record_file_action("导出实时曲线", path.clone());
                            }
                            self.export_note = format!(
                                "导出成功：{}",
                                paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("；")
                            );
                            if done.start_after {
                                self.session.rec.sample_ms = self.sample_ms;
                                self.session.rec.start(now_ms);
                                self.reset_plot();
                                self.plot_follow_all = false;
                                self.saved_points = 0;
                                self.capacity_stopped = false;
                            } else if done.rotate_through_t.is_some() {
                                let first_kept = done.point_count.min(self.session.rec.points.len());
                                self.session.rec.points.drain(..first_kept);
                                for index in [&mut self.measurement_a_index, &mut self.measurement_b_index] {
                                    if let Some(old) = *index {
                                        *index = old.checked_sub(first_kept).filter(|new_index| *new_index < self.session.rec.points.len());
                                    }
                                }
                                if self.measurement_a_index.is_none() || self.measurement_b_index.is_none() {
                                    self.measurement_a_index = None;
                                    self.measurement_b_index = None;
                                }
                                self.update_measurement_summary();
                                self.saved_points += done.point_count;
                                self.export_note = format!("已安全保存 {} 点；内存保留 {} 点。{}",
                                    self.saved_points, self.session.rec.points.len(),
                                    paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("；"));
                            }
                            if let Some(warning) = done.warning {
                                self.export_note.push_str(&format!("；{warning}"));
                            }
                            if self.capacity_stopped {
                                self.export_note.push_str("；记录因达到容量上限已停止，请手动开始新记录。");
                            }
                        }
                        Err(e) => {
                            self.last_export_ok = false;
                            self.export_note = format!("导出失败，原记录保留未清除：{}", e);
                            if done.rotate_through_t.is_some() {
                                self.rotate_retry_at_ms = now_ms.saturating_add(30_000);
                            }
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.export_note = "导出线程已退出。".into();
                    break;
                }
            }
        }
    }

    /// 每 ~1 秒统计一次实际帧率（比「总帧数 ÷ 总时长」稳，避免启动瞬间读数乱跳）
    fn hz(&mut self, now_ms: u64) -> f64 {
        let frames = self.session.stats.meas_frames;
        if self.hz_ms == 0 {
            self.hz_ms = now_ms;
            self.hz_frames = frames;
            return self.hz_now;
        }
        let dt = now_ms.saturating_sub(self.hz_ms);
        if dt >= 1000 {
            let df = frames.saturating_sub(self.hz_frames);
            self.hz_now = df as f64 * 1000.0 / dt as f64;
            self.hz_ms = now_ms;
            self.hz_frames = frames;
        }
        self.hz_now
    }

    /// 检测结果 → 界面用的格子（顺序固定，没有结果的格子不显示）
    fn det_tiles(&self) -> Vec<DetTile> {
        let mut out = Vec::new();
        for (key, name, rgb) in rkx3_app::detect::DET_TILES {
            let Some(t) = self.session.det.tiles.get(key) else {
                out.push(DetTile { key: (*key).into(), name: name.into(), val: "未检测".into(),
                    tint: slint::Color::from_rgb_u8(150, 160, 174) });
                continue;
            };
            let mut it = rgb.split(',').map(|x| x.trim().parse::<u8>().unwrap_or(200));
            let (r, g, b) = (
                it.next().unwrap_or(200),
                it.next().unwrap_or(200),
                it.next().unwrap_or(200),
            );
            out.push(DetTile {
                key: (*key).into(),
                name: name.into(),
                val: t.val.clone().into(),
                tint: slint::Color::from_rgb_u8(r, g, b),
            });
        }
        // 兜底：解析器认得出但不在 DET_TILES 里的键，追加在后面
        for (k, t) in &self.session.det.tiles {
            if !rkx3_app::detect::DET_TILES.iter().any(|(key, _, _)| key == k) {
                out.push(DetTile {
                    key: k.clone().into(),
                    name: t.name.clone().into(),
                    val: t.val.clone().into(),
                    tint: slint::Color::from_rgb_u8(140, 147, 163),
                });
            }
        }
        out
    }

    /// 以参考 HTML 的全程叠加视图绘制完整记录。
    /// `w`/`h` 是物理像素；点数据以借用方式交给 renderer，避免每帧复制长记录。
    fn chart_image(&self, w: usize, h: usize) -> (slint::Image, [Option<f32>; 6]) {
        let pts = &self.session.rec.points;
        let (tmin, tmax) = self.plot_range();
        let series = vec![
            // Windows x86 SERIES colors: V green, I blue, P red, Ah purple, Wh teal, temp amber.
            Series { color: slint::Rgb8Pixel { r: 22, g: 163, b: 74 }, points: pts, value: point_voltage },
            Series { color: slint::Rgb8Pixel { r: 37, g: 99, b: 235 }, points: pts, value: point_current },
            Series { color: slint::Rgb8Pixel { r: 220, g: 38, b: 38 }, points: pts, value: point_power },
            Series { color: slint::Rgb8Pixel { r: 15, g: 157, b: 143 }, points: pts, value: point_energy },
            Series { color: slint::Rgb8Pixel { r: 124, g: 58, b: 237 }, points: pts, value: point_ah },
            Series { color: slint::Rgb8Pixel { r: 217, g: 119, b: 6 }, points: pts, value: point_temp },
        ];
        let (buf, tops) = plot::render_with_options_and_axes(
            w, h, &series, tmin as f32, tmax as f32, pts.is_empty(),
            self.plot_hover_t.map(|t| t as f32), self.plot_marker_t.map(|t| t as f32),
            self.measurement_a_index.and_then(|i| pts.get(i)).map(|p| p.t as f32),
            self.measurement_b_index.and_then(|i| pts.get(i)).map(|p| p.t as f32),
            &self.plot_options,
        );
        (slint::Image::from_rgb8(buf), tops)
    }

    /// 首页白底数据线卡右侧的小曲线：只读本次记录点，与主图同范围/同 hover 时间。
    fn data_line_chart_image(&self, w: usize, h: usize) -> slint::Image {
        let (tmin, tmax) = self.plot_range();
        let buffer = plot::render_data_line_mini(&self.session.rec.points,
            tmin as f32, tmax as f32, self.data_line_hover_t.map(|t| t as f32),
            w, h, self.plot_options.scale);
        slint::Image::from_rgb8(buffer)
    }

    fn data_line_time_at_ratio(&self, x_ratio: f32) -> Option<f64> {
        if !x_ratio.is_finite() { return None; }
        let width = self.data_line_width_px.max(64);
        let (left, right) = plot::data_line_x_bounds(width, self.plot_options.scale);
        if right <= left { return None; }
        let x = x_ratio.clamp(0.0, 1.0) * width as f32;
        if x < left as f32 || x > right as f32 { return None; }
        let (tmin, tmax) = self.plot_range();
        Some(tmin + ((x - left as f32) / (right - left) as f32) as f64 * (tmax - tmin))
    }

    fn data_line_pointer(&mut self, action: i32, x_ratio: f32) {
        if action == 3 {
            self.data_line_hover_t = None;
            self.plot_hover_t = None;
            self.mini_hover_active = false;
            return;
        }
        let Some(t) = self.data_line_time_at_ratio(x_ratio) else { return; };
        if let Some(index) = self.nearest_record_index(t) {
            // Both chart renderers consume the same nearest recorded timestamp.
            let selected_t = self.session.rec.points.get(index).map(|point| point.t);
            self.data_line_hover_t = selected_t;
            self.plot_hover_t = selected_t;
            self.mini_hover_active = true;
        }
    }

    fn data_line_hover_text(&self) -> String {
        let Some(t) = self.data_line_hover_t else { return String::new(); };
        let points = &self.session.rec.points;
        if points.is_empty() { return String::new(); }
        let at = points.partition_point(|p| p.t < t).min(points.len() - 1);
        let idx = if at > 0 && (points[at - 1].t - t).abs() < (points[at].t - t).abs() { at - 1 } else { at };
        let point = &points[idx];
        format!("{} · D+ {:.2}V  D− {:.2}V  CC1 {:.2}V  CC2 {:.2}V",
            format_elapsed_x86(point.t), point.dp, point.dm, point.cc1, point.cc2)
    }

    fn metric_marker_label(&self) -> Option<(String, slint::Rgb8Pixel)> {
        let recorder = &self.session.rec;
        let (name, value, time, color) = match self.selected_metric {
            0 => {
                let (value, time) = recorder.max_voltage?;
                ("最高电压", value, time, slint::Rgb8Pixel { r: 220, g: 38, b: 38 })
            }
            1 => {
                let (value, time) = recorder.max_current?;
                ("最大电流", value, time, slint::Rgb8Pixel { r: 37, g: 99, b: 235 })
            }
            2 => {
                let (value, time) = recorder.peak_power?;
                ("峰值功率", value, time, slint::Rgb8Pixel { r: 217, g: 119, b: 6 })
            }
            4 => {
                let point = recorder.points.last()?;
                ("累计能量", point.wh, point.t, slint::Rgb8Pixel { r: 124, g: 58, b: 237 })
            }
            5 => {
                let point = recorder.points.last()?;
                ("累计容量", point.ah, point.t, slint::Rgb8Pixel { r: 15, g: 157, b: 143 })
            }
            _ => return None,
        };
        let unit = match self.selected_metric { 0 => "V", 1 => "A", 2 => "W", 4 => "Wh", _ => "Ah" };
        Some((format!("{name} {value:.2} {unit} · {}", format_elapsed_x86(time)), color))
    }

    fn plot_range(&self) -> (f64, f64) {
        if self.session.rec.points.is_empty() && self.plot_view.is_none() { return (0.0, 60.0); }
        let end = self.session.rec.elapsed_seconds()
            .max(self.session.rec.points.last().map(|p| p.t).unwrap_or(0.0)).max(1.0);
        if let Some(view) = self.plot_view { return view; }
        let points = &self.session.rec.points;
        let first = points.first().map(|p| p.t).unwrap_or(0.0);
        if self.plot_follow_all || points.is_empty() { return (0.0, end); }
        let last = points.last().map(|p| p.t).unwrap_or(0.0);
        if last - first < 1e-6 { return (last - 1.0, last + 1.0); }
        // Windows x86 默认“跟随最近 ≤60 秒”；用户点复位视图后才看全程。
        let span = (last - first).min(60.0).max(2.0);
        ((last - span).max(first), last)
    }

    fn reset_plot(&mut self) {
        if self.measurement_dialog_open { return; }
        self.selected_metric = -1;
        self.plot_view = None;
        self.plot_follow_all = true;
        self.plot_hover_t = None;
        self.data_line_hover_t = None;
        self.mini_hover_active = false;
        self.plot_marker_t = None;
        self.plot_drag = None;
        self.measurement_a_index = None;
        self.measurement_b_index = None;
        self.measurement_drag = None;
        if self.measurement_active { self.measurement_summary = "点击曲线设置 P0，再设置 P1；拖动标记可调整。".into(); }
    }

    fn overview_image(&self, w: usize, h: usize) -> slint::Image {
        let buffer = plot::render_overview(w, h, &self.session.rec.points, self.plot_range());
        slint::Image::from_rgb8(buffer)
    }

    /// Windows x86 全范围节选条：拖框平移、拖两侧缩放、点空白居中跳转。
    fn overview_pointer(&mut self, action: i32, x_ratio: f32) {
        let points = &self.session.rec.points;
        if points.len() < 2 { self.overview_drag = None; return; }
        let (tmin, tmax) = (points.first().unwrap().t, points.last().unwrap().t);
        if tmax <= tmin { self.overview_drag = None; return; }
        let total = tmax - tmin;
        let x = x_ratio.clamp(0.0, 1.0) as f64;
        if action == 0 {
            let (va, vb) = self.plot_range();
            let va = va.clamp(tmin, tmax);
            let vb = vb.clamp(tmin, tmax);
            let xa = (va - tmin) / total;
            let xb = (vb - tmin) / total;
            let grab = 6.0 * self.plot_options.scale as f64 / self.overview_width_px.max(32) as f64;
            let hit = if (x - xa).abs() <= grab { 0 }
                else if (x - xb).abs() <= grab { 1 }
                else if x > xa && x < xb { 2 }
                else { 99 };
            if hit == 99 {
                let mut span = (vb - va).max(0.5);
                if span > total * 0.9 { span = (total * 0.25).max(0.5); }
                let center = tmin + x * total;
                let mut a = center - span / 2.0;
                let mut b = center + span / 2.0;
                if a < tmin { b += tmin - a; a = tmin; }
                if b > tmax { a -= b - tmax; b = tmax; }
                self.plot_view = Some((a.max(tmin), b.min(tmax)));
                self.plot_follow_all = false;
                self.overview_drag = None;
            } else {
                self.overview_drag = Some((hit, x_ratio.clamp(0.0, 1.0), va, vb));
            }
            return;
        }
        if action == 1 {
            let Some((kind, start_x, start_a, start_b)) = self.overview_drag else { return; };
            let dx = (x - start_x as f64) * total;
            let min_span = 0.5f64.min(total);
            let (a, b) = match kind {
                0 => ((start_a + dx).clamp(tmin, start_b - min_span), start_b),
                1 => (start_a, (start_b + dx).clamp(start_a + min_span, tmax)),
                _ => { let dt = dx.clamp(tmin - start_a, tmax - start_b); (start_a + dt, start_b + dt) }
            };
            self.plot_view = Some((a, b));
            self.plot_follow_all = false;
            return;
        }
        if action == 2 {
            self.overview_drag = None;
            if let Some((a, b)) = self.plot_view {
                if a <= tmin + 1e-3 && b >= tmax - 1e-3 {
                    self.plot_view = None;
                    self.plot_follow_all = true;
                }
            }
            return;
        }
        self.overview_drag = None;
    }

    fn clamp_plot_view(&mut self) {
        let end = self.session.rec.elapsed_seconds()
            .max(self.session.rec.points.last().map(|p| p.t).unwrap_or(0.0)).max(1.0);
        if let Some((mut a, mut b)) = self.plot_view {
            let mut span = (b - a).clamp((end / 800.0).max(1.0), end);
            if span >= end { self.plot_view = None; self.plot_follow_all = true; return; }
            if a < 0.0 { a = 0.0; b = span; }
            if b > end { b = end; a = end - span; }
            span = (b - a).max(1.0);
            self.plot_view = Some((a.max(0.0), (a + span).min(end)));
        }
    }

    fn time_at_plot_x(&self, x_ratio: f32) -> f64 {
        let w = self.plot_width_px.max(128);
        let (left, right) = plot::plot_x_bounds_for(w, self.plot_options.scale, &self.plot_options.visible);
        let (left, right) = (left as f64, right as f64);
        let x = (x_ratio as f64 * w as f64).clamp(left, right);
        let (a, b) = self.plot_range();
        a + (x - left) / (right - left).max(1.0) * (b - a)
    }

    fn nearest_record_index(&self, t: f64) -> Option<usize> {
        let points = &self.session.rec.points;
        if points.is_empty() { return None; }
        let right = points.partition_point(|p| p.t < t).min(points.len() - 1);
        if right > 0 && (points[right - 1].t - t).abs() < (points[right].t - t).abs() { Some(right - 1) }
        else { Some(right) }
    }

    fn measurement_index_at(&self, x_ratio: f32) -> Option<usize> {
        self.nearest_record_index(self.time_at_plot_x(x_ratio))
    }

    fn measurement_pixel(&self, index: usize) -> Option<f32> {
        let t = self.session.rec.points.get(index)?.t;
        let w = self.plot_width_px.max(128);
        let (left, right) = plot::plot_x_bounds_for(w, self.plot_options.scale, &self.plot_options.visible);
        let (a, b) = self.plot_range();
        if t < a || t > b { return None; }
        let ratio = ((t - a) / (b - a).max(f64::EPSILON)).clamp(0.0, 1.0);
        Some((left as f64 + ratio * (right - left) as f64) as f32)
    }

    fn update_measurement_summary(&mut self) {
        if !self.measurement_active { self.measurement_summary.clear(); return; }
        self.measurement_summary = match (self.measurement_a_index, self.measurement_b_index) {
            (Some(a), Some(b)) => measurement_report(&self.session.rec.points, a, b),
            (Some(_), None) => "P0 已设置；点击曲线设置 P1。".into(),
            _ if self.session.rec.points.len() < 2 => "至少需要两个记录点才能测量。".into(),
            _ => "点击曲线设置 P0，再设置 P1；拖动标记可调整。".into(),
        };
    }

    fn set_measurement_index(&mut self, which: u8, index: usize) {
        let index = index.min(self.session.rec.points.len().saturating_sub(1));
        if which == 0 { self.measurement_a_index = Some(index); }
        else { self.measurement_b_index = Some(index); }
        self.update_measurement_summary();
    }

    fn toggle_measurement(&mut self) {
        self.measurement_active = !self.measurement_active;
        self.plot_drag = None;
        self.measurement_drag = None;
        self.measurement_dialog_open = false;
        self.measurement_a_index = None;
        self.measurement_b_index = None;
        if self.measurement_active { self.update_measurement_summary(); }
        else { self.measurement_summary.clear(); }
    }

    fn plot_pointer(&mut self, action: i32, x_ratio: f32) {
        if self.measurement_dialog_open { return; }
        let x_ratio = x_ratio.clamp(0.0, 1.0);
        let (a, b) = self.plot_range();
        if self.measurement_active {
            if action == 0 {
                let Some(index) = self.measurement_index_at(x_ratio) else { return; };
                let pixel = x_ratio * self.plot_width_px.max(128) as f32;
                let hit_a = self.measurement_a_index.and_then(|i| self.measurement_pixel(i).map(|x| (0u8, (x - pixel).abs())));
                let hit_b = self.measurement_b_index.and_then(|i| self.measurement_pixel(i).map(|x| (1u8, (x - pixel).abs())));
                let hit_distance = 14.0 * self.plot_options.scale.max(0.5);
                let hit = [hit_a, hit_b].into_iter().flatten().filter(|(_, d)| *d <= hit_distance).min_by(|x, y| x.1.total_cmp(&y.1));
                let which = hit.map(|x| x.0).unwrap_or_else(|| if self.measurement_a_index.is_none() { 0 } else { 1 });
                self.plot_drag = None;
                self.measurement_drag = Some(which);
                self.set_measurement_index(which, index);
            } else if action == 1 {
                self.mini_hover_active = false;
                self.plot_hover_t = self.snap_hover_time(x_ratio);
                self.data_line_hover_t = self.plot_hover_t;
                if let Some(which) = self.measurement_drag {
                    if let Some(index) = self.measurement_index_at(x_ratio) { self.set_measurement_index(which, index); }
                }
            } else if action == 2 {
                if let Some(which) = self.measurement_drag {
                    if let Some(index) = self.measurement_index_at(x_ratio) { self.set_measurement_index(which, index); }
                    self.measurement_drag = None;
                    self.update_measurement_summary();
                    self.measurement_dialog_open = self.measurement_a_index.is_some()
                        && self.measurement_b_index.is_some();
                }
            } else if action == 3 {
                self.measurement_drag = None;
                self.plot_hover_t = None;
                self.data_line_hover_t = None;
                self.mini_hover_active = false;
                self.update_measurement_summary();
            }
            return;
        }
        if action == 0 {
            self.plot_drag = Some((x_ratio, a, b));
        } else if action == 1 {
            self.mini_hover_active = false;
            if let Some((start_x, start_a, start_b)) = self.plot_drag {
                let w = self.plot_width_px.max(128);
                let (left, right) = plot::plot_x_bounds_for(w, self.plot_options.scale, &self.plot_options.visible);
                let plot_width = (right - left).max(1) as f64;
                let dt = (x_ratio - start_x) as f64 * w as f64 / plot_width * (start_b - start_a);
                self.plot_view = Some((start_a - dt, start_b - dt));
                self.plot_follow_all = false;
                self.clamp_plot_view();
                self.plot_hover_t = self.snap_hover_time(x_ratio);
                self.data_line_hover_t = self.plot_hover_t;
            } else {
                self.plot_hover_t = self.snap_hover_time(x_ratio);
                self.data_line_hover_t = self.plot_hover_t;
            }
        } else if action == 2 || action == 3 {
            self.plot_drag = None;
            if action == 3 {
                self.plot_hover_t = None;
                self.data_line_hover_t = None;
                self.mini_hover_active = false;
            }
        }
    }

    fn snap_hover_time(&self, x_ratio: f32) -> Option<f64> {
        let t = self.time_at_plot_x(x_ratio);
        let points = &self.session.rec.points;
        if points.is_empty() { return None; }
        self.nearest_record_index(t).and_then(|i| points.get(i)).map(|p| p.t).or(Some(t))
    }

    fn plot_scroll(&mut self, x_ratio: f32, delta_y: f32) {
        if self.measurement_dialog_open { return; }
        let end = self.session.rec.elapsed_seconds()
            .max(self.session.rec.points.last().map(|p| p.t).unwrap_or(0.0)).max(1.0);
        let (a, b) = self.plot_range();
        let center = self.time_at_plot_x(x_ratio.clamp(0.0, 1.0));
        // Slint's positive vertical delta means wheel-up (zoom in), opposite to DOM deltaY.
        let factor = if delta_y < 0.0 { 1.18 } else { 1.0 / 1.18 };
        let span = ((b - a) * factor).clamp((end / 800.0).max(1.0), end);
        let ratio = if b > a { (center - a) / (b - a) } else { 0.5 };
        self.plot_view = Some((center - span * ratio, center + span * (1.0 - ratio)));
        self.plot_follow_all = false;
        self.clamp_plot_view();
    }

    fn clear_metric_marker(&mut self) {
        self.selected_metric = -1;
        self.plot_marker_t = None;
    }

    fn select_metric(&mut self, metric: i32) {
        if self.session.rec.points.len() < 2 { return; }
        self.selected_metric = metric.clamp(0, 5);
        let end = self.session.rec.elapsed_seconds()
            .max(self.session.rec.points.last().map(|p| p.t).unwrap_or(0.0)).max(1.0);
        let target = match self.selected_metric {
            0 => self.session.rec.max_voltage.map(|(_, t)| t),
            1 => self.session.rec.max_current.map(|(_, t)| t),
            2 => self.session.rec.peak_power.map(|(_, t)| t),
            3 => None,
            _ => Some(end),
        };
        if self.selected_metric == 3 {
            self.plot_marker_t = None;
            return;
        }
        if let Some(t) = target {
            let (a, b) = self.plot_range();
            // Keep the current time scale. If a peak lies outside the visible
            // interval, pan by moving the same-width window to include it.
            if t < a || t > b {
                let span = (b - a).clamp(1.0f64.min(end), end);
                let mut start = t - span / 2.0;
                let mut finish = start + span;
                if start < 0.0 { finish -= start; start = 0.0; }
                if finish > end { start -= finish - end; finish = end; }
                self.plot_view = Some((start.max(0.0), finish.min(end)));
                self.plot_follow_all = false;
            }
            self.plot_marker_t = Some(t);
        }
    }

    fn plot_tooltip(&self) -> String {
        let Some(t) = self.plot_hover_t else { return String::new() };
        let pts = &self.session.rec.points;
        if pts.is_empty() { return String::new(); }
        let at = pts.partition_point(|p| p.t < t).min(pts.len() - 1);
        let idx = if at > 0 && (pts[at - 1].t - t).abs() < (pts[at].t - t).abs() { at - 1 } else { at };
        let p = &pts[idx];
        let mut text = format_elapsed_x86(p.t);
        let entries: [(usize, &str, f32, &str); 6] = [
            (0, "电压", p.v, "V"), (1, "电流", p.i, "A"), (2, "功率", p.p, "W"),
            (4, "容量", p.ah, "Ah"), (3, "能量", p.wh, "Wh"), (5, "温度", p.temp, "℃"),
        ];
        for (index, name, value, unit) in entries {
            if !self.plot_options.visible[index] { continue; }
            if !value.is_finite() || (index == 5 && value == 10000.0) {
                text.push_str(&format!("\n{name} —"));
            } else {
                text.push_str(&format!("\n{name} {} {unit}", format_value_x86(value)));
            }
        }
        text
    }

    fn plot_selection(&self) -> String {
        let rec = &self.session.rec;
        let selected = match self.selected_metric {
            0 => rec.max_voltage.map(|(v, t)| format!("最高电压 {v:.2} V · {}", format_elapsed(t))),
            1 => rec.max_current.map(|(i, t)| format!("最大电流 {i:.2} A · {}", format_elapsed(t))),
            2 => rec.peak_power.map(|(p, t)| format!("峰值功率 {p:.2} W · {}", format_elapsed(t))),
            3 => rec.average_power_w().map(|p| format!("全程平均功率 {p:.2} W · {}（能量积分 ÷ 记录时长）", format_elapsed(rec.elapsed_seconds()))),
            4 => Some(format!("累计能量 {:.2} Wh · {}", rec.energy_wh(), format_elapsed(rec.elapsed_seconds()))),
            5 => Some(format!("累计容量 {:.4} Ah · {}", rec.points.last().map(|p| p.ah).unwrap_or(0.0), format_elapsed(rec.elapsed_seconds()))),
            _ => None,
        };
        selected.unwrap_or_else(|| "点击上方卡片计算并定位对应指标".into())
    }

    fn now(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn selected_message_detail(&self) -> String {
        let Some(message) = self.messages.iter().find(|message| message.number.as_str() == self.selected_message_number) else {
            return String::new();
        };
        format!(
            "编号：{}\n时间：{}\n协议：{}\n报文：{}\nSOP：{}\nMessage ID：{}\n方向：{}\n协议修订：{}\n扩展报文：{}\nVBUS：{}\nIBUS：{}\n校验：{}\n\n解析摘要\n{}\n\n原始帧\n{}",
            message.number, message.elapsed, message.protocol, message.name, message.sop,
            message.message_id, message.direction, message.revision, message.extended,
            message.voltage, message.current, message.crc, message.detail, message.bytes,
        )
    }

    fn selected_message_title(&self) -> String {
        self.messages.iter()
            .find(|message| message.number.as_str() == self.selected_message_number)
            .map(|message| format!("#{} {}", message.number, message.name))
            .unwrap_or_default()
    }

    fn selected_message_fields(&self) -> Vec<DetDetailItem> {
        let Some(message) = self.messages.iter()
            .find(|message| message.number.as_str() == self.selected_message_number)
        else { return Vec::new(); };
        let sc_context = self.message_source_caps(message);
        message_detail::message_detail_fields_with_context(message, &sc_context).into_iter()
            .map(|(label, value)| DetDetailItem { label: label.into(), value: value.into() })
            .collect()
    }

    /// Match the legacy JS decoder's last Source_Capabilities context, scoped to SOP.
    fn message_source_caps(&self, selected: &MessageItem) -> Vec<u32> {
        let Some(index) = self.messages.iter().position(|message|
            message.number == selected.number && message.name == selected.name
        ) else { return Vec::new(); };
        self.messages.iter().take(index).rev()
            .find(|message| message.name == "Source_Capabilities" && message.sop == selected.sop)
            .and_then(message_detail::source_capabilities)
            .unwrap_or_default()
    }

    fn selected_message_rows(&self) -> Vec<MessageDetailRow> {
        let Some(message) = self.messages.iter()
            .find(|message| message.number.as_str() == self.selected_message_number)
        else { return Vec::new(); };
        let sc_context = self.message_source_caps(message);
        let fields = message_detail::message_detail_fields_with_context(message, &sc_context);
        let is_object_header = |label: &str| -> bool {
            matches!(label, "RDO" | "EPR Mode" | "VDM" | "SKEDB" | "BCDB" | "MFInfo" | "BSDO")
                || ["PDO", "SIDO", "CBDB"].iter().any(|prefix| label.strip_prefix(prefix).is_some_and(|rest| {
                    !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit())
                }))
        };
        let object_prefixes: Vec<String> = fields.iter().filter(|(label, _)| is_object_header(label))
            .map(|(label, _)| format!("{label} ")).collect();
        let rdo_summary = {
            let mut parts = Vec::new();
            for key in ["RDO Object Position", "RDO Operating Current"] {
                if let Some((_, value)) = fields.iter().find(|(label, _)| label == key) {
                    parts.push(value.clone());
                }
            }
            parts.join(" · ")
        };
        let mut base = Vec::new();
        let mut electrical = Vec::new();
        let mut pdo = Vec::new();
        let mut objects = Vec::new();
        let mut content = Vec::new();
        for (label, value) in fields {
            if is_object_header(&label) {
                let (tag, title) = value.split_once('\u{1f}')
                    .map(|(tag, title)| (tag.to_string(), title.to_string()))
                    .unwrap_or_else(|| (label.clone(), value.clone()));
                let detail = if label == "RDO" && !rdo_summary.is_empty() {
                    rdo_summary.clone()
                } else if tag == label {
                    title
                } else {
                    format!("{label} · {title}")
                };
                objects.push((tag, detail));
                continue;
            }
            let label = if label == "RDO 类型" { label } else {
                object_prefixes.iter().find_map(|prefix| label.strip_prefix(prefix.as_str()).map(str::to_owned))
                    .unwrap_or(label)
            };
            let digits = label.strip_prefix('P').unwrap_or("");
            let is_pdo = !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit());
            if matches!(label.as_str(), "编号" | "耗时" | "协议" | "SOP" | "报文" | "报文 ID" | "方向" | "修订版" | "扩展报文") {
                base.push((label, value));
            } else if matches!(label.as_str(), "VBUS" | "IBUS" | "CRC") {
                electrical.push((label, value));
            } else if is_pdo {
                pdo.push((label, value));
            } else {
                content.push((label, value));
            }
        }
        let mut rows = Vec::new();
        // 解析对象（RDO / EPR Mode / PDO1…）用醒目的徽标先给出结论，
        // 例如 SPR RDO + PDo6 · 4.40 A、EPR Mode + 进入成功。
        if !objects.is_empty() {
            let mut section = slint::SharedString::from("对象摘要");
            for (badge, detail) in objects {
                rows.push(MessageDetailRow { wide: true, section: std::mem::take(&mut section),
                    units: 0, left_label: "".into(), left_value: "".into(),
                    right_label: "".into(), right_value: "".into(),
                    label_width: detail_label_width(&badge), badge: badge.into(), badge_detail: detail.into() });
            }
        }
        // Put the broadcast PDOs into their own clearly titled section, before the
        // long summary/protocol-data/full-frame rows. Earlier they were appended to
        // "解析内容" and, for a Source_Capabilities message with several PDOs, ended
        // below the fold so users thought the PDO parsing had disappeared.
        let groups = [("基础信息", base), ("电气参数", electrical), ("PDO 档位", pdo), ("解析内容", content)];
        for (title, group) in groups {
            if group.is_empty() { continue; }
            let mut section = slint::SharedString::from(title);
            let mut pending: Option<(String, String)> = None;
            for (label, value) in group {
                // PDO 档位统一按两列顺序配对（P1/P2、P3/P4…）；其余分组仍让
                // 超长值或超长标签独占一行，避免任何标签被固定列宽截断。
                let is_long = matches!(label.as_str(), "解析摘要" | "协议数据" | "整帧")
                    || (title != "PDO 档位" && (detail_units(&value) > 13 || detail_units(&label) > 14));
                if is_long {
                    if let Some((left_label, left_value)) = pending.take() {
                        rows.push(MessageDetailRow { wide: true, section: std::mem::take(&mut section),
                            units: detail_units(&left_value) as i32,
                            left_label: left_label.clone().into(), left_value: left_value.into(),
                            right_label: "".into(), right_value: "".into(),
                            label_width: detail_label_width(&left_label), badge: "".into(), badge_detail: "".into() });
                    }
                    rows.push(MessageDetailRow { wide: true, section: std::mem::take(&mut section),
                        units: detail_units(&value) as i32,
                        left_label: label.clone().into(), left_value: value.into(),
                        right_label: "".into(), right_value: "".into(),
                        label_width: detail_label_width(&label), badge: "".into(), badge_detail: "".into() });
                } else if let Some((left_label, left_value)) = pending.take() {
                    let label_width = detail_label_width(&left_label).max(detail_label_width(&label));
                    rows.push(MessageDetailRow { wide: false, section: std::mem::take(&mut section),
                        units: detail_units(&left_value).max(detail_units(&value)) as i32,
                        left_label: left_label.into(), left_value: left_value.into(),
                        right_label: label.into(), right_value: value.into(),
                        label_width, badge: "".into(), badge_detail: "".into() });
                } else {
                    pending = Some((label, value));
                }
            }
            if let Some((label, value)) = pending {
                rows.push(MessageDetailRow { wide: true, section: std::mem::take(&mut section),
                    units: detail_units(&value) as i32,
                    left_label: label.clone().into(), left_value: value.into(),
                    right_label: "".into(), right_value: "".into(),
                    label_width: detail_label_width(&label), badge: "".into(), badge_detail: "".into() });
            }
        }
        rows
    }

    /// 打开 AF03 设备并起读线程；AF01 仅识别为 IAP，不打开接口。
    #[cfg(windows)]
    fn try_open(&mut self) -> DeviceOpen {
        if self.hid.is_some() {
            return DeviceOpen::Streaming;
        }
        let Ok(list) = rkx3_hid::enumerate() else { return DeviceOpen::Unavailable };
        let Some(dev) = list.iter().find(|d| d.is_ryken()) else { return DeviceOpen::Unavailable };
        if dev.is_iap() { return DeviceOpen::Iap; }
        let Ok(hid) = rkx3_hid::Hid::open(&dev.path) else { return DeviceOpen::Unavailable };
        let hid = Arc::new(hid);
        let stop = Arc::new(AtomicBool::new(false));
        let (_jh, rx) = rkx3_hid::spawn_timestamped_reader(hid.clone(), stop.clone());
        let (write_tx, write_rx) = spawn_hid_writer(hid.clone());
        self.hid = Some(hid);
        self.rx = Some(rx);
        self.write_tx = Some(write_tx);
        self.write_rx = Some(write_rx);
        self.pending_hid_writes = 0;
        self.stop = Some(stop);
        DeviceOpen::Streaming
    }

    /// 关闭当前 HID 读线程与句柄。用于用户点“连接设备”时真正重新枚举/打开设备；
    /// 旧版在 hid 仍为 Some 时直接 return Streaming，设备重启或拔插后会永远停在
    /// “已连接 0 Hz”，点连接也打不开新句柄。
    #[cfg(windows)]
    fn release_hid(&mut self) {
        if let Some(stop) = self.stop.take() { stop.store(true, Ordering::Relaxed); }
        // The inventory and a dynamic selection belong to the old device
        // session. Do not keep showing/using them after unplug/reconnect.
        self.emarker_entries.clear();
        self.emarker_query_started = false;
        self.emarker_query_done = false;
        self.emarker_query_retry_at_ms = None;
        self.emarker_query_extended = false;
        self.emarker_query_note = "设备已断开，eMarker 列表已清除".into();
        if self.det_emarker_index > 1 {
            self.det_emarker_index = 0;
            self.det_emarker = false;
        }
        self.rx = None;
        // Dropping the sender lets the old worker drain its short queue and exit;
        // it is never joined here because a faulty device may still be in WriteFile.
        self.write_tx = None;
        self.write_rx = None;
        self.pending_hid_writes = 0;
        self.hid = None;
    }

    /// 发起连接（界面点「连接设备」）
    fn begin(&mut self) {
        self.diagnostics.lock();
        self.diagnostics.operation("连接设备，读取 INFO");
        self.emarker_entries.clear();
        self.emarker_query_started = false;
        self.emarker_query_done = false;
        self.emarker_query_retry_at_ms = None;
        self.emarker_query_extended = false;
        self.emarker_query_note = "等待设备连接后读取 eMarker…".into();
        // Reconnect is a new stream: do not carry the old session's rate/window.
        self.hz_now = 0.0;
        self.hz_ms = 0;
        self.hz_frames = 0;
        self.session.begin(self.now());
        self.flush_outbox();
    }

    /// 每 40ms 调一次：发命令 + 收帧 + 驱动心跳/看门狗
    fn pump(&mut self, now_ms: u64) {
        // 0x03 闸门由抓包持有时，测量流停是设备正常行为（见协议资料），
        // 暂停测量看门狗，避免它重取 INFO 后把抓包闸门关掉。
        self.session.measurement_watchdog_paused = self.capture_on;
        #[cfg(windows)]
        self.poll_hid_writes();
        self.flush_outbox();
        #[cfg(windows)]
        {
            // 先在 receiver 的不可变借用期内取帧，借用结束后再更新 self 的报文缓存与会话。
            let mut incoming = Vec::new();
            let mut reader_disconnected = false;
            if let Some(rx) = &self.rx {
                for _ in 0..64 {
                    match rx.recv_timeout(Duration::from_millis(1)) {
                        Ok(report) => incoming.push(report),
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => { reader_disconnected = true; break; }
                    }
                }
            }
            for report in incoming {
                let arrived_ms = report.received_at.saturating_duration_since(self.started).as_millis() as u64;
                if let Some(info) = rkx3_core::emarker::parse(&report.data) {
                    self.accept_emarker_report(info);
                }
                if self.handle_offline_report(&report.data, arrived_ms) { continue; }
                self.remember_frame(&report.data, arrived_ms);
                self.protect_recording_capacity();
                let previous_jumps = self.session.stats.seq_jumps;
                let previous_meas_frames = self.session.stats.meas_frames;
                let previous_pd_detail = self.session.det.pdo_generation;
                let detection_was_running = self.session.det.running;
                let event = self.session.on_report(&report.data, arrived_ms);
                let info_received = matches!(&event, Event::Info(_));
                if self.det_detail_query_pending && self.session.det.pdo_generation != previous_pd_detail {
                    self.det_detail_query_pending = false;
                    self.det_detail_query_tries = 0;
                    self.det_detail_note = self.session.det.pd_detail_note.clone();
                    self.release_pd_detail_gate();
                }
                if detection_was_running && !self.session.det.running {
                    self.queue_measurement_resume();
                }
                if let Event::Pdo(table) = event {
                    self.receive_pdo(table, arrived_ms);
                }
                if info_received && self.capture_on {
                    // 连接/重连或别处重取 INFO 后，设备闸门可能已复位；
                    // 抓包仍处于运行态时重申开闸，避免 UI 显示抓包中但设备不再上报 0x30。
                    self.session.outbox.push(rkx3_core::frames::gate_on(self.capture_mode));
                    self.diagnostics.run("抓包仍开启：INFO 回包后重申 GATE on，保持报文监听");
                }
                if self.session.stats.meas_frames > previous_meas_frames {
                    if self.session.stats.seq_jumps > previous_jumps {
                        if let Some(gap) = self.session.stats.last_seq_gap {
                            self.diagnostics.run(&format!("测量序号缺口：{} → {}，缺失 {} 帧", gap.previous, gap.current, gap.missing));
                            let read_interval_ms = self.last_measurement_arrival_ms
                                .map(|previous| arrived_ms.saturating_sub(previous)).unwrap_or(0);
                            let pump_delay_ms = self.now().saturating_sub(arrived_ms);
                            if let Some(log) = self.sequence_gap_log.as_mut() {
                                use std::io::Write;
                                let _ = writeln!(log, "{},{},{},{},{},{},{}", gap.at_ms, gap.previous,
                                    gap.current, gap.step, gap.missing, read_interval_ms, pump_delay_ms);
                                let _ = log.flush();
                            }
                        }
                    }
                    self.last_measurement_arrival_ms = Some(arrived_ms);
                }
            }
            if reader_disconnected {
                self.release_hid();
                self.session.phase = Phase::Disconnected;
                self.diagnostics.run("设备 HID 读线程退出：连接已断开，可重新点击「连接设备」");
            }
        }
        if self.session.phase == Phase::Streaming && !self.emarker_query_started {
            self.start_emarker_query(now_ms);
        }
        self.tick_emarker_query(now_ms);
        // 检测完成后自动问一次 PD 档位（0x12），这样即使用户没先点 PD 磁贴，
        // 导出的瀑布流图片里也能写出具体 Fix/PPS/AVS/EPR 档位。只自动发起一次；
        // 手动点磁贴仍可随时重新查询。
        if self.session.det.done && !self.det_pd_auto_query_started
            && self.session.det.pd_len.is_some()
            && self.session.det.tiles.contains_key("pd")
            && !self.det_detail_query_pending
        {
            self.begin_pd_detail_query();
        }
        self.tick_pd_detail_query(now_ms);
        self.tick_detection_resume(now_ms);
        if self.pdo_query_busy { self.tick_pdo(now_ms); }
        self.session.tick(now_ms);
        self.tick_offline(now_ms);
        self.write_periodic_diagnostics(now_ms);
    }

    #[cfg(windows)]
    fn poll_hid_writes(&mut self) {
        let completed: Vec<_> = self.write_rx.as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default();
        for completion in completed { self.record_hid_write(completion); }
    }

    #[cfg(windows)]
    fn record_hid_write(&mut self, completion: HidWriteCompletion) {
        self.pending_hid_writes = self.pending_hid_writes.saturating_sub(1);
        match completion.result {
            Ok(written) if written == rkx3_hid::REPORT_LEN => {
                self.diagnostics.run(&format!("TX cmd=0x{:02X} {} B", completion.command, written));
                if matches!(completion.command, 0x03 | 0x09 | 0x0A | 0x0B | 0x14 | 0x15 | 0x16 | 0x17) {
                    self.diagnostics.operation(&format!("设备命令 0x{:02X} 已写入（{} B）", completion.command, written));
                }
            }
            result => {
                let message = match result {
                    Ok(written) => format!("设备命令 0x{:02X} 写入不完整：{} / {} 字节；请检查设备状态。", completion.command, written, rkx3_hid::REPORT_LEN),
                    Err(error) => format!("设备命令 0x{:02X} 写入失败：{}；请检查设备状态。", completion.command, error),
                };
                self.capture_note = message.clone();
                if self.session.det.notes.len() < 8 { self.session.det.notes.push(message.clone()); }
                self.diagnostics.run(&message);
                self.sync_det = true;
            }
        }
    }

    #[cfg(windows)]
    fn wait_for_hid_writes_on_shutdown(&mut self) {
        // Give stop/disarm packets a brief chance to leave before the process exits,
        // but never let a stuck USB driver hold the close path indefinitely.
        let deadline = Instant::now() + Duration::from_millis(250);
        while self.pending_hid_writes > 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() { break; }
            let completion = self.write_rx.as_ref()
                .and_then(|rx| rx.recv_timeout(remaining).ok());
            match completion {
                Some(completion) => self.record_hid_write(completion),
                None => break,
            }
        }
    }

    fn write_periodic_diagnostics(&mut self, now_ms: u64) {
        if now_ms < self.report_log_at_ms { return; }
        self.report_log_at_ms = now_ms.saturating_add(1000);
        if self.session.phase != Phase::Streaming { return; }
        self.diagnostics.run(&format!("接收累计 {} 帧，测量 {} 帧，序号缺失 {}，CRC 错误 {}",
            self.session.stats.total_frames, self.session.stats.meas_frames,
            self.session.stats.dropped, self.session.stats.crc_bad));
        if self.capture_on && self.capture_mode == 0 {
            self.diagnostics.run(&format!("PD 0x30：收到 {}，解码成功 {}，拒绝 {}",
                self.pd_rx_30_reports, self.pd_rx_30_decoded, self.pd_rx_30_rejected));
        }
    }

    fn receive_pdo(&mut self, table: rkx3_core::pdo_table::PdoTable, arrived_ms: u64) {
        if !self.pdo_query_pending { return; }
        self.pdo_query_pending = false;
        self.pdo_table = Some(table);
        self.pdo_note = "设备 PDO 表已收到。".into();
        if self.pdo_gate_owned {
            self.pdo_close_gate_at_ms = Some(arrived_ms.saturating_add(600));
        } else {
            self.pdo_query_busy = false;
        }
    }

    fn tick_pdo(&mut self, now_ms: u64) {
        if self.pdo_query_busy {
            if let Some(close_at) = self.pdo_close_gate_at_ms {
                if now_ms >= close_at {
                    let shared_pd_user = self.capture_on && self.capture_mode == 0;
                    if !shared_pd_user {
                        self.session.outbox.push(rkx3_core::frames::gate_off());
                    }
                    if self.flush_outbox() {
                        self.pdo_query_busy = false;
                        self.pdo_gate_owned = false;
                        self.pdo_close_gate_at_ms = None;
                        if self.queue_measurement_resume() { self.flush_outbox(); }
                        if shared_pd_user {
                            self.pdo_note = if self.pdo_table.is_none() {
                                "PDO 查询结束；未取得有效表，共用 PD 抓包仍保持上报。".into()
                            } else {
                                "设备 PDO 表已收到；PDO 查询结束，共用 PD 抓包继续运行。".into()
                            };
                        } else if self.pdo_table.is_none() {
                            self.pdo_note = "未取得有效 PDO 表；查询结束，关闸命令已发送。".into();
                        } else {
                            self.pdo_note = "设备 PDO 表已收到；本次查询关闸命令已发送。".into();
                        }
                    } else {
                        self.pdo_close_gate_at_ms = Some(now_ms.saturating_add(1000));
                        self.pdo_note = format!("关闸写入未成功，闸门状态尚未确认；将重试。{}", self.capture_note);
                    }
                }
            } else if now_ms >= self.pdo_deadline_ms {
                self.pdo_query_pending = false;
                if self.pdo_gate_owned {
                    self.pdo_close_gate_at_ms = Some(now_ms);
                    self.pdo_note = "设备未返回 PDO 表；正在关闭本次打开的闸门。".into();
                } else {
                    self.pdo_query_busy = false;
                    self.pdo_note = "设备未返回 PDO 表；现有 PD 抓包闸门保持不变。".into();
                }
            }
        }
    }

    fn remember_frame(&mut self, buf: &[u8], now_ms: u64) {
        if rkx3_core::frame::split(buf).map(|f| f.is_up() && f.cmd == 0x17).unwrap_or(false) {
            return; // PDO table responses are rendered in their own panel, not as protocol packets.
        }
        let capture_elapsed = now_ms.saturating_sub(self.capture_started_ms);
        let mode = match self.capture_mode { 1 => capture::CaptureMode::Ufcs, 2 => capture::CaptureMode::Svooc, 3 => capture::CaptureMode::Scp, _ => capture::CaptureMode::Pd };
        let diagnose_pd_30 = self.capture_on && self.capture_mode == 0
            && capture::command_hint(buf) == Some(0x30);
        if diagnose_pd_30 { self.pd_rx_30_reports = self.pd_rx_30_reports.saturating_add(1); }
        let mut event = match capture::decode(buf, mode) {
            Some(capture::CaptureEvent::GateResponse(message)) => {
                self.capture_note = format!("设备监听响应：{}", message);
                return;
            }
            Some(capture::CaptureEvent::DeviceText(message)) => {
                if diagnose_pd_30 { self.pd_rx_30_decoded = self.pd_rx_30_decoded.saturating_add(1); }
                self.capture_note = format!("设备事件：{}", message);
                return;
            }
            Some(capture::CaptureEvent::Packet(packet)) => packet,
            None => {
                if diagnose_pd_30 {
                    self.pd_rx_30_rejected = self.pd_rx_30_rejected.saturating_add(1);
                    if self.pd_rx_30_reject_samples < 8 {
                        self.pd_rx_30_reject_samples += 1;
                        let raw = buf.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ");
                        let reason = capture::pd_rejection_reason(buf).unwrap_or("解码器未提供原因");
                        self.diagnostics.run(&format!("PD 0x30 已收到但未入表：{reason}；原始 HID={raw}"));
                    }
                }
                return;
            }
        };
        if diagnose_pd_30 { self.pd_rx_30_decoded = self.pd_rx_30_decoded.saturating_add(1); }
        if !self.capture_on || now_ms < self.capture_started_ms { return; }
        if let Some(reassembly) = self.extended_assembler.push(&event, now_ms) {
            event.summary.push_str(" · ");
            event.summary.push_str(&reassembly);
        }
        let crc = match event.crc { capture::CrcStatus::Crc16Ok => "CRC16 OK", capture::CrcStatus::Crc8Ok => "CRC8 OK", capture::CrcStatus::Invalid => "ERR" };
        let raw_hex = event.raw_frame.iter().map(|b| format!("{:02X}", b)).collect::<Vec<_>>().join(" ");
        let protocol_hex = event.protocol_data.iter().map(|b| format!("{:02X}", b)).collect::<Vec<_>>().join(" ");
        let mut item = MessageItem {
            number: "".into(),
            elapsed: format!("{:02}:{:02}.{:03}", capture_elapsed / 60_000, (capture_elapsed / 1000) % 60, capture_elapsed % 1000).into(),
            protocol: event.protocol.into(), name: event.name.clone().into(), short_name: short_pd_name(&event.name).into(), sop: event.sop.into(),
            tint: message_tint(&event.name),
            message_id: event.message_id.into(), direction: event.direction.clone().into(), direction_label: direction_display(&event.direction).into(),
            revision: event.revision.into(), extended: if event.extended { "是" } else { "否" }.into(),
            voltage: "—".into(), current: "—".into(), detail: format!("{} · [{}] {}", event.summary, crc, protocol_hex).into(),
            crc: crc.into(), bytes: raw_hex.into(),
        };
        self.capture_seq = self.capture_seq.wrapping_add(1);
        item.number = self.capture_seq.to_string().into();
        if let Some(meas) = &self.session.last {
            item.voltage = format!("{:.3}V", meas.vbus).into();
            item.current = format!("{:.3}A", meas.ibus).into();
        }
        if self.capture_mode == 0
            && event.protocol_data.len() <= rkx3_core::protocol_record::MAX_PROTOCOL_BYTES_PER_RECORD {
            let (voltage, current) = self.session.last.as_ref().map(|m| (m.vbus as f64, m.ibus as f64)).unwrap_or((0.0, 0.0));
            self.pd_records.push(Arc::new(rkx3_core::protocol_record::Record {
                time_ms: capture_elapsed, voltage, current, protocol_data: event.protocol_data.clone(),
            }));
        } else if self.capture_mode == 0
            && event.protocol_data.len() > rkx3_core::protocol_record::MAX_PROTOCOL_BYTES_PER_RECORD {
            self.capture_note = "单条 PD 协议数据超过 4096 字节，未加入导出记录。".into();
        }
        self.messages.push_back(item);
        self.message_version = self.message_version.wrapping_add(1);
    }

    fn flush_outbox(&mut self) -> bool {
        let cmds = self.session.take_outbox();
        if cmds.is_empty() { return true; }
        #[cfg(windows)]
        if let Some(tx) = self.write_tx.as_ref().cloned() {
            let mut pending = cmds.into_iter();
            while let Some(frame) = pending.next() {
                let command = frame.get(2).copied().unwrap_or(0);
                let report = frame_to_hid_report(&frame);
                match tx.try_send(report) {
                    Ok(()) => {
                        self.pending_hid_writes = self.pending_hid_writes.saturating_add(1);
                        self.diagnostics.run(&format!("TX queue cmd=0x{command:02X} {} B", frame.len()));
                    }
                    Err(std::sync::mpsc::TrySendError::Full(_)) => {
                        self.session.outbox.push(frame);
                        self.session.outbox.extend(pending);
                        self.capture_note = "设备发送队列繁忙；命令暂未发送，请稍后重试。".into();
                        self.diagnostics.run(&self.capture_note);
                        return false;
                    }
                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                        self.capture_note = "设备写入线程已退出；请断开并重新连接设备。".into();
                        self.diagnostics.run(&self.capture_note);
                        return false;
                    }
                }
            }
            return true;
        }
        #[cfg(not(windows))]
        let _ = cmds;
        self.capture_note = "命令未发送：设备未连接。".into();
        self.diagnostics.run(&self.capture_note);
        false
    }

    /// 正常手动关闭/退出前先下发解除诱骗命令（不是依赖已放弃的守护进程方案）。
    /// 发送失败时不中断退出但写诊断与明确报警，下一次 shutdown 还会再试一次。
    fn disarm_decoy_on_exit(&mut self) {
        if !self.session.dec.running { return; }
        let proto = self.session.dec.proto;
        self.session.outbox.push(rkx3_core::frames::dec(false, proto));
        if self.flush_outbox() {
            self.session.dec.set_running(false);
            self.session.dec.note = "关闭软件前已发送解除诱骗命令。".into();
            self.diagnostics.operation("关闭软件：解除诱骗命令已发送");
        } else {
            let warning = "关闭前解除诱骗命令发送失败，请立即手动解除诱骗或断开输出！";
            self.capture_note = warning.into();
            self.diagnostics.operation(warning);
        }
    }

    /// 退出前结束所有协议任务：先发解除诱骗指令，再发停止检测指令。
    fn stop_protocol_tasks_on_exit(&mut self) {
        self.disarm_decoy_on_exit();
        if self.session.det.running {
            if let Some(frame) = self.session.det.stop() {
                self.session.outbox.push(frame);
                if self.flush_outbox() {
                    self.diagnostics.operation("关闭软件：停止检测命令已发送");
                } else {
                    // 保留 running 标记，让 ui.run 返回后的 shutdown 再试一次并记录告警。
                    self.session.det.running = true;
                    let warning = "关闭前停止检测命令发送失败，请立即手动停止检测或断开输出！";
                    self.capture_note = warning.into();
                    self.diagnostics.operation(warning);
                }
            }
            self.sync_det = true;
        }
    }

    fn shutdown(&mut self) {
        self.stop_protocol_tasks_on_exit();
        #[cfg(windows)]
        self.wait_for_hid_writes_on_shutdown();
        self.diagnostics.lock();
        self.diagnostics.operation("应用关闭");
        #[cfg(windows)]
        {
            if let Some(s) = &self.stop {
                s.store(true, Ordering::Relaxed);
            }
            self.rx = None;
            self.hid = None;
        }
    }
}

#[cfg(test)]
mod recording_tests {
    use super::*;

    #[test]
    fn debug_bypass_code_requires_exact_content() {
        assert!(is_debug_bypass("susu3482473735"));
        assert!(is_debug_bypass("  susu3482473735 \n"));
        assert!(!is_debug_bypass("susu"));
        assert!(!is_debug_bypass("susu34824737350"));
        assert!(!is_debug_bypass(""));
    }

    #[test]
    fn removal_prompt_is_at_most_once_per_local_day_and_can_be_switched_off() {
        assert!(removal_prompt_due(true, "", "2026-12-21"));
        assert!(!removal_prompt_due(true, "2026-12-21", "2026-12-21"));
        assert!(removal_prompt_due(true, "2026-12-20", "2026-12-21"));
        assert!(!removal_prompt_due(false, "", "2026-12-21"));
    }

    #[test]
    fn persisted_sample_interval_accepts_only_dropdown_choices() {
        for ms in [0u64, 5, 10, 20, 100, 1000] {
            assert_eq!(normalize_sample_interval_ms(ms), ms);
        }
        assert_eq!(normalize_sample_interval_ms(7), 0);
        assert_eq!(normalize_sample_interval_ms(u64::MAX), 0);
    }

    #[test]
    fn export_dir_path_boundary_check_does_not_block_similar_folder_names() {
        assert!(path_is_on_or_under_dir(r"c:\windows\system32", r"c:\windows"));
        assert!(path_is_on_or_under_dir(r"c:\windows", r"c:\windows"));
        assert!(!path_is_on_or_under_dir(r"c:\windows-export", r"c:\windows"));
    }

    #[test]
    fn settings_write_verifies_readback_and_replaces_existing_file() {
        let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        // The test runner in this environment cannot create files directly under the OS temp dir;
        // keep the verification fixture alongside the other export tests in build/.
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../build")
            .join(format!("ryken-x3-settings-test-{}-{unique}", std::process::id()));
        let path = dir.join("settings.json");
        let _ = std::fs::remove_dir_all(&dir);
        write_settings_file_verified(&path, b"{\"v\":1}").unwrap_or_else(|e| panic!("write {}: {e}", dir.display()));
        write_settings_file_verified(&path, b"{\"v\":2}").unwrap_or_else(|e| panic!("rewrite {}: {e}", dir.display()));
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"v\":2}");
        let temp = dir.join(format!(".settings.json.{}.tmp", std::process::id()));
        assert!(!temp.exists(), "verified replace should not leave a temporary file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn capture_export_names_follow_protocol_time_and_user_text() {
        assert_eq!(sanitize_export_name(" 小米120瓦 "), "小米120瓦");
        assert_eq!(sanitize_export_name("a/b:c*?<x>|"), "a_b_c___x__");
        assert_eq!(named_capture_file("PD", "20261218-195500", "小米120瓦", "rpd"),
            "PD-20261218-195500-小米120瓦.rpd");
        assert_eq!(named_capture_file("UFCS", "20261218-195500", "xx充电器120瓦", "csv"),
            "UFCS-20261218-195500-xx充电器120瓦.csv");
        assert_eq!(read_export_dir_from_text("x=1\nexport_dir=D:\\测试\\导出\n"), Some(std::path::PathBuf::from("D:\\测试\\导出")));
        assert_eq!(read_export_dir_from_text("export_dir=\n"), None);
    }

    #[test]
    fn direct_close_without_points_quits_immediately_and_busy_export_waits() {
        let pending = Rc::new(Cell::new(false));
        let exported = Rc::new(Cell::new(false));
        let mut state = LinkState::new();
        assert!(prepare_direct_close(&mut state, &pending, &exported), "empty record needs no save");
        assert!(!pending.get());
        state.export_busy = true;
        assert!(!prepare_direct_close(&mut state, &pending, &exported), "must wait for running export");
        assert!(pending.get(), "close should wait for the running export");
        assert!(!exported.get(), "after the running export, remaining points still need one final save");
    }

    #[test]
    fn successful_start_after_save_starts_new_round_and_failure_unblocks_retry() {
        let mut state = LinkState::new();
        state.session.rec.start(0);
        state.session.rec.points = vec![point(0.0), point(1.0)];
        state.session.rec.stop();
        state.start_pending = true;
        state.export_busy = true;
        let (tx, rx) = mpsc::channel();
        state.export_rx = rx;
        tx.send(ExportResult {
            result: Ok(vec!["saved.rdb".into(), "saved.csv".into()]), start_after: true,
            rotate_through_t: None, point_count: 2, warning: None,
        }).unwrap();
        state.poll_export_results(5000);
        assert!(state.session.rec.recording, "after saving previous segment, new round starts automatically");
        assert!(state.session.rec.points.is_empty(), "new round starts from a clean curve");
        assert!(!state.start_pending && !state.export_busy);

        state.session.rec.stop();
        state.session.rec.points = vec![point(0.0)];
        state.start_pending = true;
        state.export_busy = true;
        let (tx_fail, rx_fail) = mpsc::channel();
        state.export_rx = rx_fail;
        tx_fail.send(ExportResult {
            result: Err("拒绝访问".into()), start_after: true, rotate_through_t: None, point_count: 1, warning: None,
        }).unwrap();
        state.poll_export_results(6000);
        assert!(!state.session.rec.recording);
        assert!(state.session.rec.points.len() == 1, "failed save keeps old points");
        assert!(!state.start_pending && !state.export_busy, "failed auto-save must not leave start button permanently stuck");
    }

    #[test]
    fn writable_export_directory_skips_blocked_location() {
        let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let base = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target")
            .join(format!("export-dir-fallback-test-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let blocker = base.join("blocked");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let good = base.join("good");
        let picked = first_writable_export_dir(vec![blocker.join("child"), good.clone()]).unwrap();
        assert_eq!(picked, good, "unwritable Documents-like location must fall back");
        assert!(picked.is_dir());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn manual_close_disarms_running_decoy_before_dropping_link() {
        let mut state = LinkState::new();
        state.session.dec.running = true;
        state.session.dec.proto = 1;
        state.disarm_decoy_on_exit();
        // no HID in unit test: the attempt must warn and leave dec.running true for shutdown retry
        if cfg!(windows) {
            assert!(state.capture_note.contains("解除诱骗"));
            assert!(state.session.dec.running);
        }
    }

    #[test]
    fn exit_stops_running_detection_and_keeps_retry_on_failure() {
        let mut state = LinkState::new();
        state.session.det.running = true;
        state.stop_protocol_tasks_on_exit();
        assert!(state.sync_det);
        if cfg!(windows) {
            // no HID in unit test: warn and keep running=true so shutdown retries.
            assert!(state.capture_note.contains("停止检测"));
            assert!(state.session.det.running);
        }
    }

    #[cfg(windows)]
    #[test]
    fn hid_writer_keeps_ui_queue_nonblocking_and_preserves_rapid_stop_order() {
        use std::sync::{Condvar, Mutex};

        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let writer_gate = gate.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (tx, completions) = spawn_hid_write_worker(move |report| {
            let _ = started_tx.send(());
            let (lock, ready) = &*writer_gate;
            let mut released = lock.lock().unwrap();
            while !*released { released = ready.wait(released).unwrap(); }
            Ok(report.len())
        });

        // The first write is now stuck in the worker (simulated driver wait).
        for command in 0..=HID_WRITE_QUEUE_CAPACITY as u8 {
            let mut report = vec![0u8; rkx3_hid::REPORT_LEN];
            report[3] = command;
            tx.try_send(report).expect("bounded nonblocking enqueue should accept capacity");
            if command == 0 {
                started_rx.recv_timeout(Duration::from_secs(1)).expect("writer started");
            }
        }
        let mut overflow = vec![0u8; rkx3_hid::REPORT_LEN];
        overflow[3] = 0xFF;
        assert!(matches!(tx.try_send(overflow), Err(std::sync::mpsc::TrySendError::Full(_))),
            "a stalled device must report a full queue immediately, not block the UI thread");

        // Release the simulated write and verify every accepted report completes in order.
        {
            let (lock, ready) = &*gate;
            *lock.lock().unwrap() = true;
            ready.notify_all();
        }
        for expected in 0..=HID_WRITE_QUEUE_CAPACITY as u8 {
            let completion = completions.recv_timeout(Duration::from_secs(2)).expect("writer completion");
            assert_eq!(completion.command, expected);
            assert_eq!(completion.result.unwrap(), rkx3_hid::REPORT_LEN);
        }
    }

    #[test]
    fn offline_csv_export_roundtrips_measurements_without_touching_live_state() {
        let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let build_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../build");
        let dir = build_dir.join(format!("offline-csv-test-{}-{unique}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let file = rkx3_app::offline::OfflineFile { name:"01_100ms".into(), points:2, interval_ms:100 };
        let raw = [0x13,0x88,0x03,0xE8, 0x17,0x70,0x07,0xD0];
        let path = write_offline_csv(&dir, &file, &raw).unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        let samples = rkx3_core::record::decode_csv(&text).unwrap();
        assert_eq!(samples.len(), 2);
        assert!((samples[0].v - 5.0).abs() < 0.0001);
        assert!((samples[0].i - 1.0).abs() < 0.0001);
        assert!((samples[1].v - 6.0).abs() < 0.0001);
        assert!((samples[1].i - 2.0).abs() < 0.0001);
        assert!((samples[1].e - 0.00014).abs() < 0.00002);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn measurement_watchdog_keeps_running_during_pdo_query() {
        let mut state = LinkState::new();
        state.session.phase = Phase::Streaming;
        state.session.info = Some(rkx3_core::info::Info { sn:"test".into(), raw:Vec::new(),
            start_params:Some((0x71,0x86)), crc_ok:true });
        assert!(state.session.resume_measurements(0));
        state.pdo_query_busy = true;
        state.pdo_gate_owned = false;
        state.pdo_deadline_ms = 5000;
        state.pdo_close_gate_at_ms = None;
        state.pump(2200);
        let sent = state.session.take_outbox();
        assert!(sent.contains(&rkx3_core::frames::start(0x71,0x86)),
            "PDO timer must not suppress the measurement watchdog START");
    }

    #[cfg(windows)]
    #[test]
    fn explicit_detection_stop_defers_measurement_resume() {
        let mut state = LinkState::new();
        state.session.phase = Phase::Streaming;
        state.session.info = Some(rkx3_core::info::Info {
            sn: "test".into(), raw: Vec::new(), start_params: Some((0x71, 0x86)), crc_ok: true,
        });
        state.det_resume_at_ms = Some(300);
        let (write_tx, write_rx) = std::sync::mpsc::sync_channel(4);
        state.write_tx = Some(write_tx);
        state.pump(299);
        assert!(write_rx.try_recv().is_err(), "no START should immediately follow the stop request");
        state.pump(300);
        let report = write_rx.try_recv().expect("trusted measurement parameters should resume after the settling delay");
        assert_eq!(report[3], 0xFF, "the deferred write should be START");
    }

    #[test]
    fn detection_image_is_a_portrait_png_with_active_and_inactive_tiles() {
        let tiles = vec![
            DetectionImageTile { name: "PD 3.0".into(), rgb: (52,197,94), detected: true,
                lines: vec![
                    DetectionImageLine { header: true, text: "固定档 Fix（≤20V）".into() },
                    DetectionImageLine { header: false, text: "Fix1 5V · 3A".into() },
                    DetectionImageLine { header: true, text: "可调 PPS".into() },
                    DetectionImageLine { header: false, text: "PPS1 5V–11V · 3A".into() },
                ] },
            DetectionImageTile { name: "QC2.0".into(), rgb: (245,158,11), detected: false, lines: Vec::new() },
        ];
        let settings = DetectionImageSettings {
            mode: 1, emarker: 0, power_bank: false, auto_pe: true,
            emarker_text: "NO eMarker".into(), device_model: "RYKEN-X3 Pro".into(),
        };
        let png = render_detection_png(&tiles, settings.clone()).expect("encode PNG");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let decoder = png::Decoder::new(std::io::Cursor::new(png));
        let reader = decoder.read_info().expect("read PNG header");
        assert_eq!(reader.info().width, 2520, "x86 waterfall report is 840 logical @3x");
        assert!(reader.info().height > 300 && reader.info().height < 1920,
            "waterfall height follows detail lines instead of a fixed poster height");
        assert!(render_detection_png(&[], settings.clone()).unwrap_err().contains("没有检测结果"));
        let inactive = vec![DetectionImageTile { name: "QC2.0".into(),
            rgb: (245,158,11), detected: false, lines: Vec::new() }];
        assert!(render_detection_png(&inactive, settings).unwrap_err().contains("没有检测结果"));
    }

    #[test]
    fn link_state_resume_uses_session_info_parameters() {
        let mut state = LinkState::new();
        state.session.phase = Phase::Streaming;
        state.session.info = Some(rkx3_core::info::Info {
            sn: "test".into(), raw: Vec::new(), start_params: Some((0x71, 0x86)), crc_ok: true,
        });
        assert!(state.queue_measurement_resume());
        assert_eq!(state.session.take_outbox(), vec![rkx3_core::frames::start(0x71, 0x86)]);
        state.session.det.running = true;
        assert!(state.queue_measurement_resume(), "measurement task is independent of detection");
        assert_eq!(state.session.take_outbox(), vec![rkx3_core::frames::start(0x71, 0x86)]);

        state.capture_on = true;
        state.capture_mode = 1;
        state.pdo_query_busy = true;
        assert!(state.queue_measurement_resume(), "capture and PDO tasks are independent of measurement");
        assert_eq!(state.session.take_outbox(), vec![rkx3_core::frames::start(0x71, 0x86)]);
    }

    #[test]
    fn capture_mode_switch_during_collection_keeps_device_listener_running() {
        let mut state = LinkState::new();
        state.capture_on = true;
        state.capture_mode = 0;
        state.capture_started_ms = 10;
        state.capture_seq = 3;
        let record = rkx3_core::protocol_record::Record {
            time_ms: 1, voltage: 5.0, current: 1.0, protocol_data: vec![0xE0, 0x01, 0x00],
        };
        state.pd_records.push(Arc::new(record.clone()));
        state.messages.push_back(imported_message(1, &record));
        state.set_capture_mode(1);
        assert!(state.capture_on, "changing display decoder must not stop device report collection");
        assert_eq!(state.capture_mode, 1);
        assert!(state.messages.is_empty() && state.pd_records.is_empty(), "old-mode rows cannot be mislabeled under the new decoder");
        assert_eq!(state.capture_seq, 0);
        assert_eq!(state.capture_started_ms, state.now());
        assert!(state.session.take_outbox().is_empty(), "mode switch must not send gate-off/on commands");
    }

    #[test]
    fn capture_pauses_watchdog_and_reasserts_gate_after_info_response() {
        let mut state = LinkState::new();
        let (tx, rx) = mpsc::channel();
        state.rx = Some(rx);
        state.session.phase = Phase::Streaming;
        state.session.info = Some(rkx3_core::info::Info {
            sn: "test".into(), raw: Vec::new(), start_params: Some((0x71, 0x86)), crc_ok: true,
        });
        state.capture_on = true;
        state.capture_mode = 0;
        state.capture_started_ms = 0;
        tx.send(rkx3_hid::TimestampedReport {
            received_at: state.started + Duration::from_millis(100),
            data: real_info_report(),
        }).unwrap();
        state.pump(100);
        assert!(state.session.measurement_watchdog_paused, "capture must pause the measurement watchdog");
        assert!(state.session.outbox.contains(&rkx3_core::frames::gate_on(0)),
            "INFO response while capturing must reassert GATE on");
        assert!(!state.session.outbox.contains(&rkx3_core::frames::gate_off()),
            "INFO response must not close the capture gate");

        state.session.take_outbox();
        state.pump(2400);
        let out = state.session.take_outbox();
        assert!(!out.contains(&rkx3_core::frames::info()), "watchdog must not re-read INFO while capture holds the gate: {out:?}");
        assert!(!out.contains(&rkx3_core::frames::start(0x71, 0x86)), "watchdog must not send START while capture holds the gate: {out:?}");
        assert!(state.capture_on);
    }

    #[test]
    fn simultaneous_pd_capture_and_detection_completion_restore_measurements() {
        let mut state = LinkState::new();
        let (tx, rx) = mpsc::channel();
        state.rx = Some(rx);
        state.session.phase = Phase::Streaming;
        state.session.info = Some(rkx3_core::info::Info {
            sn: "test".into(), raw: Vec::new(), start_params: Some((0x71, 0x86)), crc_ok: true,
        });
        state.session.det.running = true;
        state.capture_on = true;
        state.capture_mode = 0;
        state.capture_started_ms = 0;
        for (at_ms, cmd, data) in [
            (100u64, 0x30, vec![0xE0, 0x07, 0x00]),
            (200u64, 0x0E, vec![0, 0, 0, 0, 0, 0]),
        ] {
            let mut bytes = vec![0];
            bytes.extend(up_frame(cmd, &data));
            tx.send(rkx3_hid::TimestampedReport { received_at: state.started + Duration::from_millis(at_ms), data: bytes }).unwrap();
        }
        state.pump(200);
        assert_eq!(state.pd_records.len(), 1, "PD packet must reach analyzer while detection is active");
        assert!(!state.session.det.running, "0x0E completion must end detection");
        assert!(state.session.outbox.iter().any(|frame| frame == &rkx3_core::frames::start(0x71, 0x86)),
            "measurement stream must be restored after detection completion while PD collection remains enabled");
    }

    #[test]
    fn locked_log_copy_does_not_touch_system_clipboard_or_log_state() {
        let mut state = LinkState::new();
        let version = state.diagnostics.version;
        assert!(!state.advanced_unlocked());
        state.copy_log(false);
        state.copy_log(true);
        assert_eq!(state.diagnostics.version, version);
    }

    #[test]
    fn periodic_info_log_is_silent_until_streaming_and_rate_limited() {
        let mut state = LinkState::new();
        state.write_periodic_diagnostics(0);
        let initial = state.diagnostics.version;
        assert!(state.diagnostics.text(true).is_empty());
        state.session.phase = Phase::NeedInfo;
        state.write_periodic_diagnostics(1000);
        state.session.phase = Phase::Iap;
        state.write_periodic_diagnostics(2000);
        assert_eq!(state.diagnostics.version, initial);
        state.session.phase = Phase::Streaming;
        state.write_periodic_diagnostics(2500);
        assert_eq!(state.diagnostics.version, initial);
        state.write_periodic_diagnostics(3000);
        assert_eq!(state.diagnostics.text(true).lines().count(), 1);
        state.write_periodic_diagnostics(3500);
        assert_eq!(state.diagnostics.text(true).lines().count(), 1);
        state.write_periodic_diagnostics(4000);
        assert_eq!(state.diagnostics.text(true).lines().count(), 2);
    }

    #[test]
    fn curve_import_reads_csv_and_rdb_and_rejects_bad_input_without_mutation() {
        let sample = rkx3_core::record::Sample {
            t: 1.0, v: 5.0, i: 2.0, p: 10.0, ah: 0.01, e: 0.02,
            temp: Some(25.0), dp: 2.7, dm: 2.6, cc1: 0.4, cc2: 0.2, phone_power: 80.0,
        };
        let csv = rkx3_core::record::encode_csv(&[sample.clone()]);
        let points = import_curve_bytes("CSV", csv.as_bytes()).unwrap();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].v, 5.0);
        let rdb = rkx3_core::record::encode_rdb(&[sample], "test", 10);
        assert_eq!(import_curve_bytes("rdb", &rdb).unwrap(), points);
        assert!(import_curve_bytes("csv", b"not,a,curve\n").is_err());
        assert!(import_curve_bytes("json", b"{}").is_err());
        let mut later = rkx3_core::record::Sample {
            t: 2.0, v: 5.0, i: 2.0, p: 10.0, ah: 0.02, e: 0.04,
            temp: Some(25.0), dp: 0.0, dm: 0.0, cc1: 0.0, cc2: 0.0, phone_power: 0.0,
        };
        let mut earlier = later.clone();
        earlier.t = 1.0;
        later.t = 3.0;
        let unordered = rkx3_core::record::encode_rdb(&[later, earlier], "bad-order", 10);
        assert!(import_curve_bytes("rdb", &unordered).unwrap_err().contains("时间顺序错误"));

        let mut state = LinkState::new();
        state.session.rec.points = vec![point(4.0)];
        state.rpd_rx = {
            let (tx, rx) = mpsc::channel();
            tx.send(RpdResult::ImportCurve(Err("corrupt".into()))).unwrap();
            rx
        };
        state.rpd_busy = true;
        state.curve_import_busy = true;
        state.poll_rpd_results();
        assert_eq!(state.session.rec.points, vec![point(4.0)]);
        assert!(!state.rpd_busy && !state.curve_import_busy);
        assert!(state.curve_import_note.contains("当前曲线未更改"));
    }

    #[test]
    fn curve_import_is_blocked_during_recording_capture_and_other_file_jobs() {
        let mut state = LinkState::new();
        state.session.rec.start(0);
        state.queue_curve_import("record.rdb".into());
        assert!(!state.curve_import_busy);
        assert!(state.curve_import_note.contains("停止当前记录"));
        state.session.rec.stop();
        state.capture_on = true;
        state.queue_curve_import("record.rdb".into());
        assert!(!state.curve_import_busy);
        assert!(state.curve_import_note.contains("停止报文抓包"));
        state.capture_on = false;
        state.export_busy = true;
        state.queue_curve_import("record.rdb".into());
        assert!(!state.curve_import_busy);
        assert!(state.curve_import_note.contains("文件操作正在进行"));
    }

    #[test]
    fn auto_connect_retry_is_disabled_for_ui_only_and_rate_limited() {
        let mut state = LinkState::new();
        assert!(!state.take_auto_connect_retry(0));
        state.auto_connect_enabled = true;
        assert!(state.take_auto_connect_retry(0));
        assert!(!state.take_auto_connect_retry(1999));
        assert!(state.take_auto_connect_retry(2000));
    }

    #[test]
    fn pdo_query_owns_and_retries_its_gate_independently_of_other_tasks() {
        let mut owned = LinkState::new();
        owned.pdo_query_busy = true;
        owned.pdo_query_pending = true;
        owned.pdo_gate_owned = true;
        owned.pdo_deadline_ms = 2200;
        owned.tick_pdo(2200);
        assert_eq!(owned.pdo_close_gate_at_ms, Some(2200));
        owned.tick_pdo(2200); // No device handle in the unit test: write fails safely.
        assert!(owned.pdo_query_busy);
        assert!(owned.pdo_gate_owned);
        assert_eq!(owned.pdo_close_gate_at_ms, Some(3200));
        assert!(owned.pdo_note.contains("闸门状态尚未确认"));

        let mut parallel = LinkState::new();
        parallel.pdo_query_busy = true;
        parallel.pdo_query_pending = true;
        parallel.pdo_gate_owned = false;
        parallel.capture_on = true;
        parallel.capture_mode = 0;
        parallel.session.det.running = true;
        parallel.session.dec.set_running(true);
        parallel.pdo_deadline_ms = 2200;
        let table = rkx3_core::pdo_table::parse(&[0x10, 0, 0, 5, 0xB8, 0x0B], &[]).unwrap();
        parallel.receive_pdo(table, 1000);
        assert!(!parallel.pdo_query_busy, "a query reusing the active PD capture gate completes without closing it");
        assert_eq!(parallel.pdo_close_gate_at_ms, None);
        assert!(parallel.capture_on && parallel.session.det.running && parallel.session.dec.running);
        assert!(parallel.session.take_outbox().is_empty(), "releasing the query must not send gate-off for other active tasks");

        let mut parallel_timeout = LinkState::new();
        parallel_timeout.pdo_query_busy = true;
        parallel_timeout.pdo_query_pending = true;
        parallel_timeout.pdo_gate_owned = true;
        parallel_timeout.capture_on = true;
        parallel_timeout.session.det.running = true;
        parallel_timeout.pdo_deadline_ms = 2200;
        parallel_timeout.tick_pdo(2200);
        assert!(parallel_timeout.pdo_query_busy);
        assert_eq!(parallel_timeout.pdo_close_gate_at_ms, Some(2200));
    }

    #[test]
    fn interval_measurement_handles_reversed_indices_and_uses_integrated_energy() {
        let mut a = point(0.0);
        a.v = 5.0; a.i = 1.0; a.p = 5.0; a.wh = 0.0; a.ah = 0.0; a.temp = 20.0;
        let mut b = point(10.0);
        b.v = 9.0; b.i = 2.0; b.p = 18.0; b.wh = 0.025; b.ah = 0.005; b.temp = 30.0;
        let mut mid = point(5.0);
        mid.v = 7.0; mid.i = 1.5; mid.p = 10.5; mid.wh = 0.010; mid.ah = 0.002; mid.temp = 25.0;
        let points = vec![a, mid, b];
        let forward = measurement_report(&points, 0, 2);
        let reverse = measurement_report(&points, 2, 0);
        assert!(forward.contains("P0 0:00，P1 0:10"));
        assert!(reverse.contains("P0 0:10，P1 0:00"));
        assert_eq!(forward.split("时间顺序").nth(1), reverse.split("时间顺序").nth(1));
        assert!(forward.contains("Δt 10.0s"));
        assert!(forward.contains("ΔWh 0.025"));
        assert!(forward.contains("ΔmAh 5.0"));
        assert!(forward.contains("平均功率 9.0W"));
        assert!(forward.contains("V均/峰 7.00/9.00"));
        let (range, count, duration, energy, capacity, average_power, rows) = measurement_details(&points, 0, 2);
        assert_eq!(range, "00:00 → 00:10");
        assert_eq!(count, "3 点");
        assert_eq!(duration, "10.0 s");
        assert_eq!(energy, "0.025 Wh");
        assert_eq!(capacity, "5.0 mAh");
        assert_eq!(average_power, "9.0 W");
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].name, "电压 V");
        assert_eq!(rows[0].start, "5.00");
        assert_eq!(rows[0].end, "9.00");
        assert_eq!(rows[0].average, "7.00");
        assert_eq!(rows[0].maximum, "9.00");
    }

    #[test]
    fn measurement_drag_cancel_preserves_interval_and_rotation_invalidates_removed_points() {
        let mut state = LinkState::new();
        state.session.rec.points = vec![point(0.0), point(1.0), point(2.0), point(3.0)];
        state.toggle_measurement();
        let ratio = |state: &LinkState, i| state.measurement_pixel(i).unwrap() / state.plot_width_px as f32;
        let x0 = ratio(&state, 0);
        state.plot_pointer(0, x0);
        state.plot_pointer(2, x0);
        let x3 = ratio(&state, 3);
        state.plot_pointer(0, x3);
        state.plot_pointer(2, x3);
        assert_eq!((state.measurement_a_index, state.measurement_b_index), (Some(0), Some(3)));
        assert!(state.measurement_dialog_open, "selecting P1 after P0 opens interval details");
        assert!(state.plot_view.is_none());
        state.measurement_dialog_open = false; // user closes the detail dialog
        let x2 = ratio(&state, 2);
        state.plot_pointer(0, x3);
        state.plot_pointer(1, x2);
        state.plot_pointer(2, x2);
        assert_eq!(state.measurement_b_index, Some(2));
        assert!(state.measurement_dialog_open, "releasing a moved endpoint reopens interval details");
        assert!(state.measurement_summary.contains("3 点"));
        assert!(!state.measurement_summary.contains("拖动完成"));
        completion(&mut state, Ok(vec!["segment.rdb".into()]), true);
        assert_eq!((state.measurement_a_index, state.measurement_b_index), (None, None));
        state.toggle_measurement();
        assert!(state.measurement_summary.is_empty());
    }

    #[test]
    fn fixed_tier_click_sends_but_adjustable_click_only_loads_values() {
        let mut session = Session::new(SessionConfig::default(), 1000, 0);
        session.dec.proto = 5;
        session.dec.dec_frame(true);
        assert_eq!(fixed_tier_selection_frame(&session.dec, 0), Some(rkx3_core::frames::dec_set(0, 5000, 0)));

        session.dec.proto = 6;
        session.dec.dec_frame(true);
        let adjustable = session.dec.tiers.first().unwrap();
        assert_eq!(tier_adjustment_defaults(adjustable), Some((5000, 0)));
        assert_eq!(fixed_tier_selection_frame(&session.dec, 0), None);
    }

    #[test]
    fn adjustment_rejects_invalid_text_and_respects_voltage_step_and_current_segment() {
        assert_eq!(parse_adjustment_texts("oops", "3000", None), None);
        assert_eq!(parse_adjustment_texts("5000", "-1", None), None);
        assert_eq!(parse_adjustment_texts("5000", "", None), None);
        assert_eq!(parse_adjustment_texts("5000", "", Some(0)), Some((5000, 0)));

        let tier = rkx3_core::tier::TierRow {
            tag: "SPRAVS".into(), v: 20000, i: 5000, vmin: 9000, vmax: 20000,
            imin: 3000, imax: 5000, adj: true, w: 100.0,
            segs: Some(vec![[9000, 15000, 5000], [15000, 20000, 3000]]),
            rail_i: None, pw: None, no_i: false, i_flat: false, vs: 100, is: 1000,
        };
        assert_eq!(tier_adjustment_values(&tier, 15120, 5000), Some((15100, 3000)));
    }

    #[test]
    fn capture_gate_response_updates_note_even_after_stop() {
        let mut state = LinkState::new();
        state.capture_on = false;
        state.remember_frame(&up_frame(0x03, b"accept"), 100);
        assert!(state.capture_note.contains("accept"));
        assert!(state.messages.is_empty());
        state.remember_frame(&up_frame(0x30, &[0xE0, 7, 0]), 101);
        assert!(state.messages.is_empty());
    }

    #[test]
    fn no_device_write_failure_is_visible_and_capture_remains_off() {
        let mut state = LinkState::new();
        state.session.outbox.push(rkx3_core::frames::gate_on(0));
        assert!(!state.flush_outbox());
        assert!(state.capture_note.contains("未连接"));
        assert!(!state.capture_on);
    }

    #[test]
    fn clearing_capture_history_restarts_sequence_at_one() {
        let mut state = LinkState::new();
        state.capture_on = true;
        state.capture_started_ms = 100;
        state.capture_seq = 12;
        state.messages.push_back(preview_message_item());
        state.selected_message_number = "44".into();
        state.clear_capture_history();
        assert!(state.messages.is_empty());
        assert!(state.selected_message_number.is_empty());
        assert_eq!(state.capture_seq, 0, "cleared list must number the next packet #1, not #13");
        assert_eq!(state.capture_started_ms, state.now(), "cleared capture restarts its elapsed clock");
    }

    #[test]
    fn capture_keeps_all_history_without_800_row_cap() {
        let mut state = LinkState::new();
        state.capture_on = true;
        state.capture_started_ms = 100;
        let report = up_frame(0x30, &[0xE0, 1, 0]); // GoodCRC retained despite display mask
        state.remember_frame(&report, 99);
        assert_eq!(state.capture_seq, 0);
        for t in 100..1004 { state.remember_frame(&report, t); }
        assert_eq!(state.messages.len(), 904, "all captured rows stay in history");
        assert_eq!(state.capture_seq, 904);
        assert_eq!(state.messages.front().unwrap().number, "1");
        assert_eq!(state.messages.back().unwrap().number, "904");
        assert_eq!(state.messages.back().unwrap().name, "GoodCRC");
    }

    #[test]
    fn pd_capture_store_keeps_sop_bytes_and_measurements_outside_ui_window() {
        let mut state = LinkState::new();
        state.capture_on = true;
        state.capture_started_ms = 100;
        state.session.last = Some(rkx3_core::meas::Meas { vbus: 9.0, ibus: 1.25, power: 11.25,
            dp: 0.0, dm: 0.0, cc1: 0.0, cc2: 0.0, temp: 0.0, battery: 0.0,
            proto: 0, pd_count: 0, rdo_idx: 0, rdo_type: 0, rdo_len: 0, pd_max: 0,
            ufcs_v: 0, ufcs_a: 0, frame_len: 0, seq: None, crc_ok: true });
        let mut body = vec![0xE0];
        body.extend_from_slice(&0x1001u16.to_le_bytes());
        body.extend_from_slice(&0x0001_912Cu32.to_le_bytes());
        let report = up_frame(0x30, &body);
        state.remember_frame(&report, 145);
        let record = state.pd_records.last().expect("typed PD row");
        assert_eq!(record.time_ms, 45);
        assert_eq!(record.voltage, 9.0);
        assert_eq!(record.current, 1.25);
        assert_eq!(record.protocol_data[0], 0xE0); // starts at SOP, never HID sync 0x55
        assert_eq!(record.protocol_data.len(), body.len());
    }

    #[test]
    fn failed_rpd_or_csv_decode_does_not_mutate_existing_capture_rows() {
        let original = rkx3_core::protocol_record::Record {
            time_ms: 17, voltage: 5.0, current: 0.5, protocol_data: vec![0xE1, 1, 2],
        };
        let existing = vec![original.clone()];
        let error = rkx3_core::protocol_record::decode_rpd(&[0x55, 0x55]).unwrap_err();
        assert!(!error.is_empty());
        let header = capture::PD_CSV_HEADER.join(",");
        let csv = format!("{header}\r\n1,PD,SOP,ok,,SRC,17,5.0,0.5,,,E1 01 02,ok\r\n2,PD,SOP,bad,,SRC,18,5.0,0.5,,,E1 0Z 02,bad\r\n");
        assert!(capture::decode_pd_csv(csv.as_bytes()).is_err());
        assert_eq!(existing, vec![original]);
    }

    fn up_frame(cmd: u8, data: &[u8]) -> Vec<u8> {
        let mut raw = vec![0x55, (data.len() + 5) as u8, cmd];
        raw.extend_from_slice(data);
        let crc = rkx3_core::frame::crc16(&raw);
        raw.extend_from_slice(&crc.to_be_bytes());
        raw.resize(64, 0);
        raw
    }

    fn real_info_report() -> Vec<u8> {
        let mut raw = vec![
            0x55, 0x1A, 0x00, 0x00, 0x10, 0x30, 0xB8, 0x0C, 0x74, 0x80, 0x40, 0x00, 0x07,
            0x8C, 0x94, 0x16, 0x25, 0x07, 0x01, 0x20, 0x0E, 0xCA, 0x71, 0x86, 0x94, 0x0B,
        ];
        raw.resize(64, 0);
        raw
    }

    fn point(t: f64) -> rkx3_app::Point {
        rkx3_app::Point { t, v: 5.0, i: 1.0, p: 5.0, ah: 0.1, wh: 0.5,
            temp: 30.0, dp: 0.2, dm: 0.3, cc1: 0.4, cc2: 0.5, phone_power: 50.0 }
    }

    #[test]
    fn pd_capture_excludes_measurement_info_and_bad_crc() {
        let meas = up_frame(0x20, &[0; 25]);
        let mut info_data = vec![0x1A];
        info_data.resize(20, 0);
        let info = up_frame(0x00, &info_data);
        let mut bad = up_frame(0x30, &[0xE0, 0x07, 0x00]);
        bad[7] ^= 1;
        assert!(capture::decode(&meas, capture::CaptureMode::Pd).is_none());
        assert!(capture::decode(&info, capture::CaptureMode::Pd).is_none());
        assert!(capture::decode(&bad, capture::CaptureMode::Pd).is_none());
    }

    #[test]
    fn pd_capture_decodes_only_the_declared_packet_and_header() {
        let report = up_frame(0x30, &[0xE0, 0x07, 0x00]);
        let Some(capture::CaptureEvent::Packet(item)) = capture::decode(&report, capture::CaptureMode::Pd) else { panic!("valid PD packet") };
        assert_eq!(item.protocol, "PD");
        assert_eq!(item.name, "Get_Source_Cap");
        assert_eq!(item.sop, "SOP");
        assert_eq!(item.message_id, "0");
        assert_eq!(item.direction, "Sink");
        assert!(item.raw_frame.len() < 64);
        let unknown_cmd = up_frame(0x01, &[0xE0, 0x07, 0x00]);
        assert!(capture::decode(&unknown_cmd, capture::CaptureMode::Pd).is_none());
    }

    fn completion(state: &mut LinkState, result: Result<Vec<std::path::PathBuf>, String>, rotate: bool) {
        let (tx, rx) = mpsc::channel();
        state.export_rx = rx;
        state.export_busy = true;
        tx.send(ExportResult { result, start_after: false,
            rotate_through_t: if rotate { Some(1.0) } else { None }, point_count: 2, warning: None }).unwrap();
        // Sender remains alive while results are processed, as it does in the worker.
        state.poll_export_results(5000);
    }

    #[test]
    fn segment_completion_removes_only_saved_prefix_even_with_equal_times() {
        let mut state = LinkState::new();
        state.session.rec.start(0);
        state.session.rec.points = vec![point(0.0), point(1.0), point(1.0), point(2.0)];
        completion(&mut state, Ok(vec!["segment.rdb".into(), "segment.csv".into()]), true);
        assert_eq!(state.session.rec.points, vec![point(1.0), point(2.0)]);
        assert!(state.session.rec.recording);
        assert_eq!(state.saved_points, 2);
        assert!(!state.session.rec.trimmed);
    }

    #[test]
    fn failed_segment_save_preserves_all_points_and_defers_retry() {
        let mut state = LinkState::new();
        state.session.rec.start(0);
        let original = vec![point(0.0), point(1.0), point(2.0)];
        state.session.rec.points = original.clone();
        completion(&mut state, Err("disk full".into()), true);
        assert_eq!(state.session.rec.points, original);
        assert_eq!(state.saved_points, 0);
        assert_eq!(state.rotate_retry_at_ms, 35_000);
        assert!(state.session.rec.recording);
    }

    #[test]
    fn unsaved_recording_stops_before_capacity_can_trim_old_points() {
        let mut state = LinkState::new();
        state.session.rec.cap = 3;
        state.session.rec.start(0);
        let original = vec![point(0.0), point(1.0), point(2.0)];
        state.session.rec.points = original.clone();
        state.protect_recording_capacity();
        assert!(!state.session.rec.recording);
        assert!(!state.session.rec.trimmed);
        assert_eq!(state.session.rec.points, original);
    }

    #[test]
    fn metric_cards_pan_without_zoom_and_keep_full_record_viewport() {
        let mut state = LinkState::new();
        state.session.rec.points = vec![point(0.0), point(100.0)];
        state.session.rec.points.last_mut().unwrap().ah = 0.1234;
        state.session.rec.max_voltage = Some((12.04, 5.32));
        state.session.rec.max_current = Some((2.47, 80.0));
        state.session.rec.peak_power = Some((29.74, 80.0));
        state.plot_view = Some((30.0, 60.0));
        state.select_metric(0);
        assert_eq!(state.selected_metric, 0);
        assert_eq!(state.plot_marker_t, Some(5.32));
        let (a, b) = state.plot_range();
        assert!(a <= 5.32 && b >= 5.32);
        assert_eq!(b - a, 30.0, "locating an offscreen peak pans the current viewport without zooming");
        state.select_metric(3);
        assert_eq!(state.plot_view, Some((0.0, 30.0)), "average selection leaves the current viewport unchanged");
        assert_eq!(state.plot_marker_t, None);
        state.select_metric(4);
        assert_eq!(state.plot_marker_t, Some(100.0));
        assert_eq!(state.plot_range(), (70.0, 100.0));
        state.select_metric(5);
        assert_eq!(state.selected_metric, 5);
        assert_eq!(state.plot_marker_t, Some(100.0));
        assert!(state.plot_selection().contains("累计容量"));
        assert!(state.plot_selection().contains("0.1234 Ah"));

        state.plot_view = Some((0.0, 100.0));
        state.select_metric(0);
        assert_eq!(state.plot_view, Some((0.0, 100.0)), "an on-screen peak does not change the viewport");
        let (label, color) = state.metric_marker_label().unwrap();
        assert_eq!(label, "最高电压 12.04 V · 00:05");
        assert_eq!(color, slint::Rgb8Pixel { r: 220, g: 38, b: 38 });
    }

    #[test]
    fn repeated_metric_click_refreshes_peak_and_clear_preserves_view() {
        let mut state = LinkState::new();
        state.session.rec.points = vec![point(0.0), point(100.0)];
        state.session.rec.max_voltage = Some((12.04, 5.0));
        state.plot_view = Some((0.0, 30.0));
        state.select_metric(0);
        assert_eq!(state.plot_marker_t, Some(5.0));

        // A new record high arrives; another card click refreshes the marker.
        state.session.rec.max_voltage = Some((12.91, 20.0));
        state.select_metric(0);
        assert_eq!(state.plot_marker_t, Some(20.0));
        assert_eq!(state.plot_view, Some((0.0, 30.0)));
        assert!(state.metric_marker_label().unwrap().0.contains("12.91 V"));

        state.clear_metric_marker();
        assert_eq!(state.selected_metric, -1);
        assert_eq!(state.plot_marker_t, None);
        assert_eq!(state.plot_view, Some((0.0, 30.0)), "leaving peak-display mode keeps the current plot range");
    }

    #[test]
    fn plot_zoom_clamps_to_record_and_new_record_clears_selection() {
        let mut state = LinkState::new();
        state.session.rec.points = vec![point(0.0), point(100.0)];
        state.plot_scroll(0.5, 1.0);
        let (a, b) = state.plot_range();
        assert!(a >= 0.0 && b <= 100.0 && b - a < 100.0);
        state.plot_view = Some((-10.0, 10.0));
        state.clamp_plot_view();
        assert_eq!(state.plot_view, Some((0.0, 20.0)));
        state.plot_marker_t = Some(10.0);
        state.selected_metric = 1;
        state.reset_plot();
        assert_eq!(state.selected_metric, -1);
        assert!(state.plot_view.is_none() && state.plot_marker_t.is_none());
    }

    #[test]
    fn measurement_dialog_blocks_underlying_plot_zoom_and_pointer_actions() {
        let mut state = LinkState::new();
        state.session.rec.points = vec![point(0.0), point(100.0)];
        let original = state.plot_range();
        state.measurement_dialog_open = true;
        state.plot_scroll(0.5, 1.0);
        state.plot_pointer(0, 0.5);
        state.reset_plot();
        assert_eq!(state.plot_view, None);
        assert_eq!(state.plot_range(), original);
        assert_eq!(state.plot_drag, None);
    }

    #[test]
    fn decoy_protocol_switch_failure_keeps_old_protocol_and_running_state() {
        let mut state = LinkState::new();
        state.session.dec.proto = 5;
        let _ = state.session.dec.dec_frame(true);
        assert!(state.session.dec.running);
        state.switch_decoy_protocol(6);
        assert_eq!(state.session.dec.proto, 5, "a stop that was not sent must not switch protocol");
        assert!(state.session.dec.running, "failed stop must leave decoy running state unchanged");
        assert!(state.session.dec.note.contains("失败"));

        let mut idle = LinkState::new();
        idle.session.dec.proto = 5;
        idle.switch_decoy_protocol(6);
        assert_eq!(idle.session.dec.proto, 6);
        assert!(!idle.session.dec.running);
    }

    #[test]
    fn starting_detection_preempts_decoy_and_clears_its_tiers() {
        let mut state = LinkState::new();
        state.session.dec.proto = 5;
        let _ = state.session.dec.dec_frame(true);
        state.session.dec.tiers = rkx3_core::tier::builtin_tiers(5);
        assert!(!state.session.dec.tiers.is_empty());
        state.selected_decoy_tier = 0;
        assert!(state.session.dec.running);

        assert!(state.stop_decoy_for_detection());
        assert!(!state.session.dec.running, "detection entry stops decoy immediately");
        assert!(state.session.dec.tiers.is_empty(), "old decoy tiers are invalidated");
        assert_eq!(state.selected_decoy_tier, -1);
        assert!(state.sync_decoy);
        assert_eq!(state.session.take_outbox(), vec![rkx3_core::frames::dec(false, 5)]);
    }

    #[test]
    fn first_decoy_page_has_a_valid_protocol_selection() {
        let state = LinkState::new();
        assert_eq!(state.session.dec.proto, 1, "first option PD2.0-3.0 must not be blank");
        assert!(!rkx3_core::DEC_NAMES[state.session.dec.proto as usize].is_empty());
    }

    #[test]
    fn top_cards_use_live_statistics_until_recording_begins() {
        let mut state = LinkState::new();
        assert!(std::ptr::eq(state.summary_recorder(), &state.session.live));
        state.session.rec.start(100);
        assert!(std::ptr::eq(state.summary_recorder(), &state.session.rec));
        state.session.rec.stop();
        state.session.rec.points.push(point(0.0));
        assert!(std::ptr::eq(state.summary_recorder(), &state.session.rec),
            "stopped record stays visible instead of being replaced by live stats");
        state.session.rec.points.clear();
        assert!(std::ptr::eq(state.summary_recorder(), &state.session.live),
            "empty record falls back to always-on live measurements");
    }

    #[test]
    fn device_model_uses_temperature_sentinel_for_pro_and_non_pro() {
        assert_eq!(device_model_from_temperature(Some(29.0)), "RYKEN-X3 Pro");
        assert_eq!(device_model_from_temperature(Some(10000.0)), "RKX3（非 Pro）");
        assert_eq!(device_model_from_temperature(None), "—（等待测量帧）");
        let mut sample = point(1.0);
        sample.temp = 10000.0;
        assert!(point_temp(&sample).is_nan(), "non-Pro 10000 is a no-sensor sentinel");
        sample.temp = 29.0;
        assert_eq!(point_temp(&sample), 29.0);
        let mut state = LinkState::new();
        state.session.last = Some(rkx3_core::meas::Meas {
            vbus: 5.0, ibus: 1.0, power: 5.0, dp: 0.0, dm: 0.0, cc1: 0.0, cc2: 0.0,
            temp: 10000.0, battery: 0.0, proto: 0, pd_count: 0, rdo_idx: 0, rdo_type: 0,
            rdo_len: 0, pd_max: 0, ufcs_v: 0, ufcs_a: 0, frame_len: 0, seq: None, crc_ok: true,
        });
        assert_eq!(state.device_model(), "RKX3（非 Pro）");
    }

    #[test]
    fn data_line_modal_uses_x86_cc_thresholds_and_orientation() {
        assert_eq!(cc_judge(1.629, 0.0), "Source · 3 A 档　·　CC1 有效（正向插入）");
        assert!(cc_judge(0.0, 0.30).contains("Sink · 1.5 A 档"));
        assert!(cc_judge(0.0, 0.30).contains("CC2 有效（反向插入）"));
        assert!(cc_judge(0.0, 0.0).contains("CC 未连接"));
    }

    #[test]
    fn data_line_mini_tracks_pointer_and_selects_nearest_recorded_point() {
        let mut state = LinkState::new();
        let mut first = point(0.0);
        first.dp = 0.41; first.dm = 0.12; first.cc1 = 1.63; first.cc2 = 0.0;
        state.session.rec.points = vec![first, point(1.0)];
        state.data_line_width_px = 400;
        let (left, right) = plot::data_line_x_bounds(400, state.plot_options.scale);
        let (tmin, tmax) = state.plot_range();
        let ratio_for = |time: f64| {
            (left as f64 + (time - tmin) / (tmax - tmin) * (right - left) as f64) as f32 / 400.0
        };
        state.data_line_pointer(1, ratio_for(0.1));
        assert_eq!(state.data_line_hover_t, Some(0.0), "moving over the mini chart snaps to the nearest sample");
        assert_eq!(state.plot_hover_t, state.data_line_hover_t, "the main plot follows the mini chart cursor");
        let text = state.data_line_hover_text();
        assert!(text.starts_with("00:00"));
        assert!(text.contains("D+ 0.41V") && text.contains("D− 0.12V"));
        assert!(text.contains("CC1 1.63V") && text.contains("CC2 0.00V"));
        let image = state.data_line_chart_image(400, 80);
        assert_eq!((image.size().width, image.size().height), (400, 80));
        state.data_line_pointer(2, ratio_for(0.9));
        assert_eq!(state.data_line_hover_t, Some(1.0), "clicking the mini chart selects the nearest recorded point");
        assert_eq!(state.plot_hover_t, Some(1.0), "the main plot follows a mini chart point selection");
        let main_width = state.plot_width_px.max(128);
        let (main_left, main_right) = plot::plot_x_bounds_for(main_width, state.plot_options.scale, &state.plot_options.visible);
        let (main_tmin, main_tmax) = state.plot_range();
        let main_ratio_for = |time: f64| {
            (main_left as f64 + (time - main_tmin) / (main_tmax - main_tmin) * (main_right - main_left) as f64) as f32 / main_width as f32
        };
        state.plot_pointer(1, main_ratio_for(0.1));
        assert_eq!(state.plot_hover_t, Some(0.0), "moving over the main chart snaps to its nearest sample");
        assert_eq!(state.data_line_hover_t, state.plot_hover_t, "the mini chart follows the main chart cursor");
        state.plot_pointer(3, 0.0);
        assert_eq!(state.plot_hover_t, None);
        assert_eq!(state.data_line_hover_t, None, "leaving either plot clears both linked cursors");
        assert_eq!(state.data_line_hover_text(), "", "leaving both plots clears the cursor/tooltip");
    }

    #[test]
    fn curve_import_success_is_staged_for_an_independent_window_without_touching_main_curve() {
        let mut state = LinkState::new();
        state.session.rec.points = vec![point(4.0)];
        let (tx, rx) = mpsc::channel();
        tx.send(RpdResult::ImportCurve(Ok(vec![point(1.0), point(2.0)]))).unwrap();
        state.rpd_rx = rx;
        state.rpd_busy = true;
        state.curve_import_busy = true;
        state.poll_rpd_results();
        assert_eq!(state.session.rec.points, vec![point(4.0)], "imported curve must not replace main record");
        assert_eq!(state.pending_imported_curve.as_ref().map(Vec::len), Some(2));
        assert!(state.curve_import_note.contains("独立曲线窗口"));
        assert!(!state.rpd_busy && !state.curve_import_busy);

        let (first, last) = (point(0.0), point(60.0));
        let summary = imported_curve_summary(&[first, last], "demo.rdb");
        assert!(summary.contains("demo.rdb") && summary.contains("2 点") && summary.contains("01:00"));
        let image = imported_curve_image(&[first, last], &plot::PlotOptions::default(), 320, 200);
        assert_eq!((image.size().width, image.size().height), (320, 200));
    }

    #[test]
    fn imported_curve_pointer_maps_to_time_and_lists_all_selected_point_values() {
        let mut first = point(0.0);
        first.v = 5.0; first.i = 1.25; first.p = 6.25; first.ah = 0.125; first.wh = 0.75;
        first.temp = 28.0; first.dp = 0.4; first.dm = 0.1; first.cc1 = 1.63; first.cc2 = 0.0;
        let mut last = first;
        last.t = 10.0;
        let points = [first, last];
        let options = plot::PlotOptions::default();
        let t = imported_curve_time_at(&points, &options, 1120, 0.5).unwrap();
        assert!(t > 0.0 && t < 10.0, "middle of chart maps into the imported time range");
        assert!(imported_curve_time_at(&points, &options, 1120, 0.0).is_none(),
            "left margin is outside plot and selects no point");
        let detail = imported_curve_detail(&points, t);
        for expected in ["电压 5.000 V", "电流 1.250 A", "功率 6.25 W", "容量 0.1250 Ah",
            "能量 0.7500 Wh", "温度 28.0 ℃", "D+ 0.40 V", "CC1 1.63 V"] {
            assert!(detail.contains(expected), "missing {expected} in {detail}");
        }
    }

    #[test]
    fn message_detail_rows_pair_short_fields_and_span_long_values() {
        let item = MessageItem {
            number: "21".into(), elapsed: "00:10.081".into(), protocol: "PD".into(),
            name: "EPR_Request".into(), short_name: "EPR_Request".into(), sop: "SOP".into(),
            tint: message_tint("EPR_Request"),
            message_id: "5".into(), direction: "Sink".into(), direction_label: "Sink".into(),
            revision: "PD 3.x".into(), extended: "否".into(), voltage: "5.066V".into(),
            current: "0.000A".into(), detail: "P1 5.00V · P2 9.00V".into(),
            crc: "CRC16 OK".into(), bytes: "".into(),
        };
        let mut state = LinkState::new();
        state.messages.push_back(item);
        state.selected_message_number = "21".into();
        let rows = state.selected_message_rows();
        assert_eq!(rows[0].left_label.as_str(), "编号");
        assert_eq!(rows[0].right_label.as_str(), "耗时");
        assert_eq!(rows[0].section.as_str(), "基础信息");
        let sections: Vec<&str> = rows.iter().filter(|row| !row.section.is_empty())
            .map(|row| row.section.as_str()).collect();
        assert_eq!(sections, vec!["基础信息", "电气参数", "PDO 档位"]);
        let pdo = rows.iter().find(|row| row.left_label.as_str() == "P1").unwrap();
        assert_eq!(pdo.section.as_str(), "PDO 档位", "broadcast PDO rows get their own visible section");
        assert!(!rows[0].wide, "two short values share one horizontal row");
        assert!(rows.iter().any(|row| !row.wide && row.left_label.as_str() == "P1" && row.right_label.as_str() == "P2"));

        let mut wide = state.messages.front().unwrap().clone();
        wide.detail = "这是一段很长的解析摘要，应该独占整行而不是挤进半列".into();
        wide.bytes = "55 22 20 40 9E 2D 0E 3F 76 26 26 0A 63".into();
        state.messages.clear();
        state.messages.push_back(wide);
        let rows = state.selected_message_rows();
        let summary = rows.iter().find(|row| row.left_label.as_str() == "解析摘要").unwrap();
        assert!(summary.wide, "long summary spans the full detail width");
        assert_eq!(summary.section.as_str(), "解析内容");
        let raw = rows.iter().find(|row| row.left_label.as_str() == "整帧").unwrap();
        assert!(raw.wide, "raw frame spans the full detail width");
        assert!(rows.iter().all(|row| row.wide || !row.right_label.is_empty()));
    }

    #[test]
    fn message_detail_rows_show_rdo_badge_with_clean_labels() {
        let mut state = LinkState::new();
        state.messages.push_back(MessageItem {
            number: "1".into(), elapsed: "00:00.010".into(), protocol: "PD".into(),
            name: "Request".into(), short_name: "Request".into(), sop: "SOP".into(),
            tint: message_tint("Request"),
            message_id: "0".into(), direction: "Sink".into(), direction_label: "SNK→SRC".into(),
            revision: "PD 3.x".into(), extended: "否".into(), voltage: "5.000V".into(),
            current: "0.500A".into(), detail: "Request · [CRC16 OK] E0 02 10 00 B0 04 10".into(),
            crc: "CRC16 OK".into(), bytes: "E0 02 10 00 B0 04 10".into(),
        });
        state.selected_message_number = "1".into();
        let rows = state.selected_message_rows();
        let badge = rows.iter().find(|row| row.badge.as_str() == "SPR RDO").expect("RDO badge visible");
        assert_eq!(badge.section.as_str(), "对象摘要");
        assert!(badge.badge_detail.contains("PDo1"));
        assert!(badge.badge_detail.contains("3.00 A"));
        let current = rows.iter().find(|row| row.left_label.as_str() == "Operating Current").expect("clean RDO label");
        assert!(current.label_width > 80, "long labels get enough width: {}", current.label_width);
        assert!(!rows.iter().any(|row| row.left_label.starts_with("RDO ") && row.left_label.as_str() != "RDO 类型"), "prefix duplication removed");
        assert_ne!(message_tint("Request"), message_tint("Accept"));
        assert_ne!(message_tint("Accept"), message_tint("PS_RDY"));
    }

    #[test]
    fn ufcs_capture_csv_export_contains_decoded_summary_and_full_frame() {
        let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target")
            .join(format!("ufcs-csv-export-test-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rows = vec![CaptureCsvRow {
            number: "1".into(), protocol: "UFCS".into(), sop: "—".into(), name: "Output_Capabilities".into(),
            message_id: "1".into(), direction: "—".into(), elapsed: "00:00.100".into(),
            voltage: "5.000V".into(), current: "1.000A".into(), crc: "CRC8 OK".into(),
            detail: "Output_Capabilities · 3 档, \"quoted\"".into(), bytes: "55 0A 30 58".into(),
        }];
        let target = dir.join("ufcs抓包.csv");
        let path = write_capture_messages_csv(&target, &rows).unwrap();
        assert_eq!(path, target);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with('\u{FEFF}'));
        assert!(text.contains("序号,协议,SOP,报文,消息ID,方向,耗时,VBUS(V),IBUS(A),CRC,解析,整帧"));
        assert!(text.contains("1,UFCS,—,Output_Capabilities,1,—,00:00.100,5.000V,1.000A,CRC8 OK,\"Output_Capabilities · 3 档, \"\"quoted\"\"\",55 0A 30 58"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pd_message_export_uses_chosen_save_as_paths() {
        let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target")
            .join(format!("pd-save-dialog-test-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let records = vec![rkx3_core::protocol_record::Record {
            time_ms: 1, voltage: 5.0, current: 1.0,
            protocol_data: vec![0xE1, 0x01, 0x02, 0x03, 0x04],
        }];
        let rpd = dir.join("我选的抓包.rpd");
        assert_eq!(write_rpd_to(&rpd, &records).unwrap(), rpd);
        assert!(std::fs::metadata(&rpd).unwrap().len() > 0);
        let csv = dir.join("我选的抓包.csv");
        assert_eq!(write_pd_csv_to(&csv, &records).unwrap(), csv);
        assert!(std::fs::metadata(&csv).unwrap().len() > 0);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "exact paths, no temp remnants");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn completing_detection_automatically_queries_pd_tiers_once_for_export() {
        let mut state = LinkState::new();
        state.session.phase = Phase::Streaming;
        state.session.det.running = false;
        state.session.det.done = true;
        state.session.det.pd_len = Some(rkx3_app::detect::PdLen { fixlen: 1, ..Default::default() });
        state.session.det.tiles.insert("pd".into(), rkx3_app::detect::Tile {
            name: "PD 3.0".into(), val: "PD 20W".into(), rows: Vec::new(),
        });
        state.pump(100);
        assert!(state.det_pd_auto_query_started, "PD tiers queried after detection finishes");
        assert!(state.det_detail_query_pending);
        assert!(state.det_detail_gate_owned);
        assert_eq!(state.det_detail_query_tries, 1);
        state.pump(140);
        assert_eq!(state.det_detail_query_tries, 1, "no duplicate automatic query per detection run");
    }

    #[test]
    fn pd_detail_query_accepts_reply_and_releases_owned_gate() {
        let mut state = LinkState::new();
        let (tx, rx) = mpsc::channel();
        state.rx = Some(rx);
        state.session.det.pd_len = Some(rkx3_app::detect::PdLen { fixlen: 1, ..Default::default() });
        state.begin_pd_detail_query();
        assert!(state.det_detail_query_pending);
        assert!(state.det_detail_gate_owned);
        assert_eq!(state.det_detail_query_tries, 1);

        let data = vec![5, 0xB8, 0x0B];
        let mut report = vec![0];
        report.extend(up_frame(0x12, &data));
        tx.send(rkx3_hid::TimestampedReport {
            received_at: state.started + Duration::from_millis(10), data: report,
        }).unwrap();
        state.pump(10);
        assert!(!state.det_detail_query_pending);
        assert!(!state.det_detail_gate_owned);
        assert_eq!(state.session.det.pd_rows, vec![("Fix1".into(), "5V · 3A".into())]);
        assert_eq!(state.session.outbox, vec![rkx3_core::frames::gate_off_for(0)]);
    }

    #[test]
    fn pd_detail_gate_is_shared_or_released_only_when_owned() {
        let mut shared = LinkState::new();
        shared.capture_on = true;
        shared.capture_mode = 0;
        shared.begin_pd_detail_query();
        assert!(!shared.det_detail_gate_owned, "active PD capture owns the listener");

        let mut detected = LinkState::new();
        detected.session.det.running = true;
        detected.det_detail_gate_owned = true;
        detected.release_pd_detail_gate();
        assert!(detected.session.outbox.is_empty(), "must not close gate used by detection");
        assert!(!detected.det_detail_gate_owned);

        let mut owned = LinkState::new();
        owned.det_detail_gate_owned = true;
        owned.release_pd_detail_gate();
        assert_eq!(owned.session.outbox, vec![rkx3_core::frames::gate_off_for(0)]);
    }

    #[test]
    fn detection_png_export_writes_unique_valid_files_without_hardlinks() {
        let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let build_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../build");
        let dir = build_dir.join(format!("detection-png-test-{}-{unique}", std::process::id()));
        let tiles = vec![
            DetectionImageTile { name: "PD 3.0".into(), rgb: (34, 197, 94), detected: true,
                lines: vec![DetectionImageLine { header: false, text: "Fix1 5V · 3A".into() }] },
            DetectionImageTile { name: "QC2.0".into(), rgb: (245, 158, 11), detected: false, lines: Vec::new() },
        ];
        let settings = DetectionImageSettings {
            mode: 3, emarker: 1, power_bank: true, auto_pe: true,
            emarker_text: "zimi 50V 5A (IN)".into(), device_model: "RYKEN-X3 Pro".into(),
        };
        let first = write_detection_png(&dir, &tiles, settings.clone())
            .unwrap_or_else(|e| panic!("first export to {}: {e}", dir.display()));
        let second = write_detection_png(&dir, &tiles, settings)
            .unwrap_or_else(|e| panic!("second export to {}: {e}", dir.display()));
        assert_ne!(first, second, "exports must never overwrite an earlier image");
        for path in [&first, &second] {
            assert_eq!(path.extension().and_then(|e| e.to_str()), Some("png"));
            let bytes = std::fs::read(path).unwrap();
            assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
            let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
            let reader = decoder.read_info().unwrap();
            assert_eq!(reader.info().width, 2520);
            assert!(reader.info().height > 300);
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "no temporary or link artifacts remain");
        if std::env::var_os("RYKEN_KEEP_TEST_PNG").is_some() {
            println!("kept detection PNG: {}", first.display());
        } else {
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }


    #[test]
    fn x86_curve_follows_last_sixty_seconds_until_reset_or_full_zoom() {
        let mut state = LinkState::new();
        state.session.rec.points = vec![point(0.0), point(100.0)];
        assert_eq!(state.plot_range(), (40.0, 100.0));
        state.session.rec.points.push(point(200.0));
        assert_eq!(state.plot_range(), (140.0, 200.0));
        state.reset_plot();
        assert!(state.plot_follow_all);
        assert_eq!(state.plot_range(), (0.0, 200.0));
        state.plot_scroll(0.5, 1.0);
        assert!(!state.plot_follow_all);
        let (a, b) = state.plot_range();
        assert!(b - a < 200.0 && b - a >= 1.0);
        state.plot_view = Some((0.0, 200.0));
        state.clamp_plot_view();
        assert!(state.plot_view.is_none() && state.plot_follow_all);
    }

    #[test]
    fn x86_overview_edges_and_box_drag_update_the_visible_window() {
        let mut state = LinkState::new();
        state.session.rec.points = (0..=100).map(|i| point(i as f64)).collect();
        state.overview_width_px = 1000;
        let expect_view = |state: &LinkState, a: f64, b: f64| {
            let (va, vb) = state.plot_view.expect("free view expected");
            assert!((va - a).abs() < 1e-3 && (vb - b).abs() < 1e-3, "view=({va}, {vb}) expected ({a}, {b})");
        };
        // Default recent-60s window is 40..100 → left handle at x=0.4.
        state.overview_pointer(0, 0.4);
        state.overview_pointer(1, 0.3);
        expect_view(&state, 30.0, 100.0);
        state.overview_pointer(2, 0.3);
        // Drag the box body left by 10s.
        state.overview_pointer(0, 0.65);
        state.overview_pointer(1, 0.55);
        expect_view(&state, 20.0, 90.0);
        state.overview_pointer(2, 0.55);
        // Click blank to the left: center at 5s, keep 70s span, sliding right to 0..70.
        state.overview_pointer(0, 0.05);
        expect_view(&state, 0.0, 70.0);
        // Expand the right edge all the way; releasing snaps back to follow-all.
        state.plot_view = Some((0.0, 80.0));
        state.plot_follow_all = false;
        state.overview_pointer(0, 0.8);
        state.overview_pointer(1, 1.0);
        expect_view(&state, 0.0, 100.0);
        state.overview_pointer(2, 1.0);
        assert!(state.plot_view.is_none() && state.plot_follow_all);
        assert!(state.overview_drag.is_none());
    }

    #[test]
    fn tooltip_uses_x86_time_and_only_visible_series() {
        let mut state = LinkState::new();
        state.session.rec.points = vec![point(0.0), point(5.0)];
        state.plot_hover_t = Some(5.0);
        let text = state.plot_tooltip();
        assert!(text.starts_with("00:05\n"), "x86 fmtT has zero-padded seconds: {text}");
        assert!(text.contains("电压 5.00 V"));
        assert!(text.contains("电流 1.00 A"));
        assert!(text.contains("功率 5.00 W"));
        assert!(!text.contains("容量") && !text.contains("能量") && !text.contains("温度"));
        state.plot_options.visible[4] = true;
        state.plot_options.visible[3] = true;
        let text = state.plot_tooltip();
        assert!(text.contains("容量 0.10 Ah"));
        assert!(text.contains("能量 0.50 Wh"));
        assert!(!text.contains("温度"));
    }

    #[test]
    fn pd_detection_detail_rows_follow_x86_groups_and_power_summary() {
        let mut det = rkx3_app::detect::Detect::new();
        det.begin(1, 0, false, true);
        let mut summary = vec![0u8; 17];
        summary[4] = 60; summary[5] = 30; summary[6] = 45;
        summary[11] = 1; summary[12] = 1; summary[13] = 1;
        det.on_frame(0x0E, &summary);
        det.on_frame(0x12, &[
            5, 0xB8, 0x0B, // Fix1 5V 3A
            0x2C, 0x01, 0xF4, 0x01, // SPRAVS 3A / 5A
            33, 0xF8, 0x2A, 0xB8, 0x0B, // PPS1 3.3-11V 3A
        ]);
        let rows = detection_detail_rows(&det, "pd");
        let labels: Vec<&str> = rows.iter().map(|row| row.label.as_ref()).collect();
        assert_eq!(labels[0], "功率档位");
        assert_eq!(rows[0].value, "PD 60W · PPS 30W · SPRAVS 45W");
        assert_eq!(labels[1], "固定档 Fix（≤20V）");
        assert_eq!(labels[2], "Fix1");
        assert_eq!(labels[3], "SPR AVS（PD3.2 可调）");
        assert_eq!(labels[4], "SPRAVS（PD3.2）");
        assert_eq!(rows[4].value, "9V–15V 3.00A · 15V–20V 5.00A");
        assert_eq!(labels[5], "可调 PPS");
        assert_eq!(labels[6], "PPS1");
        assert!(rows[1].value.is_empty() && rows[3].value.is_empty() && rows[5].value.is_empty());
    }

    #[test]
    fn detection_export_tiles_carry_x86_detail_lines_for_waterfall() {
        let mut state = LinkState::new();
        state.session.det.begin(1, 0, false, true);
        let mut summary = vec![0u8; 17];
        summary[4] = 60;
        summary[11] = 1;
        summary[12] = 1;
        state.session.det.on_frame(0x0E, &summary);
        state.session.det.on_frame(0x12, &[
            5, 0xB8, 0x0B, // Fix1 5V 3A
            33, 0xF8, 0x2A, 0xB8, 0x0B, // PPS1 3.3-11V 3A
        ]);
        let tiles = detection_image_tiles(&state);
        let pd = tiles.iter().find(|tile| tile.name == "PD 3.0").unwrap();
        assert!(pd.detected);
        let texts: Vec<&str> = pd.lines.iter().map(|line| line.text.as_str()).collect();
        assert!(texts.contains(&"固定档 Fix（≤20V）"));
        assert!(texts.contains(&"Fix1 5V · 3A"));
        assert!(texts.contains(&"可调 PPS"));
        assert!(texts.contains(&"PPS1 3.3V–11V · 3A"));
        assert!(pd.lines.iter().any(|line| line.header && line.text == "可调 PPS"));
        let qc2 = tiles.iter().find(|tile| tile.name == "QC2.0").unwrap();
        assert!(!qc2.detected && qc2.lines.is_empty(), "undetected tile stays as a dim empty title card");
    }

    #[test]
    fn detection_export_headers_include_mode_emarker_and_safety_options() {
        let settings = DetectionImageSettings {
            mode: 3, emarker: 1, power_bank: true, auto_pe: true,
            emarker_text: "zimi 50V 5A (IN)".into(), device_model: "RYKEN-X3 Pro".into(),
        };
        let (mode_line, option_line) = detection_image_headers(&settings, "2026-12-17 08:45");
        assert_eq!(mode_line, "2026-12-17 08:45 · PD 模式：PD3.1");
        assert_eq!(option_line, "设备：RYKEN-X3 Pro · eMarker：zimi 50V 5A (IN) · 充电宝：开 · 自动 PE：开");
        let defaults = DetectionImageSettings {
            mode: 1, emarker: 0, power_bank: false, auto_pe: false,
            emarker_text: "NO eMarker".into(), device_model: "RKX3（非 Pro）".into(),
        };
        let defaults = detection_image_headers(&defaults, "2026-12-17 08:45");
        assert_eq!(defaults.0, "2026-12-17 08:45 · PD 模式：自动");
        assert_eq!(defaults.1, "设备：RKX3（非 Pro） · eMarker：NO eMarker · 充电宝：关 · 自动 PE：关");
        let confirmed = DetectionImageSettings {
            mode: 1, emarker: 0, power_bank: false, auto_pe: true,
            emarker_text: "NO eMarker（已确认）".into(), device_model: "—（等待测量帧）".into(),
        };
        assert_eq!(detection_image_headers(&confirmed, "t").1,
            "设备：未识别 · eMarker：NO eMarker（已确认） · 充电宝：关 · 自动 PE：开");
    }

    #[test]
    fn emarker_confirmation_requires_manual_text_or_explicit_no_emarker_choice() {
        assert!(resolve_emarker_confirmation("", false).is_err());
        assert!(resolve_emarker_confirmation("   ", false).is_err());
        assert_eq!(resolve_emarker_confirmation("", true).unwrap(), "NO eMarker（已确认）");
        assert_eq!(resolve_emarker_confirmation("  6A C-to-C eMarker 线  ", false).unwrap(),
            "6A C-to-C eMarker 线（手动填写）");
        assert!(resolve_emarker_confirmation("6A eMarker", true).is_err(),
            "manual text and no-eMarker confirmation are mutually exclusive");
        let too_long = "线".repeat(EMARKER_MANUAL_MAX_CHARS + 1);
        assert!(resolve_emarker_confirmation(&too_long, false).is_err());
        assert_eq!(normalize_emarker_input("a\nb\tc"), "abc");
        // 只测不导出时不打扰；导出时只有 NO eMarker 且没有确认文本才弹确认。
        let unconfirmed = DetectionImageSettings {
            mode: 1, emarker: 0, power_bank: false, auto_pe: true,
            emarker_text: String::new(), device_model: "RYKEN-X3 Pro".into(),
        };
        assert!(detection_needs_emarker_confirmation(&unconfirmed));
        assert!(!detection_needs_emarker_confirmation(&DetectionImageSettings {
            emarker_text: "NO eMarker（已确认）".into(), ..unconfirmed.clone() }));
        assert!(!detection_needs_emarker_confirmation(&DetectionImageSettings {
            emarker: 1, emarker_text: "zimi 50V 5A (IN)".into(), ..unconfirmed }));
    }

    #[test]
    fn detection_snapshot_keeps_start_settings_after_ui_changes() {
        let mut state = LinkState::new();
        state.det_mode = 3;
        state.det_emarker = false;
        state.det_emarker_index = 0;
        state.det_power_bank = true;
        state.det_auto_pe = false;
        let snapshot = state.detection_image_settings("NO eMarker（已确认）".into());
        // The UI is allowed to change after the test, but the exported report must stay on the run snapshot.
        state.det_mode = 1;
        state.det_emarker = true;
        state.det_emarker_index = 4;
        state.det_power_bank = false;
        state.det_auto_pe = true;
        let (mode_line, option_line) = detection_image_headers(&snapshot, "2026-12-21 21:00");
        assert_eq!(mode_line, "2026-12-21 21:00 · PD 模式：PD3.1");
        assert_eq!(option_line, "设备：未识别 · eMarker：NO eMarker（已确认） · 充电宝：开 · 自动 PE：关");
    }

    #[test]
    fn dynamic_emarker_options_keep_device_index_and_export_name() {
        let mut state = LinkState::new();
        state.emarker_entries.insert(1, "Xiaomi 20V 5A".into());
        state.emarker_entries.insert(2, "Xiaomi 50V 5A".into());
        state.emarker_entries.insert(3, "Undefined 50V 5A".into());
        let options = state.emarker_options();
        assert_eq!(options, vec![
            (0, "NO eMarker".into()), (1, "zimi 50V 5A (IN)".into()),
            (2, "Xiaomi 20V 5A".into()), (3, "Xiaomi 50V 5A".into()),
            (4, "Undefined 50V 5A".into()),
        ]);
        assert_eq!(state.emarker_label(1), "zimi 50V 5A (IN)",
            "HID index 1 must not overwrite the fixed built-in DET option");
        assert_eq!(state.emarker_label(2), "Xiaomi 20V 5A");
        assert_eq!(state.emarker_label(3), "Xiaomi 50V 5A");
        assert_eq!(state.emarker_label(4), "Undefined 50V 5A");
        state.det_emarker_index = 4;
        let frame = rkx3_core::frames::det(1, state.det_emarker_index, false, true);
        assert_eq!(rkx3_core::frame::split(&frame).unwrap().data, &[1, 4, 0, 1],
            "HID index 3 must transmit DET index 4 for Undefined 50V 5A");
        let snapshot = state.detection_image_settings(state.emarker_label(4));
        assert_eq!(snapshot.emarker, 4, "the DET eMarker index is preserved in the run snapshot");
        assert_eq!(snapshot.emarker_text, "Undefined 50V 5A");
    }

    #[test]
    fn missing_dynamic_emarker_selection_is_cleared_not_remapped_to_zimi() {
        let mut state = LinkState::new();
        state.det_emarker_index = 4;
        state.det_emarker = true;
        state.emarker_entries.insert(1, "Xiaomi 20V 5A".into());
        state.emarker_entries.insert(2, "Xiaomi 50V 5A".into());
        // "Undefined 50V 5A" (HID index 3 -> DET index 4) disappeared.
        assert!(state.drop_missing_emarker_selection());
        assert_eq!(state.det_emarker_index, 0, "a removed item must become NO eMarker, never zimi");
        assert!(!state.det_emarker);
        assert_eq!(state.emarker_label(state.det_emarker_index), "");

        let mut still_valid = LinkState::new();
        still_valid.det_emarker_index = 4;
        still_valid.det_emarker = true;
        still_valid.emarker_entries.insert(3, "Undefined 50V 5A".into());
        assert!(!still_valid.drop_missing_emarker_selection());
        assert_eq!(still_valid.det_emarker_index, 4);
    }

    #[test]
    fn decoy_preflight_writes_det_emarker_then_stops_probe_detection() {
        let mut state = LinkState::new();
        state.session.phase = Phase::Streaming;
        state.det_mode = 2;
        state.det_emarker_index = 4;
        state.det_emarker = true;
        state.det_power_bank = true;
        state.det_auto_pe = false;
        state.emarker_entries.insert(3, "Undefined 50V 5A".into());

        assert!(state.queue_decoy_emarker_preflight());
        let sent = state.session.take_outbox();
        assert_eq!(sent, vec![
            rkx3_core::frames::det(2, 4, true, false),
            rkx3_core::frames::em_stop(),
        ]);
        assert_eq!(rkx3_core::frame::split(&sent[0]).unwrap().data, &[2, 4, 1, 0]);
        assert_eq!(rkx3_core::frame::split(&sent[1]).unwrap().data, &[0]);
    }

    #[test]
    fn decoy_preflight_does_not_steal_detection_or_capture_state() {
        let mut state = LinkState::new();
        state.session.phase = Phase::Streaming;
        state.session.det.running = true;
        assert!(!state.queue_decoy_emarker_preflight(), "running detection must own the 0x10 command");
        assert!(state.session.take_outbox().is_empty());

        let mut capture = LinkState::new();
        capture.session.phase = Phase::Streaming;
        capture.capture_on = true;
        assert!(!capture.queue_decoy_emarker_preflight());
        assert!(capture.session.take_outbox().is_empty());
    }

    #[test]
    fn partial_emarker_inventory_extends_query_and_reports_incomplete() {
        let mut state = LinkState::new();
        state.session.phase = Phase::Streaming;
        state.emarker_query_started = true;
        state.emarker_query_done = false;
        state.emarker_query_total = 3;
        state.emarker_entries.insert(1, "Xiaomi 20V 5A".into());
        state.emarker_entries.insert(2, "Xiaomi 50V 5A".into());
        state.emarker_query_deadline_ms = 1200;
        state.det_emarker_index = 4; // requires HID index 3, which is missing
        state.det_emarker = true;

        state.tick_emarker_query(1200);
        assert!(!state.emarker_query_done, "2 of 3 must not be accepted as a complete query");
        assert!(state.emarker_query_extended);
        assert_eq!(state.emarker_query_deadline_ms, 2000);
        assert_eq!(state.emarker_query_retry_at_ms, Some(1200));

        state.tick_emarker_query(1240); // sends the extra 0F 01
        assert_eq!(state.emarker_query_retry_at_ms, None);
        assert!(!state.emarker_query_done);

        state.tick_emarker_query(2000);
        assert!(state.emarker_query_done);
        assert_eq!(state.det_emarker_index, 0, "missing HID 3 selection must not remain active");
        assert!(state.emarker_query_note.contains("2/3"));
        assert!(state.emarker_query_note.contains("未读全"));
    }

    #[test]
    fn detected_vfc_exports_as_dark_blue_tile_not_grey() {
        let mut state = LinkState::new();
        state.session.det.begin(1, 0, false, true);
        state.session.det.on_frame(0x10, &[1]);
        state.session.det.on_frame(0x11, &[0x06, 65, 50, 33]); // VFC: 65W, 5.0A @11V, 3.3A @20V
        let tiles = detection_image_tiles(&state);
        let vfc = tiles.iter().find(|tile| tile.name == "VFC").expect("VFC tile");
        assert!(vfc.detected, "a detected VFC must not be exported as an inactive grey tile");
        assert_eq!(detection_tile_accent(&vfc.name, vfc.rgb), (42, 62, 94));
        assert!(vfc.lines.iter().any(|line| line.text.contains("65W")));
    }

    #[test]
    fn monet_detection_preview_when_requested() {
        if std::env::var_os("RYKEN_MONET_PREVIEW").is_none() { return; }
        let body = |text: &str| DetectionImageLine { header: false, text: text.into() };
        let head = |text: &str| DetectionImageLine { header: true, text: text.into() };
        let mut pd = Vec::new();
        for text in ["PD 100W PPS 105W", "MI 100W", "EPR 140W AVS 140W"] { pd.push(body(text)); }
        pd.push(head("固定档 Fix（≤20V）"));
        for text in ["Fix1 5V · 3A", "Fix2 9V · 3A", "Fix3 15V · 3A", "Fix4 20V · 5A"] { pd.push(body(text)); }
        pd.push(head("可调 PPS"));
        for text in ["PPS1 5V–11V · 5A", "PPS2 4.5V–21V · 5A"] { pd.push(body(text)); }
        pd.push(head("MiPPS（小米私有 PPS）"));
        for text in ["MiPPS1 3.6V–11V · 5A", "MiPPS2 3.6V–16V · 5A", "MiPPS3 3.6V–20V · 5A"] { pd.push(body(text)); }
        pd.push(head("EPR 扩展功率"));
        pd.push(body("EPR1 28V · 5A"));
        pd.push(head("AVS 可调电压"));
        pd.push(body("AVS1 15V–28V · 140W"));
        pd.push(body("MiPPS 总功率 100W"));
        let tile = |name: &str, rgb: (u8, u8, u8), detected: bool, lines: Vec<DetectionImageLine>| DetectionImageTile {
            name: name.into(), rgb, detected, lines,
        };
        let tiles = vec![
            tile("PD 3.1", (34,197,94), true, pd),
            tile("QC2.0", (245,158,11), true, vec![body("12V"), body("最大电压 12V"), body("电压档位 5/9/12V")]),
            tile("QC3.0", (249,115,22), true, vec![body("12V"), body("最大电压 12V")]),
            tile("QC3+", (234,179,8), false, vec![]),
            tile("QC4+", (239,68,68), true, vec![body("已识别")]),
            tile("QC5", (217,119,6), true, vec![body("已识别")]),
            tile("UFCS", (168,85,247), false, vec![]),
            tile("VFC", (99,102,241), true, vec![body("65W"), body("11V 档电流 5.0A"), body("20V 档电流 3.3A")]),
            tile("SCP", (239,68,68), false, vec![]),
            tile("FCP", (236,72,153), false, vec![]),
            tile("AFC", (59,130,246), true, vec![body("12V"), body("档位数 3"), body("电压档位 5/9/12V")]),
            tile("SVOOC", (6,182,212), false, vec![]),
            tile("TFCP", (14,165,233), false, vec![]),
            tile("PE1.1", (139,92,246), false, vec![]),
            tile("PE2.0", (192,38,211), false, vec![]),
            tile("DCP", (100,116,139), true, vec![body("已识别")]),
            tile("Apple 2.4A", (71,85,105), true, vec![body("已识别")]),
        ];
        let settings = DetectionImageSettings {
            mode: 1, emarker: 0, power_bank: false, auto_pe: true,
            emarker_text: "NO eMarker（已确认）".into(), device_model: "RYKEN-X3 Pro".into(),
        };
        let bytes = render_detection_png(&tiles, settings).expect("render monet preview");
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../build/detection-preview-monet.png");
        std::fs::write(&path, bytes).unwrap();
        println!("wrote {}", path.display());
    }
}
