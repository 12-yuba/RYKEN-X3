//! 协议检测（0x10 开始 / 0x11 明细 / 0x0E 汇总 / 0x12 PD 详情）
//!
//! 时序（照 APK `app.js` 检测窗口移植）：
//! ```text
//! 开始：AA|LEN|10|PD模式|eMarker|充电宝|自动PE|CRC，600ms × 3 重试等「10 01」确认
//! 回帧：0x10 状态 / 0x11 各协议明细（部分固件在此嵌 0x0E 完成）/ 0x0E 汇总 / 0x12 PD 档位详情
//! 停止：AA|06|0F|00|CRC + 关闸；收到 0x0E 说明设备自己已停，只关闸不再发 0F 00
//! ```
//!
//! ⚠ 检测期间会占用设备上报通道，测量流变稀是**正常**的 —— 此时**不能**开流看门狗补发 START。

use std::collections::BTreeMap;

use rkx3_core::pd::Field;
use rkx3_core::{fmt, frames};

/// 检测模式（0x10 第一字节）
pub fn mode_name(m: u8) -> &'static str {
    match m {
        1 => "自动",
        2 => "PD3.0&PD3.2",
        3 => "PD3.1",
        4 => "私有PPS",
        _ => "未知",
    }
}

/// 界面磁贴（key, 显示名, RGB）
pub const DET_TILES: [(&str, &str, &str); 17] = [
    ("pd", "PD 3.0", "34,197,94"),
    ("qc2", "QC2.0", "245,158,11"),
    ("qc3", "QC3.0", "249,115,22"),
    ("qc3p", "QC3+", "234,179,8"),
    ("qc4", "QC4+", "239,68,68"),
    ("qc5", "QC5", "217,119,6"),
    ("ufcs", "UFCS", "168,85,247"),
    ("vfc", "VFC", "99,102,241"),
    ("scp", "SCP", "239,68,68"),
    ("fcp", "FCP", "236,72,153"),
    ("afc", "AFC", "59,130,246"),
    ("svoc", "SVOOC", "6,182,212"),
    ("tfcp", "TFCP", "14,165,233"),
    ("pe1", "PE1.1", "139,92,246"),
    ("pe2", "PE2.0", "192,38,211"),
    ("dcp", "DCP", "100,116,139"),
    ("ip24", "Apple 2.4A", "71,85,105"),
];

/// 只报「检测到」、没有档位可展开的协议
pub const DET_TILE_PLAIN: [&str; 6] = ["dcp", "qc4", "qc5", "ip24", "pe1", "pe2"];

const DET_FCP_V: [&str; 4] = ["", "5V", "9V", "12V"];
const DET_PPS_PRIV: [&str; 4] = ["", "MI", "SVOOC", "NUBIA"];

/// 去掉小数尾零与孤立小数点（对应 JS 的 `.replace(/\.?0+$/,'')`）
fn trim_zeros(s: &str) -> String {
    if !s.contains('.') {
        return s.to_string();
    }
    let t = s.trim_end_matches('0').trim_end_matches('.');
    t.to_string()
}

/// 单字节电压：≤32 当整数伏，再大当 0.1V（QC2.0 / QC3.0 用）
pub fn det_volt(b: u8) -> String {
    if b <= 32 {
        format!("{}V", b)
    } else {
        trim_zeros(&fmt::fixed(b as f64 / 10.0, 1)) + "V"
    }
}

/// 单字节电流固定 0.1A
pub fn det_ua(b: u8) -> String {
    fmt::fixed(b as f64 / 10.0, 1) + "A"
}

/// 2 字节数值 → `n/1000` 后去尾零
pub fn det_unit(n: u16, unit: &str) -> String {
    trim_zeros(&fmt::fixed(n as f64 / 1000.0, 3)) + unit
}
pub fn det_uv(n: u16) -> String {
    det_unit(n, "V")
}
pub fn det_ia(n: u16) -> String {
    det_unit(n, "A")
}

