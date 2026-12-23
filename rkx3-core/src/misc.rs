//! SCP / VFC / UFCS 的档位区间解析
//!
//! 这三种协议的 0x15 数据段不是 PD 档位头结构，各有各的排布，必须单独解。
//! 全部小端。

use crate::tier::{u16_le, TierRow};

/// SCP（协议号 10）
///
/// ```text
/// [功率 u8]                        ← 仅 len>=13 时存在
/// [vmin u16] [vmax u16] [imin u16] [imax u16] [vstep u16] [istep u16]
/// ```
pub fn scp_range(a: &[u8]) -> Option<TierRow> {
    if a.len() < 12 {
        return None;
    }
    let has_pw = a.len() >= 13;
    let o = if has_pw { 1 } else { 0 };
    let vmin = u16_le(a, o) as u32;
    let vmax = u16_le(a, o + 2) as u32;
    let imin = u16_le(a, o + 4) as u32;
    let imax = u16_le(a, o + 6) as u32;
    let vs = {
        let v = u16_le(a, o + 8) as u32;
        if v == 0 { 100 } else { v }
    };
    let is = {
        let v = u16_le(a, o + 10) as u32;
        if v == 0 { 50 } else { v }
    };
    if !(vmax > vmin) || vmax > 30000 || imax < imin {
        return None;
    }
    let pw = if has_pw {
        a[0] as u32
    } else {
        ((vmax as f64 * imax as f64 / 1e5).round() / 10.0).round() as u32
    };

    let mut r = TierRow::base("可调");
    r.v = vmax.min(vmin.max(5000));
    r.i = imax;
    r.vmin = vmin;
    r.vmax = vmax;
    r.imin = 30.max(imin);
    r.imax = imax;
    r.adj = true;
    r.vs = vs;
    r.is = is;
    r.pw = Some(pw);
    r.w = pw as f32;
    Some(r)
}

/// VFC / VFCP（协议号 9）
///
/// 两种形态：
/// - `len>=10` 且字段像完整区间 → 四段区间
/// - 否则按「11V 档电流 + 20V 档电流」两段轨处理
pub fn vfc_range(a: &[u8]) -> Option<TierRow> {
    if a.len() < 6 {
        return None;
    }
    let pw_w = (u16_le(a, 0) as f64 / 10.0).round() as u32;

    if a.len() >= 10 {
        let vmin = u16_le(a, 2) as u32;
        let vmax = u16_le(a, 4) as u32;
        let cmin = u16_le(a, 6) as u32;
        let cmax = u16_le(a, 8) as u32;
        if vmin >= 3000 && vmax <= 30000 && vmax > vmin && cmin >= 1 && cmax >= cmin {
            let mut r = TierRow::base("可调");
            r.v = vmax.min(vmin.max(5000));
            r.i = cmax;
            r.vmin = vmin;
            r.vmax = vmax;
            r.imin = 30.max(cmin);
            r.imax = cmax;
            r.adj = true;
            r.vs = 20;
            r.is = 50;
            r.pw = Some(pw_w);
            r.w = pw_w as f32;
            return Some(r);
        }
    }

    let c11 = u16_le(a, 2) as u32;
    let c20 = u16_le(a, 4) as u32;
    let mut rails: Vec<[u32; 2]> = Vec::new();
    if (1..=10000).contains(&c11) {
        rails.push([11000, c11]);
    }
    if (1..=10000).contains(&c20) {
        rails.push([20000, c20]);
    }
    if rails.is_empty() {
        return None;
    }
    let mut r = TierRow::base("可调");
    r.v = 5000;
    r.i = rails[0][1];
    r.vmin = 5000;
    r.vmax = rails[rails.len() - 1][0];
    r.imin = 500;
    r.imax = rails[0][1];
    r.adj = true;
    r.vs = 20;
    r.is = 50;
    r.rail_i = Some(rails);
    r.pw = Some(pw_w);
    r.w = pw_w as f32;
    Some(r)
}

/// UFCS（协议号 8）：12 字节一组，可多组
///
/// ```text
/// [vmin u16] [vmax u16] [imin u16] [imax u16] [vstep u16] [istep u16]
/// ```
pub fn ufcs_tiers(a: &[u8]) -> Option<Vec<TierRow>> {
    if a.len() < 12 || a.len() % 12 != 0 {
        return None;
    }
    let cnt = a.len() / 12;
    let mut rows = Vec::new();
    for k in 0..cnt {
        let o = k * 12;
        let vmin = u16_le(a, o) as u32;
        let vmax = u16_le(a, o + 2) as u32;
        let imin = u16_le(a, o + 4) as u32;
        let imax = u16_le(a, o + 6) as u32;
        let vs = {
            let v = u16_le(a, o + 8) as u32;
            if v == 0 { 100 } else { v }
        };
        let is = {
            let v = u16_le(a, o + 10) as u32;
            if v == 0 { 50 } else { v }
        };
        if !(vmax > vmin) || vmax > 30000 || imax < imin {
            continue;
        }
        let mut r = TierRow::base(&if cnt > 1 { format!("U{}", k + 1) } else { "可调".to_string() });
        r.v = vmax.min(vmin.max(5000));
        r.i = imax;
        r.vmin = vmin;
        r.vmax = vmax;
        r.imin = 30.max(imin);
        r.imax = imax;
        r.adj = true;
        r.vs = vs;
        r.is = is;
        r.w = vmax as f32 / 1000.0 * imax as f32 / 1000.0;
        rows.push(r);
    }
    if rows.is_empty() {
        None
    } else {
        Some(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn le(v: u16) -> [u8; 2] {
        [(v & 0xFF) as u8, (v >> 8) as u8]
    }
    fn push16(out: &mut Vec<u8>, v: u16) {
        out.extend_from_slice(&le(v));
    }

    #[test]
    fn scp_with_power_byte() {
        let mut a = vec![65u8]; // 65W
        for v in [5000u16, 11000, 100, 5000, 100, 50] {
            push16(&mut a, v);
        }
        let r = scp_range(&a).expect("应能解析 SCP");
        assert_eq!((r.vmin, r.vmax), (5000, 11000));
        assert_eq!((r.imin, r.imax), (100, 5000));
        assert_eq!(r.pw, Some(65));
    }

    #[test]
    fn scp_rejects_bad_range() {
        let mut a = vec![];
        for v in [9000u16, 5000, 100, 5000, 100, 50] {
            push16(&mut a, v);
        }
        assert!(scp_range(&a).is_none(), "vmax<=vmin 应拒绝");
    }

    #[test]
    fn vfc_rails_form() {
        let mut a = vec![];
        for v in [1000u16, 3000, 5000, 0, 0] {
            push16(&mut a, v);
        }
        let r = vfc_range(&a).expect("应能解析 VFC 双轨");
        let rails = r.rail_i.as_ref().expect("应有 rail_i");
        assert_eq!(rails[0], [11000, 3000]);
        assert_eq!(rails[1], [20000, 5000]);
    }

    #[test]
    fn ufcs_two_groups() {
        let mut a = vec![];
        for v in [3300u16, 11000, 100, 5000, 20, 50, 3300, 21000, 100, 3000, 20, 50] {
            push16(&mut a, v);
        }
        let rows = ufcs_tiers(&a).expect("应解出 2 组");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].tag, "U1");
        assert_eq!(rows[1].tag, "U2");
        assert_eq!(rows[1].vmax, 21000);
    }

    #[test]
    fn ufcs_rejects_non_multiple_of_12() {
        assert!(ufcs_tiers(&[0u8; 13]).is_none());
    }
}
