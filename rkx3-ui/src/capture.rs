//! Legacy-compatible protocol capture decoding for the RYKEN-X3 USB envelope.
//! The UI records decoded protocol frames separately from measurement traffic.

use rkx3_core::frame;
use rkx3_core::{pd, pdmsg, ufcs};
use std::collections::BTreeMap;

pub const PD_CSV_HEADER: [&str; 13] = ["序号", "类型", "SOP", "报文", "ID", "方向", "耗时(ms)", "VBUS(V)", "IBUS(A)", "D+(V)", "D-(V)", "数据", "解析"];
const APK_PD_CSV_HEADER: [&str; 14] = ["序号", "时间(s)", "SOP", "帧类型", "消息", "报文类型", "对象数", "Rev", "ID", "方向", "VBUS(V)", "IBUS(A)", "数据", "备注"];

/// Build the legacy PD-analyzer CSV columns from the same durable records as RPD.
/// Raw protocol bytes are preserved exactly; fields unavailable in RPD remain blank.
pub fn encode_pd_csv(records: &[rkx3_core::protocol_record::Record]) -> Result<Vec<u8>, String> {
    use std::fmt::Write as _;
    if records.is_empty() { return Err("没有可导出的 PD 记录".into()); }
    fn cell(value: &str) -> String {
        if value.bytes().any(|b| matches!(b, b',' | b'"' | b'\r' | b'\n')) {
            format!("\"{}\"", value.replace('"', "\"\""))
        } else { value.to_string() }
    }
    let mut out = String::with_capacity(records.len().saturating_mul(100).min(64 * 1024 * 1024));
    out.push('\u{FEFF}');
    out.push_str(&PD_CSV_HEADER.join(","));
    out.push_str("\r\n");
    for (index, record) in records.iter().enumerate() {
        let packet = if record.protocol_data.len() <= 250 {
            let len = record.protocol_data.len() + 5;
            let mut frame = Vec::with_capacity(len);
            frame.extend_from_slice(&[0x55, len as u8, 0x30]);
            frame.extend_from_slice(&record.protocol_data);
            let crc = rkx3_core::frame::crc16(&frame);
            frame.extend_from_slice(&crc.to_be_bytes());
            match decode(&frame, CaptureMode::Pd) { Some(CaptureEvent::Packet(packet)) => Some(packet), _ => None }
        } else { None };
        let sop = packet.as_ref().map(|p| p.sop.clone()).unwrap_or_else(||
            record.protocol_data.first().map(|b| format!("0x{:02X}", b)).unwrap_or_default());
        let name = packet.as_ref().map(|p| p.name.as_str()).unwrap_or("原始 PD 数据");
        let id = packet.as_ref().map(|p| p.message_id.as_str()).unwrap_or("");
        let direction = packet.as_ref().map(|p| p.direction.as_str()).unwrap_or("");
        let summary = packet.as_ref().map(|p| p.summary.as_str()).unwrap_or("");
        let data = record.protocol_data.iter().map(|b| format!("{:02X}", b)).collect::<Vec<_>>().join(" ");
        let _ = write!(out, "{},{},{},{},{},{},{},{:.4},{:.4},,,{},{}\r\n",
            index + 1, cell("PD"), cell(&sop), cell(name), cell(id), cell(direction), record.time_ms,
            record.voltage, record.current, cell(&data), cell(summary));
        if out.len() > 64 * 1024 * 1024 { return Err("CSV 导出超过 64 MiB 上限".into()); }
    }
    Ok(out.into_bytes())
}

/// Strictly import the PD-only CSV emitted by the legacy/Rust analyzer.
/// The whole file is validated before returning any records to the caller.
pub fn decode_pd_csv(bytes: &[u8]) -> Result<Vec<rkx3_core::protocol_record::Record>, String> {
    const MAX_BYTES: usize = 64 * 1024 * 1024;
    const FORMAT_RUST_13: u8 = 1;
    const FORMAT_APK_14: u8 = 2;
    if bytes.is_empty() || bytes.len() > MAX_BYTES { return Err("CSV 文件须为 1 至 64 MiB".into()); }
    let mut text = std::str::from_utf8(bytes).map_err(|e| format!("CSV 不是有效 UTF-8：{e}"))?;
    text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut records = Vec::new();
    let mut header_seen = false;
    let mut format = 0u8;
    let mut footer_started = false;
    let mut line = 0usize;
    let mut total_protocol_bytes = 0usize;
    visit_csv_rows(text, |row| {
        line += 1;
        if !header_seen {
            let header = row.iter().map(String::as_str).collect::<Vec<_>>();
            format = if header == PD_CSV_HEADER { FORMAT_RUST_13 }
                else if header == APK_PD_CSV_HEADER { FORMAT_APK_14 }
                else { return Err("CSV 表头不匹配 PD 13 列或旧 APK 14 列格式".into()); };
            header_seen = true;
            return Ok(());
        }
        if row.iter().all(String::is_empty) { return Ok(()); }
        if format == FORMAT_APK_14 && row.len() == 1 && row[0].starts_with('#') {
            footer_started = true; // Legacy APK appends text-event comments after its CSV table.
            return Ok(());
        }
        if footer_started { return Err("APK CSV 文本事件之后出现数据行".into()); }
        let data_line = line;
        let (time_ms, voltage_col, current_col, data_col) = match format {
            FORMAT_RUST_13 => {
                if row.len() != PD_CSV_HEADER.len() { return Err(format!("CSV 第 {data_line} 行应有 13 列，实际 {} 列", row.len())); }
                if row[1] != "PD" { return Err(format!("CSV 第 {data_line} 行协议类型不是 PD")); }
                let ms = row[6].parse::<u64>().map_err(|_| format!("CSV 第 {data_line} 行耗时(ms)无效"))?;
                (ms, 7, 8, 11)
            }
            FORMAT_APK_14 => {
                if row.len() != APK_PD_CSV_HEADER.len() { return Err(format!("APK CSV 第 {data_line} 行应有 14 列，实际 {} 列", row.len())); }
                if row[3].eq_ignore_ascii_case("UFCS") { return Err(format!("APK CSV 第 {data_line} 行是 UFCS，当前只支持 PD")); }
                let ms = parse_apk_seconds(&row[1]).ok_or_else(|| format!("APK CSV 第 {data_line} 行时间(s)无效"))?;
                if row[10].trim().is_empty() || row[11].trim().is_empty() {
                    return Err(format!("APK CSV 第 {data_line} 行缺少 VBUS/IBUS；为避免伪造测量值，拒绝导入"));
                }
                (ms, 10, 11, 12)
            }
            _ => return Err("未识别 CSV 格式".into()),
        };
        let parse_number = |col: usize, name: &str| -> Result<f64, String> {
            row[col].trim().parse::<f64>().ok().filter(|v| v.is_finite()).ok_or_else(|| format!("CSV 第 {data_line} 行{name}无效"))
        };
        let voltage = parse_number(voltage_col, "VBUS")?;
        let current = parse_number(current_col, "IBUS")?;
        let protocol_data = parse_pd_csv_hex(&row[data_col], data_line)?;
        let Some(next_total) = total_protocol_bytes.checked_add(protocol_data.len()) else {
            return Err("CSV 协议字节总量溢出".into());
        };
        if next_total > MAX_BYTES {
            return Err("CSV 协议字节总量超过 64 MiB 上限".into());
        }
        total_protocol_bytes = next_total;
        records.push(rkx3_core::protocol_record::Record { time_ms, voltage, current, protocol_data });
        Ok(())
    })?;
    if !header_seen { return Err("CSV 缺少表头".into()); }
    if records.is_empty() { return Err("CSV 中没有 PD 报文记录".into()); }
    Ok(records)
}

