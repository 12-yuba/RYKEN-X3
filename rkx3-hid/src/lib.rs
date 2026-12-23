//! rkx3-hid —— Windows HID 传输层（零第三方依赖，直接绑 Win32 API）
//!
//! ## 为什么必须用重叠 I/O
//!
//! 同步（non-overlapped）句柄上，一个挂起的 `ReadFile` 会把同句柄的 `WriteFile` 堵死。
//! 本设备以 ~250 Hz 持续推流，读操作几乎永远挂着 —— 实测表现就是
//! 「INFO 能发出去、GATE 卡住不返回」。所以：
//!
//! - `CreateFileW` 必须带 `FILE_FLAG_OVERLAPPED`
//! - 每次读写都带 `OVERLAPPED` + 事件对象，用 `WaitForSingleObject` 控超时
//! - 超时后用 `CancelIoEx` 取消，而不是干等
//!
//! ## 为什么不给「一读一写」各开一个句柄
//!
//! Windows 允许同一 HID 多句柄打开，但**输入报告会在句柄之间被瓜分**
//! （项目文档里记过：两实例各抢一半数据包）。所以只能单句柄 + 重叠 I/O。
//!
//! ## 两条从实测得出的硬约束（见 `docs/01-帧格式实测.md`）
//!
//! 1. `WriteFile` 的**首字节是 Report ID**，必须补 `0x00`，即 `[0, ...64B 帧]`；
//!    且写入长度必须**精确等于报告长度**（否则 ERROR_INVALID_PARAMETER 87）。
//! 2. `ReadFile` 返回 **65 字节**（Report ID + 64B 帧），同步头在 `[1]`；
//!    而 hidapi/node-hid 返回 64 字节、同步头在 `[0]`。解析侧必须自适应。
//!
//! ## 不链接 `hid.dll`
//!
//! `HidD_GetAttributes` 能做的事，设备接口路径里已经写好了
//! （`\\?\HID#VID_2E3C&PID_AF03#...`），解析路径即可，少一个 DLL 依赖，
//! GNU 工具链也能链接。

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::io;
use std::ptr;

type HANDLE = *mut c_void;
type BOOL = i32;
type DWORD = u32;
type WCHAR = u16;
type HDEVINFO = *mut c_void;

const INVALID_HANDLE_VALUE: HANDLE = -1isize as HANDLE;
const DIGCF_PRESENT: DWORD = 0x0000_0002;
const DIGCF_DEVICEINTERFACE: DWORD = 0x0000_0010;
const FILE_SHARE_READ: DWORD = 0x0000_0001;
const FILE_SHARE_WRITE: DWORD = 0x0000_0002;
const OPEN_EXISTING: DWORD = 3;
const GENERIC_READ: DWORD = 0x8000_0000;
const GENERIC_WRITE: DWORD = 0x4000_0000;
const FILE_FLAG_OVERLAPPED: DWORD = 0x4000_0000;
const WAIT_OBJECT_0: DWORD = 0;
const WAIT_TIMEOUT: DWORD = 0x0000_0102;
const ERROR_IO_PENDING: i32 = 997;

/// HID 报告长度：1 字节 Report ID + 64 字节负载
pub const REPORT_LEN: usize = 65;

/// `{4D1E55B2-F16F-11CF-88CB-001111000030}` —— HID 设备接口类
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}
const GUID_DEVINTERFACE_HID: Guid = Guid {
    data1: 0x4D1E55B2,
    data2: 0xF16F,
    data3: 0x11CF,
    data4: [0x88, 0xCB, 0x00, 0x11, 0x11, 0x00, 0x00, 0x30],
};

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SpDeviceInterfaceData {
    cb_size: DWORD,
    interface_class_guid: Guid,
    flags: DWORD,
    reserved: usize,
}

/// `OVERLAPPED`（x64 上是 32 字节）
#[repr(C)]
#[derive(Default)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: DWORD,
    offset_high: DWORD,
    h_event: HANDLE,
}

impl Overlapped {
    fn with_event(ev: HANDLE) -> Overlapped {
        Overlapped {
            h_event: ev,
            ..Default::default()
        }
    }
}

