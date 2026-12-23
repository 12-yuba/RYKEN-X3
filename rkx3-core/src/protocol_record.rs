//! PD protocol capture records in the legacy `.rpd` XOR-JSON format.
//!
//! The byte array starts at SOP (for example `0xE1`) and is preserved verbatim;
//! it does not include a HID transport envelope. This module handles only
//! `protocol_pd` / `PD` captures, not regular-data `.rdb` or UFCS records.

use crate::json;

pub const RPD_XOR: u8 = 0x55;
pub const MAX_RPD_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_PROTOCOL_BYTES_PER_RECORD: usize = 4096;

/// One PD packet and the electrical values observed with it.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    /// Milliseconds elapsed since the capture began.
    pub time_ms: u64,
    pub voltage: f64,
    pub current: f64,
    /// Raw PD bytes beginning with SOP; no HID envelope.
    pub protocol_data: Vec<u8>,
}

/// A legacy-compatible PD capture document.
#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    /// ISO-8601 creation timestamp (preserved as supplied).
    pub created_at: String,
    pub records: Vec<Record>,
}

/// Encode the legacy v1 `protocol_pd` document and XOR every UTF-8 byte by 0x55.
pub fn encode_rpd(document: &Document) -> Result<Vec<u8>, String> {
    if document.created_at.is_empty() || document.created_at.len() > MAX_RPD_BYTES || document.created_at.chars().any(char::is_control) {
        return Err("created_at must be a nonempty printable string within the file size limit".into());
    }
    let mut text = String::with_capacity(document.records.len().saturating_mul(96).min(MAX_RPD_BYTES) + 256);
    text.push_str("{\"created_at\":");
    text.push_str(&json::escape(&document.created_at));
    text.push_str(",\"protocolData\":[");
    for (index, record) in document.records.iter().enumerate() {
        validate_record(record, index)?;
        if index != 0 { text.push(','); }
        text.push_str("{\"current\":");
        text.push_str(&json::fmt_num(record.current));
        text.push_str(",\"protocol_data\":[");
        for (i, byte) in record.protocol_data.iter().enumerate() {
            if i != 0 { text.push(','); }
            text.push_str(&byte.to_string());
        }
        text.push_str("],\"time\":");
        text.push_str(&json::escape(&format_time(record.time_ms)));
        text.push_str(",\"voltage\":");
        text.push_str(&json::fmt_num(record.voltage));
        text.push('}');
        if text.len() > MAX_RPD_BYTES {
            return Err(format!("encoded .rpd exceeds {} bytes", MAX_RPD_BYTES));
        }
    }
    text.push_str("],\"protocolRegularData\":[],\"protocolType\":\"PD\",\"type\":\"protocol_pd\",\"version\":1,\"stats\":{\"elapsed_time\":");
    text.push_str(&document.records.last().map(|r| r.time_ms).unwrap_or(0).to_string());
    text.push_str(",\"total_read\":");
    text.push_str(&document.records.len().to_string());
    text.push_str("}}");
    if text.len() > MAX_RPD_BYTES {
        return Err(format!("encoded .rpd exceeds {} bytes", MAX_RPD_BYTES));
    }
    Ok(text.bytes().map(|b| b ^ RPD_XOR).collect())
}

