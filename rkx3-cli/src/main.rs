//! rkx3 —— 协议命令行工具
//!
//! 用途：在没有 GUI 的情况下验证协议层、回放真机报文、生成参考帧。
//!
//! 子命令：
//!   `rkx3 frames`            打印全部标准下行帧（hex），用于和抓包对照
//!   `rkx3 crc <hex...>`      计算任意字节串的 CRC16
//!   `rkx3 start <b1b2>`      按给定参数组 START 帧
//!   `rkx3 info <hex...>`     解析一帧 INFO 回帧
//!   `rkx3 meas <hex...>`     解析一帧 0x20 测量帧
//!   `rkx3 tiers <hex...>`    解析一段 0x15 数据段
//!   `rkx3 replay <file>`     回放采集到的 JSONL，统计帧率 / CRC / 丢帧

use std::collections::BTreeMap;
use std::process::ExitCode;

use rkx3_core::{frame, frames, info, meas, tier};

#[cfg(windows)]
mod live;
#[cfg(windows)]
mod monitor;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        print_help();
        return ExitCode::from(2);
    }
    let r = match args[0].as_str() {
        "frames" => cmd_frames(),
        "crc" => cmd_crc(&args[1..]),
        "start" => cmd_start(&args[1..]),
        "info" => cmd_info(&args[1..]),
        "meas" => cmd_meas(&args[1..]),
        "tiers" => cmd_tiers(&args[1..]),
        "replay" => cmd_replay(&args[1..]),
        "monitor" => {
            #[cfg(windows)]
            { monitor::run(&args[1..]) }
            #[cfg(not(windows))]
            { eprintln!("monitor 仅在 Windows 下可用"); Err(()) }
        }
        "live" => {
            #[cfg(windows)]
            { live::run(&args[1..]) }
            #[cfg(not(windows))]
            { eprintln!("live 仅在 Windows 下可用"); Err(()) }
        }
        "-h" | "--help" | "help" => {
            print_help();
            Ok(())
        }
        other => {
            eprintln!("未知子命令：{}", other);
            print_help();
            Err(())
        }
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(()) => ExitCode::from(1),
    }
}

fn print_help() {
    println!(
        "rkx3 —— RK-X3 协议工具\n\
         \n\
         用法：\n\
         \x20 rkx3 frames              打印标准下行帧\n\
         \x20 rkx3 crc <hex...>        计算 CRC16\n\
         \x20 rkx3 start <b1b2>        组 START 帧（如 7186）\n\
         \x20 rkx3 info <hex...>       解析 INFO 回帧\n\
         \x20 rkx3 meas <hex...>       解析 0x20 测量帧\n\
         \x20 rkx3 tiers <hex...>      解析 0x15 数据段\n\
         \x20 rkx3 replay <file.jsonl> 回放采集文件\n"
    );
}

fn hex_of(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{:02X}", x))
        .collect::<Vec<_>>()
        .join(" ")
}

