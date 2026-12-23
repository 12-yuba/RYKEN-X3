//! 记录文件读写：`.rdb`（XOR 0x55 的 JSON）与 CSV
//!
//! `.rdb` 是官方 PC 端/手机端的原生存档格式，字段名与 Rust `RegularData` 结构体逐字一致，
//! 因此本实现与官方、与 `chargekit`、与 `RK Metter` 三者可以互读。
//!
//! 格式：
//! ```text
//! JSON 文本逐字节 XOR 0x55，得到二进制 .rdb
//! ```
//!
//! 顶层结构：
//! ```json
//! {"chartTitle":…,"count":N,"created_at":…,"pollInterval":ms,
//!  "data":[{cc1,cc2,charge,current,d_minus,d_plus,energy,phone_power,power,temperature,time,voltage}],
//!  "stats":{"elapsed_time":ms,"total_read":N},"type":"regular_data","version":1}
//! ```

use crate::json;

/// `.rdb` 的 XOR 掩码
pub const RDB_XOR: u8 = 0x55;

/// 导入上限：文件字节数。
///
/// 导入路径会同时持有「原始字节 + XOR 后字节 + UTF-8 文本 + JSON AST + 样本」，
/// 峰值远高于最终样本本身。没有上限时一个大文件就能把进程顶爆。
pub const MAX_RDB_BYTES: usize = 256 * 1024 * 1024;
/// CSV 导入上限，避免一次性读入不受控的大文本。
pub const MAX_CSV_BYTES: usize = 256 * 1024 * 1024;
/// 导入上限：采样点数量
pub const MAX_SAMPLES: usize = 2_000_000;

/// 一个采样点
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    /// 相对记录起点的秒数
    pub t: f64,
    pub v: f32,
    pub i: f32,
    pub p: f32,
    /// 累计容量 Ah
    pub ah: f32,
    /// 累计能量 Wh
    pub e: f32,
    pub temp: Option<f32>,
    /// D+ / D− / CC1 / CC2（V），来源是测量帧
    pub dp: f32,
    pub dm: f32,
    pub cc1: f32,
    pub cc2: f32,
    /// 手机电量
    pub phone_power: f32,
}

impl Sample {
    /// 从测量帧 + 累计量构造
    pub fn from_meas(m: &crate::meas::Meas, t: f64, ah: f32, e: f32) -> Sample {
        Sample {
            t,
            v: m.vbus,
            i: m.ibus,
            p: m.power,
            ah,
            e,
            temp: Some(m.temp),
            dp: m.dp,
            dm: m.dm,
            cc1: m.cc1,
            cc2: m.cc2,
            phone_power: m.battery,
        }
    }
}

/// 把秒数格式化成 `HH:MM:SS.mmm`（与官方一致）
pub fn fmt_time(t: f64) -> String {
    let ms_total = (t.max(0.0) * 1000.0).round() as u64;
    let h = ms_total / 3_600_000;
    let m = (ms_total / 60_000) % 60;
    let s = (ms_total / 1000) % 60;
    let ms = ms_total % 1000;
    format!("{:02}:{:02}:{:02}.{:03}", h, m, s, ms)
}

/// 解析 `HH:MM:SS.mmm` / `HH:MM:SS` / 纯数字秒
///
/// 注意：纯小数（如 `12.5`）**不能**走冒号分支 —— 它含 `.` 但不含 `:`。
/// 这与 JS 侧「先用 `(\d+):(\d+):([\d.]+)` 正则匹配，失败再 parseFloat」等价。
pub fn parse_time(s: &str) -> Option<f64> {
    let s = s.trim();
    if !s.contains(':') {
        return s.parse().ok();
    }
    let (hms, frac) = match s.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (s, None),
    };
    let mut it = hms.split(':');
    let h: f64 = it.next()?.parse().ok()?;
    let m: f64 = it.next()?.parse().ok()?;
    let sec: f64 = it.next()?.parse().ok()?;
    let f: f64 = match frac {
        Some(b) => format!("0.{}", b).parse().ok()?,
        None => 0.0,
    };
    Some(h * 3600.0 + m * 60.0 + sec + f)
}

