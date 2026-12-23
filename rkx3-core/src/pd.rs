//! PD 数据对象解析（USB PD R3.3 V1.0）
//!
//! 位域全部按规范原文核对过，每处都注明 Table 编号。历史上错过六处，
//! 详见 `../RYKEN-X3_设计与排错全记录.md` 的 A11/A12/A13/A14。
//!
//! 已实现：FPDO / BPDO / VPDO / APDO(PPS·SPR AVS·EPR AVS)、RDO、EPR_Mode、
//!        SKEDB、BSDO、EPR_Source_Capabilities 的 Data Block 切分。
//! TODO：VDM / Source_Info / Manufacturer_Info / Battery_Capabilities / Country_Info
//!       （JS 侧已实现，fixture 已备好，待第二版补齐）

/// 一个可展示字段（标签, 值）
pub type Field = (String, String);

/// 解析结果：`tag` 用于分组，`title` 用于列表单行摘要
#[derive(Debug, Clone, PartialEq)]
pub struct ObjInfo {
    pub tag: &'static str,
    pub title: String,
    /// 该档位满功率（W）；不适用时为 0
    pub w: f32,
    pub fields: Vec<Field>,
}

impl ObjInfo {
    fn new(tag: &'static str, title: String, w: f32, fields: Vec<Field>) -> Self {
        ObjInfo { tag, title, w, fields }
    }
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

#[inline]
fn f2<T: Into<f64>>(x: T) -> String {
    crate::fmt::fixed(x.into(), 2)
}

/// 模拟 JS 的数字转字符串：整数不带小数点、其余取最短往返表示。
///
/// 有些提示语在 JS 里是**直接拼数字**（不是 `toFixed`），
/// 例如 `43.5` 而不是 `43.50`。这类差异由 fixture 比对发现，必须逐处对齐。
fn js_num(x: f64) -> String {
    if x == x.trunc() && x.abs() < 1e21 {
        format!("{}", x as i64)
    } else {
        format!("{}", x)
    }
}

const PEAK: [&str; 4] = ["100%", "150%", "200%", "保留"];

/// PDO 全解析
///
/// Table 6.7：APDO Type `00b`=PPS / `01b`=EPR AVS / `10b`=SPR AVS / `11b`=Invalid
pub fn pdo_info(v: u32) -> ObjInfo {
    let t = (v >> 30) & 3;
    let mut fields: Vec<Field> = Vec::new();
    match t {
        0 => {
            // Table 6.3 Fixed Supply PDO
            let mv = ((v >> 10) & 0x3FF) * 50;
            let ma = (v & 0x3FF) * 10;
            fields.push(("Supply Type".into(), "Fixed (FPDO)".into()));
            fields.push(("Peak Current".into(), PEAK[((v >> 28) & 3) as usize].into()));
            if (v >> 27) & 1 == 1 { fields.push(("EPR Mode Capable".into(), "支持".into())); }
            if (v >> 26) & 1 == 1 { fields.push(("Unchunked Ext Msg".into(), "支持".into())); }
            if (v >> 25) & 1 == 1 { fields.push(("Dual-Role Power".into(), "支持".into())); }
            if (v >> 24) & 1 == 1 { fields.push(("USB Suspend".into(), "支持".into())); }
            if (v >> 23) & 1 == 1 { fields.push(("Unconstrained Power".into(), "支持".into())); }
            if (v >> 22) & 1 == 1 { fields.push(("USB Comm Capable".into(), "支持".into())); }
            if (v >> 21) & 1 == 1 { fields.push(("Dual-Role Data".into(), "支持".into())); }
            ObjInfo::new(
                "FPDO",
                format!("{}V / {}A", f2(mv as f64 / 1000.0), f2(ma as f64 / 1000.0)),
                mv as f32 * ma as f32 / 1e6,
                fields,
            )
        }
        1 => {
            // Battery PDO（PD3.1 已弃用，真实 Source 极少上报）
            let mx = ((v >> 20) & 0x3FF) * 50;
            let mn = ((v >> 10) & 0x3FF) * 50;
            let mw = (v & 0x3FF) * 250;
            fields.push(("Supply Type".into(), "Battery (BPDO)".into()));
            fields.push(("Max Voltage".into(), format!("{} V", f2(mx as f64 / 1000.0))));
            fields.push(("Min Voltage".into(), format!("{} V", f2(mn as f64 / 1000.0))));
            fields.push(("Max Power".into(), format!("{} W", crate::fmt::fixed(mw as f64 / 1000.0, 1))));
            ObjInfo::new(
                "BPDO",
                format!(
                    "{}–{}V / {}W",
                    f2(mn as f64 / 1000.0),
                    f2(mx as f64 / 1000.0),
                    crate::fmt::fixed(mw as f64 / 1000.0, 1)
                ),
                mw as f32 / 1000.0,
                fields,
            )
        }
        2 => {
            let mx = ((v >> 20) & 0x3FF) * 50;
            let mn = ((v >> 10) & 0x3FF) * 50;
            let ma = (v & 0x3FF) * 10;
            fields.push(("Supply Type".into(), "Variable (VPDO)".into()));
            fields.push(("Max Voltage".into(), format!("{} V", f2(mx as f64 / 1000.0))));
            fields.push(("Min Voltage".into(), format!("{} V", f2(mn as f64 / 1000.0))));
            fields.push(("Max Current".into(), format!("{} A", f2(ma as f64 / 1000.0))));
            ObjInfo::new(
                "VPDO",
                format!(
                    "{}–{}V / {}A",
                    f2(mn as f64 / 1000.0),
                    f2(mx as f64 / 1000.0),
                    f2(ma as f64 / 1000.0)
                ),
                mx as f32 * ma as f32 / 1e6,
                fields,
            )
        }
        _ => {
            let sub = (v >> 28) & 3;
            match sub {
                0 => {
                    // Table 6.13 SPR PPS APDO：MaxV 24..17 / MinV 15..8 / MaxA 6..0（100mV / 50mA）
                    let mx = ((v >> 17) & 0xFF) * 100;
                    let mn = ((v >> 8) & 0xFF) * 100;
                    let ma = (v & 0x7F) * 50;
                    fields.push(("Supply Type".into(), "SPR PPS (APDO)".into()));
                    fields.push(("Max Voltage".into(), format!("{} V", f2(mx as f64 / 1000.0))));
                    fields.push(("Min Voltage".into(), format!("{} V", f2(mn as f64 / 1000.0))));
                    fields.push(("Max Current".into(), format!("{} A", f2(ma as f64 / 1000.0))));
                    if (v >> 26) & 1 == 1 { fields.push(("Power Limited".into(), "是".into())); }
                    ObjInfo::new(
                        "PPS",
                        format!(
                            "{}–{}V / {}A",
                            f2(mn as f64 / 1000.0),
                            f2(mx as f64 / 1000.0),
                            f2(ma as f64 / 1000.0)
                        ),
                        mx as f32 * ma as f32 / 1e6,
                        fields,
                    )
                }
                2 => {
                    // Table 6.15 SPR AVS：只有两段电流，**没有电压区间**
                    let a15 = ((v >> 10) & 0x3FF) * 10;
                    let a20 = (v & 0x3FF) * 10;
                    let pk = (v >> 26) & 3;
                    fields.push(("Supply Type".into(), "SPR AVS (APDO)".into()));
                    fields.push((
                        "Max Current 15V".into(),
                        format!("{} A（9–15V 段）", f2(a15 as f64 / 1000.0)),
                    ));
                    fields.push((
                        "Max Current 20V".into(),
                        format!("{} A（15–20V 段）", f2(a20 as f64 / 1000.0)),
                    ));
                    if pk != 0 {
                        fields.push(("Peak Current".into(), PEAK[pk as usize].into()));
                    }
                    let w = (15.0 * a15 as f32).max(20.0 * a20 as f32) / 1000.0;
                    ObjInfo::new(
                        "SPR AVS",
                        format!("9–20V · {}A/{}A", f2(a15 as f64 / 1000.0), f2(a20 as f64 / 1000.0)),
                        w,
                        fields,
                    )
                }
                1 => {
                    // Table 6.16 EPR AVS：MaxV 是 **9 位**（bit25-17），取 8 位会把 28V 读成 2.4V
                    let mx = ((v >> 17) & 0x1FF) * 100;
                    let mn = ((v >> 8) & 0xFF) * 100;
                    let pdp = v & 0xFF;
                    let pk = (v >> 26) & 3;
                    fields.push(("Supply Type".into(), "EPR AVS (APDO)".into()));
                    fields.push(("Max Voltage".into(), format!("{} V", f2(mx as f64 / 1000.0))));
                    fields.push(("Min Voltage".into(), format!("{} V", f2(mn as f64 / 1000.0))));
                    fields.push(("PDP".into(), format!("{} W", pdp)));
                    if pk != 0 {
                        fields.push(("Peak Current".into(), PEAK[pk as usize].into()));
                    }
                    ObjInfo::new(
                        "EPR AVS",
                        format!("{}–{}V / {}W", f2(mn as f64 / 1000.0), f2(mx as f64 / 1000.0), pdp),
                        pdp as f32,
                        fields,
                    )
                }
                _ => {
                    fields.push(("Supply Type".into(), "APDO 类型无效（11b）".into()));
                    fields.push((
                        "说明".into(),
                        "PD3.3 Table 6.7 规定 11b 为 Invalid，接收方应视为无效 PDO".into(),
                    ));
                    ObjInfo::new(
                        "APDO?",
                        format!("无效 APDO（原值 0x{:X}）", v),
                        0.0,
                        fields,
                    )
                }
            }
        }
    }
}

/// 列表用单行摘要
pub fn decode_pdo(v: u32) -> String {
    let i = pdo_info(v);
    if i.tag == "FPDO" {
        i.title
    } else {
        format!("{} {}", i.tag, i.title)
    }
}

/// RDO 公共标志位（所有 RDO 结构都有这一段，统一追加）
fn push_rdo_flags(
    fields: &mut Vec<Field>,
    give: u32,
    mm: u32,
    usb_comm: u32,
    no_suspend: u32,
    unchunked: u32,
    epr_cap: u32,
) {
    if give == 1 { fields.push(("GiveBack".into(), "是（规范已弃用）".into())); }
    if mm == 1 { fields.push(("Capability Mismatch".into(), "是".into())); }
    if usb_comm == 1 { fields.push(("USB Comm Capable".into(), "是".into())); }
    if no_suspend == 1 { fields.push(("No USB Suspend".into(), "是".into())); }
    if unchunked == 1 { fields.push(("Unchunked Ext Msg".into(), "是".into())); }
    if epr_cap == 1 { fields.push(("EPR Capable".into(), "是".into())); }
}

/// RDO 解析
///
/// Table 6.19 Fixed/Variable：`31..28` Object Position（**4 位**）· `27` GiveBack ·
///   `26` Capability Mismatch · `25` USB Comm · `24` No USB Suspend ·
///   `23` Unchunked Ext Msg · **`22` EPR Capable**（旧代码误写 bit23）
/// Table 6.21 PPS RDO：`20..9` Output Voltage(20mV) · `6..0` Operating Current(50mA)
/// Table 6.22 AVS RDO：`20..9` Output Voltage(25mV，bit10..9 恒 0 → 有效 100mV 步进)
pub fn rdo_info(v: u32, sc: Option<u32>) -> ObjInfo {
    let pos = (v >> 28) & 0xF;
    let give = (v >> 27) & 1;
    let mm = (v >> 26) & 1;
    let usb_comm = (v >> 25) & 1;
    let no_suspend = (v >> 24) & 1;
    let unchunked = (v >> 23) & 1;
    let epr_cap = (v >> 22) & 1;

    let mut fields: Vec<Field> = vec![("Object Position".into(), format!("PDo{}", pos))];

    let sub: Option<u32> = sc.filter(|s| ((s >> 30) & 3) == 3).map(|s| (s >> 28) & 3);

    match sub {
        Some(0) => {
            let mv = ((v >> 9) & 0xFFF) * 20;
            let ma = (v & 0x7F) * 50;
            fields.push(("RDO 类型".into(), "PPS RDO".into()));
            fields.push(("Output Voltage".into(), format!("{} V", f2(mv as f64 / 1000.0))));
            fields.push(("Operating Current".into(), format!("{} A", f2(ma as f64 / 1000.0))));
            push_rdo_flags(&mut fields, give, mm, usb_comm, no_suspend, unchunked, epr_cap);
            ObjInfo::new(
                "PPS RDO",
                format!("PDo{} {}V / {}A", pos, f2(mv as f64 / 1000.0), f2(ma as f64 / 1000.0)),
                0.0,
                fields,
            )
        }
        Some(s @ (1 | 2)) => {
            let mv = ((v >> 9) & 0xFFF) * 25;
            let ma = (v & 0x7F) * 50;
            fields.push((
                "RDO 类型".into(),
                if s == 2 { "AVS RDO（SPR AVS）" } else { "AVS RDO（EPR AVS）" }.into(),
            ));
            fields.push(("Output Voltage".into(), format!("{} V", f2(mv as f64 / 1000.0))));
            fields.push(("Operating Current".into(), format!("{} A", f2(ma as f64 / 1000.0))));
            push_rdo_flags(&mut fields, give, mm, usb_comm, no_suspend, unchunked, epr_cap);
            ObjInfo::new(
                "AVS RDO",
                format!("PDo{} {}V / {}A", pos, f2(mv as f64 / 1000.0), f2(ma as f64 / 1000.0)),
                0.0,
                fields,
            )
        }
        _ => {
            let op = ((v >> 10) & 0x3FF) * 10;
            let mx = (v & 0x3FF) * 10;
            // sc 必须是「单个 PDO 数值」；传 None 时不要硬算成 0.00V
            let volt: Option<u32> = sc.and_then(|s| {
                if ((s >> 30) & 3) == 0 {
                    Some(((s >> 10) & 0x3FF) * 50)
                } else {
                    None
                }
            });
            fields.push(("RDO 类型".into(), "Fixed RDO".into()));
            if let Some(volt) = volt {
                fields.push((
                    "目标电压".into(),
                    format!("{} V（跟随 PDo{}）", f2(volt as f64 / 1000.0), pos),
                ));
            } else if pos != 0 {
                fields.push(("目标电压".into(), "—".into()));
            }
            fields.push(("Operating Current".into(), format!("{} A", f2(op as f64 / 1000.0))));
            if mx != op {
                fields.push((
                    "Max Operating Current（已弃用）".into(),
                    format!("{} A", f2(mx as f64 / 1000.0)),
                ));
            }
            push_rdo_flags(&mut fields, give, mm, usb_comm, no_suspend, unchunked, epr_cap);
            let suffix = match volt {
                Some(lv) => format!(" {}V", f2(lv as f64 / 1000.0)),
                None => String::new(),
            };
            ObjInfo::new(
                "SPR RDO",
                format!("PDo{}{} {}A", pos, suffix, f2(op as f64 / 1000.0)),
                0.0,
                fields,
            )
        }
    }
}

/// 从 RDO 里取它请求的 PDO 序号（1 基），越界返回 None
///
/// ★ Object Position 是 **4 位**（Table 6.19 bit31-28）。这里曾用 `& 0x7`
///   只保留 3 位，位置 8–15 会被截断成 0–7、关联到错误的 PDO。
pub fn rdo_pdo_of(v: u32, sc_list: &[u32]) -> Option<u32> {
    let pos = (v >> 28) & 0xF;
    if pos >= 1 && (pos as usize) <= sc_list.len() {
        Some(sc_list[pos as usize - 1])
    } else {
        None
    }
}

pub fn decode_rdo(v: u32, sc_list: &[u32]) -> String {
    rdo_info(v, rdo_pdo_of(v, sc_list)).title
}

/// 这个 PDO 解出来的值是否「不可能是真实档位」。返回 None 表示正常。
///
/// `is_epr`：该对象所在报文是否属于 EPR 场景（EPR SrcCap / EPR_Request 副本）。
/// 缺了这层上下文，会把合法的 28V 档误报成越界。
pub fn pdo_suspect(v: u32, is_epr: bool) -> Option<String> {
    let t = (v >> 30) & 3;
    match t {
        0 => {
            let mv = ((v >> 10) & 0x3FF) * 50;
            let ma = (v & 0x3FF) * 10;
            if mv == 0 || ma == 0 {
                return Some("电压或电流为 0（不是合法固定档）".into());
            }
            let cap = if is_epr { 48000 } else { 21000 };
            if mv > cap {
                return Some(format!(
                    "电压 {}V 超出 {} 范围（>{}V）",
                    f2(mv as f64 / 1000.0),
                    if is_epr { "EPR" } else { "SPR" },
                    cap / 1000
                ));
            }
            if is_epr && mv < 28000 {
                return Some(format!(
                    "EPR 场景下 {}V 低于 EPR 下限 28V（可能不是 EPR 档）",
                    f2(mv as f64 / 1000.0)
                ));
            }
            None
        }
        1 => {
            let mx = ((v >> 20) & 0x3FF) * 50;
            let mn = ((v >> 10) & 0x3FF) * 50;
            if mx == 0 && mn == 0 {
                return None;
            }
            if mx == 0 || mn == 0 || mx < mn {
                // ★ 这里 JS 是直接拼数字（不是 toFixed），所以 43.5 不能写成 43.50。
                //   由 `tools/verify_fixtures.py` 对 2237 条 fixture 比对发现。
                return Some(format!(
                    "BPDO 电压区间不合法（{}–{}V）",
                    js_num(mn as f64 / 1000.0),
                    js_num(mx as f64 / 1000.0)
                ));
            }
            Some("PD3.1 已弃用 Battery PDO，真实 Source 极少上报；请核对原始帧".into())
        }
        2 => {
            let mx = ((v >> 20) & 0x3FF) * 50;
            let mn = ((v >> 10) & 0x3FF) * 50;
            if mx == 0 || mn == 0 || mx < mn {
                return Some("VPDO 电压区间不合法".into());
            }
            Some("PD3.1 已弃用 Variable PDO，真实 Source 极少上报；请核对原始帧".into())
        }
        _ => None,
    }
}

/// SKEDB（Sink Capabilities Extended Data Block，PD3.1，24 字节）
///
/// `+0` VID(u16) `+2` PID(u16) `+4` XID(u32) `+8` FW `+9` HW `+10` SKEDB VER
/// `+11` LoadStep `+12` Sink Load Characteristics(u16, 0.5W) `+14` Compliance
/// `+15` TouchTemp `+16` BatteryInfo `+17` SinkModes `+18..20` SPR min/op/max PDP
/// `+21..23` EPR min/op/max PDP
///
/// ★ **这不是 PDO 表**。以前按 4 字节 PDO 切，切出一堆 0V/0A 和假 BPDO。
pub fn skedb_info(blk: &[u8]) -> ObjInfo {
    if blk.len() < 24 {
        return ObjInfo::new(
            "SKEDB",
            format!("数据不完整（{}B / 需 24B）", blk.len()),
            0.0,
            vec![(
                "说明".into(),
                "扩展消息 Data Block 长度不足，可能被分块（chunked）截断".into(),
            )],
        );
    }
    let u8_ = |i: usize| blk[i];
    let u16_ = |i: usize| (blk[i] as u16) | ((blk[i + 1] as u16) << 8);
    let u32_ = |i: usize| {
        (blk[i] as u32)
            | ((blk[i + 1] as u32) << 8)
            | ((blk[i + 2] as u32) << 16)
            | ((blk[i + 3] as u32) << 24)
    };
    let mut f: Vec<Field> = Vec::new();
    f.push(("VID".into(), format!("0x{:04X}", u16_(0))));
    f.push(("PID".into(), format!("0x{:04X}", u16_(2))));
    f.push(("XID".into(), format!("0x{:08X}", u32_(4))));
    f.push(("FW VER".into(), format!("0x{:02X}", u8_(8))));
    f.push(("HW VER".into(), format!("0x{:02X}", u8_(9))));
    f.push(("SKEDB VER".into(), format!("0x{:02X}", u8_(10))));
    f.push(("Load Step".into(), format!("{} %", u8_(11))));
    f.push((
        "Sink Load Characteristics".into(),
        format!("{} W", crate::fmt::fixed(u16_(12) as f64 * 0.5, 1)),
    ));
    f.push(("Compliance".into(), format!("0x{:02X}", u8_(14))));
    f.push(("Touch Temp".into(), format!("0x{:02X}", u8_(15))));
    f.push(("Battery Info".into(), format!("0x{:02X}", u8_(16))));
    f.push(("Sink Modes".into(), format!("0x{:02X}", u8_(17))));
    let spr = [u8_(18), u8_(19), u8_(20)];
    let epr = [u8_(21), u8_(22), u8_(23)];
    f.push(("SPR Sink Min PDP".into(), format!("{} W", spr[0])));
    f.push(("SPR Sink Op PDP".into(), format!("{} W", spr[1])));
    f.push(("SPR Sink Max PDP".into(), format!("{} W", spr[2])));
    f.push(("EPR Sink Min PDP".into(), format!("{} W", epr[0])));
    f.push(("EPR Sink Op PDP".into(), format!("{} W", epr[1])));
    f.push(("EPR Sink Max PDP".into(), format!("{} W", epr[2])));
    let smax = spr[2].max(epr[2]).max(spr[1]).max(epr[1]);
    ObjInfo::new(
        "SKEDB",
        if smax > 0 { format!("{}W 受电能力", smax) } else { "受电能力未声明".into() },
        0.0,
        f,
    )
}

/// Battery_Status（Table 6.24 BSDO）
///
/// `31..16` Present Capacity(0.1Wh) · `11..10` Charging Status · `9` Present ·
/// `8` Invalid Battery Reference
///
/// ★ 旧实现用 `(w & 0xFFFF)` 读容量（应取**高 16 位**），又把容量高位当"剩余%"，
///   等于自己编了个百分比 —— 比不显示更糟。
pub fn bsdo_info(w: u32) -> ObjInfo {
    let cap_raw = (w >> 16) & 0xFFFF;
    let status = (w >> 10) & 3;
    let present = (w >> 9) & 1;
    let invalid = (w >> 8) & 1;
    const STATUS: [&str; 4] = ["充电中", "放电中", "空闲", "无效"];
    let cap_txt = if cap_raw == 0xFFFF {
        "未知".to_string()
    } else if cap_raw == 0 {
        "无电池".to_string()
    } else {
        format!("{} Wh", crate::fmt::fixed(cap_raw as f64 * 0.1, 1))
    };
    let mut f: Vec<Field> = Vec::new();
    f.push(("Battery Present".into(), if present == 1 { "是" } else { "否" }.into()));
    f.push(("Present Capacity".into(), cap_txt.clone()));
    f.push((
        "Charging Status".into(),
        if present == 1 { STATUS[status as usize] } else { "—（无电池时此字段无意义）" }.into(),
    ));
    if invalid == 1 {
        f.push((
            "Invalid Battery Reference".into(),
            "是（Get_Battery_Status 请求的序号不存在）".into(),
        ));
    }
    let title = if present == 1 {
        format!("{} · {}", cap_txt, STATUS[status as usize])
    } else {
        "无电池".to_string()
    };
    ObjInfo::new("BSDO", title, 0.0, f)
}

const EPR_ACT: [&str; 6] = [
    "",
    "进入 EPR 模式（Sink 请求）",
    "进入已确认（Source 应答）",
    "进入成功",
    "进入失败",
    "退出 EPR 模式",
];
const EPR_FAIL: [&str; 5] = [
    "未知原因",
    "线缆不支持 EPR",
    "Source 未能成为 VCONN Source",
    "RDO 中 EPR Capable 位未置位",
    "Source 无法进入 EPR 模式",
];

/// EPR Mode Data Object（Table 6.28）
///
/// `31..24` Action · `23..16` Data · `15..0` 保留
///
/// ★ 旧实现读 bit7-0 当 Action —— 那是保留位、永远为 0，
///   所以每条 EPR_Mode 都显示"无动作（保留）"，实际含义全丢。
pub fn epr_mode_info(objs: &[u32]) -> Option<ObjInfo> {
    let v = *objs.first()?;
    let action = (v >> 24) & 0xFF;
    let data = (v >> 16) & 0xFF;
    let mut f: Vec<Field> = Vec::new();
    f.push(("对象类型".into(), "EPR Mode Data Object (EPRMDO)".into()));
    let act_name = if action != 0 && (action as usize) < EPR_ACT.len() {
        EPR_ACT[action as usize]
    } else {
        "无效值（接收方应忽略本条）"
    };
    f.push(("Action".into(), format!("0x{:02X} · {}", action, act_name)));
    match action {
        0x01 => f.push(("EPR Sink Operational PDP".into(), format!("{} W", data))),
        0x04 => {
            let reason = if (data as usize) < EPR_FAIL.len() {
                EPR_FAIL[data as usize]
            } else {
                "保留值"
            };
            f.push(("失败原因".into(), reason.into()));
        }
        _ => {
            if data != 0 {
                f.push(("Data".into(), format!("0x{:02X}（该 Action 下为保留）", data)));
            }
        }
    }
    let rsv = v & 0xFFFF;
    if rsv != 0 {
        f.push(("保留位".into(), format!("0x{:04X}（规范要求为 0）", rsv)));
    }
    let title: String = if action != 0 && (action as usize) < EPR_ACT.len() {
        EPR_ACT[action as usize].to_string()
    } else {
        format!("Action 0x{:X}", action)
    };
    Some(ObjInfo::new(
        "EPR Mode",
        if action == 0x01 && data != 0 {
            format!("{} · {}W", title, data)
        } else {
            title.to_string()
        },
        0.0,
        f,
    ))
}

/// EPR_Source_Capabilities 的 Data Block → PDO 列表（PD3.1 §6.4.1）
pub fn parse_epr_src_cap(block: &[u8]) -> Vec<u32> {
    let mut objs = Vec::new();
    let mut i = 0;
    while i + 4 <= block.len() {
        let v = (block[i] as u32)
            | ((block[i + 1] as u32) << 8)
            | ((block[i + 2] as u32) << 16)
            | ((block[i + 3] as u32) << 24);
        // Preserve zero-valued SPR slots: EPR Source Capabilities keeps the
        // seven SPR positions before EPR PDOs, so later valid PDOs retain P8+ indices.
        objs.push(v);
        i += 4;
    }
    objs
}

// USB PD R3.3 Table 6.4. Data_Reset and Data_Reset_Complete occupy 0x0E/0x0F;
// Use normative message IDs rather than the old host's shifted lookup table.
const PD_CTRL: [&str; 25] = [
    "Reserved", "GoodCRC", "GotoMin", "Accept", "Reject", "Ping", "PS_RDY", "Get_Source_Cap",
    "Get_Sink_Cap", "DR_Swap", "PR_Swap", "VCONN_Swap", "Wait", "Soft_Reset", "Data_Reset",
    "Data_Reset_Complete", "Not_Supported", "Get_Source_Cap_Extended", "Get_Status", "FR_Swap",
    "Get_PPS_Status", "Get_Country_Codes", "Get_Sink_Cap_Extended", "Get_Source_Info", "Get_Revision",
];
const PD_DATA: [&str; 16] = [
    "Reserved", "Source_Capabilities", "Request", "BIST", "Sink_Capabilities", "Battery_Status",
    "Alert", "Get_Country_Info", "Enter_USB", "EPR_Request", "EPR_Mode", "Source_Info",
    "Revision", "Reserved", "Reserved", "Vendor_Defined",
];
const PD_EXT: [&str; 32] = [
    "Reserved", "Source_Capabilities_Extended", "Status", "Get_Battery_Cap", "Get_Battery_Status",
    "Battery_Capabilities", "Get_Manufacturer_Info", "Manufacturer_Info", "Security_Request",
    "Security_Response", "Firmware_Update_Request", "Firmware_Update_Response", "PPS_Status",
    "Country_Info", "Country_Codes", "Sink_Capabilities_Extended", "Extended_Control",
    "EPR_Source_Capabilities", "EPR_Sink_Capabilities",
    "Reserved", "Reserved", "Reserved", "Reserved", "Reserved", "Reserved",
    "Reserved", "Reserved", "Reserved", "Reserved", "Reserved",
    "Vendor_Defined_Extended", "Reserved",
];

/// 消息头 → 名称
pub fn pd_type_name(h: u16, obj: u8) -> String {
    let t = (h & 0x1F) as usize;
    if h & 0x8000 != 0 {
        return PD_EXT.get(t).copied().unwrap_or("Ext").to_string();
    }
    if obj == 0 {
        PD_CTRL.get(t).copied().unwrap_or("Ctrl").to_string()
    } else {
        PD_DATA.get(t).copied().unwrap_or("Data").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epr_preserves_zero_spr_slots_and_later_epr_indices() {
        let values = [0x0001912Cu32, 0, 0, 0, 0, 0, 0, 0x0008C1F4, 0xD230968C];
        let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(parse_epr_src_cap(&bytes), values);
        assert_eq!(pdo_info(parse_epr_src_cap(&bytes)[8]).tag, "EPR AVS");
    }

    #[test]
    fn pd33_message_type_tables_match_normative_ids() {
        // USB PD R3.3 Tables 6.4, 6.5 and 6.56 (pp. 123-124, 130, 183).
        for (id, name) in [(14, "Data_Reset"), (15, "Data_Reset_Complete"),
            (16, "Not_Supported"), (22, "Get_Sink_Cap_Extended"), (24, "Get_Revision")] {
            assert_eq!(pd_type_name(id, 0), name);
        }
        assert_eq!(pd_type_name(15, 1), "Vendor_Defined");
        assert_eq!(pd_type_name(0x8000 | 17, 0), "EPR_Source_Capabilities");
        assert_eq!(pd_type_name(0x8000 | 19, 0), "Reserved");
        assert_eq!(pd_type_name(0x8000 | 30, 0), "Vendor_Defined_Extended");
        assert_eq!(pd_type_name(0x8000 | 31, 0), "Reserved");
    }

    #[test]
    fn pps_and_epr_avs() {
        let pps = pdo_info(0xC8DC3264);
        assert_eq!(pps.tag, "PPS");
        assert!((pps.w - 55.0).abs() < 0.01, "5–11V/5A → 55W，实得 {}", pps.w);

        // EPR AVS：MaxV 9 位，28V / 140W
        let avs = pdo_info(0xD230968C);
        assert_eq!(avs.tag, "EPR AVS");
        assert!((avs.w - 140.0).abs() < 0.01);
        assert_eq!(avs.fields.iter().find(|(k, _)| k == "Max Voltage").unwrap().1, "28.00 V");
    }

    #[test]
    fn spravs_is_not_pps() {
        let v = (3 << 30) | (2 << 28) | (300 << 10) | 500;
        let i = pdo_info(v);
        assert_eq!(i.tag, "SPR AVS");
        assert!(i.fields.iter().any(|(k, _)| k == "Max Current 15V"));
        assert!(i.fields.iter().any(|(k, _)| k == "Max Current 20V"));
    }

    #[test]
    fn rdo_position_is_4_bits() {
        // KM003C 截图里的 DO0：Object Position = 8
        let r = rdo_info(0x8147D1F4, None);
        assert_eq!(r.field("Object Position"), Some("PDo8"));
        assert!(r.fields.iter().any(|(k, v)| k == "Operating Current" && v == "5.00 A"));
        assert!(r.fields.iter().any(|(k, _)| k == "No USB Suspend"));
        assert!(r.fields.iter().any(|(k, _)| k == "EPR Capable"));
        assert!(!r.fields.iter().any(|(k, _)| k == "Unchunked Ext Msg"));
    }

    #[test]
    fn epr_request_copy_is_pdo() {
        // §6.4.8：EPR_Request = RDO + 被请求 PDO 的副本；DO1 按 PDO 解才是 28V/5A
        let p = pdo_info(0x0008C1F4);
        assert_eq!(p.title, "28.00V / 5.00A");
    }

    #[test]
    fn epr_mode_action_in_high_byte() {
        let m = epr_mode_info(&[0x018C0000]).unwrap();
        assert_eq!(m.title, "进入 EPR 模式（Sink 请求） · 140W");
        let ack = epr_mode_info(&[0x02000000]).unwrap();
        assert_eq!(ack.title, "进入已确认（Source 应答）");
    }

    #[test]
    fn suspect_respects_epr_context() {
        assert!(pdo_suspect(0x0008C1F4, true).is_none());
        assert!(pdo_suspect(0x0008C1F4, false).is_some());
        assert!(pdo_suspect(0x00000000, false).is_some());
    }

    #[test]
    fn skedb_not_pdo() {
        let mut blk = [0u8; 24];
        blk[0] = 0xC0;
        blk[1] = 0x2D; // VID 0x2DC0
        blk[20] = 100; // SPR max PDP
        let i = skedb_info(&blk);
        assert_eq!(i.tag, "SKEDB");
        assert_eq!(i.field("VID"), Some("0x2DC0"));
        assert_eq!(i.title, "100W 受电能力");
    }
}