fn parse_pd_csv_hex(text: &str, line: usize) -> Result<Vec<u8>, String> {
    let mut data = Vec::new();
    for token in text.split_whitespace() {
        if token.len() != 2 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("CSV 第 {line} 行协议数据须由两位十六进制字节组成"));
        }
        data.push(u8::from_str_radix(token, 16).map_err(|_| format!("CSV 第 {line} 行协议数据无效"))?);
        if data.len() > rkx3_core::protocol_record::MAX_PROTOCOL_BYTES_PER_RECORD {
            return Err(format!("CSV 第 {line} 行协议数据超过单条上限"));
        }
    }
    if data.len() < 3 || data[0] & 0xF0 != 0xE0 {
        return Err(format!("CSV 第 {line} 行不是有效的 PD SOP 数据"));
    }
    Ok(data)
}

fn parse_apk_seconds(text: &str) -> Option<u64> {
    let (whole, fraction) = match text.split_once('.') {
        Some((whole, fraction)) if !fraction.is_empty() && fraction.len() <= 3
            && fraction.bytes().all(|b| b.is_ascii_digit()) => (whole, fraction),
        Some(_) => return None,
        None => (text, ""),
    };
    if whole.is_empty() || !whole.bytes().all(|b| b.is_ascii_digit()) { return None; }
    let seconds = whole.parse::<u64>().ok()?;
    let millis = match fraction.len() {
        0 => 0,
        1 => fraction.parse::<u64>().ok()? * 100,
        2 => fraction.parse::<u64>().ok()? * 10,
        3 => fraction.parse::<u64>().ok()?,
        _ => return None,
    };
    seconds.checked_mul(1000)?.checked_add(millis)
}

