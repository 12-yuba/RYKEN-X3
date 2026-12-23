//! 0x00 设备信息帧
//!
//! 结构（相对同步头）：
//! ```text
//! [0]    0x55
//! [1]    LEN = 0x1A (26)
//! [2]    0x00
//! [3]    帧序号（00/01 交替）
//! [4..21]  设备标识 / 校准数据
//! [22..23] ★ 启动参数（START 帧要回填的 b1 b2）
//! [24..25] CRC16(BE)，覆盖 [0..23]
//! ```
//!
//! ★ 启动参数**每次会话都可能不同**。实测同一台设备：
//!   - 2026-12-09 16:35 → `86 EB`
//!   - 2026-12-13 17:52 → `71 86`
//! 所以必须每次连接现取，不能写死 `"32"`，也不能写死某次实测值。

use crate::frame::{split, Frame};

/// 启动参数在 INFO 回帧里的偏移（相对同步头）
pub const START_PARAM_OFF: usize = 22;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Info {
    /// 设备 SN（解码后）
    pub sn: String,
    /// 原始 26 字节（相对同步头）
    pub raw: Vec<u8>,
    /// 启动参数；回帧不足 24 字节时为 None
    pub start_params: Option<(u8, u8)>,
    /// CRC 是否通过
    pub crc_ok: bool,
}

/// SN 三段解码（2026-12-11 修正：SN 可能含英文字符）
///
/// 1. 全部可打印且**含字母** → 直接当 ASCII
/// 2. 每个半字节都在 0–9 → 按 BCD 拼 8 位数字
/// 3. 其它 → 大写十六进制 8 位
///
/// 三条都返回非空，保证「总有一个说得通的名字」，不会出现空 SN。
pub fn decode_sn(b: &[u8], i: usize) -> String {
    if b.len() < i + 20 {
        return String::new();
    }
    let by = &b[i + 16..i + 20];

    let printable = by.iter().all(|&v| (0x20..=0x7E).contains(&v));
    let has_alpha = by
        .iter()
        .any(|&v| (0x41..=0x5A).contains(&v) || (0x61..=0x7A).contains(&v));
    if printable && has_alpha {
        let s: String = by
            .iter()
            .map(|&v| v as char)
            .collect::<String>()
            .trim()
            .to_string();
        return s;
    }

    let mut bcd = String::with_capacity(8);
    let mut is_bcd = true;
    for &v in by {
        let (hi, lo) = (v >> 4, v & 0x0F);
        if hi > 9 || lo > 9 {
            is_bcd = false;
            break;
        }
        bcd.push(char::from(b'0' + hi));
        bcd.push(char::from(b'0' + lo));
    }
    if is_bcd {
        return bcd;
    }

    by.iter().map(|v| format!("{:02X}", v)).collect()
}

impl Info {
    /// 从完整报告解析。
    ///
    /// ★ `raw` 只取**声明帧长**内的字节，不把 HID 报告尾部填充算进来 ——
    ///   否则启动参数/诊断数据会随报告包装方式变化。
    pub fn parse(buf: &[u8]) -> Option<Info> {
        let f: Frame<'_> = split(buf)?;
        if f.cmd != 0x00 || !f.is_up() {
            return None;
        }
        let i = f.sync_off;
        let len = f.len;
        if len < 20 {
            return None;
        }
        let end = i + len;
        if end > buf.len() {
            return None; // 帧被截断
        }
        let raw = buf[i..end].to_vec();
        let start_params = if raw.len() >= START_PARAM_OFF + 2 {
            Some((raw[START_PARAM_OFF], raw[START_PARAM_OFF + 1]))
        } else {
            None
        };
        Some(Info { sn: decode_sn(buf, i), raw, start_params, crc_ok: f.crc_ok })
    }

    /// 官方 x86 app.exe 的设备信息界面和 Android `RykenBle.onInfoFrame` 都从
    /// 0x00 INFO 帧取固件版本：相对 0x55 同步头的字节 21。
    ///
    /// x86 官方公式：`V{byte/100}.{byte%100:02}`（例如 0xCA=202 → V2.02）。
    /// Android 同字节，并在 byte21 为 1..99、byte20 为 100..254 时把两字节
    /// 视作对调做兼容；正常帧（含本项目的真机样本）无需该兜底。
    /// 0 和 255 在 Android 端视为无版本；我们也返回 None 让 UI 显示 —。
    pub fn software_version(&self) -> Option<String> {
        let byte = *self.raw.get(21)?;
        if byte == 0 || byte == 255 {
            return None;
        }
        Some(format!("V{}.{:02}", byte / 100, byte % 100))
    }

