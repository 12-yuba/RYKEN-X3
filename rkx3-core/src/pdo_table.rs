//! RK-X3 firmware 0x17 PDO table payload parser.
//!
//! The table header and compact entry encodings follow the shipped legacy
//! host application's `parsePdo17` implementation. `data` excludes the outer
//! 0x55/LEN/0x17/CRC16 envelope.

#[derive(Debug, Clone, PartialEq)]
pub struct PdoEntry {
    pub tag: String,
    pub summary: String,
    pub watts: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PdoTable {
    pub fixed_count: u8,
    pub pps_count: u8,
    pub spr_avs_count: u8,
    pub epr_fixed_count: u8,
    pub avs_count: u8,
    pub entries: Vec<PdoEntry>,
    pub raw_hex: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    ShortHeader,
    EmptyTable,
    TruncatedEntry,
    TooManyEntries,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self)
    }
}

pub fn parse(data: &[u8], raw_frame: &[u8]) -> Result<PdoTable, ParseError> {
    if data.len() < 3 { return Err(ParseError::ShortHeader); }
    let fixed_count = data[0] >> 4;
    let pps_count = data[0] & 0x0F;
    let spr_avs_count = data[1] >> 4;
    let spr_index = data[1] & 0x0F;
    let epr_fixed_count = data[2] >> 4;
    let avs_count = data[2] & 0x0F;
    let epr_start = fixed_count as usize + pps_count as usize + spr_avs_count as usize;
    let avs_start = epr_start + epr_fixed_count as usize;
    let total = avs_start + avs_count as usize;
    if total == 0 { return Err(ParseError::EmptyTable); }
    if total > 64 { return Err(ParseError::TooManyEntries); }

    let mut entries = Vec::with_capacity(total);
    let mut cursor = 3usize;
    let mut spr_at = None;
    let mut spr_currents = Vec::<f32>::new();
    for n in 0..total {
        if n < fixed_count as usize || (n >= epr_start && n < avs_start) {
            if cursor + 3 > data.len() { return Err(ParseError::TruncatedEntry); }
            let volts = data[cursor] as u32;
            let ma = u16::from_le_bytes([data[cursor + 1], data[cursor + 2]]) as u32;
            cursor += 3;
            entries.push(PdoEntry { tag: "FIX".into(), summary: format!("{}V · {:.2}A", volts, ma as f64 / 1000.0), watts: volts as f32 * ma as f32 / 1000.0 });
        } else if n < epr_start {
            if spr_index != 0 && n == spr_index as usize {
                if cursor + 4 > data.len() { return Err(ParseError::TruncatedEntry); }
                let a0 = u16::from_le_bytes([data[cursor], data[cursor + 1]]) as f32 / 100.0;
                let a1 = u16::from_le_bytes([data[cursor + 2], data[cursor + 3]]) as f32 / 100.0;
                cursor += 4;
                spr_at.get_or_insert(entries.len());
                spr_currents.extend([a0, a1]);
            } else if n < fixed_count as usize + pps_count as usize {
                if cursor + 5 > data.len() { return Err(ParseError::TruncatedEntry); }
                let vmin = data[cursor] as f64 / 10.0;
                let vmax = u16::from_le_bytes([data[cursor + 1], data[cursor + 2]]) as f64 / 1000.0;
                let ma = u16::from_le_bytes([data[cursor + 3], data[cursor + 4]]) as u32;
                cursor += 5;
                entries.push(PdoEntry { tag: "PPS".into(), summary: format!("{vmin:.1}–{vmax:.2}V · {:.2}A", ma as f64 / 1000.0), watts: vmax as f32 * ma as f32 / 1000.0 });
            } else {
                if cursor + 5 > data.len() { return Err(ParseError::TruncatedEntry); }
                let ma = u16::from_le_bytes([data[cursor + 3], data[cursor + 4]]) as f32 / 100.0;
                cursor += 5;
                spr_at.get_or_insert(entries.len());
                spr_currents.push(ma);
            }
        } else {
            if cursor + 4 > data.len() { return Err(ParseError::TruncatedEntry); }
            let vmin = data[cursor];
            let vmax = u16::from_le_bytes([data[cursor + 1], data[cursor + 2]]) as f64 / 1000.0;
            let pdp = data[cursor + 3];
            cursor += 4;
            entries.push(PdoEntry { tag: "AVS".into(), summary: format!("{}–{vmax:.2}V · {}W", vmin, pdp), watts: pdp as f32 });
        }
    }
    if !spr_currents.is_empty() {
        let labels = ["9–15V", "15–20V"];
        let parts = spr_currents.iter().take(2).enumerate()
            .map(|(i, a)| format!("{} {:.2}A", labels[i], a)).collect::<Vec<_>>().join(" · ");
        let watts = spr_currents.iter().take(2).enumerate().map(|(i, a)| (if i == 0 { 15.0 } else { 20.0 }) * a).fold(0.0f32, f32::max);
        let entry = PdoEntry { tag: "SPR AVS".into(), summary: parts, watts };
        entries.insert(spr_at.unwrap_or(entries.len()).min(entries.len()), entry);
    }
    let raw_hex = raw_frame.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ");
    Ok(PdoTable { fixed_count, pps_count, spr_avs_count, epr_fixed_count, avs_count, entries, raw_hex })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fixed_pps_epr_and_avs_layout() {
        let mut data = vec![0x11, 0x00, 0x11]; // FIX1, PPS1, EPR-FIX1, AVS1
        data.extend_from_slice(&[5, 0xB8, 0x0B]);
        data.extend_from_slice(&[50, 0xF8, 0x2A, 0x88, 0x13]);
        data.extend_from_slice(&[20, 0x88, 0x13]);
        data.extend_from_slice(&[15, 0xA0, 0x3E, 100]);
        let table = parse(&data, &[0x55, 0x17]).unwrap();
        assert_eq!((table.fixed_count, table.pps_count, table.epr_fixed_count, table.avs_count), (1, 1, 1, 1));
        assert_eq!(table.entries.len(), 4);
        assert_eq!(table.entries[0].summary, "5V · 3.00A");
        assert!(table.entries[1].summary.contains("5.0–11.00V"));
        assert_eq!(table.entries[2].tag, "FIX");
        assert_eq!(table.entries[3].tag, "AVS");
    }

    #[test]
    fn combines_spr_avs_segments_and_rejects_truncation() {
        let mut data = vec![0x00, 0x20, 0x00]; // two regular SPR AVS entries, no packed index
        data.extend_from_slice(&[9, 0x98, 0x3A, 0xF4, 0x01]); // 15000mV and 5A
        data.extend_from_slice(&[15, 0x20, 0x4E, 0x2C, 0x01]); // 20000mV and 3A
        let table = parse(&data, &[]).unwrap();
        assert_eq!(table.entries.len(), 1);
        assert_eq!(table.entries[0].tag, "SPR AVS");
        assert!(table.entries[0].summary.contains("9–15V 5.00A"));

        let mut data = vec![0x00, 0x10, 0x00]; // one packed SPR AVS entry, at index 1
        // Add one PPS slot before the packed SPR slot so its absolute index is nonzero.
        data[0] = 0x01;
        data[1] = 0x11;
        data.extend_from_slice(&[50, 0xF8, 0x2A, 0x88, 0x13]);
        data.extend_from_slice(&500u16.to_le_bytes());
        data.extend_from_slice(&300u16.to_le_bytes());
        let table = parse(&data, &[]).unwrap();
        assert_eq!(table.entries.len(), 2);
        assert_eq!(table.entries[1].tag, "SPR AVS");
        assert!(table.entries[1].summary.contains("9–15V 5.00A"));
        assert_eq!(parse(&[0x10, 0, 0], &[]), Err(ParseError::TruncatedEntry));
    }
}
