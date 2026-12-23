//! Parser for the device's 0x0F eMarker inventory uplink.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmarkerInfo {
    /// Number of eMarker entries reported by the device.
    pub total: u8,
    /// One-based index in the HID-reported inventory (not the 0x10 DET index).
    pub index: u8,
    /// Printable ASCII label, limited to the device's 20-byte field.
    pub name: String,
    /// Exact complete frame, including sync, LEN, command and CRC.
    pub raw: Vec<u8>,
}

/// Parse a complete `55 LEN 0F total index name[20] CRC16` uplink frame.
pub fn parse(buf: &[u8]) -> Option<EmarkerInfo> {
    let frame = crate::frame::split(buf)?;
    if frame.sync != crate::frame::SYNC_UP || frame.cmd != crate::cmd::EM || !frame.crc_ok {
        return None;
    }
    if frame.data.len() < 22 { return None; }
    let total = frame.data[0];
    let index = frame.data[1];
    if total == 0 || index == 0 || index > total { return None; }
    let name = frame.data[2..22].iter().map(|byte| {
        if (0x20..0x7F).contains(byte) { *byte as char } else { ' ' }
    }).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ");
    let off = frame.sync_off;
    Some(EmarkerInfo {
        total,
        index,
        name: if name.is_empty() { format!("eMarker {}", index) } else { name },
        raw: buf[off..off + frame.len].to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_indexed_emarker_and_keeps_raw_frame() {
        let mut data = vec![3, 2];
        data.extend_from_slice(b"Vendor 5A 5A");
        data.resize(22, 0);
        let mut bytes = vec![crate::frame::SYNC_UP, (data.len() + 5) as u8, crate::cmd::EM];
        bytes.extend_from_slice(&data);
        let crc = crate::frame::crc16(&bytes);
        bytes.extend_from_slice(&[(crc >> 8) as u8, crc as u8]);
        let parsed = parse(&bytes).unwrap();
        assert_eq!((parsed.total, parsed.index), (3, 2));
        assert_eq!(parsed.name, "Vendor 5A 5A");
        assert_eq!(parsed.raw, bytes);
    }

    #[test]
    fn rejects_bad_crc_wrong_direction_and_invalid_index() {
        let mut data = vec![1, 1]; data.resize(22, 0);
        let mut frame = vec![0x55, 27, 0x0F]; frame.extend_from_slice(&data);
        let crc = crate::frame::crc16(&frame); frame.extend_from_slice(&[(crc >> 8) as u8, crc as u8]);
        let mut bad = frame.clone(); *bad.last_mut().unwrap() ^= 1;
        assert!(parse(&bad).is_none());
        let mut down = frame.clone(); down[0] = 0xAA;
        let crc = crate::frame::crc16(&down[..down.len()-2]);
        let n = down.len(); down[n-2] = (crc >> 8) as u8; down[n-1] = crc as u8;
        assert!(parse(&down).is_none());
        let mut invalid = vec![2, 3]; invalid.resize(22, 0);
        let mut bytes = vec![0x55, 27, 0x0F]; bytes.extend_from_slice(&invalid);
        let crc = crate::frame::crc16(&bytes); bytes.extend_from_slice(&[(crc >> 8) as u8, crc as u8]);
        assert!(parse(&bytes).is_none());
    }
}
