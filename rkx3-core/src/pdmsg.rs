//! PD **消息级**解析：Source_Info / Manufacturer_Info / Battery_Capabilities /
//! Country_Info / VDM
//!
//! 这些属于「数据消息」或「扩展消息」，payload 是 Data Block 而非 PDO 列表，
//! 所以不能走 [`crate::pd::pdo_info`]。
//!
//! ★ VID/PID 的归属必须分清（规范 §6.1.5 原文）：
//!   - Discover Identity 回应（VDM）      → 线缆 / Port Partner 本身
//!   - Source_Capabilities_Extended       → 源端 Port
//!   - Sink_Capabilities_Extended         → 受电端 Port
//!   - Manufacturer_Info（Table 6.66）    → **Battery manufacturer**
//!
//! 所以同一套 VID 在不同消息里指向不同实体，`SVID_NAME` 与 `VENDOR_NAME`
//! 必须分开维护，不能混用。

use crate::pd::{Field, ObjInfo};

#[inline]
#[allow(dead_code)]
fn f2(x: f32) -> String {
    format!("{:.2}", x)
}
#[inline]
fn fmt1<T: Into<f64>>(x: T) -> String {
    crate::fmt::fixed(x.into(), 1)
}

/// USB-IF 分配的厂商 VID（§6.1.5，与 USB 设备描述符一致）
pub fn vendor_name(vid: u16) -> &'static str {
    match vid {
        0x2717 => "Xiaomi 小米",
        0x8087 => "Intel 英特尔",
        0x05AC => "Apple 苹果",
        0x04E8 => "Samsung 三星",
        0x18D1 => "Google 谷歌",
        0x12D1 => "Huawei 华为",
        0x22D9 => "OPPO",
        0x2A70 => "OnePlus 一加",
        0x0BB4 => "HTC",
        0x0FCE => "Sony Mobile 索尼移动",
        0x054C => "Sony 索尼",
        0x05C6 => "Qualcomm 高通",
        0x0CF3 => "Qualcomm Atheros",
        0x0E8D => "MediaTek 联发科",
        0x0BDA => "Realtek 瑞昱",
        0x0451 => "Texas Instruments TI",
        0x0483 => "STMicroelectronics 意法半导体",
        0x04B4 => "Cypress 赛普拉斯",
        0x1D6B => "Linux Foundation",
        0x046D => "Logitech 罗技",
        0x056A => "Wacom",
        0x1532 => "Razer 雷蛇",
        0x0B05 => "ASUS 华硕",
        0x17EF => "Lenovo 联想",
        0x152E => "Lenovo 联想（较新）",
        0x03F0 => "HP 惠普",
        0x103C => "HP 惠普（旧）",
        0x413C => "Dell 戴尔",
        0x045E => "Microsoft 微软",
        0x291A => "Anker 安克",
        0x2BCF => "Anker 安克（较新）",
        0x256A => "Baseus 倍思",
        0x0AF8 => "Belkin 贝尔金",
        0x2E3C => "Rykend",
        0x152D => "JMicron 智微",
        0x174C => "ASMedia 祥硕",
        0x2109 => "VIA Labs 威锋",
        0x05E3 => "Genesys Logic 创惟",
        _ => "",
    }
}

/// VDM 里的 Standard/Vendor ID（标识**扩展模式**的提供方）
pub fn svid_name(svid: u16) -> &'static str {
    match svid {
        0x05AC => "Apple",
        0x04E8 => "Samsung",
        0x18D1 => "Google",
        0x0BDA => "Realtek",
        0x05C6 => "Qualcomm",
        0x0E8D => "MediaTek",
        0x17EF => "Lenovo",
        0x03F0 => "HP",
        0x045E => "Microsoft",
        0x2E3C => "Rykend",
        0x0B05 => "ASUS",
        0x1D5C => "Anker",
        0x291A => "Anker",
        0x256A => "Baseus",
        _ => "",
    }
}

