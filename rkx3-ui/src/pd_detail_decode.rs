use rkx3_core::{pd, pdmsg};

#[derive(Debug, Default)]
pub(crate) struct DecodedPd {
    pub fields: Vec<(String, String)>,
    /// A valid PD header was found. This lets the caller avoid treating prose
    /// such as “P1” as a PDO row.
    pub valid_header: bool,
    pub has_pdo_rows: bool,
}

fn hex32(v: u32) -> String {
    format!("0x{v:08X}")
}

fn obj_from_le(bytes: &[u8]) -> Vec<u32> {
    bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

fn add_info(out: &mut Vec<(String, String)>, prefix: &str, info: &pd::ObjInfo) {
    // `tag` is the protocol object's short type name (SPR RDO / PPS RDO / EPR Mode
    // / FPDO…). Keep it with the summary so the UI can show it as a prominent
    // badge instead of losing it and duplicating the generic RDO prefix.
    out.push((prefix.to_owned(), format!("{}\u{1f}{}", info.tag, info.title)));
    for (k, v) in &info.fields {
        out.push((format!("{prefix} {k}"), v.clone()));
    }
}

fn add_rdo_flags(out: &mut Vec<(String, String)>, v: u32) {
    // pd::rdo_info intentionally omits false flags for compact list summaries.
    // The detail view must expose every normative flag, including zero values.
    let flags = [
        ("GiveBack", 27),
        ("Capability Mismatch", 26),
        ("USB Comm Capable", 25),
        ("No USB Suspend", 24),
        ("Unchunked Ext Msg", 23),
        ("EPR Capable", 22),
    ];
    for (name, bit) in flags {
        let value = (v >> bit) & 1;
        out.push((
            name.to_string(),
            if value == 1 {
                "是（1）".into()
            } else {
                "否（0）".into()
            },
        ));
    }
}

fn revision_name(v: u16) -> &'static str {
    match (v >> 6) & 3 {
        0 => "PD 1.0",
        1 => "PD 2.0",
        2 => "PD 3.x",
        _ => "reserved",
    }
}

