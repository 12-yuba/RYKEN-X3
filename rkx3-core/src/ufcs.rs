//! UFCS（T/TAF 083-2021）帧解码
//!
//! 与 PD 完全不同的协议栈：
//! - 单端 UART 115200 8N1，帧前可能有若干 `0xAA` Training 前导
//! - **CRC-8**：poly `0x29`、init `0`、MSB first；**只覆盖「消息头 + 主体」，不含 Training**
//! - 消息头（§7.2.2）：`bit15-13` 设备地址(1=SRC 2=SNK 3=CAB) · `bit12-9` 消息编号 ·
//!   `bit8-3` 协议版本 · `bit2-0` 类型(0=控制 1=数据 2=自定义)
//!
//! ⚠ 实测充电头会把版本字段填成 `2` / `17` 等非标准值，
//!   所以**解码不能按 `ver === 1` 硬卡**（旧实现因此整包丢弃）。

use crate::fmt;
use crate::pd::Field;

/// CRC-8：poly 0x29（X8+X5+X3+1），init 0，MSB first
pub fn crc8(bytes: &[u8]) -> u8 {
    let mut c: u8 = 0;
    for &b in bytes {
        c ^= b;
        for _ in 0..8 {
            c = if c & 0x80 != 0 {
                (c << 1) ^ 0x29
            } else {
                c << 1
            };
        }
    }
    c
}

/// 控制命令名（type = 0）
pub const UFCS_CTRL: [&str; 16] = [
    "Ping",
    "ACK",
    "NCK",
    "Accept",
    "Soft_Reset",
    "Power_Ready",
    "Get_Output_Capabilities",
    "Get_Source_Info",
    "Get_Sink_Info",
    "Get_Cable_Info",
    "Get_Device_Info",
    "Get_Error_Info",
    "Detect_Cable_Info",
    "Start_Cable_Detect",
    "End_Cable_Detect",
    "Exit_UFCS_Mode",
];

/// 数据命令名（type = 1）
pub fn data_name(cmd: u8) -> Option<&'static str> {
    Some(match cmd {
        0x01 => "Output_Capabilities",
        0x02 => "Request",
        0x03 => "Source_Information",
        0x04 => "Sink_Information",
        0x05 => "Cable_Information",
        0x06 => "Device_Information",
        0x07 => "Error_Information",
        0x08 => "Config_Watchdog",
        0x09 => "Refuse",
        0x0A => "Verify_Request",
        0x0B => "Verify_Response",
        0xFF => "Test_Request",
        _ => return None,
    })
}

/// 设备地址（消息头 bit15-13）
pub fn addr_name(addr: u8) -> Option<&'static str> {
    match addr {
        1 => Some("SRC"),
        2 => Some("SNK"),
        3 => Some("CAB"),
        _ => None,
    }
}

/// 异常位（表 22，bit0 起，共 15 位）
pub const UFCS_ERRBIT: [&str; 15] = [
    "输出OVP",
    "输出UVP",
    "输出OCP",
    "输出SCP",
    "USB接口OTP",
    "设备/电池OTP",
    "CC OVP",
    "D- OVP",
    "D+ OVP",
    "输入OVP",
    "输入UVP",
    "漏电流超标",
    "输入掉电",
    "CRC异常关闭输出",
    "看门狗溢出",
];

/// 拒绝原因（表 24 bit7-0）
pub fn refuse_reason(rc: u8) -> Option<&'static str> {
    Some(match rc {
        0x01 => "无法识别的命令或数据",
        0x02 => "不支持的命令或数据",
        0x03 => "设备忙，暂无法响应",
        0x04 => "请求的电压/电流/功率超出范围",
        0x05 => "其它原因",
        _ => return None,
    })
}

fn hex_upper(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{:02X}", x))
        .collect::<Vec<_>>()
        .join(" ")
}

fn hx(n: u32, w: usize) -> String {
    format!("0x{:0width$X}", n, width = w)
}

