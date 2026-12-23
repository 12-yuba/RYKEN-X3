//! Streaming and non-overwriting export of the live recording.
//!
//! This module deliberately does not call `record::encode_*`: those helpers build
//! the complete output in memory, which is too expensive for a long 250 Hz capture.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rkx3_app::Point;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Csv,
    Rdb,
}

impl Format {
    fn extension(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Rdb => "rdb",
        }
    }
}

/// Stream a recording to a temporary file, flush it, then atomically publish it
/// under a new, non-overwriting name in `dir`.
///
/// RDB is written as JSON XOR 0x55 directly through a small fixed-size buffer;
/// CSV rows are formatted and written one at a time. Memory use is independent
/// of the number of recorded points.
pub fn write_record(
    dir: &Path,
    points: &[Point],
    sample_ms: u64,
    format: Format,
) -> Result<PathBuf, String> {
    if points.is_empty() {
        return Err("当前没有记录点".into());
    }
    fs::create_dir_all(dir).map_err(|e| format!("创建导出目录失败：{}", e))?;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let stamp = now.as_secs();
    let millis = now.subsec_millis();
    let nonce = now.as_nanos();

    let (temp_path, temp_file) = create_temp(dir, stamp, millis, nonce)?;
    let mut guard = TempGuard(Some(temp_path.clone()));
    let result = match format {
        Format::Csv => write_csv(temp_file, points),
        Format::Rdb => write_rdb(temp_file, points, sample_ms),
    };
    result.map_err(|e| format!("写出记录失败：{}", e))?;

    let ext = format.extension();
    for suffix in 0..1000u16 {
        let name = if suffix == 0 {
            format!("RYKEN-X3-{}-{:03}.{}", stamp, millis, ext)
        } else {
            format!("RYKEN-X3-{}-{:03}-{}.{}", stamp, millis, suffix, ext)
        };
        let final_path = dir.join(name);
        match fs::hard_link(&temp_path, &final_path) {
            Ok(()) => {
                // The published hard link already refers to the fully flushed file.
                // Drop guard also retries cleanup if this best-effort removal fails.
                if fs::remove_file(&temp_path).is_ok() {
                    guard.0 = None;
                }
                return Ok(final_path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "原子发布失败（临时文件已清理）：{}；文件系统可能不支持同目录硬链接",
                    e
                ));
            }
        }
    }
    Err("同一毫秒内导出次数过多".into())
}

/// 用户通过 Windows 原生“另存为”选定的确切路径：同样先写临时文件，写完再替换。
/// Save 对话框已经做覆盖确认；这里仅在选中路径存在时删除旧文件后原子改名。
pub fn write_record_to(
    path: &Path,
    points: &[Point],
    sample_ms: u64,
    format: Format,
) -> Result<PathBuf, String> {
    if points.is_empty() {
        return Err("当前没有记录点".into());
    }
    let dir = path.parent().filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir).map_err(|e| format!("创建导出目录失败：{e}"))?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let (temp_path, temp_file) = create_temp(dir, now.as_secs(), now.subsec_millis(), now.as_nanos())?;
    let mut guard = TempGuard(Some(temp_path.clone()));
    let result = match format {
        Format::Csv => write_csv(temp_file, points),
        Format::Rdb => write_rdb(temp_file, points, sample_ms),
    };
    result.map_err(|e| format!("写出记录失败：{e}"))?;
    if path.exists() {
        fs::remove_file(path).map_err(|e| format!("覆盖目标文件失败：{e}"))?;
    }
    match fs::rename(&temp_path, path) {
        Ok(()) => {
            guard.0 = None;
            Ok(path.to_path_buf())
        }
        Err(e) => Err(format!("保存到目标文件失败：{e}")),
    }
}

fn create_temp(
    dir: &Path,
    stamp: u64,
    millis: u32,
    nonce: u128,
) -> Result<(PathBuf, File), String> {
    for suffix in 0..1000u16 {
        let path = dir.join(format!(
            ".RYKEN-X3-{}-{:03}-{}-{}.tmp",
            stamp, millis, nonce, suffix
        ));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("创建临时文件失败：{}", e)),
        }
    }
    Err("无法生成唯一临时文件名".into())
}