/// 生成 `.rdb` 字节
pub fn encode_rdb(samples: &[Sample], title: &str, poll_interval_ms: u32) -> Vec<u8> {
    let mut s = String::with_capacity(samples.len() * 180 + 256);
    s.push_str("{\"chartTitle\":");
    s.push_str(&json::escape(title));
    s.push_str(&format!(",\"count\":{}", samples.len()));
    s.push_str(",\"created_at\":\"\"");
    s.push_str(",\"data\":[");
    for (n, x) in samples.iter().enumerate() {
        if n > 0 {
            s.push(',');
        }
        s.push_str(&format!(
            "{{\"cc1\":{},\"cc2\":{},\"charge\":{},\"current\":{},\"d_minus\":{},\"d_plus\":{},\
             \"energy\":{},\"phone_power\":{},\"power\":{},\"temperature\":{},\"time\":{},\"voltage\":{}}}",
            json::fmt_num(x.cc1 as f64),
            json::fmt_num(x.cc2 as f64),
            json::fmt_num(x.ah as f64),
            json::fmt_num(x.i as f64),
            json::fmt_num(x.dm as f64),
            json::fmt_num(x.dp as f64),
            json::fmt_num(x.e as f64),
            json::fmt_num(x.phone_power as f64),
            json::fmt_num(x.p as f64),
            json::fmt_num(x.temp.unwrap_or(0.0) as f64),
            json::escape(&fmt_time(x.t)),
            json::fmt_num(x.v as f64),
        ));
    }
    s.push_str("],");
    let elapsed = samples.last().map(|x| (x.t * 1000.0).round() as u64).unwrap_or(0);
    s.push_str(&format!(
        "\"pollInterval\":{},\"stats\":{{\"elapsed_time\":{},\"total_read\":{}}},\
         \"type\":\"regular_data\",\"version\":1}}",
        poll_interval_ms,
        elapsed,
        samples.len()
    ));

    s.into_bytes().iter().map(|b| b ^ RDB_XOR).collect()
}

/// 解 `.rdb` 字节
pub fn decode_rdb(bytes: &[u8]) -> Result<Vec<Sample>, String> {
    if bytes.len() > MAX_RDB_BYTES {
        return Err(format!(
            "文件过大：{} 字节（上限 {}）",
            bytes.len(),
            MAX_RDB_BYTES
        ));
    }
    let txt: Vec<u8> = bytes.iter().map(|b| b ^ RDB_XOR).collect();
    let text = String::from_utf8(txt).map_err(|e| format!("XOR 后不是合法 UTF-8：{}", e))?;
    let root = json::parse(&text)?;
    let data = root
        .get("data")
        .and_then(|d| d.as_arr())
        .ok_or("缺少 data 数组")?;
    if data.len() > MAX_SAMPLES {
        return Err(format!(
            "采样点过多：{}（上限 {}）",
            data.len(),
            MAX_SAMPLES
        ));
    }

    let mut out = Vec::with_capacity(data.len());
    for (n, item) in data.iter().enumerate() {
        let t = item
            .string("time")
            .and_then(|s| parse_time(&s))
            .or_else(|| item.num("t"))
            .ok_or_else(|| format!("第 {} 条缺少 time", n))?;
        let v = item.num("voltage").ok_or_else(|| format!("第 {} 条缺少 voltage", n))?;
        let i = item.num("current").ok_or_else(|| format!("第 {} 条缺少 current", n))?;
        out.push(Sample {
            t,
            v: v as f32,
            i: i as f32,
            p: item.num("power").unwrap_or(v * i) as f32,
            ah: item.num("charge").unwrap_or(0.0) as f32,
            e: item.num("energy").unwrap_or(0.0) as f32,
            temp: item.num("temperature").map(|x| x as f32),
            dp: item.num("d_plus").unwrap_or(0.0) as f32,
            dm: item.num("d_minus").unwrap_or(0.0) as f32,
            cc1: item.num("cc1").unwrap_or(0.0) as f32,
            cc2: item.num("cc2").unwrap_or(0.0) as f32,
            phone_power: item.num("phone_power").unwrap_or(0.0) as f32,
        });
    }
    // 时间归零，方便看图
    if let Some(t0) = out.first().map(|x| x.t) {
        for x in &mut out {
            x.t -= t0;
        }
    }
    Ok(out)
}