fn volts(mv: u32) -> String {
    format!("{} V", fmt::fixed(mv as f64 / 1000.0, 2))
}
fn amps(ma: u32) -> String {
    format!("{} A", fmt::fixed(ma as f64 / 1000.0, 2))
}

/// 帧长（含 CRC，不含 Training）：控制 4 / 数据 5+len / 自定义 6+len
pub fn frame_len(b: &[u8], off: usize) -> Option<usize> {
    if b.len() < off + 4 {
        return None;
    }
    let h = ((b[off] as u16) << 8) | b[off + 1] as u16;
    match h & 7 {
        0 => Some(4),
        1 => {
            let len = *b.get(off + 3)? as usize;
            Some(5 + len)
        }
        2 => {
            let len = *b.get(off + 4)? as usize;
            Some(6 + len)
        }
        _ => None,
    }
}

/// 数据消息字段表（§7.2.4，全部先高字节后低字节）
pub fn fields(cmd: u8, d: &[u8]) -> Vec<Field> {
    let mut out: Vec<Field> = Vec::new();
    if d.is_empty() {
        return out;
    }
    let u16_at = |i: usize| -> u32 {
        if i + 1 < d.len() {
            (((d[i] as u32) << 8) | d[i + 1] as u32) & 0xFFFF
        } else {
            0
        }
    };
    let u32_at = |i: usize| -> u32 {
        if i + 3 < d.len() {
            ((d[i] as u32) << 24) | ((d[i + 1] as u32) << 16) | ((d[i + 2] as u32) << 8) | d[i + 3] as u32
        } else {
            0
        }
    };

    match cmd {
        0x01 => {
            // Output_Capabilities：8B/模式，1~15 档
            let n = (d.len() / 8).min(15);
            if n == 0 {
                out.push(("数据".into(), "(空)".into()));
                return out;
            }
            for i in 0..n {
                let p = &d[i * 8..i * 8 + 8];
                let mode = p[0] >> 4;
                let istep = ((p[0] >> 1) & 7) + 1;
                let vstep = if p[0] & 1 != 0 { 20 } else { 10 };
                let vmax = u16_at(i * 8 + 1) * 10;
                let vmin = u16_at(i * 8 + 3) * 10;
                let imax = u16_at(i * 8 + 5) * 10;
                let imin = p[7] as u32 * 10;
                out.push((
                    format!("输出模式 {}", if mode != 0 { mode as u32 } else { (i + 1) as u32 }),
                    format!(
                        "{}–{} / {}–{} · 步进 {} mV / {} mA",
                        volts(vmin),
                        volts(vmax),
                        amps(imin),
                        amps(imax),
                        vstep,
                        istep as u32 * 10
                    ),
                ));
            }
        }
        0x02 => {
            // Request：bit63-60 模式号，bit31-16 电压，bit15-0 电流
            if d.len() < 8 {
                out.push(("数据".into(), hex_upper(d)));
                return out;
            }
            let mode = d[0] >> 4;
            let mv = u16_at(4) * 10;
            let ma = u16_at(6) * 10;
            out.push((
                "输出模式".into(),
                format!("模式 {}", if mode != 0 { mode.to_string() } else { "?".into() }),
            ));
            out.push(("请求电压".into(), volts(mv)));
            out.push(("请求电流".into(), amps(ma)));
            out.push((
                "请求功率".into(),
                format!("{} W", fmt::fixed(mv as f64 * ma as f64 / 1e6, 2)),
            ));
        }
        0x03 | 0x04 => {
            if d.len() < 8 {
                out.push(("数据".into(), hex_upper(d)));
                return out;
            }
            let t1 = d[1];
            let t2 = d[3];
            out.push((
                if cmd == 0x03 { "内部温度" } else { "电池温度" }.into(),
                if t1 != 0 { format!("{} ℃", t1 as i32 - 50) } else { "无数据".into() },
            ));
            out.push((
                "USB 接口温度".into(),
                if t2 != 0 { format!("{} ℃", t2 as i32 - 50) } else { "无数据".into() },
            ));
            out.push((
                if cmd == 0x03 { "输出电压" } else { "电池电压" }.into(),
                volts(u16_at(4) * 10),
            ));
            out.push((
                if cmd == 0x03 { "输出电流" } else { "充电电流" }.into(),
                amps(u16_at(6) * 10),
            ));
        }
        0x05 => {
            if d.len() < 8 {
                out.push(("数据".into(), hex_upper(d)));
                return out;
            }
            out.push(("线缆厂家 ID".into(), hx(u16_at(0), 4)));
            out.push(("电子标签厂家 ID".into(), hx(u16_at(2), 4)));
            out.push(("线缆阻抗".into(), format!("{} mΩ", u16_at(4))));
            out.push(("最大承载电压".into(), format!("{} V", d[6])));
            out.push(("最大承载电流".into(), format!("{} A", d[7])));
        }
        0x06 => {
            if d.len() < 8 {
                out.push(("数据".into(), hex_upper(d)));
                return out;
            }
            out.push(("设备厂家 ID".into(), hx(u16_at(0), 4)));
            out.push(("协议芯片厂家 ID".into(), hx(u16_at(2), 4)));
            out.push(("硬件版本".into(), hx(u16_at(4), 4)));
            out.push(("软件版本".into(), hx(u16_at(6), 4)));
        }
        0x07 => {
            if d.len() < 4 {
                out.push(("数据".into(), hex_upper(d)));
                return out;
            }
            let w = u32_at(0);
            let on: Vec<&str> = UFCS_ERRBIT
                .iter()
                .enumerate()
                .filter(|(i, _)| (w >> i) & 1 != 0)
                .map(|(_, s)| *s)
                .collect();
            out.push((
                "异常状态".into(),
                if on.is_empty() { "正常".to_string() } else { on.join(" / ") },
            ));
            out.push(("原始标志".into(), hx(w, 8)));
        }
        0x08 => {
            if d.len() < 2 {
                out.push(("数据".into(), hex_upper(d)));
                return out;
            }
            let ms = u16_at(0);
            out.push((
                "看门狗溢出".into(),
                if ms != 0 { format!("{} ms", ms) } else { "关闭".to_string() },
            ));
        }
        0x09 => {
            if d.len() < 4 {
                out.push(("数据".into(), hex_upper(d)));
                return out;
            }
            let w = u32_at(0);
            let rc = (w & 0xFF) as u8;
            out.push(("被拒消息编号".into(), format!("No{}", (w >> 24) & 0xF)));
            out.push((
                "被拒消息类型".into(),
                match (w >> 16) & 7 {
                    0 => "控制",
                    1 => "数据",
                    2 => "自定义",
                    _ => "—",
                }
                .to_string(),
            ));
            out.push(("被拒命令".into(), hx((w >> 8) & 0xFF, 2)));
            out.push((
                "拒绝原因".into(),
                refuse_reason(rc).map(|s| s.to_string()).unwrap_or_else(|| hx(rc as u32, 2)),
            ));
        }
        0x0A => {
            out.push(("密钥编号".into(), hx(d[0] as u32, 2)));
            out.push(("随机数".into(), hex_upper(&d[1.min(d.len())..])));
        }
        0x0B => {
            let a = d.len().min(32);
            out.push(("加密数据".into(), hex_upper(&d[..a])));
            if d.len() > 32 {
                out.push(("随机数".into(), hex_upper(&d[32..])));
            }
        }
        0xFF => {
            if d.len() < 2 {
                out.push(("数据".into(), hex_upper(d)));
                return out;
            }
            let w = u16_at(0);
            out.push((
                "电压精度测试".into(),
                if (w >> 14) & 1 != 0 { "开（电流可超 10%）" } else { "关" }.to_string(),
            ));
            out.push((
                "目标设备".into(),
                match (w >> 11) & 7 {
                    1 => "SRC",
                    2 => "SNK",
                    3 => "CAB",
                    _ => "—",
                }
                .to_string(),
            ));
            out.push((
                "目标消息类型".into(),
                match (w >> 8) & 7 {
                    0 => "控制",
                    1 => "数据",
                    2 => "自定义",
                    _ => "—",
                }
                .to_string(),
            ));
            out.push(("目标消息编号".into(), hx(w & 0xFF, 2)));
        }
        _ => out.push(("数据".into(), hex_upper(d))),
    }
    out
}

