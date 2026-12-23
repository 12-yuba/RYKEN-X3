//! Structured message details for the legacy PD/UFCS analyzer.
//!
//! This module consumes the generated Slint `MessageItem` and presents its
//! structured PD fields. The protocol payload is decoded only when it contains
//! a complete SOP token/header/object layout; otherwise the original bytes and
//! legacy prose remain available.

use crate::MessageItem;

#[path = "pd_detail_decode.rs"]
mod pd_detail_decode;

/// Build ordered label/value rows for a captured PD or UFCS message.
///
/// The capture elapsed time is already stored by the caller in `item.elapsed`;
/// no clock or device access is performed here.
pub fn message_detail_fields(item: &MessageItem) -> Vec<(String, String)> {
    message_detail_fields_with_context(item, &[])
}

/// Build detail rows with an optional Source_Capabilities PDO list.
///
/// The empty-list wrapper above preserves the existing public API. Callers
/// that have a matching Source_Capabilities transaction can pass its raw PDO
/// values to let an ordinary Request RDO show its target voltage.
pub fn message_detail_fields_with_context(
    item: &MessageItem,
    sc_context: &[u32],
) -> Vec<(String, String)> {
    let mut fields = Vec::with_capacity(13);
    push_if_present(&mut fields, "编号", item.number.as_str());
    push_if_present(&mut fields, "耗时", item.elapsed.as_str());
    push_if_present(&mut fields, "协议", item.protocol.as_str());
    push_if_present(&mut fields, "SOP", item.sop.as_str());
    push_if_present(&mut fields, "报文", item.name.as_str());
    push_if_present(&mut fields, "报文 ID", item.message_id.as_str());
    push_if_present(&mut fields, "方向", item.direction.as_str());
    push_if_present(&mut fields, "修订版", item.revision.as_str());
    push_if_present(&mut fields, "扩展报文", item.extended.as_str());
    push_if_present(&mut fields, "VBUS", item.voltage.as_str());
    push_if_present(&mut fields, "IBUS", item.current.as_str());
    push_if_present(&mut fields, "CRC", item.crc.as_str());

    let protocol_bytes = protocol_bytes(item);
    let decoded = protocol_bytes
        .as_deref()
        .and_then(|bytes| pd_detail_decode::decode(bytes, sc_context));
    if let Some(decoded) = &decoded {
        fields.extend(decoded.fields.iter().cloned());
    }

    let (pdos, extra_summary) = split_summary(item.detail.as_str());
    if !extra_summary.is_empty() {
        fields.push(("解析摘要".into(), extra_summary));
    }
    // Once a valid PD header was decoded, object rows come only from the
    // message type. This prevents arbitrary prose containing “P1” from being
    // presented as a PDO, while retaining the legacy fallback for old/imported
    // rows whose detail text has no SOP token and header.
    if decoded.as_ref().map_or(true, |d| !d.valid_header) {
        for (label, value) in pdos {
            fields.push((label, value));
        }
    }
    push_if_present(
        &mut fields,
        "协议数据",
        protocol_bytes
            .as_deref()
            .map(|bytes| {
                bytes
                    .iter()
                    .map(|b| format!("{b:02X}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .as_deref()
            .unwrap_or(""),
    );
    push_if_present(&mut fields, "整帧", item.bytes.as_str());
    fields
}

/// Source_Capabilities context for decoding a later ordinary Request message.
pub(crate) fn source_capabilities(item: &MessageItem) -> Option<Vec<u32>> {
    let bytes = protocol_bytes(item)?;
    pd_detail_decode::source_capabilities(&bytes)
}

fn protocol_bytes(item: &MessageItem) -> Option<Vec<u8>> {
    protocol_data_from_detail(item.detail.as_str())
        .and_then(|hex| pd_detail_decode::parse_hex(&hex))
        .or_else(|| {
            pd_detail_decode::parse_hex(item.bytes.as_str()).and_then(|bytes| {
                pd_detail_decode::body_from_frame(&bytes).map(|body| body.to_vec())
            })
        })
}

/// Keep the legacy decoder's non-PDO prose (Request RDO, VDM fields,
/// reassembly notes) as well as splitting PDO objects into their own rows.
fn split_summary(detail: &str) -> (Vec<(String, String)>, String) {
    let mut pdos = Vec::new();
    let mut rest = Vec::new();
    for part in detail.split(" · ") {
        let part = part.trim();
        if part.is_empty() || part.starts_with('[') {
            break;
        }
        let is_pdo = part.split_once(' ').is_some_and(|(label, value)| {
            let digits = label.strip_prefix('P').unwrap_or("");
            !digits.is_empty()
                && digits.bytes().all(|byte| byte.is_ascii_digit())
                && !value.trim().is_empty()
        });
        if is_pdo {
            let (label, value) = part.split_once(' ').unwrap_or(("", ""));
            pdos.push((label.to_owned(), value.trim().to_owned()));
        } else {
            rest.push(part);
        }
    }
    (pdos, rest.join(" · "))
}

fn push_if_present(fields: &mut Vec<(String, String)>, label: &str, value: &str) {
    let value = value.trim();
    if !value.is_empty() && value != "—" && value != "-" {
        fields.push((label.to_owned(), value.to_owned()));
    }
}

/// The capture detail appends `[CRC status] <protocol hex>` as its final
/// components. Return that byte text only when every token is a byte; otherwise
/// leave it unavailable instead of presenting unrelated prose as wire data.
fn protocol_data_from_detail(detail: &str) -> Option<String> {
    let parts: Vec<&str> = detail.split(" · ").collect();
    for (index, part) in parts.iter().enumerate() {
        let marker = part.trim();
        let Some((status, trailing)) = marker.strip_prefix('[').and_then(|s| s.split_once(']'))
        else {
            continue;
        };
        if status.trim().is_empty() {
            continue;
        }
        let hex = if trailing.trim().is_empty() {
            parts.get(index + 1)?.trim()
        } else {
            trailing.trim()
        };
        let tokens: Vec<&str> = hex.split_ascii_whitespace().collect();
        if tokens.is_empty()
            || tokens.iter().any(|token| {
                token.len() != 2 || !token.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        {
            return None;
        }
        return Some(
            tokens
                .iter()
                .map(|token| token.to_ascii_uppercase())
                .collect::<Vec<_>>()
                .join(" "),
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> MessageItem {
        MessageItem {
            number: "17".into(),
            elapsed: "00:01.234".into(),
            protocol: "PD".into(),
            name: "Source_Capabilities".into(),
            short_name: "SrcCap".into(),
            tint: crate::message_tint("Source_Capabilities"),
            sop: "SOP".into(),
            message_id: "2".into(),
            direction: "Source".into(),
            direction_label: "SRC→SNK".into(),
            revision: "3.0".into(),
            extended: "否".into(),
            voltage: "5.000V".into(),
            current: "0.500A".into(),
            detail: "Source_Capabilities · P1 5.00V / 3.00A · P2 PPS 3.30–11.00V / 3.00A · [CRC16 OK] 21 91 01 2C".into(),
            crc: "CRC16 OK".into(),
            bytes: "E1 21 91 01 2C 00 00 00".into(),
        }
    }

    #[test]
    fn emits_metadata_pdos_protocol_data_and_full_frame() {
        let fields = message_detail_fields(&sample());
        assert!(fields.contains(&("编号".into(), "17".into())));
        assert!(fields.contains(&("耗时".into(), "00:01.234".into())));
        assert!(fields.contains(&("SOP".into(), "SOP".into())));
        assert!(fields.contains(&("报文".into(), "Source_Capabilities".into())));
        assert!(fields.contains(&("方向".into(), "Source".into())));
        assert!(fields.contains(&("VBUS".into(), "5.000V".into())));
        assert!(fields.contains(&("IBUS".into(), "0.500A".into())));
        assert!(fields.contains(&("CRC".into(), "CRC16 OK".into())));
        assert!(fields.contains(&("P1".into(), "5.00V / 3.00A".into())));
        assert!(fields.contains(&("P2".into(), "PPS 3.30–11.00V / 3.00A".into())));
        assert!(fields.contains(&("解析摘要".into(), "Source_Capabilities".into())));
        assert!(fields.contains(&("协议数据".into(), "21 91 01 2C".into())));
        assert!(fields.contains(&("整帧".into(), "E1 21 91 01 2C 00 00 00".into())));
    }

    #[test]
    fn omits_empty_values_and_rejects_non_byte_protocol_text() {
        let mut item = sample();
        item.number = "".into();
        item.elapsed = "—".into();
        item.detail = "Vendor message · [CRC16 OK] not-hex".into();
        let fields = message_detail_fields(&item);
        assert!(!fields
            .iter()
            .any(|(label, _)| label == "编号" || label == "耗时" || label == "协议数据"));
        assert!(!fields.iter().any(|(label, _)| label == "P1"));
    }

    #[test]
    fn parses_pdo_rows_without_assuming_protocol_bytes() {
        let (pdos, summary) =
            split_summary("Source_Capabilities · P1 5.00V / 3.00A · P2 PPS 3.30–11.00V / 3.00A");
        assert_eq!(
            pdos,
            vec![
                ("P1".into(), "5.00V / 3.00A".into()),
                ("P2".into(), "PPS 3.30–11.00V / 3.00A".into()),
            ]
        );
        assert_eq!(summary, "Source_Capabilities");
        let (pdos, summary) = split_summary("VendorDefined · Product P1 details");
        assert!(pdos.is_empty());
        assert_eq!(
            summary, "VendorDefined · Product P1 details",
            "arbitrary prose must not be mistaken for a PDO"
        );
    }

    fn pd_item(name: &str, protocol: &[u8]) -> MessageItem {
        let hex = protocol
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(" ");
        MessageItem {
            number: "1".into(),
            elapsed: "00:00.001".into(),
            protocol: "PD".into(),
            name: name.into(),
            short_name: name.into(),
            tint: crate::message_tint(name),
            sop: "SOP".into(),
            message_id: "0".into(),
            direction: "Source".into(),
            direction_label: "Source".into(),
            revision: "PD 3.x".into(),
            extended: "否".into(),
            voltage: "—".into(),
            current: "—".into(),
            detail: format!("{name} · [CRC16 OK] {hex}").into(),
            crc: "CRC16 OK".into(),
            bytes: hex.into(),
        }
    }

    #[test]
    fn epr_request_decodes_copy_pdo_and_all_flags() {
        // PD header: EPR_Request, 2 DO, PD 3.x, Source role.
        let mut bytes = vec![0xE1, 0x89, 0x21];
        bytes.extend_from_slice(&0x1344_B12Cu32.to_le_bytes());
        bytes.extend_from_slice(&0x0A81_912Cu32.to_le_bytes());
        let fields = message_detail_fields(&pd_item("EPR_Request", &bytes));
        assert!(fields
            .iter()
            .any(|(k, v)| k == "PDO1" && v.contains("5.00V / 3.00A")));
        for flag in [
            "GiveBack",
            "Capability Mismatch",
            "USB Comm Capable",
            "No USB Suspend",
            "Unchunked Ext Msg",
            "EPR Capable",
        ] {
            assert!(fields.iter().any(|(k, _)| k == flag), "missing flag {flag}");
        }
        assert!(fields
            .iter()
            .any(|(k, v)| k == "GiveBack" && v.contains("（0）")));
        assert!(fields
            .iter()
            .any(|(k, v)| k == "EPR Capable" && v.contains("（1）")));
        assert!(fields
            .iter()
            .any(|(k, v)| k == "CRC16 归属" && v.contains("HID")));
        assert!(fields
            .iter()
            .any(|(k, v)| k == "PD CRC32" && v.contains("未提供")));
    }

    #[test]
    fn epr_request_uses_rdo_position_for_pdo8_copy() {
        let mut bytes = vec![0xE1, 0x89, 0x21];
        bytes.extend_from_slice(&0x8347_D1F4u32.to_le_bytes());
        bytes.extend_from_slice(&0x0008_C1F4u32.to_le_bytes());
        let fields = message_detail_fields(&pd_item("EPR_Request", &bytes));
        assert!(fields
            .iter()
            .any(|(k, v)| k == "PDO8" && v.contains("28.00V / 5.00A")));
        assert!(!fields.iter().any(|(k, _)| k == "PDO2"));
    }

    #[test]
    fn epr_mode_action_three_is_success() {
        let mut bytes = vec![0xE1, 0x8A, 0x10];
        bytes.extend_from_slice(&0x0300_0000u32.to_le_bytes());
        let fields = message_detail_fields(&pd_item("EPR_Mode", &bytes));
        assert!(fields
            .iter()
            .any(|(k, v)| k == "EPR Mode" && v.contains("进入成功")));
        assert!(!fields.iter().any(|(k, _)| k.starts_with("PDO")));
    }

    #[test]
    fn ordinary_request_uses_last_source_capability_context() {
        let mut source = vec![0xE0, 0x01, 0x10];
        source.extend_from_slice(&0x0001_912Cu32.to_le_bytes()); // Fixed PDO 5V / 3A.
        let caps = pd_detail_decode::source_capabilities(&source).unwrap();
        let mut request = vec![0xE0, 0x02, 0x10];
        request.extend_from_slice(&0x1004_B000u32.to_le_bytes()); // Position 1, 3A.
        let fields = message_detail_fields_with_context(&pd_item("Request", &request), &caps);
        assert!(fields.iter().any(|(k, v)| k == "RDO 目标电压" && v.contains("5.00 V")), "fields={fields:?}");
        assert!(fields.iter().any(|(k, v)| k == "RDO Operating Current" && v.contains("3.00 A")));
    }
}