struct TempGuard(Option<PathBuf>);

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn write_csv(file: File, points: &[Point]) -> std::io::Result<()> {
    let mut out = BufWriter::new(file);
    out.write_all(
        "\u{FEFF}时间,相对时间(s),电压(V),电流(A),功率(W),累计电量(Ah),累计能量(Wh),温度(℃),D+(V),D-(V),CC1(V),CC2(V),手机电量\r\n"
            .as_bytes(),
    )?;
    for p in points {
        write!(
            out,
            "{},{:.3},{:.4},{:.4},{:.3},{:.5},{:.5},{:.1},{:.4},{:.4},{:.4},{:.4},{:.1}\r\n",
            rkx3_core::record::fmt_time(p.t),
            p.t,
            p.v,
            p.i,
            p.p,
            p.ah,
            p.wh,
            p.temp,
            p.dp,
            p.dm,
            p.cc1,
            p.cc2,
            p.phone_power,
        )?;
    }
    out.flush()?;
    out.get_ref().sync_all()
}

fn write_rdb(file: File, points: &[Point], sample_ms: u64) -> std::io::Result<()> {
    let mut out = XorWriter(BufWriter::new(file));
    out.write_all(b"{\"chartTitle\":\"RYKEN-X3\",\"count\":")?;
    write!(out, "{}", points.len())?;
    out.write_all(b",\"created_at\":\"\",\"data\":[")?;

    for (index, p) in points.iter().enumerate() {
        if index != 0 {
            out.write_all(b",")?;
        }
        let time = rkx3_core::record::fmt_time(p.t);
        out.write_all(b"{\"cc1\":")?;
        write_num(&mut out, p.cc1 as f64)?;
        out.write_all(b",\"cc2\":")?;
        write_num(&mut out, p.cc2 as f64)?;
        out.write_all(b",\"charge\":")?;
        write_num(&mut out, p.ah as f64)?;
        out.write_all(b",\"current\":")?;
        write_num(&mut out, p.i as f64)?;
        out.write_all(b",\"d_minus\":")?;
        write_num(&mut out, p.dm as f64)?;
        out.write_all(b",\"d_plus\":")?;
        write_num(&mut out, p.dp as f64)?;
        out.write_all(b",\"energy\":")?;
        write_num(&mut out, p.wh as f64)?;
        out.write_all(b",\"phone_power\":")?;
        write_num(&mut out, p.phone_power as f64)?;
        out.write_all(b",\"power\":")?;
        write_num(&mut out, p.p as f64)?;
        out.write_all(b",\"temperature\":")?;
        write_num(&mut out, p.temp as f64)?;
        out.write_all(b",\"time\":")?;
        write_json_string(&mut out, &time)?;
        out.write_all(b",\"voltage\":")?;
        write_num(&mut out, p.v as f64)?;
        out.write_all(b"}")?;
    }

    let elapsed = points
        .last()
        .map(|p| (p.t.max(0.0) * 1000.0).round() as u64)
        .unwrap_or(0);
    out.write_all(b"],\"pollInterval\":")?;
    write!(out, "{}", sample_ms.min(u32::MAX as u64))?;
    out.write_all(b",\"stats\":{\"elapsed_time\":")?;
    write!(out, "{}", elapsed)?;
    out.write_all(b",\"total_read\":")?;
    write!(out, "{}", points.len())?;
    out.write_all(b"},\"type\":\"regular_data\",\"version\":1}")?;
    out.flush()?;
    out.0.get_ref().sync_all()
}

fn write_num<W: Write>(out: &mut W, value: f64) -> std::io::Result<()> {
    out.write_all(rkx3_core::json::fmt_num(value).as_bytes())
}

fn write_json_string<W: Write>(out: &mut W, value: &str) -> std::io::Result<()> {
    out.write_all(b"\"")?;
    for c in value.chars() {
        match c {
            '"' => out.write_all(b"\\\"")?,
            '\\' => out.write_all(b"\\\\")?,
            '\u{08}' => out.write_all(b"\\b")?,
            '\u{0C}' => out.write_all(b"\\f")?,
            '\n' => out.write_all(b"\\n")?,
            '\r' => out.write_all(b"\\r")?,
            '\t' => out.write_all(b"\\t")?,
            c if c <= '\u{1F}' => write!(out, "\\u{:04x}", c as u32)?,
            c => {
                let mut bytes = [0u8; 4];
                out.write_all(c.encode_utf8(&mut bytes).as_bytes())?;
            }
        }
    }
    out.write_all(b"\"")
}

/// Writes the official bytewise XOR-0x55 RDB encoding without staging the JSON.
struct XorWriter<W>(W);