/// 一行摘要
pub fn summary(cmd: u8, d: &[u8], fields: &[Field]) -> String {
    let pick = |prefix: &str| -> String {
        fields
            .iter()
            .find(|(k, _)| k.starts_with(prefix))
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    match cmd {
        0x01 => {
            // ★ 不要从 fields 的显示串里反向截取区间 —— `–` 是 3 字节 UTF-8，
            //   按字节偏移切片会落在字符中间并 panic（正常帧就能触发）。
            //   这里直接从数据段按 8 字节一组重算。
            let n = d.len() / 8;
            if n == 0 {
                return String::new();
            }
            let u16b = |o: usize| -> u32 { (((d[o] as u32) << 8) | d[o + 1] as u32) * 10 };
            let vmax = |i: usize| u16b(i * 8 + 1);
            let vmin = |i: usize| u16b(i * 8 + 3);
            let mut out = format!("{} 档", n);
            out.push_str(&format!(" · {}–{}", volts(vmin(0)), volts(vmax(0))));
            if n > 1 {
                out.push_str(&format!(" … {}", volts(vmax(n - 1))));
            }
            out
        }
        0x02 => format!(
            "{} / {}",
            pick("请求电压").replace(' ', ""),
            pick("请求电流").replace(' ', "")
        ),
        0x03 => format!(
            "{} / {}",
            pick("输出电压").replace(' ', ""),
            pick("输出电流").replace(' ', "")
        ),
        0x04 => format!(
            "{} / {}",
            pick("电池电压").replace(' ', ""),
            pick("充电电流").replace(' ', "")
        ),
        0x05 => format!("{} · {}", pick("线缆阻抗"), pick("最大承载电流")),
        0x07 => pick("异常状态"),
        0x08 => pick("看门狗溢出"),
        0x09 => pick("拒绝原因"),
        _ => String::new(),
    }
}

/// 解析结果
#[derive(Debug, Clone, PartialEq)]
pub struct UfcsFrame {
    pub frame_type: u8,
    pub addr: u8,
    pub addr_txt: &'static str,
    pub num: u8,
    pub ver: u8,
    pub ver_txt: String,
    pub cmd: Option<u8>,
    pub msg: String,
    pub msg_short: String,
    pub crc_ok: bool,
    pub crc_calc: u8,
    /// Training 前导字节（可能为空）
    pub training: Vec<u8>,
    /// 帧体（消息头之后、CRC 之前）
    pub body: Vec<u8>,
    /// 原始帧（不含 Training）
    pub raw: Vec<u8>,
    pub fields: Vec<Field>,
    pub notes: Vec<String>,
}

/// 从可能带 Training 的原始字节里解一帧
pub fn try_parse(b: &[u8]) -> Option<UfcsFrame> {
    if b.is_empty() {
        return None;
    }
    let mut off = 0usize;
    while off < b.len() && b[off] == 0xAA {
        off += 1;
    }
    if b.len() < off + 4 {
        return None;
    }
    let h = ((b[off] as u16) << 8) | b[off + 1] as u16;
    let ftype = (h & 7) as u8;
    let addr = ((h >> 13) & 7) as u8;
    let num = ((h >> 9) & 0xF) as u8;
    let ver = ((h >> 3) & 0x3F) as u8;
    let addr_txt = addr_name(addr)?;
    if ftype > 2 {
        return None;
    }
    let flen = frame_len(b, off)?;
    if off + flen > b.len() {
        return None;
    }
    let m = &b[off..off + flen];
    let crc_calc = crc8(&m[..m.len() - 1]);
    let crc_ok = crc_calc == m[m.len() - 1];
    let body = &m[2..m.len() - 1];

    let mut msg = "保留".to_string();
    let mut msg_short = String::new();
    let mut fields: Vec<Field> = Vec::new();
    let mut cmd: Option<u8> = None;
    let mut summ = String::new();

    match ftype {
        0 => {
            let c = body[0];
            cmd = Some(c);
            msg = UFCS_CTRL
                .get(c as usize)
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("控制 {}", hx(c as u32, 2)));
            msg_short = msg.clone();
            fields = vec![("控制命令".into(), format!("{}（{}）", msg, hx(c as u32, 2)))];
        }
        1 => {
            let c = body[0];
            cmd = Some(c);
            msg = data_name(c)
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("数据 {}", hx(c as u32, 2)));
            msg_short = msg.clone();
            let d = &body[2..];
            fields = fields_of(c, d);
            summ = summary(c, d, &fields);
        }
        _ => {
            let vid = ((body[0] as u32) << 8) | body[1] as u32;
            msg = format!("厂家自定义 {}", hx(vid, 4));
            msg_short = "自定义".into();
            fields = vec![
                ("厂家 ID".into(), hx(vid, 4)),
                ("数据".into(), hex_upper(&body[3.min(body.len())..])),
            ];
        }
    }

    let tail = &b[off + flen..];
    let mut notes: Vec<String> = Vec::new();
    if !summ.is_empty() {
        notes.push(summ);
    }
    if !crc_ok {
        notes.push(format!("CRC-8 不符（应为 {}）", hx(crc_calc as u32, 2)));
    }
    if ftype == 2 {
        notes.push("自定义消息不参与标准解码".into());
    }
    if !tail.is_empty() {
        notes.push(format!("附加 {}", hex_upper(tail)));
    }

    Some(UfcsFrame {
        frame_type: ftype,
        addr,
        addr_txt,
        num,
        ver,
        ver_txt: if ver == 1 {
            "V1.0".to_string()
        } else {
            format!("{}（非标准值）", hx(ver as u32, 2))
        },
        cmd,
        msg,
        msg_short,
        crc_ok,
        crc_calc,
        training: b[..off].to_vec(),
        body: body.to_vec(),
        raw: m.to_vec(),
        fields,
        notes,
    })
}