#[link(name = "setupapi")]
extern "system" {
    fn SetupDiGetClassDevsW(
        class_guid: *const Guid,
        enumerator: *const WCHAR,
        hwnd_parent: HANDLE,
        flags: DWORD,
    ) -> HDEVINFO;
    fn SetupDiEnumDeviceInterfaces(
        dev_info: HDEVINFO,
        dev_info_data: *mut c_void,
        interface_class_guid: *const Guid,
        member_index: DWORD,
        interface_data: *mut SpDeviceInterfaceData,
    ) -> BOOL;
    fn SetupDiGetDeviceInterfaceDetailW(
        dev_info: HDEVINFO,
        interface_data: *mut SpDeviceInterfaceData,
        detail_data: *mut c_void,
        detail_size: DWORD,
        required_size: *mut DWORD,
        device_info_data: *mut c_void,
    ) -> BOOL;
    fn SetupDiDestroyDeviceInfoList(dev_info: HDEVINFO) -> BOOL;
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateFileW(
        file_name: *const WCHAR,
        desired_access: DWORD,
        share_mode: DWORD,
        security_attributes: *mut c_void,
        creation_disposition: DWORD,
        flags_and_attributes: DWORD,
        template_file: HANDLE,
    ) -> HANDLE;
    fn ReadFile(
        file: HANDLE,
        buffer: *mut c_void,
        bytes_to_read: DWORD,
        bytes_read: *mut DWORD,
        overlapped: *mut Overlapped,
    ) -> BOOL;
    fn WriteFile(
        file: HANDLE,
        buffer: *const c_void,
        bytes_to_write: DWORD,
        bytes_written: *mut DWORD,
        overlapped: *mut Overlapped,
    ) -> BOOL;
    fn GetOverlappedResult(
        file: HANDLE,
        overlapped: *mut Overlapped,
        bytes_transferred: *mut DWORD,
        wait: BOOL,
    ) -> BOOL;
    fn CancelIoEx(file: HANDLE, overlapped: *mut Overlapped) -> BOOL;
    fn CreateEventW(
        attrs: *mut c_void,
        manual_reset: BOOL,
        initial_state: BOOL,
        name: *const WCHAR,
    ) -> HANDLE;
    fn ResetEvent(handle: HANDLE) -> BOOL;
    fn CloseHandle(object: HANDLE) -> BOOL;
    fn WaitForSingleObject(handle: HANDLE, milliseconds: DWORD) -> DWORD;
    fn GetLastError() -> DWORD;
}

fn last_error() -> u32 {
    unsafe { GetLastError() }
}

fn to_wide(s: &str) -> Vec<WCHAR> {
    let mut v: Vec<WCHAR> = s.encode_utf16().collect();
    v.push(0);
    v
}

/// 从设备接口路径里解 `VID_xxxx` / `PID_xxxx`
pub fn parse_vid_pid(path: &str) -> (u16, u16) {
    fn grab(hay: &str, key: &str) -> u16 {
        let up = hay.to_uppercase();
        if let Some(i) = up.find(key) {
            let s = &up[i + key.len()..];
            let hex: String = s.chars().take_while(|c| c.is_ascii_hexdigit()).take(4).collect();
            u16::from_str_radix(&hex, 16).unwrap_or(0)
        } else {
            0
        }
    }
    (grab(path, "VID_"), grab(path, "PID_"))
}

/// 一个 HID 设备
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub path: String,
    pub vid: u16,
    pub pid: u16,
}

impl DeviceInfo {
    /// 是否为 RYKEN 设备（`0x2E3C` / `0xAF03|0xAF01`）
    pub fn is_ryken(&self) -> bool {
        self.vid == 0x2E3C && (self.pid == 0xAF03 || self.pid == 0xAF01)
    }
    /// 是否 IAP 模式（PID 0xAF01）
    pub fn is_iap(&self) -> bool {
        self.pid == 0xAF01
    }
}