/// 生成 CSV（带 BOM + CRLF，Excel 直接双击可读）
pub fn encode_csv(samples: &[Sample]) -> String {
    let mut s = String::with_capacity(samples.len() * 96 + 128);
    s.push('\u{FEFF}');
    s.push_str("时间,相对时间(s),电压(V),电流(A),功率(W),累计电量(Ah),累计能量(Wh),温度(℃),D+(V),D-(V),CC1(V),CC2(V),手机电量\r\n");
    for x in samples {
        s.push_str(&format!(
            "{},{:.3},{:.4},{:.4},{:.3},{:.5},{:.5},{},{:.4},{:.4},{:.4},{:.4},{:.1}\r\n",
            fmt_time(x.t),
            x.t,
            x.v,
            x.i,
            x.p,
            x.ah,
            x.e,
            match x.temp {
                Some(t) => format!("{:.1}", t),
                None => String::new(),
            },
            x.dp,
            x.dm,
            x.cc1,
            x.cc2,
            x.phone_power,
        ));
    }
    s
}

/// 解析 CSV（认表头，认不出就按「时间/电压/电流」前三列）
pub fn decode_csv(text: &str) -> Result<Vec<Sample>, String> {
    if text.len() > MAX_CSV_BYTES {
        return Err(format!("CSV 超过导入上限（{} MiB）", MAX_CSV_BYTES / 1024 / 1024));
    }
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let head = lines.next().ok_or("CSV 为空")?;
    let sep = if head.matches('\t').count() > head.matches(',').count() { '\t' } else { ',' };
    let cols: Vec<&str> = head.split(sep).map(|s| s.trim()).collect();
    let find = |pat: &[&str]| {
        cols.iter().position(|c| {
            let lc = c.to_lowercase();
            pat.iter().any(|p| lc.contains(&p.to_lowercase()))
        })
    };
    let mut i_t = find(&["相对时间", "时间", "time", "elapsed"]);
    let mut i_v = find(&["电压", "voltage", "volt"]);
    let mut i_i = find(&["电流", "current"]);
    let i_p = find(&["功率", "power"]);
    let i_a = find(&["容量", "capacity", "ah"]);
    let i_e = find(&["能量", "energy", "wh"]);
    let i_c = find(&["温度", "temp"]);
    let i_dp = find(&["d+", "d_plus"]);
    let i_dm = find(&["d-", "d_minus"]);
    let i_cc1 = find(&["cc1"]);
    let i_cc2 = find(&["cc2"]);
    let i_phone = find(&["手机电量", "phone_power"]);
    if i_v.is_none() {
        i_v = Some(1);
    }
    if i_i.is_none() {
        i_i = Some(2);
    }
    if i_t.is_none() {
        i_t = Some(0);
    }

    let num = |c: &[&str], idx: Option<usize>| -> Option<f64> {
        let k = idx?;
        c.get(k)?.trim().trim_matches('"').parse().ok()
    };

    let mut out = Vec::new();
    for line in lines {
        if out.len() >= MAX_SAMPLES {
            return Err(format!("CSV 超过采样点上限（{} 点）", MAX_SAMPLES));
        }
        let c: Vec<&str> = line.split(sep).collect();
        let v = match num(&c, i_v) {
            Some(v) => v,
            None => continue,
        };
        let i = match num(&c, i_i) {
            Some(v) => v,
            None => continue,
        };
        let t = c
            .get(i_t.unwrap_or(0))
            .and_then(|s| parse_time(s))
            .unwrap_or_else(|| out.len() as f64 * 0.1);
        let p = num(&c, i_p).unwrap_or(v * i);
        out.push(Sample {
            t,
            v: v as f32,
            i: i as f32,
            p: p as f32,
            ah: num(&c, i_a).unwrap_or(0.0) as f32,
            e: num(&c, i_e).unwrap_or(0.0) as f32,
            temp: num(&c, i_c).map(|x| x as f32),
            dp: num(&c, i_dp).unwrap_or(0.0) as f32,
            dm: num(&c, i_dm).unwrap_or(0.0) as f32,
            cc1: num(&c, i_cc1).unwrap_or(0.0) as f32,
            cc2: num(&c, i_cc2).unwrap_or(0.0) as f32,
            phone_power: num(&c, i_phone).unwrap_or(0.0) as f32,
        });
    }
    if out.is_empty() {
        return Err("CSV 里没解析出有效数据点".into());
    }
    if let Some(t0) = out.first().map(|x| x.t) {
        for x in &mut out {
            x.t -= t0;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn demo() -> Vec<Sample> {
        vec![
            Sample {
                t: 0.0,
                v: 4.943,
                i: 0.961,
                p: 4.75,
                ah: 0.000267,
                e: 0.00132,
                temp: Some(38.0),
                dp: 2.659,
                dm: 2.61,
                cc1: 0.447,
                cc2: 0.128,
                phone_power: 0.0,
            },
            Sample {
                t: 1.5,
                v: 4.941,
                i: 0.958,
                p: 4.73,
                ah: 0.000667,
                e: 0.00329,
                temp: Some(38.0),
                dp: 2.659,
                dm: 2.61,
                cc1: 0.447,
                cc2: 0.128,
                phone_power: 0.0,
            },
        ]
    }

    #[test]
    fn rdb_roundtrip() {
        let src = demo();
        let bytes = encode_rdb(&src, "RK-X3 测试", 20);
        // 应能 XOR 回合法 JSON
        let txt: Vec<u8> = bytes.iter().map(|b| b ^ RDB_XOR).collect();
        let txt = String::from_utf8(txt).expect("XOR 后应是 UTF-8");
        assert!(txt.starts_with("{\"chartTitle\":"), "头部不对：{}", &txt[..40]);
        assert!(txt.contains("\"type\":\"regular_data\""));
        assert!(txt.contains("\"version\":1"));

        let back = decode_rdb(&bytes).expect("应能解回");
        assert_eq!(back.len(), 2);
        assert!((back[0].v - 4.943).abs() < 0.001);
        assert!((back[0].i - 0.961).abs() < 0.001);
        assert_eq!(back[1].t, 1.5);
    }

    #[test]
    fn oversized_rdb_is_rejected() {
        let huge = vec![0u8; MAX_RDB_BYTES + 1];
        let e = decode_rdb(&huge).unwrap_err();
        assert!(e.contains("文件过大"), "{}", e);
    }

    #[test]
    fn csv_roundtrip() {
        let src = demo();
        let csv = encode_csv(&src);
        assert!(csv.starts_with('\u{FEFF}'), "应带 BOM 给 Excel");
        assert!(csv.contains("\r\n"), "应使用 CRLF");
        let back = decode_csv(&csv).expect("应能解回");
        assert_eq!(back.len(), 2);
        assert!((back[0].v - 4.943).abs() < 0.001);
        assert!(back[0].temp.unwrap() > 37.0);
    }

    #[test]
    fn oversized_csv_is_rejected() {
        let huge = "x".repeat(MAX_CSV_BYTES + 1);
        assert!(decode_csv(&huge).unwrap_err().contains("CSV 超过导入上限"));
    }

    #[test]
    fn time_format_and_parse() {
        assert_eq!(fmt_time(0.0), "00:00:00.000");
        assert_eq!(fmt_time(3661.5), "01:01:01.500");
        assert!((parse_time("01:01:01.500").unwrap() - 3661.5).abs() < 1e-6);
        assert!((parse_time("00:00:07").unwrap() - 7.0).abs() < 1e-6);
        assert!((parse_time("12.5").unwrap() - 12.5).abs() < 1e-6);
    }
}