fn visit_csv_rows(text: &str, mut visit: impl FnMut(Vec<String>) -> Result<(), String>) -> Result<(), String> {
    let bytes = text.as_bytes();
    let mut row = Vec::new();
    let mut field = Vec::new();
    let mut quoted = false;
    let mut after_quote = false;
    let mut i = 0;
    while i < bytes.len() {
        let ch = bytes[i];
        if quoted {
            if ch == b'"' {
                if bytes.get(i + 1) == Some(&b'"') { field.push(b'"'); i += 1; }
                else { quoted = false; after_quote = true; }
            } else { field.push(ch); }
        } else if after_quote {
            match ch {
                b',' => { row.push(String::from_utf8(std::mem::take(&mut field)).map_err(|e| format!("CSV 字段不是 UTF-8：{e}"))?); after_quote = false; }
                b'\n' => {
                    row.push(String::from_utf8(std::mem::take(&mut field)).map_err(|e| format!("CSV 字段不是 UTF-8：{e}"))?);
                    if row.iter().all(String::is_empty) { row.clear(); } else { visit(std::mem::take(&mut row))?; }
                    after_quote = false;
                }
                b'\r' if bytes.get(i + 1) == Some(&b'\n') => {
                    row.push(String::from_utf8(std::mem::take(&mut field)).map_err(|e| format!("CSV 字段不是 UTF-8：{e}"))?);
                    if row.iter().all(String::is_empty) { row.clear(); } else { visit(std::mem::take(&mut row))?; }
                    after_quote = false; i += 1;
                }
                _ => return Err("CSV 引号后只能接逗号或换行".into()),
            }
        } else {
            match ch {
                b'"' if field.is_empty() => quoted = true,
                b'"' => return Err("CSV 未加引号字段中出现双引号".into()),
                b',' => row.push(String::from_utf8(std::mem::take(&mut field)).map_err(|e| format!("CSV 字段不是 UTF-8：{e}"))?),
                b'\n' => {
                    row.push(String::from_utf8(std::mem::take(&mut field)).map_err(|e| format!("CSV 字段不是 UTF-8：{e}"))?);
                    if row.iter().all(String::is_empty) { row.clear(); } else { visit(std::mem::take(&mut row))?; }
                }
                b'\r' if bytes.get(i + 1) == Some(&b'\n') => {
                    row.push(String::from_utf8(std::mem::take(&mut field)).map_err(|e| format!("CSV 字段不是 UTF-8：{e}"))?);
                    if row.iter().all(String::is_empty) { row.clear(); } else { visit(std::mem::take(&mut row))?; }
                    i += 1;
                }
                b'\r' => return Err("CSV 含有非 CRLF 回车".into()),
                _ => field.push(ch),
            }
        }
        i += 1;
    }
    if quoted { return Err("CSV 引号未闭合".into()); }
    if after_quote || !field.is_empty() || !row.is_empty() {
        row.push(String::from_utf8(field).map_err(|e| format!("CSV 字段不是 UTF-8：{e}"))?);
        if !row.iter().all(String::is_empty) { visit(row)?; }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMode { Pd, Ufcs, Svooc, Scp }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrcStatus { Crc16Ok, Crc8Ok, Invalid }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturePacket {
    pub protocol: &'static str,
    pub name: String,
    pub sop: String,
    pub message_id: String,
    pub direction: String,
    pub revision: String,
    pub summary: String,
    pub raw_frame: Vec<u8>,
    /// Protocol bytes after the outer 0x30 envelope, excluding outer CRC.
    pub protocol_data: Vec<u8>,
    pub crc: CrcStatus,
    pub extended: bool,
    pub ext_header: Option<u16>,
    pub ext_data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureEvent {
    GateResponse(String),
    DeviceText(String),
    Packet(CapturePacket),
}

#[derive(Debug, Clone)]
struct Envelope<'a> {
    cmd: u8,
    body: &'a [u8],
    raw: &'a [u8],
    crc16_ok: bool,
}

fn envelope(report: &[u8]) -> Option<Envelope<'_>> {
    let off = if report.first().copied() == Some(0) && report.get(1).is_some_and(|b| *b == 0x55 || *b == 0xAA) { 1 } else { 0 };
    let sync = *report.get(off)?;
    if sync != 0x55 && sync != 0xAA { return None; }
    let declared = *report.get(off + 1)? as usize;
    if declared < 5 || off + declared > report.len() { return None; }
    let raw = &report[off..off + declared];
    let cmd = raw[2];
    let body = &raw[3..declared - 2];
    let expected = u16::from_be_bytes([raw[declared - 2], raw[declared - 1]]);
    Some(Envelope { cmd, body, raw, crc16_ok: frame::crc16(&raw[..declared - 2]) == expected })
}

/// Best-effort outer command byte for capture diagnostics, even when LEN/CRC is bad.
pub fn command_hint(report: &[u8]) -> Option<u8> {
    let off = if report.first().copied() == Some(0) && report.get(1).is_some_and(|b| *b == 0x55 || *b == 0xAA) { 1 } else { 0 };
    let sync = *report.get(off)?;
    if sync != 0x55 && sync != 0xAA { return None; }
    report.get(off + 2).copied()
}

/// Explain why an arriving 0x30 PD envelope was rejected by the decoder.
pub fn pd_rejection_reason(report: &[u8]) -> Option<&'static str> {
    if command_hint(report)? != 0x30 { return None; }
    if matches!(decode(report, CaptureMode::Pd), Some(CaptureEvent::Packet(_) | CaptureEvent::DeviceText(_))) {
        return None;
    }
    let Some(e) = envelope(report) else { return Some("外层 LEN/截帧无效"); };
    if !e.crc16_ok { return Some("外层 CRC16 错误"); }
    if e.body.is_empty() { return Some("0x30 协议数据为空"); }
    if e.body.iter().all(|b| (0x20..0x7f).contains(b)) { return Some("可打印设备文本，不是 PD 报文"); }
    if e.body.len() < 3 { return Some("PD 数据不足以包含 token 和两字节消息头"); }
    let h = u16::from_le_bytes([e.body[1], e.body[2]]);
    let nobj = ((h >> 12) & 7) as usize;
    let extended = h & 0x8000 != 0;
    let header_len = if extended { 5 } else { 3 };
    if e.body.len() < header_len + if extended { 0 } else { nobj * 4 } {
        return Some("PD NDO 与实收对象长度不符");
    }
    Some("PD 扩展头/分块/负载长度校验未通过")
}

fn crc8_position(bytes: &[u8]) -> Option<usize> {
    let start = bytes.len().saturating_sub(4).max(4);
    (start..bytes.len()).rev().find(|&i| ufcs::crc8(&bytes[..i]) == bytes[i])
}

fn mk_packet(env: &Envelope<'_>, mode: CaptureMode, name: String, sop: String, id: String,
             direction: String, revision: String, summary: String, protocol_data: Vec<u8>, crc: CrcStatus, extended: bool) -> CapturePacket {
    CapturePacket { protocol: match mode { CaptureMode::Pd => "PD", CaptureMode::Ufcs => "UFCS", CaptureMode::Svooc => "SVOOC", CaptureMode::Scp => "SCP" },
        name, sop, message_id: id, direction, revision, summary, raw_frame: env.raw.to_vec(), protocol_data, crc, extended,
        ext_header: None, ext_data: Vec::new() }
}

/// Decode one complete HID report. Only protocol-bearing command 0x30 is analyzed;
/// 0x20 measurements, INFO, detector, tier and offline responses are excluded.
pub fn decode(report: &[u8], mode: CaptureMode) -> Option<CaptureEvent> {
    let e = match envelope(report) {
        Some(e) => e,
        None if mode == CaptureMode::Ufcs => {
            let raw = if report.first() == Some(&0) { report.get(1..)? } else { report };
            // Old firmware sent AA directly before a UFCS frame, without LEN/30.
            if raw.first() != Some(&0xAA) { return None; }
            let old = Envelope { cmd: 0x30, body: &raw[1..], raw, crc16_ok: false };
            return decode_ufcs(&old);
        }
        None => return None,
    };
    if e.cmd == 0x03 {
        if !e.crc16_ok { return None; }
        if !e.body.iter().all(|b| (0x20..0x7f).contains(b)) { return None; }
        let text = String::from_utf8_lossy(e.body).into_owned();
        return (!text.is_empty()).then_some(CaptureEvent::GateResponse(text));
    }
    if e.cmd != 0x30 { return None; }
    // 旧上位机 parseProto 对 0x30 的 data 一律按报文解码，没有“首字节 0x0F
    // 就丢弃”的特例。这个特例会把 firmware 以 0x0F token 送来的 SOP 控制/
    // VDM 报文（KM 对照缺失的 Soft_Reset / Accept / Vendor_Defined）整块吃掉。
    // 是否真是 PD 报文交给 decode_pd 的头/长度校验判断，不靠首字节猜。
    let raw_crc = crc8_position(e.raw);
    match mode {
        CaptureMode::Pd => decode_pd(&e),
        CaptureMode::Ufcs => decode_ufcs(&e),
        CaptureMode::Svooc | CaptureMode::Scp => {
            let crc = if raw_crc.is_some() { CrcStatus::Crc8Ok } else if e.crc16_ok { CrcStatus::Crc16Ok } else { CrcStatus::Invalid };
            let protocol_data = raw_crc.map(|i| e.raw[3..i].to_vec()).unwrap_or_else(|| e.body.to_vec());
            if protocol_data.is_empty() { return None; }
            Some(CaptureEvent::Packet(mk_packet(&e, mode, "原始协议数据".into(), "RAW".into(), "—".into(), "—".into(), "—".into(),
                format!("{} bytes", protocol_data.len()), protocol_data, crc, false)))
        }
    }
}