/// 0x12 的 SPR AVS 电流按 10 mA 上报；按 x86 `sprCurNorm` 收敛到规范允许的
/// 3A / 5A，避免固件原始值被显示成 6.50A 一类的非法档位。
fn spr_avs_current(raw: u16) -> f32 {
    if raw == 0 || raw as u32 * 10 > 4000 { 5.0 } else { 3.0 }
}

#[inline]
fn u16_le(a: &[u8], i: usize) -> u16 {
    (a.get(i).copied().unwrap_or(0) as u16) | ((a.get(i + 1).copied().unwrap_or(0) as u16) << 8)
}

/// FCP/AFC 只报档位数 → 反推电压档位
pub fn det_fcp_lv(n: u8) -> Vec<u8> {
    match n {
        0 => vec![],
        1 => vec![5],
        2 => vec![5, 9],
        3 => vec![5, 9, 12],
        _ => vec![5, 9, 12, 20],
    }
}

/// 0x0E 末尾 6 字节：各档位个数（0x12 详情按它拆解）
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PdLen {
    pub fixlen: u8,
    pub ppslen: u8,
    pub spravs: u8,
    pub mippslen: u8,
    pub eprlen: u8,
    pub avslen: u8,
}

/// 一个协议的结果
#[derive(Debug, Clone, PartialEq)]
pub struct Tile {
    pub name: String,
    pub val: String,
    pub rows: Vec<Field>,
}

/// 0x0E 里 PD 的功率分项
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PdPower {
    pub pdo: u8,
    pub pps: u8,
    pub spravs: u8,
    pub epr: u8,
    pub avs: u8,
    pub mipps: u8,
    /// 私有 PPS 类型（0='' 1=MI 2=SVOOC 3=NUBIA，其余 PVTPPS）
    pub priv_idx: u8,
}

/// 单帧处理结果
#[derive(Debug, Clone, PartialEq)]
pub enum DetEvent {
    /// 设备确认进入检测（0x10=1 / 0x11 / 0x0E 都算确认）
    Confirmed,
    /// 检测异常（0x10≠1），附带提示
    Aborted(String),
    /// 某个协议出结果
    Proto(String),
    /// PD 档位详情（0x12）
    Pdo(Vec<u8>),
    /// 检测完成（0x0E）
    Done,
    /// 未识别
    Unknown,
}

/// 检测会话
#[derive(Debug, Clone, Default)]
pub struct Detect {
    pub running: bool,
    pub done: bool,
    pub tiles: BTreeMap<String, Tile>,
    pub pd_len: Option<PdLen>,
    pub pd_power: Option<PdPower>,
    /// 最近一帧 0x12 的原始数据（供 PDO 表解析）
    pub pdo_raw: Vec<u8>,
    /// PD 电压/电流档位解析结果（0x12），按旧版分段布局排列。
    pub pd_rows: Vec<Field>,
    pub pd_detail_note: String,
    /// 每次收到并解析 0x12 递增；用于可靠识别“本次查询的新回包”。
    pub pdo_generation: u64,
    pub notes: Vec<String>,
}

impl Detect {
    pub fn new() -> Detect {
        Detect::default()
    }

    /// 组 0x10 开始检测帧
    pub fn begin(&mut self, mode: u8, emarker_index: u8, power_bank: bool, auto_pe: bool) -> Vec<u8> {
        self.running = true;
        self.done = false;
        self.tiles.clear();
        self.pd_len = None;
        self.pd_power = None;
        self.pdo_raw.clear();
        self.pd_rows.clear();
        self.pd_detail_note.clear();
        self.notes.clear();
        frames::det(mode, emarker_index, power_bank, auto_pe)
    }

    /// 停止检测：`AA 06 0F 00`（收到 0x0E 后不要再发）
    pub fn stop(&mut self) -> Option<Vec<u8>> {
        if !self.running {
            return None;
        }
        self.running = false;
        Some(frames::em_stop())
    }