fn port_type(t: u32) -> &'static str {
    if t != 0 {
        "Guaranteed Capability Port（固定能力）"
    } else {
        "Managed Capability Port（能力可变）"
    }
}

/// Source_Info（§6.4.10，Table 6.29 / 6.30）—— 这是**数据消息**（type=11），含 2 个 SIDO
///
/// ```text
/// SIDO1：31 PortType  23..16 MaxPDP(1W)  15..8 PresentPDP(1W)  7..0 ReportedPDP(1W)
/// SIDO2：31 PortType  30 DPS            17..9 MaxPDP(0.5W)     8..0 GuaranteedPDP(0.5W)
/// ```
///
/// ★ 规范特别说明：Source_Info 的 PDP 用 RoundDown 到 1W，
///   而 Sink_Capabilities_Extended 用 RoundUp —— 同一物理值前者报 7W 后者报 8W。
pub fn source_info_blocks(objs: &[u32]) -> Vec<ObjInfo> {
    if objs.is_empty() {
        return vec![];
    }
    let s1 = objs[0];
    let pt1 = port_type((s1 >> 31) & 1);
    let max1 = (s1 >> 16) & 0xFF;
    let f1: Vec<Field> = vec![
        ("对象".into(), "SIDO1（Source Info Data Object 1）".into()),
        ("Port Type".into(), pt1.to_string()),
        ("Port Maximum PDP".into(), format!("{} W（1W 步进）", max1)),
        ("Port Present PDP".into(), format!("{} W（当前实际可供给）", (s1 >> 8) & 0xFF)),
        ("Port Reported PDP".into(), format!("{} W（本次 Source_Cap 实际申报值）", s1 & 0xFF)),
    ];
    let title1 = format!("{} · 最大 {}W", pt1.split('（').next().unwrap_or(pt1), max1);
    let mut out = vec![ObjInfo {
        tag: "SIDO1",
        title: title1,
        w: max1 as f32,
        fields: f1,
    }];

    if objs.len() >= 2 {
        let s2 = objs[1];
        let dps = (s2 >> 30) & 1;
        let max2 = ((s2 >> 9) & 0x1FF) as f32 * 0.5;
        let guar = (s2 & 0x1FF) as f32 * 0.5;
        let f2v: Vec<Field> = vec![
            ("对象".into(), "SIDO2（Source Info Data Object 2）".into()),
            ("Port Type".into(), port_type((s2 >> 31) & 1).into()),
            (
                "DPS Port".into(),
                if dps != 0 {
                    "是（动态功率源，此时 Port Type 应为 Managed）"
                } else {
                    "否"
                }
                .into(),
            ),
            ("Port Maximum PDP".into(), format!("{} W（0.5W 步进）", fmt1(max2))),
            ("Port Guaranteed PDP".into(), format!("{} W（保证可供给）", fmt1(guar))),
        ];
        out.push(ObjInfo {
            tag: "SIDO2",
            title: format!("保证 {}W / 最大 {}W", fmt1(guar), fmt1(max2)),
            w: max2,
            fields: f2v,
        });
    }
    out
}