/// 解析 "AA 0C FF ..." 或 "AA0CFF..." 两种写法
fn parse_hex(s: &[String]) -> Option<Vec<u8>> {
    let joined = s.join(" ");
    let mut out = Vec::new();
    for tok in joined.split_whitespace() {
        if tok.len() % 2 != 0 {
            return None;
        }
        let mut i = 0;
        while i < tok.len() {
            out.push(u8::from_str_radix(&tok[i..i + 2], 16).ok()?);
            i += 2;
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn cmd_frames() -> Result<(), ()> {
    let rows: Vec<(&str, Vec<u8>)> = vec![
        ("INFO 查询", frames::info()),
        ("心跳 KEEP", frames::keep()),
        ("关闸 GATE off", frames::gate_off()),
        ("开闸 GATE on(PD)", frames::gate_on(0)),
        ("开闸 GATE on(UFCS)", frames::gate_on(1)),
        ("开闸 GATE on(SVOOC)", frames::gate_on(2)),
        ("开闸 GATE on(SCP)", frames::gate_on(3)),
        ("进 IAP CMD4", frames::iap()),
        ("IAP 续期 CMD5", frames::iap2()),
        ("解除诱骗 14 00", frames::dec(false, 0)),
        ("诱骗进 PD3.2", frames::dec(true, 3)),
        ("选档 档7/15000mV/1800mA", frames::dec_set(7, 15000, 1800)),
        ("0x15 回执", frames::ack15()),
        ("PDO 查询 17 01", frames::pdo_query()),
    ];
    println!("{:<26} {:<48} CRC", "用途", "帧");
    for (name, f) in rows {
        let n = f.len();
        let (body, crc) = f.split_at(n - 2);
        println!(
            "{:<26} {:<48} {:02X}{:02X}",
            name,
            hex_of(body),
            crc[0],
            crc[1]
        );
    }
    Ok(())
}

fn cmd_crc(args: &[String]) -> Result<(), ()> {
    let b = match parse_hex(args) {
        Some(b) => b,
        None => {
            eprintln!("需要十六进制字节串");
            return Err(());
        }
    };
    println!("{:04X}  (高字节在前)", frame::crc16(&b));
    Ok(())
}

fn cmd_start(args: &[String]) -> Result<(), ()> {
    let s = match args.first() {
        Some(s) => s,
        None => {
            eprintln!("需要两字节参数，如 7186");
            return Err(());
        }
    };
    if s.len() != 4 {
        eprintln!("参数必须是 4 位十六进制，如 7186");
        return Err(());
    }
    let b1 = match u8::from_str_radix(&s[0..2], 16) {
        Ok(v) => v,
        Err(_) => {
            eprintln!("参数非法");
            return Err(());
        }
    };
    let b2 = match u8::from_str_radix(&s[2..4], 16) {
        Ok(v) => v,
        Err(_) => {
            eprintln!("参数非法");
            return Err(());
        }
    };
    println!("{}", hex_of(&frames::start(b1, b2)));
    Ok(())
}

fn cmd_info(args: &[String]) -> Result<(), ()> {
    let b = match parse_hex(args) {
        Some(b) => b,
        None => {
            eprintln!("需要十六进制字节串");
            return Err(());
        }
    };
    let i = match info::Info::parse(&b) {
        Some(v) => v,
        None => {
            eprintln!("不是合法 INFO 回帧");
            return Err(());
        }
    };
    println!("SN            {}", if i.sn.is_empty() { "(空)" } else { &i.sn });
    match i.start_params {
        Some((a, b2)) => println!("启动参数      {:02X} {:02X}", a, b2),
        None => println!("启动参数      (回帧过短)"),
    }
    println!("CRC           {}", if i.crc_ok { "通过" } else { "失败" });
    println!("原始          {}", hex_of(&i.raw));
    Ok(())
}

fn cmd_meas(args: &[String]) -> Result<(), ()> {
    let b = match parse_hex(args) {
        Some(b) => b,
        None => {
            eprintln!("需要十六进制字节串");
            return Err(());
        }
    };
    let m = match meas::Meas::parse(&b) {
        Some(v) => v,
        None => {
            eprintln!("不是合法 0x20 测量帧");
            return Err(());
        }
    };
    println!("VBUS      {:>9.3} V", m.vbus);
    println!("IBUS      {:>9.3} A", m.ibus);
    println!("功率      {:>9.2} W", m.power);
    println!("D+ / D-   {:.3} / {:.3} V", m.dp, m.dm);
    println!("CC1 / CC2 {:.3} / {:.3} V", m.cc1, m.cc2);
    println!("温度      {:>6.0} C", m.temp);
    println!("电量      {:>6.0} %", m.battery);
    println!("帧长      {} (扩展: {})", m.frame_len, meas::is_extended(m.frame_len));
    println!("协议号    {}", m.proto);
    println!("PD 档数   {}  当前档 {}", m.pd_count, m.rdo_idx);
    println!("CRC       {}", if m.crc_ok { "通过" } else { "失败" });
    if let Some(s) = m.seq {
        println!("帧序号    {}", s);
    }
    Ok(())
}

fn cmd_tiers(args: &[String]) -> Result<(), ()> {
    let b = match parse_hex(args) {
        Some(b) => b,
        None => {
            eprintln!("需要十六进制字节串");
            return Err(());
        }
    };
    let h = match tier::Head::parse(&b) {
        Some(v) => v,
        None => {
            eprintln!("档位头无法解析（前 3 字节全 0 或不足 6 字节）");
            return Err(());
        }
    };
    println!(
        "档位头  fix={} pps={} spr={} sprIdx={} eprFix={} avs={}",
        h.fixlen, h.ppslen, h.spr_cnt, h.spr_idx, h.epr_fix, h.avs_len
    );
    let r = tier::parse_pd_tiers(&b[3..], h);
    println!(
        "反解    {}(nPps={} nSpr={}){}",
        if r.solved { "成功 " } else { "失败，退回档位头 " },
        r.n_pps,
        r.n_spr,
        if r.fixed.is_empty() {
            String::new()
        } else {
            format!("  头部有误：{}", r.fixed)
        }
    );
    println!(
        "{:>8} {:>16} {:>10} {:>10} {:>8}",
        "档位", "电压范围", "最小电流", "最大电流", "功率"
    );
    for t in &r.rows {
        println!(
            "{:>8} {:>16} {:>10} {:>10} {:>8.1}",
            t.tag,
            format!("{:.2}-{:.2}V", t.vmin as f32 / 1000.0, t.vmax as f32 / 1000.0),
            format!("{:.2}A", t.imin as f32 / 1000.0),
            format!("{:.2}A", t.imax as f32 / 1000.0),
            t.w
        );
    }
    println!("MAX {:.1} W", r.max_w);
    Ok(())
}

/// 从我们自己的采集文件里取出 `"hex":"..."` 与 `"ms":N`
fn extract(line: &str) -> Option<(u64, Vec<u8>)> {
    let ms_pos = line.find("\"ms\":")? + 5;
    let ms_end = line[ms_pos..].find(',').map(|x| ms_pos + x)?;
    let ms: u64 = line[ms_pos..ms_end].trim().parse().ok()?;

    let h_pos = line.find("\"hex\":\"")? + 7;
    let h_end = line[h_pos..].find('"').map(|x| h_pos + x)?;
    let hex = &line[h_pos..h_end];
    let mut out = Vec::with_capacity(hex.len() / 3 + 1);
    for tok in hex.split_whitespace() {
        out.push(u8::from_str_radix(tok, 16).ok()?);
    }
    Some((ms, out))
}

fn cmd_replay(args: &[String]) -> Result<(), ()> {
    let path = match args.first() {
        Some(p) => p,
        None => {
            eprintln!("需要采集文件路径");
            return Err(());
        }
    };
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("读文件失败：{}", e);
            return Err(());
        }
    };

    let mut n = 0usize;
    let mut crc_bad = 0usize;
    let mut per_cmd: BTreeMap<u8, usize> = BTreeMap::new();
    let mut seqs: Vec<u8> = Vec::new();
    let mut first_ms: Option<u64> = None;
    let mut last_ms: u64 = 0;
    let mut v_sum = 0.0f64;
    let mut i_sum = 0.0f64;
    let mut v_min = f32::MAX;
    let mut v_max = f32::MIN;
    let mut i_min = f32::MAX;
    let mut i_max = f32::MIN;
    let mut m_count = 0usize;

    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let (ms, buf) = match extract(line) {
            Some(v) => v,
            None => continue,
        };
        if first_ms.is_none() {
            first_ms = Some(ms);
        }
        last_ms = ms;
        n += 1;
        if let Some(f) = frame::split(&buf) {
            *per_cmd.entry(f.cmd).or_insert(0) += 1;
            if !f.crc_ok {
                crc_bad += 1;
            }
        }
        if let Some(m) = meas::Meas::parse(&buf) {
            m_count += 1;
            v_sum += m.vbus as f64;
            i_sum += m.ibus as f64;
            v_min = v_min.min(m.vbus);
            v_max = v_max.max(m.vbus);
            i_min = i_min.min(m.ibus);
            i_max = i_max.max(m.ibus);
            if let Some(s) = m.seq {
                seqs.push(s);
            }
        }
    }

    let span_ms = first_ms.map(|f| last_ms.saturating_sub(f)).unwrap_or(0);
    let hz = if span_ms > 0 {
        m_count as f64 * 1000.0 / span_ms as f64
    } else {
        0.0
    };

    println!("文件        {}", path);
    println!("帧总数      {}", n);
    println!("测量帧      {}", m_count);
    println!("时间跨度    {} ms", span_ms);
    println!("实测帧率    {:.1} Hz", hz);
    println!("CRC 失败    {}", crc_bad);

    print!("按 cmd      ");
    for (c, k) in &per_cmd {
        print!("0x{:02X}x{}  ", c, k);
    }
    println!();

    if m_count > 0 {
        println!(
            "VBUS        {:.3} - {:.3} V  (均 {:.3})",
            v_min,
            v_max,
            v_sum / m_count as f64
        );
        println!(
            "IBUS        {:.3} - {:.3} A  (均 {:.3})",
            i_min,
            i_max,
            i_sum / m_count as f64
        );
    }

    if seqs.len() > 1 {
        let (m, miss) = detect_modulus(&seqs);
        println!("帧序号      模 {}，跳变 {} 次", m, miss);
    }
    Ok(())
}

/// 探测帧尾序号的模数：找出让「相邻差 ≡ +1」成立次数最多的 m
fn detect_modulus(seq: &[u8]) -> (u32, usize) {
    let mut best = (0u32, usize::MAX);
    for m in 2u32..=256 {
        let mut bad = 0usize;
        for w in seq.windows(2) {
            let expect = ((w[0] as u32 + 1) % m) as u8;
            if w[1] != expect {
                bad += 1;
            }
        }
        if bad < best.1 {
            best = (m, bad);
        }
    }
    best
}