    fn put(&mut self, key: &str, name: &str, val: String, rows: Vec<Field>) {
        self.tiles.insert(
            key.to_string(),
            Tile { name: name.to_string(), val, rows },
        );
    }

    /// 处理一帧检测上报。`data` 是去掉同步头/LEN/CMD/CRC 后的数据段。
    pub fn on_frame(&mut self, cmd: u8, data: &[u8]) -> DetEvent {
        match cmd {
            0x10 => {
                if data.first().copied() == Some(1) {
                    DetEvent::Confirmed
                } else {
                    let v = data.first().copied().unwrap_or(0);
                    let msg = format!("检测异常（0x10={}）：请移除端口设备后重试", v);
                    self.running = false;
                    DetEvent::Aborted(msg)
                }
            }
            0x12 => { self.on_pdo(data); DetEvent::Pdo(data.to_vec()) }
            0x0E => {
                self.on_done(data);
                DetEvent::Done
            }
            0x11 => self.on_proto(data),
            _ => DetEvent::Unknown,
        }
    }

    fn on_proto(&mut self, d: &[u8]) -> DetEvent {
        let sub = d.first().copied().unwrap_or(0);
        let a = if d.len() > 1 { &d[1..] } else { &[][..] };
        // Firmware variants place the 0x0E summary inside a 0x11 protocol
        // report. The legacy APK handles this as well as a direct 0x0E frame.
        if sub == 0x0E {
            self.on_done(a);
            return DetEvent::Done;
        }
        let key = match sub {
            0x02 => "qc2",
            0x03 => "qc3",
            0x04 => "qc3p",
            0x05 => "ufcs",
            0x06 => "vfc",
            0x07 => "scp",
            0x08 => "fcp",
            0x09 => "afc",
            0x0A => "svoc",
            0x0B => "tfcp",
            0x0C => "pe1",
            0x0D => "pe2",
            _ => return DetEvent::Unknown,
        };

        match sub {
            0x02 => {
                let mv = a.first().copied().unwrap_or(0);
                let lv: Vec<&str> = match mv {
                    v if v >= 20 => vec!["5", "9", "12", "20"],
                    12..=19 => vec!["5", "9", "12"],
                    9..=11 => vec!["5", "9"],
                    1..=8 => vec!["5"],
                    _ => vec![],
                };
                let val = det_volt(mv);
                let rows = vec![
                    ("最大电压".into(), val.clone()),
                    (
                        "电压档位".into(),
                        if lv.is_empty() {
                            "未上报".to_string()
                        } else {
                            format!("{}V", lv.join("/"))
                        },
                    ),
                ];
                self.put(key, "QC2.0", val, rows);
            }
            0x03 => {
                let v = det_volt(a.first().copied().unwrap_or(0));
                self.put(key, "QC3.0", v.clone(), vec![("最大电压".into(), v)]);
            }
            0x04 => {
                let v = det_volt(a.first().copied().unwrap_or(0));
                self.put(key, "QC3+", v.clone(), vec![("最大电压".into(), v)]);
            }
            0x05 => {
                let n = a.first().copied().unwrap_or(0);
                let p = a.get(1).copied().unwrap_or(0);
                let mut rows: Vec<Field> = vec![
                    ("档位数".into(), n.to_string()),
                    ("功率".into(), format!("{}W", p)),
                ];
                for i in 0..n {
                    let o = 2 + i as usize * 8;
                    rows.push((
                        format!("档位{}", i + 1),
                        format!(
                            "{}–{} · {}–{}",
                            det_uv(u16_le(a, o)),
                            det_uv(u16_le(a, o + 2)),
                            det_ia(u16_le(a, o + 6)),
                            det_ia(u16_le(a, o + 4))
                        ),
                    ));
                }
                let val = format!(
                    "{}{}",
                    if n > 0 { format!("{}档 ", n) } else { String::new() },
                    if p > 0 { format!("{}W", p) } else { String::new() }
                );
                self.put(key, "UFCS", val, rows);
            }
            0x06 => {
                let w = a.first().copied().unwrap_or(0);
                let rows = vec![
                    ("功率".into(), format!("{}W", w)),
                    ("11V 档电流".into(), det_ua(a.get(1).copied().unwrap_or(0))),
                    ("20V 档电流".into(), det_ua(a.get(2).copied().unwrap_or(0))),
                ];
                self.put(key, "VFC", format!("{}W", w), rows);
            }
            0x07 => {
                let w = a.first().copied().unwrap_or(0);
                let rows = vec![
                    ("功率".into(), format!("{}W", w)),
                    (
                        "电压".into(),
                        format!("{}–{}", det_uv(u16_le(a, 1)), det_uv(u16_le(a, 3))),
                    ),
                    (
                        "电流".into(),
                        format!("{}–{}", det_ia(u16_le(a, 5)), det_ia(u16_le(a, 7))),
                    ),
                    ("电压步进".into(), det_uv(u16_le(a, 9))),
                    ("电流步进".into(), det_ia(u16_le(a, 11))),
                ];
                let val = format!("{} {}W", det_uv(u16_le(a, 3)), w);
                self.put(key, "SCP", val, rows);
            }
            0x08 | 0x09 => {
                let n = a.first().copied().unwrap_or(0);
                let lv = det_fcp_lv(n);
                let lv_txt = if lv.is_empty() {
                    "未上报".to_string()
                } else {
                    format!(
                        "{}V",
                        lv.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("/")
                    )
                };
                let val = match DET_FCP_V.get(n as usize) {
                    Some(s) if !s.is_empty() => s.to_string(),
                    _ => {
                        if n > 0 {
                            format!("{}档", n)
                        } else {
                            "已识别".to_string()
                        }
                    }
                };
                let rows = vec![("档位数".into(), n.to_string()), ("电压档位".into(), lv_txt)];
                self.put(key, if sub == 0x08 { "FCP" } else { "AFC" }, val, rows);
            }
            0x0A => {
                if a.first().copied() == Some(2) {
                    self.put(key, "VOOC", "5.5V".into(), vec![("电压".into(), "5.5V（VOOC）".into())]);
                } else {
                    self.put(
                        key,
                        "SVOOC",
                        "10/11V".into(),
                        vec![("电压".into(), "10/11V（SVOOC）".into())],
                    );
                }
            }
            0x0B => {
                let pw = trim_zeros(&fmt::fixed(u16_le(a, 8) as f64 / 10.0, 1)) + "W";
                let rows = vec![
                    (
                        "电压".into(),
                        format!("{}–{}", det_uv(u16_le(a, 0)), det_uv(u16_le(a, 2))),
                    ),
                    (
                        "电流".into(),
                        format!("{}–{}", det_ia(u16_le(a, 4)), det_ia(u16_le(a, 6))),
                    ),
                    ("功率".into(), pw.clone()),
                ];
                self.put(key, "TFCP", pw, rows);
            }
            0x0C => {
                if a.first().copied() == Some(1) {
                    self.put(key, "PE1.1", "已识别".into(), vec![]);
                } else {
                    return DetEvent::Unknown;
                }
            }
            0x0D => {
                if a.first().copied() == Some(1) {
                    self.put(key, "PE2.0", "已识别".into(), vec![]);
                } else {
                    return DetEvent::Unknown;
                }
            }
            _ => return DetEvent::Unknown,
        }
        DetEvent::Proto(key.to_string())
    }