/// Manufacturer_Info（§6.5.8，Table 6.66）
///
/// `Byte0..1` VID / `2..3` PID / `4..N` 以 null 结尾的 ASCII（0..21 字符）
///
/// ★ 这才是「报厂商/型号」的那条消息，且这里的 VID 是**电池厂商**的 USB-IF VID。
pub fn manufacturer_info(blk: &[u8]) -> ObjInfo {
    if blk.len() < 4 {
        return ObjInfo {
            tag: "MFInfo",
            title: format!("数据不完整（{}B）", blk.len()),
            w: 0.0,
            fields: vec![(
                "说明".into(),
                "Manufacturer_Info 至少需要 VID(2B) + PID(2B)".into(),
            )],
        };
    }
    let u16_at = |i: usize| (blk[i] as u16) | ((blk[i + 1] as u16) << 8);
    let vid = u16_at(0);
    let pid = u16_at(2);

    let raw = &blk[4..];
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let mut s = String::new();
    for &b in &raw[..end] {
        if (0x20..0x7F).contains(&b) {
            s.push(b as char);
        }
    }
    let s = s.trim().to_string();

    let mut fields: Vec<Field> = Vec::new();
    let vn = vendor_name(vid);
    fields.push((
        "VID（电池/设备厂商）".into(),
        if vn.is_empty() {
            format!("0x{:04X}", vid)
        } else {
            format!("0x{:04X}（{}）", vid, vn)
        },
    ));
    if vid == 0xFFFF {
        fields.push((
            "PID".into(),
            "0x0000（规范：无 VID 时 VID=FFFFh 且 PID 必为 0000h）".into(),
        ));
    } else {
        fields.push((
            "PID（厂商自定产品号）".into(),
            if pid == 0 {
                format!("0x{:04X}（厂商未细分公司产品）", pid)
            } else {
                format!("0x{:04X}", pid)
            },
        ));
    }
    fields.push((
        "Manufacturer String".into(),
        if s.is_empty() { "（空）".to_string() } else { s.clone() },
    ));
    if s.to_lowercase().contains("not supported") {
        fields.push((
            "含义".into(),
            "对端不支持该查询（Get_Manufacturer_Info 的目标或序号无法识别）".into(),
        ));
    }
    let title = if !s.is_empty() {
        s
    } else if !vn.is_empty() {
        vn.to_string()
    } else {
        format!("VID 0x{:04X}", vid)
    };
    ObjInfo { tag: "MFInfo", title, w: 0.0, fields }
}

/// Battery_Capabilities（§6.5.6，Table 6.64 BCDB，9 字节）
///
/// `0..1` VID `2..3` PID `4..5` DesignCapacity(0.1Wh) `6..7` LastFullCharge(0.1Wh)
/// `8` BatteryType（bit0 = 无效电池引用）
pub fn battery_cap_info(blk: &[u8]) -> ObjInfo {
    if blk.len() < 9 {
        return ObjInfo {
            tag: "BCDB",
            title: format!("数据不完整（{}B / 需 9B）", blk.len()),
            w: 0.0,
            fields: vec![(
                "说明".into(),
                "Battery Capability Data Block 长度不足；可能被分块截断".into(),
            )],
        };
    }
    let u16_at = |i: usize| (blk[i] as u16) | ((blk[i + 1] as u16) << 8);
    let vid = u16_at(0);
    let pid = u16_at(2);
    let design = u16_at(4);
    let full = u16_at(6);
    let cap_txt = |v: u16| -> String {
        if v == 0 {
            "电池不存在".into()
        } else if v == 0xFFFF {
            "未知".into()
        } else {
            format!("{} Wh", fmt1(v as f32 * 0.1))
        }
    };
    let mut fields: Vec<Field> = Vec::new();
    let vn = vendor_name(vid);
    fields.push((
        "VID（电池厂商）".into(),
        if vn.is_empty() {
            format!("0x{:04X}", vid)
        } else {
            format!("0x{:04X}（{}）", vid, vn)
        },
    ));
    fields.push(("PID（厂商自定产品号）".into(), format!("0x{:04X}", pid)));
    fields.push(("Battery Design Capacity".into(), cap_txt(design)));
    fields.push(("Last Full Charge Capacity".into(), cap_txt(full)));
    if blk[8] & 1 != 0 {
        fields.push((
            "Battery Type".into(),
            "⚠ 电池引用无效（Get_Battery_Cap 请求的序号不存在）".into(),
        ));
    }
    let title = if full != 0 && full != 0xFFFF {
        format!("满充 {}Wh", fmt1(full as f32 * 0.1))
    } else if design != 0 && design != 0xFFFF {
        format!("设计 {}Wh", fmt1(design as f32 * 0.1))
    } else {
        "容量未知".into()
    };
    ObjInfo { tag: "BCDB", title, w: 0.0, fields }
}