impl<W: Write> Write for XorWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // Fixed stack chunk: no allocation grows with the recording length.
        const CHUNK: usize = 4096;
        let mut encoded = [0u8; CHUNK];
        let n = buf.len().min(CHUNK);
        for (dst, src) in encoded[..n].iter_mut().zip(&buf[..n]) {
            *dst = *src ^ rkx3_core::record::RDB_XOR;
        }
        self.0.write(&encoded[..n])
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rkx3_core::record::{decode_csv, decode_rdb};

    fn test_dir(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        // Keep test I/O inside the workspace; restricted Windows runners may deny
        // writes to the global TEMP directory.
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!(
            "export-test-{}-{}-{}",
            std::process::id(),
            label,
            nonce
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_points() -> Vec<Point> {
        vec![
            Point {
                t: 0.0,
                v: 5.125,
                i: 1.25,
                p: 6.40625,
                ah: 0.001,
                wh: 0.002,
                temp: 31.5,
                dp: 0.21,
                dm: 0.19,
                cc1: 0.44,
                cc2: 0.12,
                phone_power: 78.0,
            },
            Point {
                t: 1.25,
                v: 9.0,
                i: 2.0,
                p: 18.0,
                ah: 0.002,
                wh: 0.006,
                temp: 32.0,
                dp: 0.22,
                dm: 0.18,
                cc1: 0.45,
                cc2: 0.13,
                phone_power: 79.0,
            },
        ]
    }

    #[test]
    fn rdb_stream_roundtrip_preserves_auxiliary_fields() {
        let dir = test_dir("rdb");
        let path = write_record(&dir, &sample_points(), 100, Format::Rdb).unwrap();
        let bytes = fs::read(&path).unwrap();
        let samples = decode_rdb(&bytes).unwrap();
        assert_eq!(samples.len(), 2);
        assert!((samples[0].cc1 - 0.44).abs() < 1e-5);
        assert!((samples[0].cc2 - 0.12).abs() < 1e-5);
        assert!((samples[0].dp - 0.21).abs() < 1e-5);
        assert!((samples[0].dm - 0.19).abs() < 1e-5);
        assert!((samples[0].phone_power - 78.0).abs() < 1e-5);
        assert_eq!(samples[1].t, 1.25);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn csv_stream_roundtrip_preserves_measurement_values() {
        let dir = test_dir("csv");
        let path = write_record(&dir, &sample_points(), 100, Format::Csv).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let samples = decode_csv(&text).unwrap();
        assert_eq!(samples.len(), 2);
        assert!((samples[0].v - 5.125).abs() < 1e-4);
        assert!((samples[0].i - 1.25).abs() < 1e-4);
        assert!((samples[0].p - 6.406).abs() < 1e-3);
        assert!((samples[0].e - 0.002).abs() < 1e-5);
        assert!((samples[0].cc1 - 0.44).abs() < 1e-4);
        assert!((samples[0].cc2 - 0.12).abs() < 1e-4);
        assert!((samples[0].dp - 0.21).abs() < 1e-4);
        assert!((samples[0].dm - 0.19).abs() < 1e-4);
        assert!((samples[0].phone_power - 78.0).abs() < 1e-4);
        assert!((samples[1].t - 1.25).abs() < 1e-4);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn repeated_exports_never_overwrite_previous_file() {
        let dir = test_dir("repeat");
        let points = sample_points();
        let a = write_record(&dir, &points, 0, Format::Rdb).unwrap();
        let b = write_record(&dir, &points, 0, Format::Rdb).unwrap();
        assert_ne!(a, b);
        assert_eq!(decode_rdb(&fs::read(&a).unwrap()).unwrap().len(), 2);
        assert_eq!(decode_rdb(&fs::read(&b).unwrap()).unwrap().len(), 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_as_path_writes_exact_user_chosen_filename_and_can_overwrite_after_confirmation() {
        let dir = test_dir("save-as");
        let target = dir.join("我的记录.rdb");
        let returned = write_record_to(&target, &sample_points(), 100, Format::Rdb).unwrap();
        assert_eq!(returned, target, "Save As must use the exact chosen path/filename");
        assert_eq!(decode_rdb(&fs::read(&target).unwrap()).unwrap().len(), 2);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "no temp files after save-as");
        let mut changed = sample_points();
        changed[0].v = 7.5;
        write_record_to(&target, &changed, 100, Format::Rdb).unwrap();
        let decoded = decode_rdb(&fs::read(&target).unwrap()).unwrap();
        assert!((decoded[0].v - 7.5).abs() < 1e-4, "confirmed overwrite replaces old file");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn empty_record_is_rejected_without_creating_files() {
        let dir = test_dir("empty");
        assert!(write_record(&dir, &[], 0, Format::Csv).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir_all(dir).unwrap();
    }
}