/// Decode an XOR-0x55 UTF-8 `.rpd` document, with strict PD field validation.
pub fn decode_rpd(bytes: &[u8]) -> Result<Document, String> {
    if bytes.is_empty() { return Err("empty .rpd file".into()); }
    if bytes.len() > MAX_RPD_BYTES {
        return Err(format!(".rpd file exceeds {} bytes", MAX_RPD_BYTES));
    }
    let decoded: Vec<u8> = bytes.iter().map(|b| b ^ RPD_XOR).collect();
    let text = String::from_utf8(decoded).map_err(|e| format!("XOR data is not valid UTF-8: {}", e))?;
    let root = json::parse(&text)?;
    if root.get("type").and_then(json::Json::as_str) != Some("protocol_pd") {
        return Err("unsupported or missing .rpd type (expected protocol_pd)".into());
    }
    if root.get("protocolType").and_then(json::Json::as_str) != Some("PD") {
        return Err("unsupported or missing protocolType (expected PD)".into());
    }
    if root.get("version").and_then(json::Json::as_f64) != Some(1.0) {
        return Err("unsupported or missing .rpd version (expected 1)".into());
    }
    let created_at = root.get("created_at").and_then(json::Json::as_str)
        .ok_or("missing created_at string")?.to_owned();
    if created_at.is_empty() || created_at.chars().any(char::is_control) {
        return Err("created_at must be a nonempty printable string".into());
    }
    let values = root.get("protocolData").and_then(json::Json::as_arr)
        .ok_or("missing protocolData array")?;
    let mut records = Vec::with_capacity(values.len());
    for (index, value) in values.iter().enumerate() {
        let field = |name: &str| format!("record {}: missing or invalid {}", index, name);
        let time = value.get("time").and_then(json::Json::as_str)
            .ok_or_else(|| field("time"))?;
        let time_ms = parse_time(time).ok_or_else(|| field("time"))?;
        let voltage = value.get("voltage").and_then(json::Json::as_f64)
            .filter(|v| v.is_finite()).ok_or_else(|| field("voltage"))?;
        let current = value.get("current").and_then(json::Json::as_f64)
            .filter(|v| v.is_finite()).ok_or_else(|| field("current"))?;
        let raw = value.get("protocol_data").and_then(json::Json::as_arr)
            .ok_or_else(|| field("protocol_data array"))?;
        if raw.len() > MAX_PROTOCOL_BYTES_PER_RECORD {
            return Err(format!("record {} protocol_data exceeds {} bytes", index, MAX_PROTOCOL_BYTES_PER_RECORD));
        }
        let mut protocol_data = Vec::with_capacity(raw.len());
        for (byte_index, item) in raw.iter().enumerate() {
            let n = item.as_f64().filter(|n| n.is_finite() && *n >= 0.0 && *n <= 255.0 && n.fract() == 0.0)
                .ok_or_else(|| format!("record {} protocol_data[{}] is not a byte", index, byte_index))?;
            protocol_data.push(n as u8);
        }
        records.push(Record { time_ms, voltage, current, protocol_data });
    }
    Ok(Document { created_at, records })
}

fn validate_record(record: &Record, index: usize) -> Result<(), String> {
    if !record.voltage.is_finite() { return Err(format!("record {} voltage must be finite", index)); }
    if !record.current.is_finite() { return Err(format!("record {} current must be finite", index)); }
    if record.protocol_data.len() > MAX_PROTOCOL_BYTES_PER_RECORD {
        return Err(format!("record {} protocol_data exceeds {} bytes", index, MAX_PROTOCOL_BYTES_PER_RECORD));
    }
    Ok(())
}

/// Legacy export uses total minutes (`MM:SS.mmm`); no hour rollover occurs.
pub fn format_time(time_ms: u64) -> String {
    let minutes = time_ms / 60_000;
    let seconds = (time_ms / 1_000) % 60;
    let millis = time_ms % 1_000;
    format!("{:02}:{:02}.{:03}", minutes, seconds, millis)
}