fn decode_pd(e: &Envelope<'_>) -> Option<CaptureEvent> {
    if !e.crc16_ok || e.body.is_empty() { return None; }
    if e.body.iter().all(|b| (0x20..0x7f).contains(b)) {
        return Some(CaptureEvent::DeviceText(String::from_utf8_lossy(e.body).into_owned()));
    }
    if e.body.len() < 3 { return None; }
    let sop_byte = e.body[0];
    let sop_nibble = sop_byte >> 4;
    let h = u16::from_le_bytes([e.body[1], e.body[2]]);
    let nobj = ((h >> 12) & 7) as usize;
    let extended = h & 0x8000 != 0;
    let header_len = if extended { 5 } else { 3 };
    if e.body.len() < header_len + if extended { 0 } else { nobj * 4 } { return None; }
    let name = pd::pd_type_name(h, nobj as u8);
    // Firmware token values are not USB wire K-codes. Only E/C mappings are
    // confirmed by the legacy capture; do not invent SOP'' for unverified tokens.
    // HID 协议约定高 nibble: 0xE 或 0x0 = SOP，0xC = SOP′（线缆方向）。
    // 旧实现只认 0xE，会把 0x0 的 SOP 报文标成 token 0x0 且方向/摘要错位。
    let sop_standard = matches!(sop_nibble, 0xE | 0x0);
    let sop = match sop_nibble { 0xE | 0x0 => "SOP".into(), 0xC => "SOP′".into(), _ => format!("token 0x{:X}", sop_nibble) };
    let data_role = (h >> 5) & 1;
    let rev = (h >> 6) & 3;
    let power_role = (h >> 8) & 1;
    let id = (h >> 9) & 7;
    let dir = if sop_standard {
        if power_role == 1 { "Source" } else { "Sink" }
    } else if power_role == 1 { "Cable plug" } else { "Port" };
    let revision = match rev { 0 => "PD 1.0", 1 => "PD 2.0", 2 => "PD 3.x", _ => "reserved" }.to_string();
    let mut summary = if sop_standard {
        format!("{} · {} · {} DO · DR{}", revision, dir, nobj, data_role)
    } else {
        format!("{} · {} · {} DO", revision, dir, nobj)
    };
    let mut ext_header = None;
    let mut ext_data = Vec::new();
    if extended {
        let eh = u16::from_le_bytes([e.body[3], e.body[4]]);
        ext_header = Some(eh);
        let size = eh & 0x01ff;
        let chunked = eh & 0x8000 != 0;
        let request = eh & 0x0400 != 0;
        let chunk = (eh >> 11) & 0x0f;
        if size > 260 { return None; }
        let available = e.body.len().saturating_sub(5);
        let required = if chunked {
            if request { 0 } else {
                let start = usize::from(chunk) * 26;
                if start >= usize::from(size) && (size != 0 || chunk != 0) { return None; }
                usize::from(size).saturating_sub(start).min(26)
            }
        } else { usize::from(size) };
        if request && !chunked { return None; }
        if name == "EPR_Source_Capabilities" && !request && usize::from(size) % 4 != 0 { return None; }
        if chunked {
            let expected_objects = (required + 2 + 3) / 4;
            if nobj != expected_objects { return None; }
            let capacity = nobj * 4 - 2;
            if available != capacity && available != capacity + 4 { return None; }
        } else {
            if chunk != 0 { return None; }
            if name == "EPR_Source_Capabilities" && usize::from(size) % 4 != 0 { return None; }
            // Unchunked DataSize can exceed 26 bytes and NDO is not used to infer its payload.
            // Accept either exact DataSize, zero-padded 4-byte alignment, and either form with
            // the optional nested PD CRC32 present. Never infer a short payload from CRC bytes.
            let padded = (required + 3) & !3;
            let payload_len = if available == required || available == padded { available }
                else if available == required + 4 || available == padded + 4 { available - 4 }
                else { return None; };
            if payload_len > required && e.body[5 + required..5 + payload_len].iter().any(|b| *b != 0) { return None; }
        }
        ext_data.extend_from_slice(&e.body[5..5 + required]);
        summary.push_str(&format!(" · Extended {}B · chunked={} chunk={} request={}", size, chunked, chunk, request));
    } else if nobj > 0 {
        let mut objs = Vec::with_capacity(nobj);
        for c in e.body[3..3 + nobj * 4].chunks_exact(4) { objs.push(u32::from_le_bytes([c[0],c[1],c[2],c[3]])); }
        match name.as_str() {
            "Source_Capabilities" | "Sink_Capabilities" | "EPR_Source_Capabilities" => {
                summary.push_str(&objs.iter().enumerate().map(|(i,v)| format!(" · P{} {}",i+1,pd::decode_pdo(*v))).collect::<String>());
            }
            "Vendor_Defined" | "Vendor_Defined_Extended" => summary.push_str(&format!(" · {}",pdmsg::decode_vdm_with_sop(&objs,sop_nibble==0xC))),
            "Request" | "EPR_Request" => summary.push_str(&format!(" · {}",pd::decode_rdo(objs[0],&[]))),
            _ => {}
        }
    }
    let protocol_data = e.body.to_vec();
    let mut packet = mk_packet(e,CaptureMode::Pd,name,sop,id.to_string(),dir.into(),revision,summary,protocol_data,CrcStatus::Crc16Ok,extended);
    packet.ext_header = ext_header;
    packet.ext_data = ext_data;
    Some(CaptureEvent::Packet(packet))
}

#[derive(Debug, Default)]
pub struct ExtendedAssembler {
    size: usize,
    last_ms: u64,
    sop: String,
    next_chunk: u8,
    parts: BTreeMap<u8, Vec<u8>>,
}

impl ExtendedAssembler {
    pub fn clear(&mut self) { *self = Self::default(); }