/// 3 字母国家码按 5bit/字母塞进 15 位（A=1 从低位起）
pub fn country_code_str(v: u16) -> String {
    let mut out = String::new();
    for k in 0..3 {
        let c = (v >> (k * 5)) & 0x1F;
        out.push(if (1..=26).contains(&c) {
            char::from(b'A' + c as u8 - 1)
        } else {
            '?'
        });
    }
    out
}

/// Country_Info（§6.5.14）
///
/// 单条 CBDB：`Byte0..1` 国家码（位打包）/ `Byte2` SIDO 数 / 随后每 SIDO 4 字节
pub fn country_info_blocks(blk: &[u8]) -> Vec<ObjInfo> {
    if blk.len() < 2 {
        return vec![ObjInfo {
            tag: "CBDB",
            title: "数据不完整".into(),
            w: 0.0,
            fields: vec![("说明".into(), "Country Info 数据块长度不足".into())],
        }];
    }
    let mut out = Vec::new();
    let mut p = 0usize;
    while p + 2 <= blk.len() {
        let cc = country_code_str((blk[p] as u16) | ((blk[p + 1] as u16) << 8));
        let n = if p + 2 < blk.len() { blk[p + 2] } else { 0 };
        let mut fields: Vec<Field> = vec![
            ("Country Code".into(), cc.clone()),
            ("SIDO 数量".into(), n.to_string()),
        ];
        p += 3;
        let mut k = 0u8;
        while k < n && p + 4 <= blk.len() {
            let v = (blk[p] as u32)
                | ((blk[p + 1] as u32) << 8)
                | ((blk[p + 2] as u32) << 16)
                | ((blk[p + 3] as u32) << 24);
            let idx = k + 1;
            fields.push((
                format!("SIDO{} Port Type", idx),
                if (v >> 31) & 1 != 0 { "Guaranteed" } else { "Managed" }.into(),
            ));
            fields.push((format!("SIDO{} Max PDP", idx), format!("{} W", (v >> 16) & 0xFF)));
            fields.push((format!("SIDO{} Present PDP", idx), format!("{} W", (v >> 8) & 0xFF)));
            fields.push((format!("SIDO{} Reported PDP", idx), format!("{} W", v & 0xFF)));
            p += 4;
            k += 1;
        }
        out.push(ObjInfo {
            tag: "CBDB",
            title: format!("国家/地区 {} · {} 个 SIDO", cc, n),
            w: 0.0,
            fields,
        });
        if n == 0 {
            break; // 防死循环
        }
    }
    if out.is_empty() {
        vec![ObjInfo {
            tag: "CBDB",
            title: "无可解析条目".into(),
            w: 0.0,
            fields: vec![("说明".into(), "数据块格式不符".into())],
        }]
    } else {
        out
    }
}

const VDM_CMD: [&str; 7] = [
    "",
    "Discover Identity",
    "Discover SVIDs",
    "Discover Modes",
    "Enter Mode",
    "Exit Mode",
    "Attention",
];
const VDM_PROD: [&str; 8] = [
    "非 UFP",
    "Hub",
    "Peripheral",
    "PSD",
    "无效",
    "AMA",
    "无效",
    "无效",
];
const CABLE_PROD: [&str; 8] = [
    "非 Cable Plug/VPD",
    "无效",
    "无效",
    "Passive Cable",
    "Active Cable",
    "无效",
    "VCONN Powered USB Device",
    "无效",
];
const DFP_PROD: [&str; 8] = [
    "非 DFP", "PDUSB Hub", "PDUSB Host", "Power Brick", "Alternate Mode Controller",
    "无效", "无效", "无效",
];

