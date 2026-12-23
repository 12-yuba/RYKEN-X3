//! 帧层：CRC16、组帧、拆帧、同步头定位
//!
//! 协议：`AA | LEN | CMD | payload | CRC16(BE)`（下行）
//!       `55 | LEN | CMD | data    | CRC16(BE)`（上行）
//!
//! 两条**实测得到**的硬约束（见 `docs/01-帧格式实测.md`）：
//!
//! 1. **同步头偏移不固定**。
//!    - Win32 `ReadFile` 返回 65 字节：`[0]` = Report ID（0x00），同步头在 `[1]`；
//!    - hidapi / node-hid 的 `data` 事件返回 64 字节：同步头在 `[0]`。
//!    所以绝不能写死偏移，必须在前 2 字节里搜索。
//!
//! 2. **`LEN` 是整帧字节数**（含 AA/LEN/CMD/data/CRC）。这条在历史上被踩过三次。

/// CRC16 多项式（非标准 CCITT，切勿用现成实现替换）
pub const CRC_POLY: u16 = 0x2507;
/// CRC16 初值
pub const CRC_INIT: u16 = 0x11;

/// 下行帧同步头
pub const SYNC_DOWN: u8 = 0xAA;
/// 上行帧同步头
pub const SYNC_UP: u8 = 0x55;

/// 计算 CRC16：poly 0x2507 / init 0x11 / MSB first / **结果 +1** / 不反转。
///
/// 与固件 `RykenUsb.crc16` 同源，上下行同一算法。
#[inline]
pub fn crc16(bytes: &[u8]) -> u16 {
    let mut crc: u16 = CRC_INIT;
    for &b in bytes {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ CRC_POLY
            } else {
                crc << 1
            };
        }
    }
    crc.wrapping_add(1)
}

/// 组下行帧。`payload` 不含 CMD。
///
/// 例：`build(0x06, &[0x01])` → `AA 06 06 01 A6 97`
pub fn build(cmd: u8, payload: &[u8]) -> Vec<u8> {
    let len = payload.len() + 5;
    debug_assert!(len <= u8::MAX as usize, "帧长超过 255，协议不支持");
    let mut raw = Vec::with_capacity(len);
    raw.push(SYNC_DOWN);
    raw.push(len as u8);
    raw.push(cmd);
    raw.extend_from_slice(payload);
    let c = crc16(&raw);
    raw.push((c >> 8) as u8);
    raw.push(c as u8);
    raw
}

/// 拆出的一帧（借用原始缓冲区）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame<'a> {
    /// 同步头在缓冲区里的偏移（0 = hidapi/node-hid，1 = Win32 ReadFile）
    pub sync_off: usize,
    /// `LEN` 字段（整帧字节数）
    pub len: usize,
    /// 同步头字节：0x55 上行 / 0xAA 下行
    pub sync: u8,
    /// 命令字
    pub cmd: u8,
    /// 数据段（不含同步头/LEN/CMD/CRC）；`len` 越界时为空
    pub data: &'a [u8],
    /// CRC 是否通过。`LEN` 越界时恒为 false
    pub crc_ok: bool,
}

impl Frame<'_> {
    #[inline]
    pub fn is_up(&self) -> bool {
        self.sync == SYNC_UP
    }
    #[inline]
    pub fn is_down(&self) -> bool {
        self.sync == SYNC_DOWN
    }
}

/// 在缓冲区前 `search` 个字节里找同步头。
///
/// 只在前 2 字节里找是刻意的：抓包实测同步头只会落在 `[0]`（hidapi）或 `[1]`（ReadFile），
/// 往后搜会把帧里的数据字节误当同步头。
#[inline]
pub fn find_sync(buf: &[u8]) -> Option<(usize, u8)> {
    for (i, &b) in buf.iter().take(2).enumerate() {
        if b == SYNC_UP || b == SYNC_DOWN {
            return Some((i, b));
        }
    }
    None
}