// 与 `fields` 同名会撞，这里给一个别名入口
fn fields_of(cmd: u8, d: &[u8]) -> Vec<Field> {
    fields(cmd, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc8_known() {
        // 参考实现：init 0 / poly 0x29 / MSB first
        assert_eq!(crc8(&[]), 0);
        assert_eq!(crc8(&[0x00]), 0);
        assert_eq!(crc8(&[0x01]), 0x29);
    }

    #[test]
    fn frame_len_by_type() {
        // 控制：type=0
        let ctrl = [0x00, 0x00, 0x00, 0x00];
        assert_eq!(frame_len(&ctrl, 0), Some(4));
        // 数据：type=1，len 在 [3]
        let data = [0x00, 0x01, 0x02, 0x05, 0, 0, 0, 0, 0, 0];
        assert_eq!(frame_len(&data, 0), Some(10));
        // 自定义：type=2，len 在 [4]
        let cust = [0x00, 0x02, 0, 0, 0x03, 0, 0, 0, 0];
        assert_eq!(frame_len(&cust, 0), Some(9));
    }

    #[test]
    fn training_prefix_is_skipped() {
        // 构造：AA AA + 头 + 命令 + CRC
        let mut f = vec![0xAA, 0xAA];
        let h: u16 = (1 << 13) | (1 << 3); // addr=SRC, type=0, ver=1
        f.push((h >> 8) as u8);
        f.push((h & 0xFF) as u8);
        f.push(0x00); // cmd = Ping
        let c = crc8(&f[2..]);
        f.push(c);
        let r = try_parse(&f).expect("应能解析");
        assert_eq!(r.addr, 1);
        assert_eq!(r.addr_txt, "SRC");
        assert_eq!(r.training.len(), 2);
        assert!(r.crc_ok, "CRC 应通过");
        assert_eq!(r.msg, "Ping");
    }

    #[test]
    fn bad_crc_reported_not_dropped() {
        let mut f = vec![0x00, 0x00]; // addr=0 非法 → None
        assert!(try_parse(&f).is_none());
        f[0] = 0x40; // addr = 2 (SNK)
        f.push(0x00);
        f.push(0xFF); // 故意错 CRC
        let r = try_parse(&f).expect("结构对就应返回帧");
        assert!(!r.crc_ok);
        assert!(r.notes.iter().any(|n| n.contains("CRC-8 不符")));
    }

    #[test]
    fn non_standard_version_not_rejected() {
        // 实测充电头会填 ver=2 / 17，绝不能因此丢包
        let mut f = vec![0x00, 0x00];
        let h: u16 = (2 << 13) | (17 << 3); // addr=SNK, ver=17, type=0
        f[0] = (h >> 8) as u8;
        f[1] = (h & 0xFF) as u8;
        f.push(0x01); // ACK
        let c = crc8(&f[..3]);
        f.push(c);
        let r = try_parse(&f).expect("非标准版本也应解析");
        assert_eq!(r.ver, 17);
        assert!(r.ver_txt.contains("非标准值"));
        assert_eq!(r.msg, "ACK");
    }

    /// 构造一条 type=1 的数据帧（含 CRC），`data` 为命令字节之后的主体
    fn data_frame(cmd: u8, payload: &[u8]) -> Vec<u8> {
        let mut f = Vec::new();
        let h: u16 = (1 << 13) | (1 << 3) | 1; // addr=SRC, ver=1, type=1
        f.push((h >> 8) as u8);
        f.push((h & 0xFF) as u8);
        f.push(cmd);
        f.push(payload.len() as u8); // 数据长度
        f.extend_from_slice(payload);
        // 消息头 + 命令 + 长度 + 主体 → CRC（frames_len = 5 + len）
        let c = crc8(&f);
        f.push(c);
        f
    }

    /// 回归：正常 Output_Capabilities 曾因 `–`（3 字节 UTF-8）按字节切片而 panic
    #[test]
    fn output_capabilities_summary_does_not_panic() {
        for n in [1usize, 2, 3, 15] {
            let mut body = vec![0u8; n * 8];
            for i in 0..n {
                let o = i * 8;
                body[o] = 0x01; // mode=0, vstep=20mV
                body[o + 1] = 0x00; // vmax = 0x0064 *10 = 1000mV? 用下面赋值
                body[o + 2] = 0x64; // vmax = 100*10 = 1000 → 1.00V
                body[o + 3] = 0x00;
                body[o + 4] = 0x32; // vmin = 50*10 = 500mA→0.50V
                body[o + 5] = 0x01;
                body[o + 6] = 0x2C; // imax = 300*10 = 3000mA
                body[o + 7] = 0x0A; // imin = 10*10 = 100mA
            }
            let f = data_frame(0x01, &body);
            let r = try_parse(&f).unwrap_or_else(|| panic!("{} 档 Output_Capabilities 应能解析", n));
            assert!(r.crc_ok);
            let s = r
                .notes
                .iter()
                .find(|x| x.contains("档"))
                .unwrap_or_else(|| panic!("{} 档应生成摘要，notes={:?}", n, r.notes));
            assert!(s.contains("–"), "摘要应含区间：{}", s);
        }
    }

    /// 回归：截断/畸形数据也不能 panic
    #[test]
    fn malformed_inputs_never_panic() {
        for len in 0..40usize {
            let mut f = data_frame(0x01, &vec![0x7Fu8; len]);
            // 把 CRC 也删掉一部分，制造截断
            for cut in [0usize, 1, 2, 5] {
                if f.len() > cut {
                    f.truncate(f.len() - cut);
                }
                let _ = try_parse(&f);
            }
            // 还原
            f = data_frame(0x01, &vec![0x7Fu8; len]);
            let _ = try_parse(&f);
        }
    }
}