/// 枚举当前在线 HID 设备
pub fn enumerate() -> io::Result<Vec<DeviceInfo>> {
    let mut out = Vec::new();
    unsafe {
        let set = SetupDiGetClassDevsW(
            &GUID_DEVINTERFACE_HID,
            ptr::null(),
            ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        );
        if set == INVALID_HANDLE_VALUE {
            return Err(io::Error::from_raw_os_error(last_error() as i32));
        }

        let mut idx: DWORD = 0;
        loop {
            let mut iface: SpDeviceInterfaceData = Default::default();
            iface.cb_size = std::mem::size_of::<SpDeviceInterfaceData>() as DWORD;
            let ok = SetupDiEnumDeviceInterfaces(
                set,
                ptr::null_mut(),
                &GUID_DEVINTERFACE_HID,
                idx,
                &mut iface,
            );
            if ok == 0 {
                break;
            }
            idx += 1;

            let mut need: DWORD = 0;
            SetupDiGetDeviceInterfaceDetailW(
                set,
                &mut iface,
                ptr::null_mut(),
                0,
                &mut need,
                ptr::null_mut(),
            );
            if need == 0 {
                continue;
            }
            let mut buf = vec![0u8; need as usize];
            // SP_DEVICE_INTERFACE_DETAIL_DATA_W 的 cbSize 在 x64 上固定为 8，
            // 之后（偏移 4）紧跟以 NUL 结尾的 UTF-16 路径。
            buf[0..4].copy_from_slice(&8u32.to_le_bytes());
            let ok = SetupDiGetDeviceInterfaceDetailW(
                set,
                &mut iface,
                buf.as_mut_ptr() as *mut c_void,
                need,
                ptr::null_mut(),
                ptr::null_mut(),
            );
            if ok == 0 {
                continue;
            }
            let wide: &[u16] =
                std::slice::from_raw_parts(buf[4..].as_ptr() as *const u16, (buf.len() - 4) / 2);
            let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
            let path = String::from_utf16_lossy(&wide[..end]);
            let (vid, pid) = parse_vid_pid(&path);
            out.push(DeviceInfo { path, vid, pid });
        }
        SetupDiDestroyDeviceInfoList(set);
    }
    Ok(out)
}

fn open_overlapped(path: &str) -> io::Result<HANDLE> {
    let w = to_wide(path);
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        Err(io::Error::from_raw_os_error(last_error() as i32))
    } else {
        Ok(h)
    }
}

/// 已打开的 HID 设备（重叠 I/O）
pub struct Hid {
    handle: HANDLE,
    read_event: HANDLE,
    write_event: HANDLE,
    path: String,
}

// HANDLE 是进程级内核对象，可跨线程移动/共享。
// Windows HID 支持「一个线程读、另一个线程写」并发（各自带独立 OVERLAPPED）。
unsafe impl Send for Hid {}
unsafe impl Sync for Hid {}