/// VDM（Vendor Defined Message）
///
/// USB PD R3.3 Table 6.33: SVID[31:16], Structured[15], Major[14:13], Minor[12:11],
/// object position[10:8], command type[7:6], command[4:0].
pub fn vdm_info(objs: &[u32]) -> Option<ObjInfo> {
    vdm_info_with_sop(objs, false)
}

/// VDM解析。SOP' 的 ID Header 产品类型使用 Cable Plug/VPD 位域表。
pub fn vdm_info_with_sop(objs: &[u32], sop_prime: bool) -> Option<ObjInfo> {
    let v = *objs.first()?;
    let svid = (v >> 16) as u16;
    let structured = (v >> 15) & 1;
    let nm = svid_name(svid);
    let svid_txt = if nm.is_empty() {
        format!("0x{:04X}", svid)
    } else {
        format!("{} (0x{:04X})", nm, svid)
    };

    let mut fields: Vec<Field> = vec![
        (
            "VDM Type".into(),
            if structured != 0 { "Structured（结构化）" } else { "Unstructured（非结构化）" }.into(),
        ),
        ("SVID".into(), svid_txt.clone()),
    ];
    if structured == 0 {
        return Some(ObjInfo {
            tag: "VDM",
            title: format!("非结构化 · {}", svid_txt),
            w: 0.0,
            fields,
        });
    }

    let cmd = v & 0x1F;
    let cmd_type = (v >> 6) & 0x03;
    let pos = (v >> 8) & 0x07;
    let major = (v >> 13) & 0x03;
    let minor = (v >> 11) & 0x03;
    let cmd_name = VDM_CMD
        .get(cmd as usize)
        .copied()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("命令 {}", cmd));
    fields.push((
        "命令".into(),
        format!("{}（{}）", cmd_name, ["REQ", "ACK", "NAK", "BUSY"][cmd_type as usize]),
    ));
    let version = if major >= 2 {
        "invalid major (receiver uses 2.x)".to_string()
    } else if major == 0 {
        "1.0 (legacy)".to_string()
    } else if cmd >= 16 {
        format!("2.x · SVID-defined minor {}", minor)
    } else {
        match (major, minor) {
            (1, 0) => "2.0".to_string(),
            (1, 1) => "2.1".to_string(),
            (1, 2 | 3) => "invalid minor (reserved by PD 3.3)".to_string(),
            _ => "invalid encoding".to_string(),
        }
    };
    fields.push(("版本".into(), format!("Major {} · Minor {}（VDM {}）", major, minor, version)));
    if (4..=6).contains(&cmd) {
        fields.push(("Object Position".into(), pos.to_string()));
    }

    // Discover Identity 的后续 VDO：ID Header 里的 USB-IF Vendor ID + 产品类型
    if cmd == 1 && cmd_type == 1 && objs.len() >= 2 {
        let idh = objs[1];
        let vid = (idh & 0xFFFF) as u16;
        // R3.3 Tables 6.34-6.37 give distinct SOP and SOP' product categories.
        let ptype = ((idh >> 27) & 0x7) as usize;
        let vn = svid_name(vid);
        fields.push((
            "USB Vendor ID".into(),
            if vn.is_empty() {
                format!("0x{:04X}", vid)
            } else {
                format!("0x{:04X}（{}）", vid, vn)
            },
        ));
        fields.push((
            "Product Type".into(),
            if sop_prime { CABLE_PROD.get(ptype) } else { VDM_PROD.get(ptype) }
                .copied().unwrap_or("类型").to_string(),
        ));
        if !sop_prime {
            fields.push(("USB Host capable".into(), ((idh >> 31) & 1 != 0).to_string()));
            fields.push(("USB Device capable".into(), ((idh >> 30) & 1 != 0).to_string()));
            let dfp_type = ((idh >> 23) & 0x7) as usize;
            fields.push(("DFP Product Type".into(), DFP_PROD.get(dfp_type).copied().unwrap_or("无效").to_string()));
        }
        if objs.len() >= 4 {
            let pr = objs[3];
            fields.push((
                "bcdDevice".into(),
                format!("{:04X}", pr & 0xFFFF),
            ));
            fields.push(("USB Product ID".into(), format!("0x{:04X}", pr >> 16)));
        }
    }
    Some(ObjInfo {
        tag: "VDM",
        title: format!("{} · {}", cmd_name, svid_txt),
        w: 0.0,
        fields,
    })
}

