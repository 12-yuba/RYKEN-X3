//! 0x20 测量帧解析
//!
//! 布局（索引相对同步头 `i`，见 `docs/01-帧格式实测.md`）：
//!
//! | 偏移 | 类型 | 含义 |
//! |---|---|---|
//! | i+3..6  | f32 **BE** | VBUS (V) |
//! | i+7..10 | f32 BE     | IBUS (A) |
//! | i+11..12| u16 BE     | D+ (mV) |
//! | i+13..14| u16 BE     | D− (mV) |
//! | i+15..16| u16 BE     | CC1 (mV) |
//! | i+17..18| u16 BE     | CC2 (mV) |
//! | i+19..20| u16 BE     | 温度 (℃) |
//! | i+21..22| u16 BE     | 手机电量（>100 则 ÷10） |
//! | i+23    | u8         | 协议号（LEN≥33） |
//! | i+24    | u8         | `pdnum<<4 \| rdoid`（LEN≥33） |
//! | i+25    | u8         | `rdotype<<4 \| rdolen`（LEN≥34） |
//! | base    | u16×3      | pdmax / ufcsV / ufcsA；LEN≥34 时 base=26，LEN=33 时 base=25 |
//!
//! ⚠ **VBUS/IBUS 是大端 float32**。按小端解会得到 1e-38 量级垃圾值。
//! ⚠ 帧尾（报告最后一个字节）是**每帧 +1 的滚动序号**，可用于精确统计丢帧率。

use crate::frame::{split, Frame};

/// 设备原始输出速率（实测 245–254 Hz，硬件固定）
pub const NOMINAL_HZ: f32 = 250.0;

#[derive(Debug, Clone, PartialEq)]
pub struct Meas {
    pub vbus: f32,
    pub ibus: f32,
    pub power: f32,
    pub dp: f32,
    pub dm: f32,
    pub cc1: f32,
    pub cc2: f32,
    pub temp: f32,
    pub battery: f32,
    /// 协议号（LEN≥33 才有，否则 0）
    pub proto: u8,
    pub pd_count: u8,
    pub rdo_idx: u8,
    pub rdo_type: u8,
    pub rdo_len: u8,
    pub pd_max: u16,
    pub ufcs_v: u16,
    pub ufcs_a: u16,
    /// 帧内 `LEN` 字段（27/33/34 都是合法值）
    pub frame_len: u8,
    /// 报告尾部滚动序号（缓冲区最后一个字节）
    pub seq: Option<u8>,
    /// CRC 是否通过。**旧实现完全不校验 0x20 的 CRC，这里补上**
    pub crc_ok: bool,
}

#[inline]
fn u16_be(b: &[u8], o: usize) -> u16 {
    ((b[o] as u16) << 8) | b[o + 1] as u16
}

#[inline]
fn f32_be(b: &[u8], o: usize) -> f32 {
    f32::from_bits(
        ((b[o] as u32) << 24)
            | ((b[o + 1] as u32) << 16)
            | ((b[o + 2] as u32) << 8)
            | b[o + 3] as u32,
    )
}

impl Meas {
    /// 从完整报告（64B hidapi 或 65B ReadFile）解析。
    ///
    /// ★ 字段读取严格限制在**声明的 `LEN`** 之内，而不是 `buf.len()`。
    ///   HID 报告后面常有填充，若按 `buf.len()` 判断，一条 `LEN=5` 的短帧
    ///   会被填充"撑"成合法测量帧。
    pub fn parse(buf: &[u8]) -> Option<Meas> {
        let f: Frame<'_> = split(buf)?;
        if f.cmd != 0x20 || !f.is_up() {
            return None;
        }
        let i = f.sync_off;
        let len = f.len;
        // 该消息最低需要读到 i+22（电量），即 LEN >= 23
        if len < 23 {
            return None;
        }
        let end = i + len;
        if end > buf.len() {
            return None; // 帧被截断
        }

        let vbus = f32_be(buf, i + 3);
        let ibus = f32_be(buf, i + 7);
        if !vbus.is_finite() || !ibus.is_finite() {
            return None;
        }

        let mut battery = if len >= 25 { u16_be(buf, i + 21) as f32 } else { 0.0 };
        if battery > 100.0 {
            battery /= 10.0;
        }

        let mut m = Meas {
            vbus,
            ibus,
            power: vbus * ibus,
            dp: u16_be(buf, i + 11) as f32 / 1000.0,
            dm: u16_be(buf, i + 13) as f32 / 1000.0,
            cc1: u16_be(buf, i + 15) as f32 / 1000.0,
            cc2: u16_be(buf, i + 17) as f32 / 1000.0,
            temp: u16_be(buf, i + 19) as f32,
            battery,
            proto: 0,
            pd_count: 0,
            rdo_idx: 0,
            rdo_type: 0,
            rdo_len: 0,
            pd_max: 0,
            ufcs_v: 0,
            ufcs_a: 0,
            frame_len: len as u8,
            // 序号在**完整报告**的最后一个字节；短输入（只有主帧）不提供，
            // 否则会把 CRC 低字节误当序号。
            seq: if buf.len() >= 64 { buf.last().copied() } else { None },
            crc_ok: f.crc_ok,
        };

        let ext34 = len >= 34 && end >= i + 32;
        let ext33 = !ext34 && len >= 33 && end >= i + 31;
        if ext34 || ext33 {
            m.proto = buf[i + 23];
            let pd = buf[i + 24];
            m.pd_count = pd >> 4;
            m.rdo_idx = pd & 0x0F;
            if ext34 {
                let po = buf[i + 25];
                m.rdo_type = po >> 4;
                m.rdo_len = po & 0x0F;
            }
            let base = if ext34 { 26 } else { 25 };
            if end >= i + base + 6 {
                m.pd_max = u16_be(buf, i + base);
                m.ufcs_v = u16_be(buf, i + base + 2);
                m.ufcs_a = u16_be(buf, i + base + 4);
            }
        }
        Some(m)
    }
}

