//! Device-resident offline measurement files (HID commands 0x09–0x0B).
//!
//! This module only parses and tracks the protocol. UI code must feed it reports
//! from the existing HID reader, so it never opens a second handle or consumes a
//! separate read queue.

use rkx3_core::{cmd, frame};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineFile {
    pub name: String,
    pub points: u32,
    pub interval_ms: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileListChunk {
    pub total: usize,
    pub files: Vec<OfflineFile>,
    pub crc_ok: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataPacket {
    pub sequence: u8,
    pub bytes: Vec<u8>,
    pub crc_ok: bool,
}

pub fn request_list() -> Vec<u8> {
    frame::build(cmd::OFFLIST, &[0x01])
}

pub fn request_file(name: &str) -> Result<Vec<u8>, String> {
    let name = name.as_bytes();
    if name.is_empty() || name.len() > 8 || !name.iter().all(u8::is_ascii_graphic) {
        return Err("设备离线文件名须为 1–8 个 ASCII 字节".into());
    }
    let mut payload = [0u8; 8];
    payload[..name.len()].copy_from_slice(name);
    Ok(frame::build(cmd::OFFGET, &payload))
}

pub fn acknowledge() -> Vec<u8> {
    frame::build(cmd::OFFACK, &[0x01])
}

fn interval_from_name(name: &str) -> u32 {
    let lower = name.to_ascii_lowercase();
    let Some(ms_at) = lower.rfind("ms") else {
        if let Some(sec_at) = lower.rfind("sec") {
            let begin = lower[..sec_at].rfind(['_', '-']).map(|at| at + 1).unwrap_or(0);
            return lower[begin..sec_at].parse::<u32>().ok().and_then(|n| n.checked_mul(1000)).filter(|n| *n > 0).unwrap_or(100);
        }
        return 100;
    };
    let begin = lower[..ms_at].rfind(['_', '-']).map(|at| at + 1).unwrap_or(0);
    lower[begin..ms_at].parse::<u32>().ok().filter(|n| *n > 0).unwrap_or(100)
}

/// Decode one 0x09 list response. Legacy firmware uses an 11-byte item stride:
/// 8 name bytes, one padding byte, and a 24-bit point count at +9..+11.
pub fn decode_list_report(report: &[u8]) -> Option<FileListChunk> {
    let f = frame::split(report)?;
    if !f.is_up() || f.cmd != cmd::OFFLIST || f.data.is_empty() { return None; }
    let total = f.data[0] as usize;
    let mut files = Vec::new();
    for index in 0..total {
        let base = 1usize.checked_add(index.checked_mul(11)?)?;
        if base.checked_add(12)? > f.data.len() { break; }
        let raw_name = &f.data[base..base + 8];
        let end = raw_name.iter().position(|b| *b == 0).unwrap_or(raw_name.len());
        let name = std::str::from_utf8(&raw_name[..end]).ok()?.trim().to_string();
        if name.is_empty() || !raw_name[..end].iter().all(u8::is_ascii_graphic) { continue; }
        let points = ((f.data[base + 9] as u32) << 16)
            | ((f.data[base + 10] as u32) << 8)
            | f.data[base + 11] as u32;
        files.push(OfflineFile { interval_ms: interval_from_name(&name), name, points });
    }
    Some(FileListChunk { total, files, crc_ok: f.crc_ok })
}

/// Decode a 0x0A packet. CRC-bad data is surfaced to the caller because the
/// device protocol requires an ACK to continue; callers should record the fault.
pub fn decode_data_report(report: &[u8]) -> Option<DataPacket> {
    let f = frame::split(report)?;
    if !f.is_up() || f.cmd != cmd::OFFGET || f.data.is_empty() { return None; }
    Some(DataPacket { sequence: f.data[0], bytes: f.data[1..].to_vec(), crc_ok: f.crc_ok })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransferProgress {
    pub received_bytes: usize,
    pub sequence_gaps: u32,
    pub crc_bad_packets: u32,
    pub complete: bool,
}

#[derive(Debug, Clone)]
pub struct FileTransfer {
    first_packet_bytes: Option<usize>,
    last_sequence: Option<u8>,
    bytes: Vec<u8>,
    sequence_gaps: u32,
    crc_bad_packets: u32,
    complete: bool,
}

impl FileTransfer {
    pub fn new(file: &OfflineFile) -> Result<FileTransfer, String> {
        let expected = (file.points as usize).checked_mul(4).ok_or("离线文件长度溢出")?;
        if expected > 512 * 1024 * 1024 { return Err("离线文件超过 512 MiB 安全上限".into()); }
        Ok(FileTransfer {
            first_packet_bytes: None,
            last_sequence: None,
            bytes: Vec::with_capacity(expected.min(32 * 1024 * 1024)),
            sequence_gaps: 0,
            crc_bad_packets: 0,
            complete: false,
        })
    }

    pub fn accept(&mut self, packet: DataPacket) -> TransferProgress {
        if let Some(previous) = self.last_sequence {
            if packet.sequence != previous.wrapping_add(1) { self.sequence_gaps += 1; }
        }
        self.last_sequence = Some(packet.sequence);
        if !packet.crc_ok { self.crc_bad_packets += 1; }
        if self.first_packet_bytes.is_none() && !packet.bytes.is_empty() {
            self.first_packet_bytes = Some(packet.bytes.len());
        }
        let packet_len = packet.bytes.len();
        self.bytes.extend_from_slice(&packet.bytes);
        // The old firmware's list point count can be off by a byte because its
        // item stride overlaps adjacent fields. Treat it as progress metadata;
        // the short final packet is the reliable transfer terminator.
        self.complete = packet_len == 0 || self.first_packet_bytes.is_some_and(|first| packet_len < first);
        TransferProgress { received_bytes: self.bytes.len(), sequence_gaps: self.sequence_gaps,
            crc_bad_packets: self.crc_bad_packets, complete: self.complete }
    }

    pub fn bytes(&self) -> &[u8] { &self.bytes }
    pub fn progress(&self) -> TransferProgress { TransferProgress { received_bytes: self.bytes.len(),
        sequence_gaps: self.sequence_gaps, crc_bad_packets: self.crc_bad_packets, complete: self.complete } }

    pub fn validate(&self, file: &OfflineFile) -> Result<(), String> {
        if !self.complete { return Err("离线文件接收尚未完成".into()); }
        if self.crc_bad_packets > 0 { return Err(format!("离线文件有 {} 个 CRC 错误包", self.crc_bad_packets)); }
        if self.sequence_gaps > 0 { return Err(format!("离线文件有 {} 次包号跳变", self.sequence_gaps)); }
        if self.bytes.is_empty() { return Err("离线文件没有采样数据".into()); }
        if self.bytes.len() % 4 != 0 { return Err("离线文件长度不是 4 字节采样点的整数倍".into()); }
        if file.interval_ms == 0 { return Err("采样间隔必须大于 0 ms".into()); }
        Ok(())
    }

    pub fn into_points(self, file: &OfflineFile) -> Result<Vec<OfflinePoint>, String> {
        self.validate(file)?;
        Ok(self.bytes.chunks_exact(4).enumerate().map(|(index, bytes)| {
            let mv = u16::from_be_bytes([bytes[0], bytes[1]]);
            let ma = u16::from_be_bytes([bytes[2], bytes[3]]);
            OfflinePoint { elapsed_ms: index as u64 * file.interval_ms as u64,
                voltage_v: if mv == u16::MAX { None } else { Some(mv as f32 / 1000.0) },
                current_a: if ma == u16::MAX { None } else { Some(ma as f32 / 1000.0) } }
        }).collect())
    }

    pub fn into_bytes(self, file: &OfflineFile) -> Result<Vec<u8>, String> {
        self.validate(file)?;
        Ok(self.bytes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OfflinePoint {
    pub elapsed_ms: u64,
    pub voltage_v: Option<f32>,
    pub current_a: Option<f32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn up(cmd: u8, data: &[u8], valid_crc: bool) -> Vec<u8> {
        let mut frame = vec![0x55, (data.len() + 5) as u8, cmd];
        frame.extend_from_slice(data);
        let crc = frame::crc16(&frame);
        frame.extend_from_slice(&crc.to_be_bytes());
        if !valid_crc { let last = frame.len() - 1; frame[last] ^= 1; }
        frame
    }

    #[test]
    fn offline_commands_match_legacy_frames() {
        assert_eq!(request_list(), vec![0xAA, 0x06, 0x09, 0x01, 0xC6, 0x0F]);
        assert_eq!(request_file("01_100ms").unwrap().len(), 13);
        assert_eq!(acknowledge(), vec![0xAA, 0x06, 0x0B, 0x01, 0xE6, 0xC8]);
        assert!(request_file("名字").is_err());
    }

    #[test]
    fn file_list_uses_legacy_stride_and_extracts_interval_and_point_count() {
        let mut data = vec![0u8; 24];
        data[0] = 2;
        data[1..9].copy_from_slice(b"01_100ms"); data[9] = 0;
        data[10..13].copy_from_slice(&[0x01,0x02,b'0']);
        data[12..20].copy_from_slice(b"02_01sec"); data[20] = 0;
        data[21..24].copy_from_slice(&[0x00,0x01,0x00]);
        let list = decode_list_report(&up(cmd::OFFLIST, &data, true)).unwrap();
        assert_eq!(list.total, 2);
        assert_eq!(list.files[0], OfflineFile { name:"01_100ms".into(), points:0x010230, interval_ms:100 }, "legacy 11-byte stride overlaps the preceding count with next name's first byte");
        assert_eq!(list.files[1], OfflineFile { name:"02_01sec".into(), points:256, interval_ms:1000 });
    }

    #[test]
    fn transfer_tracks_sequence_crc_and_decodes_big_endian_samples() {
        let file = OfflineFile { name:"01_100ms".into(), points:3, interval_ms:100 }; // reported count is advisory on legacy firmware
        let mut transfer = FileTransfer::new(&file).unwrap();
        assert!(!transfer.accept(DataPacket { sequence: 7, bytes: vec![0x13,0x88,0x03,0xE8,0x17], crc_ok:true }).complete);
        let done = transfer.accept(DataPacket { sequence: 8, bytes: vec![0x70,0x07,0xD0], crc_ok:true });
        assert!(done.complete);
        assert_eq!(transfer.clone().into_points(&file).unwrap(), vec![
            OfflinePoint { elapsed_ms:0, voltage_v:Some(5.0), current_a:Some(1.0) },
            OfflinePoint { elapsed_ms:100, voltage_v:Some(6.0), current_a:Some(2.0) },
        ]);
        let mut bad = FileTransfer::new(&file).unwrap();
        bad.accept(DataPacket { sequence:1, bytes:vec![1,2,3,4], crc_ok:true });
        bad.accept(DataPacket { sequence:3, bytes:vec![1,2,3], crc_ok:false });
        assert_eq!(bad.progress().sequence_gaps,1);
        assert_eq!(bad.progress().crc_bad_packets,1);
        assert!(bad.into_points(&file).unwrap_err().contains("CRC"));
    }

    #[test]
    fn data_crc_failure_is_still_decodable_for_acknowledgement() {
        let packet = decode_data_report(&up(cmd::OFFGET, &[3, 1, 2, 3, 4], false)).unwrap();
        assert_eq!(packet.sequence, 3);
        assert_eq!(packet.bytes, [1,2,3,4]);
        assert!(!packet.crc_ok);
    }
}