    /// Reassemble EPR_Source_Capabilities frames within a bounded time window.
    /// Other extended payloads remain frame-local until their layouts are decoded.
    pub fn push(&mut self, packet: &CapturePacket, now_ms: u64) -> Option<String> {
        if self.size != 0 && now_ms.saturating_sub(self.last_ms) > 3000 { *self = Self::default(); }
        if packet.name != "EPR_Source_Capabilities" || packet.direction != "Source" || !packet.extended { return None; }
        let eh = packet.ext_header?;
        let size = usize::from(eh & 0x01ff);
        let chunked = eh & 0x8000 != 0;
        let request = eh & 0x0400 != 0;
        let chunk = ((eh >> 11) & 0x0f) as u8;
        if request { return Some(format!("请求扩展分块 #{chunk}，等待数据块。")); }
        if size == 0 || size > 260 || packet.ext_data.len() > size { return None; }
        if !chunked {
            if chunk != 0 || packet.ext_data.len() != size { return None; }
            let data = packet.ext_data.clone();
            self.clear();
            return Some(epr_summary(&data));
        }
        if chunk == 0 {
            // Every new chunk-zero starts a new transaction; Message IDs differ per chunk,
            // so retaining a prior transaction's tail would silently build a false PDO set.
            self.clear();
            self.size = size;
            self.sop.clone_from(&packet.sop);
        } else if self.size != size || self.sop != packet.sop || self.size == 0 {
            self.clear();
            return Some(format!("收到扩展分块 #{chunk}，未见匹配的 chunk 0。"));
        } else if chunk != self.next_chunk {
            return Some(if chunk < self.next_chunk {
                format!("重复扩展分块 #{chunk}，已忽略。")
            } else { format!("扩展分块缺口：期待 #{}，收到 #{chunk}。", self.next_chunk) });
        }
        self.last_ms = now_ms;
        self.parts.insert(chunk, packet.ext_data.clone());
        self.next_chunk = chunk.saturating_add(1);
        let mut data = Vec::with_capacity(size);
        for index in 0..16u8 {
            let Some(part) = self.parts.get(&index) else { break; };
            data.extend_from_slice(part);
            if data.len() >= size { break; }
        }
        let received = data.len().min(size);
        if received < size {
            return Some(format!("扩展消息分块 {} · 已收 {received}/{size} B{}",
                chunk, if chunked { "（等待后续块）" } else { "（等待补齐）" }));
        }
        data.truncate(size);
        self.clear();
        Some(epr_summary(&data))
    }
}

fn epr_summary(data: &[u8]) -> String {
    let pdo_summary = pd::parse_epr_src_cap(data).iter().enumerate().map(|(index, value)| {
        if *value == 0 { format!("P{} 未使用/保留槽", index + 1) }
        else { format!("P{} {}", index + 1, pd::decode_pdo(*value)) }
    }).collect::<Vec<_>>().join(" · ");
    if pdo_summary.is_empty() { format!("EPR_Source_Capabilities 已重组 {} B", data.len()) }
    else { format!("EPR_Source_Capabilities 已重组 {} B · {pdo_summary}", data.len()) }
}

fn decode_ufcs(e: &Envelope<'_>) -> Option<CaptureEvent> {
    // Firmware revisions use both a direct UFCS body and one extra AA/55 sync byte.
    let mut candidates: Vec<&[u8]> = vec![e.body];
    if matches!(e.body.first(),Some(0xAA|0x55)) { candidates.push(&e.body[1..]); }
    if e.raw.len() >= 4 && matches!(e.raw.first(), Some(0x55|0xAA)) && e.raw.get(2) == Some(&0x30) {
        candidates.push(&e.raw[3..]);
        if matches!(e.raw.get(3),Some(0xAA|0x55)) { candidates.push(&e.raw[4..]); }
    }
    let mut parsed = None;
    for c in candidates {
        if let Some(frame) = ufcs::try_parse(c) { if frame.crc_ok && frame.ver == 1 { parsed = Some(frame); break; } }
    }
    let u = parsed?;
    let details = u.fields.iter().map(|(k,v)|format!("{}: {}",k,v)).collect::<Vec<_>>().join(" · ");
    Some(CaptureEvent::Packet(mk_packet(e,CaptureMode::Ufcs,u.msg,u.addr_txt.into(),u.num.to_string(),"—".into(),u.ver_txt,details,u.raw,CrcStatus::Crc8Ok,false)))
}