/// 帧长 → 是否扩展帧（用于 UI 上区分新旧固件）
pub fn is_extended(frame_len: u8) -> bool {
    frame_len >= 33
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-13 18:20 真机实测帧（负载接在输出口）
    /// 原始 hex：`55 22 20 40 9E 2D 0E 3F 76 26 26 0A 63 0A 32 01 BD ...`
    const REAL: [u8; 64] = [
        0x55, 0x22, 0x20, 0x40, 0x9E, 0x2D, 0x0E, 0x3F, 0x76, 0x26, 0x26, 0x0A, 0x63, 0x0A, 0x32, 0x01,
        0xBD, 0x00, 0x7B, 0x00, 0x26, 0x00, 0x00, 0x15, 0x00, 0x00, 0x00, 0x00, 0x2E, 0xE0, 0x06, 0x86,
        0x71, 0xB1, 0x00, 0x00, 0xB1, 0xF7, 0x00, 0x08, 0x43, 0x00, 0x00, 0x00, 0x73, 0xF9, 0x00, 0x08,
        0x03, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x40, 0xE8, 0x49, 0x00, 0x20, 0xDF, 0x76, 0x06, 0x01,
    ];

    #[test]
    fn parses_real_frame() {
        let m = Meas::parse(&REAL).expect("真机帧应能解析");
        assert_eq!(m.frame_len, 0x22);
        assert!(m.crc_ok, "0x20 帧带 CRC，必须校验通过");
        assert!(
            (m.temp - 38.0).abs() < 0.01,
            "温度应为 38℃（帧内 i+19..20 = 00 26），实得 {}",
            m.temp
        );
        assert_eq!(m.seq, Some(0x01));
    }

    #[test]
    fn short_len_with_padding_is_rejected() {
        // 声明 LEN=5，后面用零填满 64 字节 —— 不能被"撑"成合法测量帧
        let mut buf = vec![0u8; 64];
        buf[0] = 0x55;
        buf[1] = 5;
        buf[2] = 0x20;
        assert!(Meas::parse(&buf).is_none(), "LEN=5 应拒绝");

        // LEN=22（差一个字节到电量）也应拒绝
        buf[1] = 22;
        assert!(Meas::parse(&buf).is_none(), "LEN=22 应拒绝");

        // LEN=23 是最小可接受长度
        buf[1] = 23;
        buf[23] = 0; // 填充
        assert!(Meas::parse(&buf).is_some(), "LEN=23 应接受");
    }

    #[test]
    fn truncated_frame_is_rejected() {
        // 声明 34 字节但只给 30 字节 → 截断，应拒绝
        let mut buf = REAL.to_vec();
        buf.truncate(30);
        assert!(Meas::parse(&buf).is_none(), "截断帧应拒绝");
    }

    #[test]
    fn seq_only_from_full_report() {
        // 完整报告（>=64B）才提供序号
        let m = Meas::parse(&REAL).expect("真机帧");
        assert_eq!(m.seq, Some(0x01));

        // 只给主帧（34B）→ 不提供序号，避免把 CRC 低字节当序号
        let short = &REAL[..34];
        let m2 = Meas::parse(short).expect("仅主帧也应能解析");
        assert_eq!(m2.seq, None, "短输入不应给出序号");
    }

    #[test]
    fn rejects_non_meas() {
        assert!(Meas::parse(&[0x00, 0x00, 0x00, 0x00]).is_none());
    }
}