    /// 0x0E 检测完成汇总
    ///
    /// 位值 1 点亮 / 0 不动；六个功率数全 0 时 PD 块不动；末尾 6 字节是各档位个数。
    fn on_done(&mut self, f: &[u8]) {
        let g = |i: usize| f.get(i).copied().unwrap_or(0);
        self.running = false;
        self.done = true;

        if g(0) == 1 {
            self.put("dcp", "DCP", "已识别".into(), vec![]);
        }
        if g(1) > 0 {
            self.put("ip24", "Apple 2.4A", "已识别".into(), vec![]);
        }
        match g(2) {
            1 => self.put("qc4", "QC4+", "已识别".into(), vec![]),
            2 => self.put("qc4", "QC4", "已识别".into(), vec![]),
            _ => {}
        }
        if g(3) == 1 {
            self.put("qc5", "QC5", "已识别".into(), vec![]);
        }

        let pow = PdPower {
            pdo: g(4),
            pps: g(5),
            spravs: g(6),
            epr: g(7),
            avs: g(8),
            priv_idx: g(9),
            mipps: g(10),
        };
        if pow.pdo | pow.pps | pow.spravs | pow.epr | pow.avs | pow.mipps != 0 {
            let name = if pow.epr > 0 {
                "PD 3.1"
            } else if pow.spravs > 0 {
                "PD 3.2"
            } else {
                "PD 3.0"
            };
            let l1 = [if pow.pdo > 0 { format!("PD {}W", pow.pdo) } else { String::new() },
                      if pow.pps > 0 { format!("PPS {}W", pow.pps) } else { String::new() }]
                .iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(" ");
            let priv_name = DET_PPS_PRIV
                .get(pow.priv_idx as usize)
                .copied()
                .unwrap_or("PVTPPS");
            let l2 = [if pow.spravs > 0 { format!("SPRAVS {}W", pow.spravs) } else { String::new() },
                      if !priv_name.is_empty() {
                          if pow.mipps > 0 { format!("{} {}W", priv_name, pow.mipps) } else { priv_name.to_string() }
                      } else { String::new() }]
                .iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(" ");
            let l3 = [if pow.epr > 0 { format!("EPR {}W", pow.epr) } else { String::new() },
                      if pow.avs > 0 { format!("AVS {}W", pow.avs) } else { String::new() }]
                .iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(" ");
            let val = [l1, l2, l3]
                .iter()
                .filter(|s| !s.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            self.put("pd", name, val, vec![]);
            self.pd_power = Some(pow);
        }

        self.pd_len = Some(PdLen {
            fixlen: g(11),
            ppslen: g(12),
            spravs: g(13),
            mippslen: g(14),
            eprlen: g(15),
            avslen: g(16),
        });
        self.pdo_raw.clear();
        self.pd_rows.clear();
        self.pd_detail_note.clear();
        self.notes.push(format!(
            "检测完成：{} 个协议（0x0E 汇总）",
            self.tiles.len()
        ));
    }

    fn on_pdo(&mut self, data: &[u8]) {
        self.pdo_generation = self.pdo_generation.wrapping_add(1);
        self.pdo_raw = data.to_vec();
        self.pd_rows.clear();
        self.pd_detail_note.clear();
        let Some(lengths) = self.pd_len else {
            self.pd_detail_note = "设备未提供档位数量（缺少 0x0E 汇总）".into();
            return;
        };
        let counts = [lengths.fixlen, lengths.ppslen, lengths.mippslen, lengths.eprlen, lengths.avslen];
        let spr_after = lengths.spravs as usize;
        let mut segments = Vec::new();
        let mut accumulated = 0usize;
        let mut spr_inserted = spr_after == 0;
        for (name, count) in ["fix", "pps", "mipps", "epr", "avs"].into_iter().zip(counts) {
            if !spr_inserted && spr_after <= accumulated { segments.push("spr"); spr_inserted = true; }
            if count > 0 { segments.push(name); accumulated += count as usize; }
        }
        if !spr_inserted { segments.push("spr"); }
        let mut offset = 0usize;
        let mut truncated = false;
        for segment in segments {
            let count = match segment { "fix" => lengths.fixlen, "pps" => lengths.ppslen,
                "mipps" => lengths.mippslen, "epr" => lengths.eprlen, "avs" => lengths.avslen, _ => 1 };
            if segment == "spr" {
                if offset + 4 > data.len() { truncated = true; break; }
                // x86: firmware reports SPR AVS currents in 10 mA units; PD3.2
                // only allows 3 A / 5 A, so normalize instead of showing e.g. 6.50A.
                let a15 = spr_avs_current(u16::from_le_bytes([data[offset], data[offset + 1]]));
                let a20 = spr_avs_current(u16::from_le_bytes([data[offset + 2], data[offset + 3]]));
                self.pd_rows.push(("SPRAVS".into(), format!("9V–15V {:.2}A · 15V–20V {:.2}A", a15, a20)));
                offset += 4;
                continue;
            }
            for index in 0..count {
                match segment {
                    "fix" | "epr" if offset + 3 <= data.len() => {
                        let tag = if segment == "fix" { "Fix" } else { "EPR" };
                        let voltage = data[offset];
                        let ma = u16::from_le_bytes([data[offset + 1], data[offset + 2]]);
                        self.pd_rows.push((format!("{tag}{}", index + 1), format!("{voltage}V · {}", det_ia(ma))));
                        offset += 3;
                    }
                    "pps" | "mipps" if offset + 5 <= data.len() => {
                        let tag = if segment == "pps" { "PPS" } else { "MIPPS" };
                        let vmin = data[offset] as u16 * 100; // 0.1V units -> mV
                        let vmax = u16::from_le_bytes([data[offset + 1], data[offset + 2]]);
                        let ma = u16::from_le_bytes([data[offset + 3], data[offset + 4]]);
                        self.pd_rows.push((format!("{tag}{}", index + 1), format!("{}–{} · {}", det_uv(vmin), det_uv(vmax), det_ia(ma))));
                        offset += 5;
                    }
                    "avs" if offset + 4 <= data.len() => {
                        let vmin = data[offset];
                        let vmax = u16::from_le_bytes([data[offset + 1], data[offset + 2]]);
                        let watts = data[offset + 3];
                        self.pd_rows.push((format!("AVS{}", index + 1), format!("{vmin}V–{} · {watts}W", det_uv(vmax))));
                        offset += 4;
                    }
                    _ => { truncated = true; break; }
                }
            }
            if truncated { break; }
        }
        if truncated { self.pd_detail_note = format!("0x12 长度不足：解析 {} 个档位，原始 {} 字节", self.pd_rows.len(), data.len()); }
        else if self.pd_rows.is_empty() { self.pd_detail_note = "测试仪未上报可显示的 PD 档位".into(); }
    }

    /// 已识别协议数
    pub fn hit_count(&self) -> usize {
        self.tiles.len()
    }

    /// 某个协议是否命中
    pub fn has(&self, key: &str) -> bool {
        self.tiles.contains_key(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_frame_has_four_value_bytes() {
        let mut d = Detect::new();
        let f = d.begin(2, 1, false, true);
        assert_eq!(f[0], 0xAA);
        assert_eq!(f[2], 0x10);
        assert_eq!(&f[3..7], &[2, 1, 0, 1]);
        assert!(d.running);
    }

    #[test]
    fn o10_one_confirms_and_zero_aborts() {
        let mut d = Detect::new();
        d.begin(1, 0, false, false);
        assert_eq!(d.on_frame(0x10, &[1]), DetEvent::Confirmed);

        d.begin(1, 0, false, false);
        match d.on_frame(0x10, &[0]) {
            DetEvent::Aborted(m) => assert!(m.contains("检测异常"), "{}", m),
            other => panic!("应为 Aborted，实得 {:?}", other),
        }
        assert!(!d.running, "异常后应停止");
    }

    #[test]
    fn qc2_voltage_tiers() {
        let mut d = Detect::new();
        d.begin(1, 0, false, false);
        d.on_frame(0x11, &[0x02, 20]);
        let t = &d.tiles["qc2"];
        assert_eq!(t.val, "20V");
        assert_eq!(t.rows[1].1, "5/9/12/20V");

        let mut d2 = Detect::new();
        d2.begin(1, 0, false, false);
        d2.on_frame(0x11, &[0x02, 9]);
        assert_eq!(d2.tiles["qc2"].rows[1].1, "5/9V");
    }

    #[test]
    fn fcp_levels_map_to_volts() {
        assert_eq!(det_fcp_lv(0), Vec::<u8>::new());
        assert_eq!(det_fcp_lv(1), vec![5]);
        assert_eq!(det_fcp_lv(2), vec![5, 9]);
        assert_eq!(det_fcp_lv(3), vec![5, 9, 12]);
        assert_eq!(det_fcp_lv(9), vec![5, 9, 12, 20], "≥4 档一律 5/9/12/20V");
    }

    #[test]
    fn scp_rows_use_le_16bit() {
        let mut d = Detect::new();
        d.begin(1, 0, false, false);
        // a = [功率, vmin(2), vmax(2), imin(2), imax(2), vstep(2), istep(2)]
        let mut a = vec![65u8];
        for v in [5000u16, 11000, 100, 5000, 100, 50] {
            a.push((v & 0xFF) as u8);
            a.push((v >> 8) as u8);
        }
        let mut data = vec![0x07u8];
        data.extend_from_slice(&a);
        d.on_frame(0x11, &data);
        let t = &d.tiles["scp"];
        assert_eq!(t.val, "11V 65W", "实得 {}", t.val);
        assert_eq!(t.rows[1].1, "5V–11V");
        assert_eq!(t.rows[2].1, "0.1A–5A");
    }

    #[test]
    fn done_marks_pd_and_records_lengths() {
        let mut d = Detect::new();
        d.begin(2, 0, false, false);
        let mut f = vec![0u8; 17];
        f[0] = 1; // dcp
        f[4] = 45; // PD 45W
        f[5] = 30; // PPS 30W
        f[6] = 60; // SPRAVS → 判为 PD3.2
        f[11] = 5; // fixlen
        f[12] = 2; // ppslen
        f[13] = 1; // spravs
        assert_eq!(d.on_frame(0x0E, &f), DetEvent::Done);
        assert!(d.done && !d.running);
        assert_eq!(d.tiles["pd"].name, "PD 3.2");
        assert!(d.tiles["dcp"].val.contains("已识别"));
        let l = d.pd_len.unwrap();
        assert_eq!((l.fixlen, l.ppslen, l.spravs), (5, 2, 1));
    }

    #[test]
    fn nested_0e_summary_finishes_detection_from_0x11_report() {
        let mut d = Detect::new();
        d.begin(1, 0, false, false);
        d.on_frame(0x11, &[0x02, 12]);
        let mut data = vec![0x0E; 18];
        data[1] = 1;
        data[2] = 1;
        assert_eq!(d.on_frame(0x11, &data), DetEvent::Done);
        assert!(d.done);
        assert!(!d.running);
        assert!(d.has("dcp"));
        assert!(d.has("qc2"), "prior protocol results must survive the summary");
    }

    #[test]
    fn done_without_pd_power_leaves_pd_empty() {
        let mut d = Detect::new();
        d.begin(2, 0, false, false);
        let mut f = vec![0u8; 17];
        f[0] = 1;
        d.on_frame(0x0E, &f);
        assert!(!d.has("pd"), "六个功率数全 0 时 PD 块不动");
        assert!(d.has("dcp"));
    }

    #[test]
    fn number_formatting_matches_js() {
        assert_eq!(det_volt(20), "20V");
        assert_eq!(det_volt(55), "5.5V");
        assert_eq!(det_ua(50), "5.0A");
        assert_eq!(det_uv(5000), "5V");
        assert_eq!(det_uv(5500), "5.5V");
        assert_eq!(det_ia(1800), "1.8A");
    }

    #[test]
    fn stop_only_when_running() {
        let mut d = Detect::new();
        assert!(d.stop().is_none());
        d.begin(1, 0, false, false);
        let f = d.stop().expect("运行中应能停");
        assert_eq!(f, frames::em_stop());
        assert!(!d.running);
    }

    #[test]
    fn pdo_details_follow_legacy_tier_order_and_formats() {
        let mut d = Detect::new();
        d.begin(1, 0, false, true);
        let mut summary = vec![0u8; 17];
        summary[4] = 1;
        summary[11] = 2; // fixed tiers
        summary[12] = 1; // PPS
        summary[13] = 2; // SPRAVS inserted after two fixed tiers
        summary[14] = 1; // MIPPS
        summary[15] = 1; // EPR
        summary[16] = 1; // AVS
        d.on_frame(0x0E, &summary);
        let data = vec![
            5, 0xB8, 0x0B, 9, 0x58, 0x02, // Fix1 5V 3A, Fix2 9V 0.6A
            0x2C, 0x01, 0xF4, 0x01, // SPRAVS 3.00A / 5.00A
            33, 0xF8, 0x2A, 0xB8, 0x0B, // PPS1 3.3V-11V 3A
            50, 0x20, 0x4E, 0x88, 0x13, // MIPPS1 5V-20V 5A
            28, 0x88, 0x13, // EPR1 28V 5A
            15, 0x60, 0x6D, 140, // AVS1 15V-28V 140W
        ];
        let generation = d.pdo_generation;
        assert_eq!(d.on_frame(0x12, &data), DetEvent::Pdo(data.clone()));
        assert_eq!(d.pdo_generation, generation + 1);
        assert_eq!(d.pd_rows, vec![
            ("Fix1".into(), "5V · 3A".into()),
            ("Fix2".into(), "9V · 0.6A".into()),
            ("SPRAVS".into(), "9V–15V 3.00A · 15V–20V 5.00A".into()),
            ("PPS1".into(), "3.3V–11V · 3A".into()),
            ("MIPPS1".into(), "5V–20V · 5A".into()),
            ("EPR1".into(), "28V · 5A".into()),
            ("AVS1".into(), "15V–28V · 140W".into()),
        ]);
        assert!(d.pd_detail_note.is_empty());
    }

    #[test]
    fn truncated_or_empty_pdo_details_keep_partial_rows_and_explain() {
        let mut d = Detect::new();
        d.begin(1, 0, false, true);
        let mut summary = vec![0u8; 17];
        summary[11] = 2;
        summary[12] = 1;
        d.on_frame(0x0E, &summary);
        d.on_frame(0x12, &[5, 0xB8, 0x0B, 9, 0x58]);
        assert_eq!(d.pd_rows, vec![("Fix1".into(), "5V · 3A".into())]);
        assert!(d.pd_detail_note.contains("长度不足"));
        assert!(d.pd_detail_note.contains("1 个档位"));

        d.on_frame(0x12, &[5, 0xB8, 0x0B, 9, 0x58, 0x02]);
        assert_eq!(d.pd_rows.len(), 2);
        let mut none = Detect::new();
        none.begin(1, 0, false, true);
        none.on_frame(0x0E, &vec![0u8; 17]);
        none.on_frame(0x12, &[5, 0xB8, 0x0B]);
        assert!(none.pd_rows.is_empty());
        assert!(none.pd_detail_note.contains("未上报"));
    }

    #[test]
    fn spravs_current_uses_x86_legal_3a_5a_values() {
        assert_eq!(spr_avs_current(0), 5.0);
        assert_eq!(spr_avs_current(300), 3.0);
        assert_eq!(spr_avs_current(400), 3.0);
        assert_eq!(spr_avs_current(500), 5.0);
        assert_eq!(spr_avs_current(650), 5.0, "invalid 6.50A raw value is normalized to 5A");
        let mut d = Detect::new();
        d.begin(1, 0, false, true);
        let mut summary = vec![0u8; 17];
        summary[11] = 1;
        summary[13] = 1;
        d.on_frame(0x0E, &summary);
        d.on_frame(0x12, &[5, 0xB8, 0x0B, 0x8A, 0x02, 0xF4, 0x01]);
        assert_eq!(d.pd_rows[1].1, "9V–15V 5.00A · 15V–20V 5.00A");
    }
}
