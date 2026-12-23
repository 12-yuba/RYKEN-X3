//! rkx3 monitor —— 用业务层（`rkx3-app::Session`）跑真机，并落盘 CSV
//!
//! 与 `live` 的区别：
//! - `live` 是裸协议验证（自己发 INFO/START/KEEP）
//! - `monitor` 走**正式状态机**：连接时序、心跳、看门狗、记录积分、丢帧统计全部由 Session 管
//!
//! 用法：
//!   rkx3 monitor --seconds 30 --csv out.csv
//!   rkx3 monitor --seconds 10 --rate 100     # 10 SPS 降采样

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rkx3_app::{Event, Session, SessionConfig};
use rkx3_core::record;
use rkx3_hid::{enumerate, spawn_reader, Hid, REPORT_LEN};

fn to_report(frame: &[u8]) -> Vec<u8> {
    let mut v = vec![0u8; REPORT_LEN];
    let n = frame.len().min(64);
    v[1..1 + n].copy_from_slice(&frame[..n]);
    v
}

pub fn run(args: &[String]) -> Result<(), ()> {
    let has = |f: &str| args.iter().any(|a| a == f);
    let val = |f: &str| -> Option<String> {
        args.iter()
            .position(|a| a == f)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let seconds: f64 = val("--seconds").and_then(|s| s.parse().ok()).unwrap_or(10.0);
    let rate_ms: u64 = val("--rate").and_then(|s| s.parse().ok()).unwrap_or(0);
    let csv_path = val("--csv");

    let list = match enumerate() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("枚举失败：{}", e);
            return Err(());
        }
    };
    let dev = match list.iter().find(|d| d.is_ryken()) {
        Some(d) => d,
        None => {
            eprintln!("未找到 RK-X3");
            return Err(());
        }
    };
    if dev.is_iap() {
        println!("设备处于 IAP 模式（PID AF01），不启流");
        return Ok(());
    }

    let hid = match Hid::open(&dev.path) {
        Ok(h) => Arc::new(h),
        Err(e) => {
            eprintln!("打开失败：{}", e);
            return Err(());
        }
    };
    let stop = Arc::new(AtomicBool::new(false));
    let (jh, rx) = spawn_reader(hid.clone(), stop.clone());

    let mut session = Session::new(SessionConfig::default(), 600_000, rate_ms);
    let t0 = Instant::now();
    let now = || t0.elapsed().as_millis() as u64;

    session.begin(now());
    println!(
        "连接中…（采样间隔 {}）",
        if rate_ms == 0 { "原生/每帧".to_string() } else { format!("{} ms", rate_ms) }
    );

    let deadline = t0 + Duration::from_secs_f64(seconds);
    let mut last_print = Instant::now();
    let mut recording_started = false;

    while Instant::now() < deadline {
        // 发命令
        for f in session.take_outbox() {
            if let Err(e) = hid.write(&to_report(&f)) {
                eprintln!("写失败：{}", e);
                break;
            }
        }
        // 收帧
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(buf) => {
                let ev = session.on_report(&buf, now());
                if let Event::Meas(_) = ev {
                    // 连上就自动开始记录（monitor 的语义就是「跑一段并落盘」）
                    if !recording_started && session.phase == rkx3_app::Phase::Streaming {
                        session.rec.start(now());
                        recording_started = true;
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(_) => break,
        }
        session.tick(now());

        if has("--verbose") && last_print.elapsed() >= Duration::from_millis(500) {
            last_print = Instant::now();
            if let Some(m) = &session.last {
                println!(
                    "{:>8.2}s  {:>7.3} V  {:>7.3} A  {:>7.2} W  {:>5.0}℃",
                    now() as f64 / 1000.0,
                    m.vbus,
                    m.ibus,
                    m.power,
                    m.temp
                );
            }
        }
    }

    session.rec.stop();
    stop.store(true, Ordering::Relaxed);
    let _ = jh.join();

    let st = &session.stats;
    let elapsed = now() as f64 / 1000.0;
    println!("\n── 结果 ──");
    println!("时长        {:.2} s", elapsed);
    println!("帧率        {:.1} Hz", st.meas_frames as f64 / elapsed.max(0.001));
    println!("测量帧      {}", st.meas_frames);
    println!("CRC 失败    {}", st.crc_bad);
    println!("丢帧        {}（{:.3}%）", st.dropped, st.drop_rate() * 100.0);
    if st.meas_frames > 0 {
        println!("VBUS        {:.3} - {:.3} V", st.v_min, st.v_max);
        println!("IBUS        {:.3} - {:.3} A", st.i_min, st.i_max);
        println!("峰值功率    {:.2} W", st.p_max);
    }
    println!("记录点数    {}", session.rec.points.len());

    if let Some(p) = &csv_path {
        let samples: Vec<record::Sample> = session
            .rec
            .points
            .iter()
            .map(|p| record::Sample {
                t: p.t,
                v: p.v,
                i: p.i,
                p: p.p,
                ah: p.ah,
                e: p.wh,
                temp: Some(p.temp),
                dp: 0.0,
                dm: 0.0,
                cc1: 0.0,
                cc2: 0.0,
                phone_power: 0.0,
            })
            .collect();
        match std::fs::write(p, record::encode_csv(&samples)) {
            Ok(()) => println!("CSV 已写入 {}", p),
            Err(e) => eprintln!("写 CSV 失败：{}", e),
        }
    }
    Ok(())
}