#[cfg(test)]
mod tests {
 use super::*;
 fn frame(cmd:u8,body:&[u8],prefix_id:bool)->Vec<u8>{
  let len=body.len()+5; let mut b=vec![0x55,len as u8,cmd]; b.extend_from_slice(body); let c=frame::crc16(&b); b.extend_from_slice(&c.to_be_bytes()); b.resize(64,0); if prefix_id { let mut p=vec![0];p.extend_from_slice(&b);p } else {b}
 }
 #[test] fn excludes_measurement_status_and_gate_text(){
  assert!(decode(&frame(0x20,&[0;25],false),CaptureMode::Pd).is_none());
  assert!(matches!(decode(&frame(0x03,b"accept",false),CaptureMode::Pd),Some(CaptureEvent::GateResponse(_))));
 }
 #[test] fn parses_real_legacy_pd_envelope(){
  let mut body=vec![0xE0]; body.extend_from_slice(&0x1001u16.to_le_bytes()); body.extend_from_slice(&0x0001_912Cu32.to_le_bytes());
  let ev=decode(&frame(0x30,&body,true),CaptureMode::Pd).unwrap();
  let CaptureEvent::Packet(p)=ev else {panic!()}; assert_eq!(p.name,"Source_Capabilities"); assert_eq!(p.sop,"SOP"); assert_eq!(p.crc,CrcStatus::Crc16Ok); assert!(p.summary.contains("P1"));
 }
 #[test] fn pd_capture_diagnostics_distinguish_received_crc_and_packet(){
  let mut body=vec![0x0F]; body.extend_from_slice(&0x008Du16.to_le_bytes());
  let good=frame(0x30,&body,false);
  assert_eq!(command_hint(&good),Some(0x30));
  assert_eq!(pd_rejection_reason(&good),None);
  assert!(matches!(decode(&good,CaptureMode::Pd),Some(CaptureEvent::Packet(_))));

  let mut bad_crc=good.clone(); bad_crc[4]^=1;
  assert_eq!(command_hint(&bad_crc),Some(0x30));
  assert_eq!(pd_rejection_reason(&bad_crc),Some("外层 CRC16 错误"));

  let bad_len=[0x55,0xFF,0x30,0x0F,0x8D,0x00];
  assert_eq!(command_hint(&bad_len),Some(0x30));
  assert_eq!(pd_rejection_reason(&bad_len),Some("外层 LEN/截帧无效"));
 }
 #[test] fn extended_pd_data_not_misread_as_pdo(){
  let mut body=vec![0xE0]; body.extend_from_slice(&0xA001u16.to_le_bytes()); body.extend_from_slice(&4u16.to_le_bytes()); body.extend_from_slice(&[1,2,3,4,0xAA,0xBB,0xCC,0xDD]);
  let ev=decode(&frame(0x30,&body,false),CaptureMode::Pd).unwrap(); let CaptureEvent::Packet(p)=ev else {panic!()}; assert!(p.extended); assert!(p.summary.contains("Extended 4B")); assert!(!p.summary.contains("P1"));
 }
 #[test] fn raw_mode_retains_corrupt_payload_for_diagnostics(){
  let mut b=frame(0x30,&[0x42,0x20,0x30,0x40],false); b[4]^=1;
  assert!(matches!(decode(&b,CaptureMode::Scp),Some(CaptureEvent::Packet(_))));
 }
 #[test] fn raw_crc8_covers_envelope_and_preserves_payload_and_extras(){
  for sync in [0x55, 0xAA] {
   for extra in 0..=2 {
    let payload = [0x10, 0x20, 0x30];
    let mut b = vec![sync, (4 + payload.len() + extra) as u8, 0x30];
    b.extend_from_slice(&payload);
    b.push(ufcs::crc8(&b));
    b.extend(std::iter::repeat(0xA5).take(extra));
    let Some(CaptureEvent::Packet(p)) = decode(&b,CaptureMode::Scp) else {panic!("CRC8 RAW")};
    assert_eq!(p.crc,CrcStatus::Crc8Ok);
    assert_eq!(p.protocol_data,payload);
   }
  }
 }
 #[test] fn legacy_ufcs_real_capture_and_old_direct_shape(){
  // app.js ufcsDecodeFrame: actual 2026-11-23 capture, with AA training.
  let raw = [0x55,0x0A,0x30,0xAA,0x58,0x08,0x01,0xB0,0x2A,0x5B];
  let Some(CaptureEvent::Packet(p)) = decode(&raw,CaptureMode::Ufcs) else {panic!("real UFCS")};
  assert_eq!(p.crc,CrcStatus::Crc8Ok);
  assert_eq!(p.protocol_data, [0x58,0x08,0x01,0xB0]);
  assert_eq!(p.name,"ACK");
  let Some(CaptureEvent::Packet(old)) = decode(&[0xAA,0x58,0x08,0x01,0xB0],CaptureMode::Ufcs) else {panic!("old UFCS")};
  assert_eq!(old.protocol_data,p.protocol_data);
  let mut bad = raw;
  bad[7] ^= 0x01;
  assert!(decode(&bad,CaptureMode::Ufcs).is_none());
 }
 #[test] fn ufcs_crc8_envelope_tail_is_not_truncated_as_crc16(){
  let mut raw = vec![0x55,8,0x30,0x58,0x08,0x01,0xB0];
  raw.push(ufcs::crc8(&raw));
  let Some(CaptureEvent::Packet(p)) = decode(&raw,CaptureMode::Ufcs) else {panic!("UFCS with CRC8 envelope")};
  assert_eq!(p.protocol_data,[0x58,0x08,0x01,0xB0]);
 }
 #[test] fn ufcs_nonstandard_version_rejected_even_with_valid_crc(){
  let mut body = vec![0x20,0x10,0x01]; // SRC, version=2, ACK
  body.push(ufcs::crc8(&body));
  assert!(decode(&frame(0x30,&body,false),CaptureMode::Ufcs).is_none());
 }
 #[test] fn extended_truncation_and_chunk_capacity_are_rejected(){
  let mut body=vec![0xE0];
  body.extend_from_slice(&0x9091u16.to_le_bytes()); // Extended EPR_Source_Capabilities
  body.extend_from_slice(&28u16.to_le_bytes());
  body.extend_from_slice(&[1,2]);
  assert!(decode(&frame(0x30,&body,false),CaptureMode::Pd).is_none());
  // A chunk carrying 26 bytes must have 7 data objects, not one.
  body[3..5].copy_from_slice(&0x801Cu16.to_le_bytes());
  body.resize(31,0);
  assert!(decode(&frame(0x30,&body,false),CaptureMode::Pd).is_none());
 }
 #[test] fn text_is_an_event_not_a_protocol_row(){
  assert!(matches!(decode(&frame(0x30,b"hello",false),CaptureMode::Pd),Some(CaptureEvent::DeviceText(_))));
 }
  #[test] fn unchunked_ignores_ndo_while_chunked_requires_allocation_and_padding(){
   let unchunked=[0xE0,0x81,0x80,0x01,0x00,0x42,0xAA,0xBB,0xCC,0xDD];
  assert!(matches!(decode(&frame(0x30,&unchunked,false),CaptureMode::Pd),Some(CaptureEvent::Packet(_))));
  let truncated_request=[0xE0,0x91,0x90,0x00,0x84];
  assert!(decode(&frame(0x30,&truncated_request,false),CaptureMode::Pd).is_none());
   let padded_request=[0xE0,0x91,0x90,0x00,0x84,0,0,0xAA,0xBB,0xCC,0xDD];
  assert!(matches!(decode(&frame(0x30,&padded_request,false),CaptureMode::Pd),Some(CaptureEvent::Packet(_))));
   let surplus_ndo=[0xE0,0x91,0xA0,0x01,0x80,0x42,0,0,0,0,0,0xAA,0xBB,0xCC,0xDD];
   assert!(decode(&frame(0x30,&surplus_ndo,false),CaptureMode::Pd).is_none());
  }
  fn epr_packet(eh: u16, data: &[u8], crc_tail: bool) -> CapturePacket {
   let count = ((data.len() + 2 + 3) / 4).min(7) as u16;
   let mut body = vec![0xE0];
   body.extend_from_slice(&(0x8191u16 | (count << 12)).to_le_bytes());
   body.extend_from_slice(&eh.to_le_bytes());
   body.extend_from_slice(data);
   if eh & 0x8000 != 0 { body.resize(3 + count as usize * 4, 0); }
   if crc_tail { body.extend_from_slice(&[0xAA,0xBB,0xCC,0xDD]); }
   let Some(CaptureEvent::Packet(packet)) = decode(&frame(0x30, &body, false), CaptureMode::Pd) else { panic!("extended packet") };
   packet
  }

  #[test] fn epr_source_capability_chunks_are_transactional_and_expire(){
   let mut bytes = Vec::new();
   for value in [0x0001912Cu32, 0, 0, 0, 0, 0, 0, 0x0008C1F4, 0xD230968C] {
    bytes.extend_from_slice(&value.to_le_bytes());
   }
   for crc_tail in [false, true] {
    let first = epr_packet(0x8024, &bytes[..26], crc_tail);
    let last = epr_packet(0x8824, &bytes[26..], crc_tail);
    assert_eq!(first.ext_data, bytes[..26]);
    assert_eq!(last.ext_data, bytes[26..]);
    let mut assembler = ExtendedAssembler::default();
    assert!(assembler.push(&last, 100).unwrap().contains("未见匹配"));
    assert!(assembler.push(&first, 200).unwrap().contains("26/36"));
    assert!(assembler.push(&first, 201).unwrap().contains("26/36"));
    let complete = assembler.push(&last, 202).unwrap();
    assert!(complete.contains("已重组 36 B"));
    assert!(complete.contains("P2 未使用"));
    assert!(complete.contains("P8") && complete.contains("28.00V"));
    assert!(complete.contains("P9") && complete.contains("EPR AVS"));
    assembler.push(&first, 1000);
    assert!(assembler.push(&last, 4001).unwrap().contains("未见匹配"));
    assert!(assembler.push(&first, 4002).unwrap().contains("26/36"));
    let mut sink = last.clone(); sink.direction = "Sink".into();
    assert!(assembler.push(&sink, 4003).is_none());
    assert!(assembler.push(&last, 4004).unwrap().contains("已重组"));
    let complete_unchunked = epr_packet(36, &bytes, crc_tail);
    assert!(assembler.push(&complete_unchunked, 5000).unwrap().contains("P8"));
   }
  }

  #[test] fn legacy_epr_real_chunks_keep_nested_crc_outside_data(){
   // Original #33/#37 protocol bytes from host-app/_pd33_test.js, not invented payload.
   let first = [0xE6,0xB1,0xFB,0x24,0x80,0x2C,0x91,0x81,0x0A,0x2C,0xD1,0x02,0x00,0x2C,0xB1,0x04,0x00,0xF4,0x41,0x06,0x00,0x64,0x32,0xDC,0xC8,0x64,0x32,0x40,0xC9,0x64,0x2D,0x0E,0xD4,0xFB,0xD7];
   let last = [0xEA,0xB1,0xBD,0x24,0x88,0xA4,0xC9,0xF4,0xC1,0x08,0x00,0x8C,0x96,0x30,0xD2,0x6C,0xF4,0x7E,0xF2];
   let Some(CaptureEvent::Packet(first_packet)) = decode(&frame(0x30, &first, false), CaptureMode::Pd) else { panic!("first") };
   let Some(CaptureEvent::Packet(last_packet)) = decode(&frame(0x30, &last, false), CaptureMode::Pd) else { panic!("last") };
   assert_eq!(first_packet.protocol_data, first);
   assert_eq!(last_packet.ext_data.len(), 10);
   let mut assembler = ExtendedAssembler::default();
   assert!(assembler.push(&first_packet, 0).unwrap().contains("26/36"));
   let summary = assembler.push(&last_packet, 100).unwrap();
   assert!(summary.contains("P8") && summary.contains("28.00V"));
   assert!(summary.contains("P9") && summary.contains("EPR AVS"));
  }

  #[test] fn malformed_epr_chunk_headers_do_not_enter_reassembly(){
   let mut body = vec![0xE0,0x91,0xF1,0x24,0x00]; // Short unchunked is never a first chunk.
   body.extend_from_slice(&[1; 26]);
   assert!(decode(&frame(0x30, &body, false), CaptureMode::Pd).is_none());
   body[3..5].copy_from_slice(&0x8025u16.to_le_bytes()); // PDO block not 4-byte aligned.
   assert!(decode(&frame(0x30, &body, false), CaptureMode::Pd).is_none());
   let partial = epr_packet(0x8038, &[1; 26], false);
   let later = epr_packet(0x9038, &[2; 4], false);
   let mut assembler = ExtendedAssembler::default();
   assembler.push(&partial, 0);
   assert!(assembler.push(&later, 1).unwrap().contains("缺口"));
   assert_eq!(assembler.next_chunk, 1);
  }
 #[test] fn sop_prime_uses_cable_role_and_identity_context(){
  let mut body=vec![0xC0];
  body.extend_from_slice(&0x218Fu16.to_le_bytes());
  body.extend_from_slice(&0xFF00_A841u32.to_le_bytes());
  body.extend_from_slice(&((3u32<<27)|0x2E3C).to_le_bytes());
  let Some(CaptureEvent::Packet(p))=decode(&frame(0x30,&body,false),CaptureMode::Pd) else {panic!("SOP prime")};
  assert_eq!(p.sop,"SOP′"); assert_eq!(p.direction,"Cable plug");
  assert!(p.summary.contains("Discover Identity")); assert!(!p.summary.contains("DR0"));
 }
 #[test] fn sop_nibble_zero_and_cable_soft_reset_accept_vdm_are_decoded(){
  let mut zero=vec![0x00]; zero.extend_from_slice(&0x1101u16.to_le_bytes());
  zero.extend_from_slice(&0x0001_912Cu32.to_le_bytes());
  let Some(CaptureEvent::Packet(p))=decode(&frame(0x30,&zero,false),CaptureMode::Pd) else {panic!("SOP high nibble 0")};
  assert_eq!(p.sop,"SOP"); assert_eq!(p.name,"Source_Capabilities"); assert!(p.summary.contains("DR"));

  // KM003C 对照缺失块：Soft_Reset / Accept / Vendor_Defined x2（每帧带 1 字节 token + CRC32）。
  // 旧 JS 没有“首字节 0x0F 就丢弃”的特例；0x0F 也应当交给 PD 头/长度校验解码。
  for token in [0xC0u8, 0x0Fu8] {
   for (h, n, objs) in [
    (0x008Du16, "Soft_Reset", vec![]),
    (0x0183u16, "Accept", vec![]),
    (0x128Fu16, "Vendor_Defined", vec![0xFF00A001u32]),
    (0x538Fu16, "Vendor_Defined", vec![0xA0000001u32, 0x00000001u32, 0x00000000u32, 0x00000000u32, 0x00000000u32]),
   ] {
    let mut body=vec![token]; body.extend_from_slice(&h.to_le_bytes());
    for o in &objs { body.extend_from_slice(&o.to_le_bytes()); }
    body.extend_from_slice(&[0;4]);
    let Some(CaptureEvent::Packet(p))=decode(&frame(0x30,&body,false),CaptureMode::Pd) else {panic!("token {token:#x} {n} dropped")};
    assert_eq!(p.name,n);
    assert_eq!(p.sop,if token==0xC0 { "SOP′" } else { "SOP" });
   }
  }
 }
  #[test] fn direct_ufcs_report_id_crc_and_length_boundaries(){
   let bytes=[0,0xAA,0x58,0x08,0x01,0xB0];
   assert!(matches!(decode(&bytes,CaptureMode::Ufcs),Some(CaptureEvent::Packet(_))));
   assert!(decode(&bytes[..5],CaptureMode::Ufcs).is_none());
   let mut bad=bytes; bad[5]^=1;
   assert!(decode(&bad,CaptureMode::Ufcs).is_none());
  }
  #[test] fn pd_csv_has_legacy_header_raw_bytes_and_elapsed_time(){
   let records=[rkx3_core::protocol_record::Record { time_ms: 1234, voltage: 5.08, current: 1.25, protocol_data: vec![0xE0,0x01,0x00] }];
   let csv=String::from_utf8(encode_pd_csv(&records).unwrap()).unwrap();
   assert!(csv.starts_with("\u{FEFF}序号,类型,SOP,报文,ID,方向,耗时(ms),VBUS(V),IBUS(A),D+(V),D-(V),数据,解析\r\n"));
    assert!(csv.contains(",PD,"));
    assert!(csv.contains(",1234,5.0800,1.2500,,,E0 01 00,"));
    assert!(csv.contains("GoodCRC"), "export serializes the full retained packet set regardless of display filtering");
   assert!(csv.ends_with("\r\n"));
   assert!(encode_pd_csv(&[]).is_err());
   }
   #[test] fn pd_csv_roundtrips_records_and_accepts_rfc4180_quoted_cells(){
    let original=[rkx3_core::protocol_record::Record { time_ms: 61_234, voltage: 9.125, current: 2.5, protocol_data: vec![0xE1,0x01,0x00] }];
    let encoded=encode_pd_csv(&original).unwrap();
    assert_eq!(decode_pd_csv(&encoded).unwrap(),original);
    let quoted=format!("\u{FEFF}{}\r\n1,PD,SOP,\"A, \"\"quoted\"\"\",,SRC,42,5.0000,0.5000,,,E0 01 00,\"第一行\r\n第二行\"\r\n",PD_CSV_HEADER.join(","));
    let decoded=decode_pd_csv(quoted.as_bytes()).unwrap();
    assert_eq!(decoded.len(),1);
    assert_eq!(decoded[0].time_ms,42);
    assert_eq!(decoded[0].protocol_data,[0xE0,0x01,0x00]);
   }
   #[test] fn pd_csv_rejects_bad_headers_protocols_numbers_and_hex(){
    let header=PD_CSV_HEADER.join(",");
    let row="1,PD,SOP,Message,,SRC,12,5.0,0.5,,,E0 01 00,summary";
    assert!(decode_pd_csv(format!("wrong\r\n{row}\r\n").as_bytes()).is_err());
    assert!(decode_pd_csv(format!("{header}\r\n1,UFCS,SOP,Message,,SRC,12,5.0,0.5,,,E0 01 00,summary\r\n").as_bytes()).is_err());
    assert!(decode_pd_csv(format!("{header}\r\n1,PD,SOP,Message,,SRC,12,NaN,0.5,,,E0 01 00,summary\r\n").as_bytes()).is_err());
    assert!(decode_pd_csv(format!("{header}\r\n1,PD,SOP,Message,,SRC,12,5.0,0.5,,,E0 0Z 00,summary\r\n").as_bytes()).is_err());
    assert!(decode_pd_csv(format!("{header}\r\n1,PD,SOP,\"unterminated,,SRC,12,5.0,0.5,,,E0 01 00,summary\r\n").as_bytes()).is_err());
   }
   #[test] fn legacy_apk_14_column_csv_imports_seconds_and_event_footer(){
    let header=APK_PD_CSV_HEADER.join(",");
    let csv=format!("\u{FEFF}{header}\r\n1,1.234,SOP,0xE1,Get_Source_Cap,Data,0,V3,1,SRC→SNK,5.0000,0.5000,E0 07 00,\"note, quoted\"\r\n\r\n#文本事件\r\n# event at 00:01\r\n");
    let records=decode_pd_csv(csv.as_bytes()).unwrap();
    assert_eq!(records.len(),1);
    assert_eq!(records[0].time_ms,1234);
    assert_eq!(records[0].voltage,5.0);
    assert_eq!(records[0].current,0.5);
    assert_eq!(records[0].protocol_data,[0xE0,0x07,0x00]);
   }
   #[test] fn legacy_apk_csv_rejects_ufcs_missing_measurements_and_bad_time(){
    let header=APK_PD_CSV_HEADER.join(",");
    let row="1,1.000,SOP,0xE1,Get_Source_Cap,Data,0,V3,1,SRC→SNK,5.0000,0.5000,E0 07 00,note";
    let ufcs=row.replacen("0xE1", "UFCS", 1);
    assert!(decode_pd_csv(format!("{header}\r\n{ufcs}\r\n").as_bytes()).is_err());
    assert!(decode_pd_csv(format!("{header}\r\n1,1.000,SOP,0xE1,msg,Data,0,V3,1,SRC→SNK,,0.5,E0 07 00,note\r\n").as_bytes()).unwrap_err().contains("缺少 VBUS/IBUS"));
    assert!(decode_pd_csv(format!("{header}\r\n1,-1,SOP,0xE1,msg,Data,0,V3,1,SRC→SNK,5,0.5,E0 07 00,note\r\n").as_bytes()).is_err());
   }
   }