impl Hid {
    pub fn open(path: &str) -> io::Result<Hid> {
        let handle = open_overlapped(path)?;
        unsafe {
            let read_event = CreateEventW(ptr::null_mut(), 1, 0, ptr::null());
            let write_event = CreateEventW(ptr::null_mut(), 1, 0, ptr::null());
            if read_event.is_null() || write_event.is_null() {
                let e = last_error();
                CloseHandle(handle);
                return Err(io::Error::from_raw_os_error(e as i32));
            }
            Ok(Hid { handle, read_event, write_event, path: path.to_string() })
        }
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    /// 写一帧。首字节由调用方填 Report ID。
    ///
    /// ★ 长度必须**精确等于** [`REPORT_LEN`]（65）。长度不对时 Win32 会回
    ///   `ERROR_INVALID_PARAMETER (87)`，但那已经是系统调用之后了；
    ///   在边界上直接拒绝更清楚，也不会让错误延迟暴露。
    pub fn write(&self, report: &[u8]) -> io::Result<usize> {
        if report.len() != REPORT_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("报告长度必须是 {} 字节，收到 {}", REPORT_LEN, report.len()),
            ));
        }
        unsafe {
            ResetEvent(self.write_event);
            let mut ov = Overlapped::with_event(self.write_event);
            let mut written: DWORD = 0;
            let ok = WriteFile(
                self.handle,
                report.as_ptr() as *const c_void,
                report.len() as DWORD,
                &mut written,
                &mut ov,
            );
            if ok != 0 {
                return Ok(written as usize);
            }
            let err = last_error() as i32;
            if err != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(err));
            }
            match WaitForSingleObject(self.write_event, 2000) {
                WAIT_OBJECT_0 => {
                    let mut n: DWORD = 0;
                    if GetOverlappedResult(self.handle, &mut ov, &mut n, 0) != 0 {
                        Ok(n as usize)
                    } else {
                        Err(io::Error::from_raw_os_error(last_error() as i32))
                    }
                }
                _ => {
                    // ★ 超时后必须等这次异步 I/O **真正结束**再返回 ——
                    //   否则局部 OVERLAPPED 与调用方的 report 缓冲可能在
                    //   内核仍持有指针时就离开作用域。
                    let _ = CancelIoEx(self.handle, &mut ov);
                    let mut n: DWORD = 0;
                    // wait=TRUE：阻塞到该 I/O 完成（取消完成也算）
                    let _ = GetOverlappedResult(self.handle, &mut ov, &mut n, 1);
                    Err(io::Error::new(io::ErrorKind::TimedOut, "write 超时"))
                }
            }
        }
    }

    /// 带超时读一帧。超时返回 `Ok(0)`（不是错误）。
    ///
    /// 必须在专用线程里循环调用（见 [`spawn_reader`]）。
    pub fn read(&self, buf: &mut [u8], timeout_ms: u32) -> io::Result<usize> {
        unsafe {
            ResetEvent(self.read_event);
            let mut ov = Overlapped::with_event(self.read_event);
            let mut got: DWORD = 0;
            let ok = ReadFile(
                self.handle,
                buf.as_mut_ptr() as *mut c_void,
                buf.len() as DWORD,
                &mut got,
                &mut ov,
            );
            if ok != 0 {
                return Ok(got as usize);
            }
            let err = last_error() as i32;
            if err != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(err));
            }
            match WaitForSingleObject(self.read_event, timeout_ms) {
                WAIT_OBJECT_0 => {
                    let mut n: DWORD = 0;
                    if GetOverlappedResult(self.handle, &mut ov, &mut n, 0) != 0 {
                        if n == 0 {
                            return Err(io::Error::from_raw_os_error(last_error() as i32));
                        }
                        Ok(n as usize)
                    } else {
                        Err(io::Error::from_raw_os_error(last_error() as i32))
                    }
                }
                WAIT_TIMEOUT => {
                    // 取消这次挂起的读，等它真正结束再返回，避免 OVERLAPPED 悬空
                    CancelIoEx(self.handle, &mut ov);
                    let mut n: DWORD = 0;
                    let _ = GetOverlappedResult(self.handle, &mut ov, &mut n, 1);
                    Ok(0)
                }
                _ => Err(io::Error::from_raw_os_error(last_error() as i32)),
            }
        }
    }
}

impl Drop for Hid {
    fn drop(&mut self) {
        unsafe {
            // 先取消所有挂起 I/O，否则 CloseHandle 可能让读线程卡在里面
            CancelIoEx(self.handle, ptr::null_mut());
            CloseHandle(self.read_event);
            CloseHandle(self.write_event);
            CloseHandle(self.handle);
        }
    }
}

/// 启一个专用读线程，把每一帧通过 channel 送出来。
///
/// `stop` 翻成 true 后线程会在下一次读超时退出。
pub fn spawn_reader(
    hid: std::sync::Arc<Hid>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> (std::thread::JoinHandle<()>, std::sync::mpsc::Receiver<Vec<u8>>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("rkx3-hid-read".into())
        .spawn(move || {
            let mut buf = vec![0u8; REPORT_LEN];
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                match hid.read(&mut buf, 200) {
                    Ok(0) => continue, // 超时，正常
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(_) => break, // 拔线 / 句柄关闭
                }
            }
        })
        .expect("创建读线程失败");
    (handle, rx)
}