/// 拆帧。`LEN` 与缓冲区长度不符时仍返回帧，但 `crc_ok = false`、`data` 截断到可用范围。
pub fn split(buf: &[u8]) -> Option<Frame<'_>> {
    let (off, sync) = find_sync(buf)?;
    if buf.len() < off + 4 {
        return None;
    }
    let len = buf[off + 1] as usize;
    let cmd = buf[off + 2];

    // LEN 至少要能装下 同步头+LEN+CMD+CRC = 5
    if len < 5 {
        return Some(Frame { sync_off: off, len, sync, cmd, data: &[], crc_ok: false });
    }
    let end = off + len;
    if end > buf.len() {
        // 帧被截断：数据段按实际可用长度给，CRC 判失败
        let avail = buf.len().saturating_sub(off + 3);
        return Some(Frame {
            sync_off: off,
            len,
            sync,
            cmd,
            data: &buf[off + 3..off + 3 + avail],
            crc_ok: false,
        });
    }

    let data = &buf[off + 3..end - 2];
    let want = ((buf[end - 2] as u16) << 8) | buf[end - 1] as u16;
    let crc_ok = crc16(&buf[off..end - 2]) == want;
    Some(Frame { sync_off: off, len, sync, cmd, data, crc_ok })
}

/// 组 START 帧：`AA 0C FF "ready" b1 b2 CRC`
///
/// `b1 b2` **必须**取自本次会话 INFO 回帧的 `raw[22..23]`（相对同步头）。
/// 实测同一台设备不同时刻取值不同（`71 86` / `86 EB`），写死必然失败。
pub fn start_frame(b1: u8, b2: u8) -> Vec<u8> {
    build(0xFF, &[0x72, 0x65, 0x61, 0x64, 0x79, b1, b2])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 文档与实测双重记录过的已知帧，逐字节校验
    #[test]
    fn known_frames() {
        let cases: &[(u8, &[u8], &[u8])] = &[
            (0x00, &[0x1A, 0x0A, 0x09, 0x0B, 0x0F], &[0xAA, 0x0A, 0x00, 0x1A, 0x0A, 0x09, 0x0B, 0x0F, 0x5A, 0x45]),
            (0x06, &[0x01], &[0xAA, 0x06, 0x06, 0x01, 0xA6, 0x97]),
            (0x03, &[0x00, 0x00], &[0xAA, 0x07, 0x03, 0x00, 0x00, 0xE7, 0xB0]),
            (0x04, &[0x01], &[0xAA, 0x06, 0x04, 0x01, 0x86, 0x60]),
            (0x05, &[0x01], &[0xAA, 0x06, 0x05, 0x01, 0x04, 0xB9]),
            (0x15, &[0x01], &[0xAA, 0x06, 0x15, 0x01, 0x27, 0xF8]),
        ];
        for (cmd, payload, want) in cases {
            assert_eq!(&build(*cmd, payload)[..], *want, "cmd 0x{:02X} 组帧不一致", cmd);
        }
    }

    #[test]
    fn start_frame_matches_capture() {
        // 2026-12-13 17:52 实测：INFO 回帧 raw[22..23] = 71 86
        assert_eq!(
            start_frame(0x71, 0x86),
            vec![0xAA, 0x0C, 0xFF, 0x72, 0x65, 0x61, 0x64, 0x79, 0x71, 0x86, 0x65, 0x85]
        );
        // 2026-12-09 16:35 抓包：raw[22..23] = 86 EB
        assert_eq!(
            start_frame(0x86, 0xEB),
            vec![0xAA, 0x0C, 0xFF, 0x72, 0x65, 0x61, 0x64, 0x79, 0x86, 0xEB, 0xB0, 0x8B]
        );
    }

    #[test]
    fn split_handles_both_offsets() {
        // 真机 0x20 帧的前 34 字节（整帧长度，CRC 覆盖前 32 字节）
        let up: [u8; 34] = [
            0x55, 0x22, 0x20, 0x40, 0x9E, 0x2D, 0x0E, 0x3F, 0x76, 0x26, 0x26, 0x0A, 0x63, 0x0A, 0x32,
            0x01, 0xBD, 0x00, 0x7B, 0x00, 0x26, 0x00, 0x00, 0x15, 0x00, 0x00, 0x00, 0x00, 0x2E, 0xE0,
            0x06, 0x86, 0x71, 0xB1,
        ];
        let f = split(&up).expect("应能拆出帧");
        assert_eq!((f.sync_off, f.cmd, f.len), (0, 0x20, 0x22));
        assert!(f.crc_ok, "0x20 帧 CRC 应通过（覆盖帧体 32 字节）");

        // 前面补一个 Report ID，同步头落到 [1]
        let mut with_id = vec![0x00u8];
        with_id.extend_from_slice(&up);
        let f2 = split(&with_id).expect("带 Report ID 也要能拆");
        assert_eq!((f2.sync_off, f2.cmd), (1, 0x20));
        assert!(f2.crc_ok);
    }

    #[test]
    fn split_rejects_non_frame() {
        assert!(split(&[0x00, 0x00, 0x00, 0x00]).is_none());
        assert!(split(&[]).is_none());
    }
}