    /// x86 官方 `checkDevice` 同步解析的硬件版本：字节 20，
    /// 格式 `V{byte/10}.{byte%10}`（真机样本 0x0E=14 → V1.4）。
    pub fn hardware_version(&self) -> Option<String> {
        let byte = *self.raw.get(20)?;
        if byte == 0 || byte == 255 {
            return None;
        }
        Some(format!("V{}.{}", byte / 10, byte % 10))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-13 17:52 真机 INFO 回帧（64B，sync@0）
    const REAL: [u8; 64] = [
        0x55, 0x1A, 0x00, 0x00, 0x10, 0x30, 0xB8, 0x0C, 0x74, 0x80, 0x40, 0x00, 0x07, 0x8C, 0x94, 0x16,
        0x25, 0x07, 0x01, 0x20, 0x0E, 0xCA, 0x71, 0x86, 0x94, 0x0B, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    #[test]
    fn parses_real_info() {
        let i = Info::parse(&REAL).expect("真机 INFO 应能解析");
        assert!(i.crc_ok, "INFO 帧 CRC 必须通过");
        assert_eq!(i.start_params, Some((0x71, 0x86)), "本会话启动参数应为 71 86");
        assert_eq!(i.software_version().as_deref(), Some("V2.02"), "byte21=0xCA");
        assert_eq!(i.hardware_version().as_deref(), Some("V1.4"), "byte20=0x0E");
    }

    #[test]
    fn firmware_and_hardware_version_follow_official_info_offsets() {
        let mut b = REAL;
        b[20] = 0x0A; // hardware raw 10 -> V1.0
        b[21] = 120; // software raw 120 -> V1.20 (x86 formula)
        let i = Info::parse(&b).unwrap();
        assert_eq!(i.software_version().as_deref(), Some("V1.20"));
        assert_eq!(i.hardware_version().as_deref(), Some("V1.0"));

        b[21] = 14; // x86 formats <100 as V0.14; Android fmtVer would say V1.4
        assert_eq!(Info::parse(&b).unwrap().software_version().as_deref(), Some("V0.14"));

        b[21] = 0;
        assert_eq!(Info::parse(&b).unwrap().software_version(), None);
        b[21] = 255;
        assert_eq!(Info::parse(&b).unwrap().software_version(), None);
        b[21] = 202;
        b[20] = 255;
        assert_eq!(Info::parse(&b).unwrap().hardware_version(), None);
    }

    #[test]
    fn sn_decode_three_paths() {
        let mut b = vec![0u8; 26];
        b[0] = 0x55;
        b[17..21].copy_from_slice(&[0x52, 0x4B, 0x32, 0x41]); // "RK2A"
        assert_eq!(decode_sn(&b, 1), "RK2A");

        b[17..21].copy_from_slice(&[0x20, 0x20, 0x20, 0x20]); // BCD 20202020
        assert_eq!(decode_sn(&b, 1), "20202020");

        b[17..21].copy_from_slice(&[0xAB, 0xCD, 0xEF, 0x01]); // 十六进制兜底
        assert_eq!(decode_sn(&b, 1), "ABCDEF01");
    }

    #[test]
    fn short_len_with_padding_is_rejected() {
        let mut buf = vec![0u8; 64];
        buf[0] = 0x55;
        buf[1] = 12; // 声明 12 字节，后面全是填充
        buf[2] = 0x00;
        assert!(Info::parse(&buf).is_none(), "LEN=12 应拒绝");

        buf[1] = 26;
        assert!(Info::parse(&buf).is_some(), "LEN=26 应接受");
    }

    #[test]
    fn raw_is_limited_to_declared_len() {
        let i = Info::parse(&REAL).expect("真机 INFO");
        assert_eq!(i.raw.len(), 0x1A, "raw 应正好是声明长度 26，不含报告填充");
    }

    #[test]
    fn rejects_meas_frame() {
        let mut b = REAL;
        b[2] = 0x20;
        assert!(Info::parse(&b).is_none());
    }
}