/// 报告读取完成的单调时钟时刻；UI 处理积压时应使用此时刻。
#[derive(Debug)]
pub struct TimestampedReport {
    pub received_at: std::time::Instant,
    pub data: Vec<u8>,
}

/// 最大积压报告数（约 16 秒 @250 Hz）。
pub const TIMESTAMPED_READER_CAPACITY: usize = 4096;

/// 启动带到达时间戳的有界读队列，保留原有 `spawn_reader` 接口。
///
/// 时间戳在 read 返回后、复制报告和等待队列之前取得。队列满时施加背压；
/// 内核/设备端仍可能丢帧，消费者应使用协议序号检测丢失。
/// 设置 stop 或丢弃接收端均可解除队列等待，再 join 不会因满队列死锁。
/// 与旧接口一样，不得同时在同一个 HID 上运行多个读线程。
pub fn spawn_timestamped_reader(
    hid: std::sync::Arc<Hid>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> (
    std::thread::JoinHandle<()>,
    std::sync::mpsc::Receiver<TimestampedReport>,
) {
    spawn_timestamped_reader_with(move |buf| hid.read(buf, 200), stop)
}

fn spawn_timestamped_reader_with<F>(
    mut read: F,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> (
    std::thread::JoinHandle<()>,
    std::sync::mpsc::Receiver<TimestampedReport>,
)
where
    F: FnMut(&mut [u8]) -> io::Result<usize> + Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::sync_channel(TIMESTAMPED_READER_CAPACITY);
    let handle = std::thread::Builder::new()
        .name("rkx3-hid-timestamped-read".into())
        .spawn(move || {
            let mut buf = [0u8; REPORT_LEN];
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let result = read(&mut buf);
                // 早于报告复制和队列等待：积压不能改变报告时间。
                let received_at = std::time::Instant::now();
                match result {
                    Ok(0) => continue,
                    Ok(n) => {
                        let report = TimestampedReport {
                            received_at,
                            data: buf[..n].to_vec(),
                        };
                        if !send_timestamped_report(&tx, report, &stop) {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        })
        .expect("创建时间戳读线程失败");
    (handle, rx)
}

fn send_timestamped_report(
    tx: &std::sync::mpsc::SyncSender<TimestampedReport>,
    mut report: TimestampedReport,
    stop: &std::sync::atomic::AtomicBool,
) -> bool {
    // SyncSender::send 在满队列上会无限等待。保留待发送报告并检查停止标记，
    // 同时允许接收端关闭来解除背压等待。
    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
        match tx.try_send(report) {
            Ok(()) => return true,
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return false,
            Err(std::sync::mpsc::TrySendError::Full(pending)) => {
                report = pending;
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    #[test]
    fn struct_layout_sane() {
        assert_eq!(std::mem::size_of::<Guid>(), 16);
        assert_eq!(std::mem::size_of::<Overlapped>(), 32);
        assert!(std::mem::size_of::<SpDeviceInterfaceData>() >= 32);
    }

    #[test]
    fn vid_pid_from_path() {
        let p = r"\\?\HID#VID_2E3C&PID_AF03#8&fc1758a&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        assert_eq!(parse_vid_pid(p), (0x2E3C, 0xAF03));
        assert_eq!(parse_vid_pid("nothing"), (0, 0));
    }

    #[test]
    fn enumerate_finds_devices() {
        let list = enumerate().expect("枚举不应失败");
        println!("枚举到 {} 个 HID 设备", list.len());
        for d in &list {
            if d.is_ryken() {
                println!("找到 RK-X3：VID={:04X} PID={:04X}", d.vid, d.pid);
            }
        }
    }

    #[test]
    #[ignore = "requires an idle, exclusive RK-X3; do not run while a user's device session is active"]
    fn passive_read_times_out() {
        let list = enumerate().expect("枚举失败");
        let dev = match list.iter().find(|d| d.is_ryken()) {
            Some(d) => d,
            None => {
                println!("（未插 RK-X3，跳过）");
                return;
            }
        };
        let hid = Hid::open(&dev.path).expect("应能打开 RK-X3");
        let mut buf = [0u8; REPORT_LEN];
        let n = hid.read(&mut buf, 300).expect("读不应报错");
        println!("被动读取 {} 字节（预期 0）", n);
        assert_eq!(n, 0, "未发 START 前不应有数据");

        // 关键回归：读超时之后**写仍然必须能返回**（同步 I/O 会在这里卡死）
        let dummy = [0u8; REPORT_LEN];
        let w = hid.write(&dummy);
        println!("读超时后写 65 字节：{:?}", w.is_ok());
        assert!(w.is_ok(), "重叠 I/O 下读超时不应阻塞写：{:?}", w);
    }

    #[test]
    #[ignore = "opens physical hardware; run explicitly with an idle RK-X3"]
    fn write_rejects_wrong_length() {
        let list = enumerate().expect("枚举失败");
        let dev = match list.iter().find(|d| d.is_ryken()) {
            Some(d) => d,
            None => return,
        };
        let hid = Hid::open(&dev.path).expect("打开失败");
        for bad in [0usize, 1, 8, 64, 66] {
            let e = hid.write(&vec![0u8; bad]).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "长度 {} 应被拒绝", bad);
        }
    }

    #[test]
    #[ignore = "consumes physical reports; run explicitly with an idle RK-X3"]
    fn reader_thread_stops() {
        let list = enumerate().expect("枚举失败");
        let dev = match list.iter().find(|d| d.is_ryken()) {
            Some(d) => d,
            None => return,
        };
        let hid = Arc::new(Hid::open(&dev.path).expect("打开失败"));
        let stop = Arc::new(AtomicBool::new(false));
        let (jh, _rx) = spawn_reader(hid.clone(), stop.clone());
        std::thread::sleep(std::time::Duration::from_millis(250));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        jh.join().expect("读线程应能正常退出");
    }

    #[test]
    fn timestamped_reader_preserves_bytes_and_read_completion_time() {
        let before = std::time::Instant::now();
        let stop = Arc::new(AtomicBool::new(false));
        let mut first = true;
        let (jh, rx) = spawn_timestamped_reader_with(
            move |buf| {
                if !first {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "test end"));
                }
                first = false;
                buf[..3].copy_from_slice(&[0, 0xaa, 0x20]);
                Ok(3)
            },
            stop,
        );
        let report = rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        let after = std::time::Instant::now();
        assert_eq!(report.data, [0, 0xaa, 0x20]);
        assert!(report.received_at >= before && report.received_at <= after);
        jh.join().unwrap();
        assert!(rx.recv().is_err(), "读错误应断开接收队列");
    }

    fn saturated_timestamped_reader() -> (
        std::thread::JoinHandle<()>,
        std::sync::mpsc::Receiver<TimestampedReport>,
        Arc<AtomicBool>,
    ) {
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let mut reads = 0usize;
        let (jh, rx) = spawn_timestamped_reader_with(
            move |buf| {
                reads += 1;
                buf[0] = (reads % 251) as u8;
                if reads == TIMESTAMPED_READER_CAPACITY + 1 {
                    ready_tx.send(()).unwrap();
                }
                Ok(1)
            },
            stop.clone(),
        );
        ready_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        assert!(!jh.is_finished());
        (jh, rx, stop)
    }

    fn assert_reader_exits(jh: std::thread::JoinHandle<()>) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !jh.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(jh.is_finished(), "满队列上的读线程必须能够停止");
        jh.join().unwrap();
    }

    #[test]
    fn dropping_receiver_releases_saturated_timestamped_reader() {
        let (jh, rx, _stop) = saturated_timestamped_reader();
        drop(rx);
        assert_reader_exits(jh);
    }

    #[test]
    fn stop_releases_saturated_timestamped_reader_and_queue_is_bounded() {
        let (jh, rx, stop) = saturated_timestamped_reader();
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_reader_exits(jh);
        let reports: Vec<_> = rx.try_iter().collect();
        assert_eq!(reports.len(), TIMESTAMPED_READER_CAPACITY);
        for (n, report) in reports.iter().enumerate() {
            assert_eq!(report.data, [((n + 1) % 251) as u8]);
        }
        assert!(reports.windows(2).all(|w| w[0].received_at <= w[1].received_at));
    }
}