/// Decode the PD protocol payload (SOP token + header + objects).
///
/// The caller supplies the optional Source_Capabilities PDO list for ordinary
/// Request RDO voltage association. EPR_Request never uses that context: its
/// second object is normatively a copy of the requested PDO.
pub(crate) fn decode(bytes: &[u8], sc_context: &[u32]) -> Option<DecodedPd> {
    if bytes.len() < 3 {
        return None;
    }
    let token = bytes[0];
    let sop_nibble = token >> 4;
    if !matches!(sop_nibble, 0x0 | 0xC | 0xE) {
        return None;
    }
    let h = u16::from_le_bytes([bytes[1], bytes[2]]);
    let nobj = ((h >> 12) & 7) as usize;
    let extended = h & 0x8000 != 0;
    let msg = pd::pd_type_name(h, nobj as u8);
    let mut out = DecodedPd::default();
    out.valid_header = true;
    out.fields.push(("PD Header".into(), format!("0x{h:04X}")));
    out.fields
        .push(("消息类型码".into(), format!("{} · {msg}", h & 0x1F)));
    out.fields.push(("数据对象数".into(), nobj.to_string()));
    out.fields
        .push(("PD 修订版".into(), revision_name(h).into()));
    out.fields
        .push(("Message ID".into(), ((h >> 9) & 7).to_string()));
    out.fields.push((
        "Power Role".into(),
        if h & (1 << 8) != 0 { "Source" } else { "Sink" }.into(),
    ));
    out.fields.push((
        "Data Role".into(),
        if h & (1 << 5) != 0 { "DFP" } else { "UFP" }.into(),
    ));
    out.fields
        .push(("SOP Token".into(), format!("0x{token:02X}")));
    out.fields
        .push(("CRC16 归属".into(), "HID 外层校验（不是 PD CRC32）".into()));

    if extended {
        if bytes.len() < 5 {
            out.fields
                .push(("扩展数据".into(), "不完整：缺少扩展头".into()));
            return Some(out);
        }
        let eh = u16::from_le_bytes([bytes[3], bytes[4]]);
        let size = usize::from(eh & 0x01FF);
        let chunked = eh & 0x8000 != 0;
        let request = eh & 0x0400 != 0;
        let chunk = ((eh >> 11) & 0x0F) as usize;
        out.fields.push(("扩展头".into(), format!("0x{eh:04X}")));
        out.fields
            .push(("扩展数据长度".into(), format!("{} B", size)));
        out.fields.push((
            "扩展分块".into(),
            if chunked {
                format!("Chunk {chunk}")
            } else {
                "不分块".into()
            },
        ));
        out.fields
            .push(("扩展请求".into(), if request { "是" } else { "否" }.into()));
        let available = bytes.len().saturating_sub(5);
        let required = if chunked {
            let start = chunk.saturating_mul(26);
            size.saturating_sub(start).min(26)
        } else {
            size
        };
        let payload_capacity = nobj.saturating_mul(4).saturating_sub(2);
        let complete = available >= required && payload_capacity >= required;
        if !complete {
            out.fields.push((
                "扩展数据".into(),
                format!("不完整：收到 {} B，当前块需 {} B", available, required),
            ));
            out.fields
                .push(("PD CRC32".into(), "未提供（CRC16 仅 HID 层）".into()));
            return Some(out);
        }
        let end = 5 + required;
        let block = &bytes[5..end];
        if !chunked && required % 4 == 0 && msg == "EPR_Source_Capabilities" {
            let objs = pd::parse_epr_src_cap(block);
            for (i, v) in objs.iter().copied().enumerate() {
                out.fields.push((format!("DO{i} 原始值"), hex32(v)));
                let info = pd::pdo_info(v);
                add_info(&mut out.fields, &format!("PDO{}", i + 1), &info);
                out.has_pdo_rows = true;
            }
        } else if !chunked {
            match msg.as_str() {
                "Sink_Capabilities_Extended" | "EPR_Sink_Capabilities" => {
                    add_info(&mut out.fields, "SKEDB", &pd::skedb_info(block))
                }
                "Battery_Capabilities" => {
                    add_info(&mut out.fields, "BCDB", &pdmsg::battery_cap_info(block))
                }
                "Manufacturer_Info" => {
                    add_info(&mut out.fields, "MFInfo", &pdmsg::manufacturer_info(block))
                }
                "Country_Info" => {
                    for (i, info) in pdmsg::country_info_blocks(block).iter().enumerate() {
                        add_info(&mut out.fields, &format!("CBDB{}", i + 1), info);
                    }
                }
                "Vendor_Defined_Extended" if required % 4 == 0 => {
                    let objs = obj_from_le(block);
                    if let Some(info) = pdmsg::vdm_info_with_sop(&objs, sop_nibble == 0xC) {
                        add_info(&mut out.fields, "VDM", &info);
                    } else {
                        out.fields.push((
                            "扩展数据原始值".into(),
                            block
                                .iter()
                                .map(|b| format!("{b:02X}"))
                                .collect::<Vec<_>>()
                                .join(" "),
                        ));
                    }
                }
                _ => out.fields.push((
                    "扩展数据原始值".into(),
                    block
                        .iter()
                        .map(|b| format!("{b:02X}"))
                        .collect::<Vec<_>>()
                        .join(" "),
                )),
            }
        } else {
            out.fields.push((
                "扩展数据原始值".into(),
                block
                    .iter()
                    .map(|b| format!("{b:02X}"))
                    .collect::<Vec<_>>()
                    .join(" "),
            ));
        }
        let wire_end = 5 + payload_capacity;
        if bytes.len() >= wire_end + 4 {
            out.fields
                .push(("PD CRC32".into(), "存在 4 B（未校验）".into()));
        } else {
            out.fields
                .push(("PD CRC32".into(), "未提供（CRC16 仅 HID 层）".into()));
        }
        return Some(out);
    }

    let wire_end = 3usize.saturating_add(nobj.saturating_mul(4));
    if bytes.len() < wire_end {
        out.fields.push((
            "数据对象".into(),
            format!(
                "不完整：收到 {} B，需 {} B",
                bytes.len().saturating_sub(3),
                nobj * 4
            ),
        ));
        out.fields
            .push(("PD CRC32".into(), "未提供（CRC16 仅 HID 层）".into()));
        return Some(out);
    }
    let objs = obj_from_le(&bytes[3..wire_end]);
    if bytes.len() >= wire_end + 4 {
        out.fields
            .push(("PD CRC32".into(), "存在 4 B（未校验）".into()));
    } else {
        out.fields
            .push(("PD CRC32".into(), "未提供（CRC16 仅 HID 层）".into()));
    }
    for (i, v) in objs.iter().copied().enumerate() {
        out.fields.push((format!("DO{i} 原始值"), hex32(v)));
    }

    match msg.as_str() {
        "Source_Capabilities" | "Sink_Capabilities" | "EPR_Sink_Capabilities" => {
            for (i, v) in objs.iter().copied().enumerate() {
                add_info(&mut out.fields, &format!("PDO{}", i + 1), &pd::pdo_info(v));
                out.has_pdo_rows = true;
            }
        }
        "Request" => {
            if let Some(v) = objs.first().copied() {
                let mut info = pd::rdo_info(v, pd::rdo_pdo_of(v, sc_context));
                if sc_context.is_empty() {
                    for (key, value) in &mut info.fields {
                        if key == "目标电压" && value == "—" {
                            *value = "未知（未提供 Source_Capabilities 上下文）".into();
                        }
                    }
                }
                add_info(&mut out.fields, "RDO", &info);
                add_rdo_flags(&mut out.fields, v);
            }
        }
        "EPR_Request" => {
            if let Some(v) = objs.first().copied() {
                let info = pd::rdo_info(v, objs.get(1).copied());
                add_info(&mut out.fields, "RDO", &info);
                add_rdo_flags(&mut out.fields, v);
                let pos = (v >> 28) & 0xF;
                if objs.len() >= 2 && pos >= 1 {
                    add_info(
                        &mut out.fields,
                        &format!("PDO{pos}"),
                        &pd::pdo_info(objs[1]),
                    );
                    out.has_pdo_rows = true;
                }
            }
        }
        "EPR_Mode" => {
            if let Some(info) = pd::epr_mode_info(&objs) {
                add_info(&mut out.fields, "EPR Mode", &info);
            }
        }
        "Vendor_Defined" | "Vendor_Defined_Extended" => {
            if let Some(info) = pdmsg::vdm_info_with_sop(&objs, sop_nibble == 0xC) {
                add_info(&mut out.fields, "VDM", &info);
            }
        }
        "Source_Info" => {
            for (i, info) in pdmsg::source_info_blocks(&objs).iter().enumerate() {
                add_info(&mut out.fields, &format!("SIDO{}", i + 1), info);
            }
        }
        "Battery_Status" => {
            if let Some(v) = objs.first().copied() {
                add_info(&mut out.fields, "BSDO", &pd::bsdo_info(v));
            }
        }
        _ => {}
    }
    Some(out)
}

