//! rkx3 live —— 直接对真机跑完整链路（INFO → START → 收流）
//!
//! 这是这次重写的第一个里程碑：**不依赖 Electron，纯 Rust 从设备读 250 Hz 数据**。
//!
//! 用法：
//!   rkx3 live               默认 5 秒
//!   rkx3 live --seconds 20
//!   rkx3 live --list        只枚举设备

use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use rkx3_core::{frame, frames, info, meas};
use rkx3_hid::{enumerate, spawn_reader, Hid, REPORT_LEN};

/// 测量帧尾序号的模数（实测 10，见 docs/01-帧格式实测.md）
const SEQ_MOD: u32 = 10;

fn hex_of(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02X}", x)).collect::<Vec<_>>().join(" ")
}

/// 把协议帧包成 65 字节的 HID 报告：[0]=Report ID(0)，[1..]=帧
///
/// ⚠ WriteFile 的长度必须精确等于报告长度（否则 ERROR_INVALID_PARAMETER 87），
///   所以不足部分必须补 0。
fn to_report(frame: &[u8]) -> Vec<u8> {
    let mut v = vec![0u8; REPORT_LEN];
    let n = frame.len().min(64);
    v[1..1 + n].copy_from_slice(&frame[..n]);
    v
}

pub fn run(args: &[String]) -> Result<(), ()> {
    let val = |f: &str, d: f64| -> f64 {
        args.iter()
            .position(|a| a == f)
            .and_then(|i| args.get(i + 1))
            .and_then(|s| s.parse().ok())
            .unwrap_or(d)
    };

    let list = match enumerate() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("枚举 HID 设备失败：{}", e);
            return Err(());
        }
    };
    if args.iter().any(|a| a == "--list") {
        for d in &list {
            println!(
                "VID={:04X} PID={:04X} {}{}",
                d.vid,
                d.pid,
                if d.is_ryken() { "[RK-X3] " } else { "" },
                d.path
            );
        }
        return Ok(());
    }

    let dev = match list.iter().find(|d| d.is_ryken()) {
        Some(d) => d,
        None => {
            eprintln!("未找到 RK-X3（VID 0x2E3C / PID 0xAF03 或 0xAF01）");
            return Err(());
        }
    };
    println!("打开 {:04X}:{:04X}", dev.vid, dev.pid);
    if dev.is_iap() {
        println!("设备处于 IAP 模式（PID AF01），不会推测量流");
        return Ok(());
    }

    let hid = match Hid::open(&dev.path) {
        Ok(h) => std::sync::Arc::new(h),
        Err(e) => {
            eprintln!("打开失败：{}", e);
            return Err(());
        }
    };
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (jh, rx) = spawn_reader(hid.clone(), stop.clone());

    // ① INFO
    let f = frames::info();
    if let Err(e) = hid.write(&to_report(&f)) {
        eprintln!("写 INFO 失败：{}", e);
        return Err(());
    }
    println!("→ INFO  {}", hex_of(&f));

    // ② 等 INFO 回帧，取启动参数
    let mut params: Option<(u8, u8)> = None;
    let deadline = Instant::now() + Duration::from_millis(1200);
    while Instant::now() < deadline && params.is_none() {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(b) => {
                if let Some(i) = info::Info::parse(&b) {
                    params = i.start_params;
                    println!(
                        "← INFO 回帧  SN={} 启动参数={:02X} {:02X}  CRC={}",
                        i.sn,
                        params.map(|p| p.0).unwrap_or(0),
                        params.map(|p| p.1).unwrap_or(0),
                        if i.crc_ok { "ok" } else { "BAD" }
                    );
                }
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(_) => break,
        }
    }
    let (b1, b2) = match params {
        Some(p) => p,
        None => {
            eprintln!("没等到 INFO 回帧，无法取启动参数");
            return Err(());
        }
    };

    // ③ 关闸 + START
    let g = frames::gate_off();
    let _ = hid.write(&to_report(&g));
    println!("→ GATE off  {}", hex_of(&g));

    let s = frames::start(b1, b2);
    let _ = hid.write(&to_report(&s));
    println!("→ START  {}", hex_of(&s));

    // ④ 收流
    let seconds = val("--seconds", 5.0);
    let start = Instant::now();
    let deadline = start + Duration::from_secs_f64(seconds);
    let mut n_meas = 0usize;
    let mut n_all = 0usize;
    let mut crc_bad = 0usize;
    let mut last_keep = Instant::now();
    let mut v_min = f32::MAX;
    let mut v_max = f32::MIN;
    let mut i_min = f32::MAX;
    let mut i_max = f32::MIN;
    let mut last_seq: Option<u8> = None;
    let mut seq_jumps = 0usize;

    while Instant::now() < deadline {
        // 1 Hz 心跳
        if last_keep.elapsed() >= Duration::from_secs(1) {
            let k = frames::keep();
            let _ = hid.write(&to_report(&k));
            last_keep = Instant::now();
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(buf) => {
                n_all += 1;
                if let Some(fr) = frame::split(&buf) {
                    if !fr.crc_ok {
                        crc_bad += 1;
                    }
                }
                if let Some(m) = meas::Meas::parse(&buf) {
                    n_meas += 1;
                    v_min = v_min.min(m.vbus);
                    v_max = v_max.max(m.vbus);
                    i_min = i_min.min(m.ibus);
                    i_max = i_max.max(m.ibus);
                    // 帧尾序号实测是**模 10**（1..9,0 周而复始），不是模 256。
                    // 用错模数会把每 10 帧一次的 9→0 误报成丢帧。
                    if let (Some(prev), Some(cur)) = (last_seq, m.seq) {
                        if (cur as u32 + SEQ_MOD - prev as u32) % SEQ_MOD != 1 {
                            seq_jumps += 1;
                        }
                    }
                    last_seq = m.seq;
                }
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(_) => break,
        }
    }

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = jh.join();
    let elapsed = start.elapsed().as_secs_f64();
    println!("\n── 结果 ──");
    println!("收到帧      {}（测量帧 {}）", n_all, n_meas);
    println!("实测帧率    {:.1} Hz", n_meas as f64 / elapsed);
    println!("CRC 失败    {}", crc_bad);
    if n_meas > 0 {
        println!("VBUS        {:.3} - {:.3} V", v_min, v_max);
        println!("IBUS        {:.3} - {:.3} A", i_min, i_max);
        println!("帧序号跳变  {} 次", seq_jumps);
    }
    Ok(())
}