/// 列表用单行摘要
pub fn decode_vdm(objs: &[u32]) -> String {
    decode_vdm_with_sop(objs, false)
}

pub fn decode_vdm_with_sop(objs: &[u32], sop_prime: bool) -> String {
    match vdm_info_with_sop(objs, sop_prime) {
        None => String::new(),
        Some(i) => i
            .fields
            .iter()
            .take(4)
            .map(|(k, v)| format!("{}: {}", k, v))
            .collect::<Vec<_>>()
            .join(" · "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_info_two_sido() {
        let s1 = (1u32 << 31) | (100 << 16) | (95 << 8) | 95;
        let s2 = (1u32 << 31) | (200 << 9) | 180;
        let r = source_info_blocks(&[s1, s2]);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].tag, "SIDO1");
        assert_eq!(r[0].title, "Guaranteed Capability Port · 最大 100W");
        assert_eq!(r[1].tag, "SIDO2");
        assert!(r[1].title.contains("保证 90.0W"), "实得 {}", r[1].title);
    }

    #[test]
    fn mfr_info_vid_pid_string() {
        let mut blk = vec![0xC0u8, 0x2D, 0x00, 0x00]; // VID 0x2DC0
        blk.extend_from_slice(b"RKX3");
        blk.push(0);
        blk.extend_from_slice(&[0x41, 0x42]); // null 之后应被丢弃
        let i = manufacturer_info(&blk);
        assert_eq!(i.tag, "MFInfo");
        assert_eq!(i.title, "RKX3");
        assert!(i.field("VID（电池/设备厂商）").unwrap().contains("0x2DC0"));
    }

    #[test]
    fn mfr_info_fffe_rule() {
        let blk = vec![0xFFu8, 0xFF, 0x12, 0x34];
        let i = manufacturer_info(&blk);
        assert!(i.field("PID").unwrap().contains("必为 0000h"));
    }

    #[test]
    fn battery_cap_short_and_full() {
        let short = battery_cap_info(&[0u8; 4]);
        assert_eq!(short.tag, "BCDB");
        assert!(short.title.contains("数据不完整"));

        let mut blk = vec![0xC0u8, 0x2D, 0x00, 0x00];
        blk.extend_from_slice(&[0xE8, 0x03]); // 1000 → 100.0Wh
        blk.extend_from_slice(&[0xB8, 0x0B]); // 3000 → 300.0Wh
        blk.push(0);
        let i = battery_cap_info(&blk);
        assert_eq!(i.title, "满充 300.0Wh");
    }

    #[test]
    fn country_code_packing() {
        // A=1 B=2 C=3 → 低 5 位 A，其次 B，再次 C
        let v: u16 = (1) | (2 << 5) | (3 << 10);
        assert_eq!(country_code_str(v), "ABC");
    }

    #[test]
    fn vdm_structured_discover_identity() {
        // 0xFF00A041: SVID=FF00, Structured=1, version=01, pos=0,
        // ACK=01, command=Discover Identity(1).
        let v: u32 = 0xFF00_A041;
        let id_header: u32 = 0x1000_2E3C; // UFP product type=2 (Peripheral), VID=2E3C
        let i = vdm_info(&[v, id_header]).unwrap();
        assert_eq!(i.tag, "VDM");
        assert!(i.title.contains("Discover Identity"));
        assert!(i.field("SVID").unwrap().contains("0xFF00"));
        assert_eq!(i.field("命令"), Some("Discover Identity（ACK）"));
        assert_eq!(i.field("版本"), Some("Major 1 · Minor 0（VDM 2.0）"));
        assert_eq!(i.field("USB Vendor ID"), Some("0x2E3C（Rykend）"));
        assert_eq!(i.field("Product Type"), Some("Peripheral"));
    }

    #[test]
    fn vdm_command_type_has_four_standard_states_and_full_object_position() {
        // Structured=1, version=00, object position=5, type=BUSY, command=Enter Mode.
        let header = 0xFF00_0000 | (1 << 15) | (5 << 8) | (3 << 6) | 4;
        let i = vdm_info(&[header]).unwrap();
        assert_eq!(i.field("命令"), Some("Enter Mode（BUSY）"));
        assert_eq!(i.field("Object Position"), Some("5"));
        assert_eq!(i.field("SVID"), Some("0xFF00"));
    }

    #[test]
    fn vdm_minor_version_and_cable_identity_follow_pd33_tables() {
        let discover_identity_v21 = 0xFF00_A841; // major 1, minor 1, ACK, Discover Identity
        let id_header = (3u32 << 27) | 0x2E3C; // SOP' passive cable and VID 2E3C
        let cable = vdm_info_with_sop(&[discover_identity_v21, id_header], true).unwrap();
        assert_eq!(cable.field("版本"), Some("Major 1 · Minor 1（VDM 2.1）"));
        assert_eq!(cable.field("USB Vendor ID"), Some("0x2E3C（Rykend）"));
        assert_eq!(cable.field("Product Type"), Some("Passive Cable"));

        let drd_header = (1u32 << 31) | (1u32 << 30) | (2u32 << 27) | (1u32 << 23) | 0x2E3C;
        let drd = vdm_info_with_sop(&[0xFF00_A041, drd_header], false).unwrap();
        assert_eq!(drd.field("USB Host capable"), Some("true"));
        assert_eq!(drd.field("USB Device capable"), Some("true"));
        assert_eq!(drd.field("Product Type"), Some("Peripheral"));
        assert_eq!(drd.field("DFP Product Type"), Some("PDUSB Hub"));

        let invalid_minor = vdm_info(&[0xFF00_B041]).unwrap(); // major=1, minor=2
        assert!(invalid_minor.field("版本").unwrap().contains("invalid minor"));
    }

    #[test]
    fn vdm_unstructured() {
        let v: u32 = 0x05AC_0000;
        let i = vdm_info(&[v]).unwrap();
        assert!(i.title.contains("非结构化"));
        assert!(i.title.contains("0x05AC"));
    }

    #[test]
    fn identity_only_ack_and_product_halves_are_distinct() {
        for kind in [0, 2, 3] {
            let h = 0xFF00_A001 | (kind << 6);
            assert!(vdm_info(&[h, 0x1000_2E3C, 0, 0xAF03_0123]).unwrap().field("USB Vendor ID").is_none());
        }
        let i = vdm_info(&[0xFF00_A041, 0x1000_2E3C, 0, 0xAF03_0123]).unwrap();
        assert_eq!(i.field("USB Product ID"), Some("0xAF03"));
        assert_eq!(i.field("bcdDevice"), Some("0123"));
        let absent = vdm_info(&[0xFF00_A041]).unwrap();
        assert!(absent.field("USB Vendor ID").is_none());
    }

    #[test]
    fn svid_specific_minor_does_not_override_major_version() {
        let i = vdm_info(&[0xFF01_B810]).unwrap();
        assert!(i.field("版本").unwrap().contains("2.x · SVID-defined minor 3"));
        let invalid = vdm_info(&[0xFF01_D810]).unwrap();
        assert!(invalid.field("版本").unwrap().contains("invalid major"));
    }
}