/// Accept legacy `MM:SS[.mmm]` and `HH:MM:SS[.mmm]` strings.
fn parse_time(time: &str) -> Option<u64> {
    let (whole, fraction) = match time.split_once('.') {
        Some((whole, frac)) if !frac.is_empty() && frac.len() <= 3 && frac.bytes().all(|b| b.is_ascii_digit()) => (whole, frac),
        Some(_) => return None,
        None => (time, ""),
    };
    let fields: Vec<&str> = whole.split(':').collect();
    if !matches!(fields.len(), 2 | 3) || fields.iter().any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    let nums: Vec<u64> = fields.iter().map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let (hours, minutes, seconds) = if nums.len() == 2 { (0, nums[0], nums[1]) } else { (nums[0], nums[1], nums[2]) };
    if (minutes >= 60 && nums.len() == 3) || seconds >= 60 { return None; }
    let millis = match fraction.len() {
        0 => 0,
        1 => fraction.parse::<u64>().ok()? * 100,
        2 => fraction.parse::<u64>().ok()? * 10,
        3 => fraction.parse::<u64>().ok()?,
        _ => return None,
    };
    hours.checked_mul(3_600_000)?
        .checked_add(minutes.checked_mul(60_000)?)?
        .checked_add(seconds.checked_mul(1_000)?)?
        .checked_add(millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xor_ascii(s: &str) -> Vec<u8> { s.bytes().map(|b| b ^ RPD_XOR).collect() }

    #[test]
    fn legacy_fixed_vector_and_round_trip() {
        let plain = r#"{"created_at":"2026-01-02T03:04:05.000000000+08:00","protocolData":[{"current":1.5,"protocol_data":[225,161],"time":"00:01.234","voltage":5}],"protocolRegularData":[],"protocolType":"PD","type":"protocol_pd","version":1,"stats":{"elapsed_time":1234,"total_read":1}}"#;
        let expected = xor_ascii(plain);
        let doc = Document { created_at: "2026-01-02T03:04:05.000000000+08:00".into(), records: vec![Record { time_ms: 1234, voltage: 5.0, current: 1.5, protocol_data: vec![0xE1, 0xA1] }] };
        assert_eq!(encode_rpd(&doc).unwrap(), expected);
        assert_eq!(decode_rpd(&expected).unwrap(), doc);
    }

    #[test]
    fn handles_both_timestamp_shapes_beyond_one_hour() {
        let plain = r#"{"created_at":"x","protocolData":[{"current":0,"protocol_data":[225],"time":"60:00.007","voltage":5},{"current":0,"protocol_data":[225],"time":"01:00:00.007","voltage":5}],"protocolRegularData":[],"protocolType":"PD","type":"protocol_pd","version":1,"stats":{"elapsed_time":3600007,"total_read":2}}"#;
        let decoded = decode_rpd(&xor_ascii(plain)).unwrap();
        assert_eq!(decoded.records[0].time_ms, 3_600_007);
        assert_eq!(decoded.records[1].time_ms, 3_600_007);
        assert_eq!(format_time(3_600_007), "60:00.007");
    }

    #[test]
    fn xor_preserves_utf8_without_bom() {
        let doc = Document { created_at: "采集".into(), records: vec![] };
        let encoded = encode_rpd(&doc).unwrap();
        let plain: Vec<u8> = encoded.iter().map(|b| b ^ RPD_XOR).collect();
        assert!(std::str::from_utf8(&plain).unwrap().contains("采集"));
        assert!(!plain.starts_with(&[0xEF, 0xBB, 0xBF]));
        assert_eq!(decode_rpd(&encoded).unwrap(), doc);
    }

    #[test]
    fn rejects_bad_fields_truncation_and_non_pd() {
        let bad_byte = r#"{"created_at":"x","protocolData":[{"current":0,"protocol_data":[256],"time":"00:00.000","voltage":5}],"protocolType":"PD","type":"protocol_pd","version":1}"#;
        assert!(decode_rpd(&xor_ascii(bad_byte)).unwrap_err().contains("not a byte"));
        let bad_time = r#"{"created_at":"x","protocolData":[{"current":0,"protocol_data":[],"time":"00:60.000","voltage":5}],"protocolType":"PD","type":"protocol_pd","version":1}"#;
        assert!(decode_rpd(&xor_ascii(bad_time)).is_err());
        let bad_float = r#"{"created_at":"x","protocolData":[{"current":0,"protocol_data":[],"time":"00:00.000","voltage":1e999}],"protocolType":"PD","type":"protocol_pd","version":1}"#;
        assert!(decode_rpd(&xor_ascii(bad_float)).is_err());
        assert!(decode_rpd(&[0x55, 0x55]).is_err());
        let regular = br#"{"type":"regular_data"}"#.iter().map(|b| b ^ RPD_XOR).collect::<Vec<_>>();
        assert!(decode_rpd(&regular).unwrap_err().contains("protocol_pd"));
    }

    #[test]
    fn rejects_input_over_limit_before_decoding() {
        // The buffer is deliberately invalid XOR/JSON: the size guard must
        // return before UTF-8 conversion or the JSON parser can inspect it.
        let oversized = vec![0u8; MAX_RPD_BYTES + 1];
        let err = decode_rpd(&oversized).unwrap_err();
        assert!(err.contains(&MAX_RPD_BYTES.to_string()));
    }

    #[test]
    fn encoding_stops_at_output_limit() {
        let record = Record { time_ms: 0, voltage: 5.0, current: 0.0,
            protocol_data: vec![255; MAX_PROTOCOL_BYTES_PER_RECORD] };
        let document = Document { created_at: "2026-12-15T00:00:00Z".into(),
            records: vec![record; 600] };
        assert!(encode_rpd(&document).unwrap_err().contains("exceeds"));
    }
}