pub(crate) fn parse_hex(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for token in text.split_ascii_whitespace() {
        if token.len() != 2 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        out.push(u8::from_str_radix(token, 16).ok()?);
    }
    (!out.is_empty()).then_some(out)
}

/// Return the Source_Capabilities PDO list for the legacy decoder's Request context.
pub(crate) fn source_capabilities(bytes: &[u8]) -> Option<Vec<u32>> {
    let token = *bytes.first()?;
    let sop = token >> 4;
    if !matches!(sop, 0x0 | 0xC | 0xE) || bytes.len() < 3 {
        return None;
    }
    let header = u16::from_le_bytes([bytes[1], bytes[2]]);
    let nobj = usize::from((header >> 12) & 7);
    if header & 0x8000 != 0 || nobj == 0 || pd::pd_type_name(header, nobj as u8) != "Source_Capabilities" {
        return None;
    }
    let end = 3usize.checked_add(nobj.checked_mul(4)?)?;
    if bytes.len() < end {
        return None;
    }
    Some(obj_from_le(&bytes[3..end]))
}

/// Extract the protocol body from a HID envelope when only `整帧` is available.
pub(crate) fn body_from_frame(bytes: &[u8]) -> Option<&[u8]> {
    let off = if bytes.first() == Some(&0) && bytes.get(1).is_some_and(|b| *b == 0x55 || *b == 0xAA)
    {
        1
    } else {
        0
    };
    if !matches!(bytes.get(off), Some(0x55 | 0xAA)) {
        return None;
    }
    let declared = usize::from(*bytes.get(off + 1)?);
    if declared < 5 || off + declared > bytes.len() {
        return None;
    }
    Some(&bytes[off + 3..off + declared - 2])
}
