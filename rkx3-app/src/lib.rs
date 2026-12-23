//! rkx3-app —— 业务状态层
//!
//! 这一层**不碰 UI、不碰 Win32**，只依赖 [`Transport`] 抽象，因此可以在
//! 纯逻辑测试里用假传输回放真机语料。
//!
//! 职责：
//! - 连接时序（INFO → 取参数 → GATE off → START → 1 Hz 心跳）
//! - 流看门狗（2 秒无测量帧 → 补发 START，最多 3 次）
//! - 记录（用户手动开始/停止；Ah / Wh 积分）
//! - 统计（帧率、丢帧率、峰值）
//! - 诱骗与档位表的「归属」校验（协议号 + 轮次）
//!
//! 设计原则：**所有时间都由外部注入**（`now_ms`），方便用假时钟做确定性测试。

#![forbid(unsafe_code)]

use std::io;

use rkx3_core::{frame, frames, info, meas, tier};

pub mod detect;
pub mod offline;
pub mod safety;

/// 传输抽象：真机实现见 `rkx3-hid`；测试里用「人造 65 字节报告」直接喂 [`Session::on_report`]
pub trait Transport {
    fn write(&mut self, report65: &[u8]) -> io::Result<()>;
    /// 收一帧（65 字节报告）。超时返回 `None`。
    fn poll(&mut self, timeout_ms: u32) -> Option<Vec<u8>>;
}

// ───────────────────────── 统计 ─────────────────────────

/// 帧尾序号周期（实测 10，见 `docs/03-HID传输层要点.md`）
pub const SEQ_MOD: u32 = 10;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stats {
    pub total_frames: u64,
    pub meas_frames: u64,
    pub crc_bad: u64,
    /// 由帧尾序号推算的丢帧数
    pub dropped: u64,
    /// 连续序号跳变次数
    pub seq_jumps: u32,
    /// 最近一次序号不连续的时间与边界，供设备诊断，不参与推算以外的控制。
    pub last_seq_gap: Option<SeqGap>,
    pub v_min: f32,
    pub v_max: f32,
    pub i_min: f32,
    pub i_max: f32,
    pub p_max: f32,
    last_seq: Option<u8>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeqGap {
    pub at_ms: u64,
    pub previous: u8,
    pub current: u8,
    pub step: u8,
    pub missing: u8,
}

impl Stats {
    pub fn new() -> Stats {
        Stats {
            v_min: f32::MAX,
            i_min: f32::MAX,
            v_max: f32::MIN,
            i_max: f32::MIN,
            ..Default::default()
        }
    }

    fn on_seq(&mut self, seq: u8, now_ms: u64) {
        if let Some(prev) = self.last_seq {
            let step = (seq as u32 + SEQ_MOD - prev as u32) % SEQ_MOD;
            if step != 1 {
                self.seq_jumps += 1;
                self.last_seq_gap = Some(SeqGap {
                    at_ms: now_ms,
                    previous: prev,
                    current: seq,
                    step: step as u8,
                    missing: step.saturating_sub(1) as u8,
                });
                // step==0 说明重复帧；step>=2 说明中间丢了 step-1 帧
                if step >= 2 {
                    self.dropped += (step - 1) as u64;
                }
            }
        }
        self.last_seq = Some(seq);
    }

    pub fn on_meas(&mut self, m: &meas::Meas, now_ms: u64) {
        self.meas_frames += 1;
        self.v_min = self.v_min.min(m.vbus);
        self.v_max = self.v_max.max(m.vbus);
        self.i_min = self.i_min.min(m.ibus);
        self.i_max = self.i_max.max(m.ibus);
        self.p_max = self.p_max.max(m.power);
        if let Some(s) = m.seq {
            self.on_seq(s, now_ms);
        }
    }

    /// 丢帧率（按序号缺口 / 期望帧数）
    pub fn drop_rate(&self) -> f64 {
        let expect = self.meas_frames + self.dropped;
        if expect == 0 {
            0.0
        } else {
            self.dropped as f64 / expect as f64
        }
    }
}

// ───────────────────────── 记录 ─────────────────────────

/// 一个记录点
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    /// 相对记录起点的秒数
    pub t: f64,
    pub v: f32,
    pub i: f32,
    pub p: f32,
    pub ah: f32,
    pub wh: f32,
    pub temp: f32,
    /// USB-C / USB-A 侧辅助通道（与测量帧同一采样时刻）
    pub dp: f32,
    pub dm: f32,
    pub cc1: f32,
    pub cc2: f32,
    /// 设备报告的手机电量字段
    pub phone_power: f32,
}

/// 记录器：**只有用户点了开始才落点**（对应原版单仓手动三态）
#[derive(Debug, Default)]
pub struct Recorder {
    pub recording: bool,
    pub points: Vec<Point>,
    /// 上限；超过后一次砍 10%（不要每帧 remove(0)，那是 O(n²)）
    pub cap: usize,
    pub trimmed: bool,
    /// Running extrema of every accepted record measurement, with elapsed time.
    pub max_voltage: Option<(f32, f64)>,
    pub max_current: Option<(f32, f64)>,
    pub peak_power: Option<(f32, f64)>,
    ah: f32,
    wh: f32,
    t0_ms: u64,
    last_ms: Option<u64>,
    last_sample_ms: u64,
    /// 记录时的软件降采样间隔（ms）；0 = 每帧都记
    pub sample_ms: u64,
}

impl Recorder {
    pub fn new(cap: usize, sample_ms: u64) -> Recorder {
        Recorder {
            cap,
            sample_ms,
            ..Default::default()
        }
    }

    pub fn start(&mut self, now_ms: u64) {
        self.recording = true;
        self.points.clear();
        self.trimmed = false;
        self.max_voltage = None;
        self.max_current = None;
        self.peak_power = None;
        self.ah = 0.0;
        self.wh = 0.0;
        self.t0_ms = now_ms;
        self.last_ms = Some(now_ms);
        self.last_sample_ms = 0;
    }

    pub fn stop(&mut self) {
        self.recording = false;
    }

    /// 将已验证的文件样本载入为当前曲线记录，并重建卡片统计所需状态。
    pub fn load_points(&mut self, points: Vec<Point>) {
        self.recording = false;
        self.points = points;
        self.trimmed = false;
        self.max_voltage = None;
        self.max_current = None;
        self.peak_power = None;
        for point in &self.points {
            if point.v.is_finite() && self.max_voltage.map_or(true, |(v, _)| point.v > v) {
                self.max_voltage = Some((point.v, point.t));
            }
            if point.i.is_finite() && self.max_current.map_or(true, |(i, _)| point.i > i) {
                self.max_current = Some((point.i, point.t));
            }
            if point.p.is_finite() && self.peak_power.map_or(true, |(p, _)| point.p > p) {
                self.peak_power = Some((point.p, point.t));
            }
        }
        let last = self.points.last().copied();
        self.ah = last.map(|point| point.ah).unwrap_or(0.0);
        self.wh = last.map(|point| point.wh).unwrap_or(0.0);
        self.t0_ms = 0;
        self.last_ms = last.map(|point| (point.t.max(0.0) * 1000.0).round() as u64);
        self.last_sample_ms = self.last_ms.unwrap_or(0);
    }

    /// 未开始 / 已停止时返回 None；记录中返回是否真的落了一个点
    pub fn push(&mut self, now_ms: u64, m: &meas::Meas) -> Option<Point> {
        // A newly started recording can encounter reports that were already in
        // the HID queue. Never rewind the integrator or include pre-start data.
        if !self.recording || now_ms < self.t0_ms
            || self.last_ms.is_some_and(|previous| now_ms < previous) {
            return None;
        }
        let dt_h = match self.last_ms {
            Some(prev) if now_ms > prev => (now_ms - prev) as f64 / 3_600_000.0,
            _ => 0.0,
        };
        self.last_ms = Some(now_ms);
        // 积分：Ah = ∫I dt，Wh = ∫P dt
        if dt_h > 0.0 {
            self.ah += m.ibus * dt_h as f32;
            self.wh += m.power * dt_h as f32;
        }

        // Summary extrema use every accepted measurement, even when the plot/export
        // record samples are downsampled. Keep their elapsed-time locator in sync.
        let point_t = now_ms.saturating_sub(self.t0_ms) as f64 / 1000.0;
        if m.vbus.is_finite() && self.max_voltage.map_or(true, |(v, _)| m.vbus > v) {
            self.max_voltage = Some((m.vbus, point_t));
        }
        if m.ibus.is_finite() && self.max_current.map_or(true, |(i, _)| m.ibus > i) {
            self.max_current = Some((m.ibus, point_t));
        }
        if m.power.is_finite() && self.peak_power.map_or(true, |(w, _)| m.power > w) {
            self.peak_power = Some((m.power, point_t));
        }

        // 软件降采样
        if self.sample_ms > 0
            && !self.points.is_empty()
            && now_ms.saturating_sub(self.last_sample_ms) < self.sample_ms
        {
            return None;
        }
        self.last_sample_ms = now_ms;

        let p = Point {
            // 饱和减法：调用方可能传入早于记录起点的时刻（例如切换时钟源），
            // 直接相减在 debug 下会 panic、release 下回绕成天文数字。
            t: point_t,
            v: m.vbus,
            i: m.ibus,
            p: m.power,
            ah: self.ah,
            wh: self.wh,
            temp: m.temp,
            dp: m.dp,
            dm: m.dm,
            cc1: m.cc1,
            cc2: m.cc2,
            phone_power: m.battery,
        };
        self.points.push(p);
        self.trim();
        Some(p)
    }

    pub fn elapsed_seconds(&self) -> f64 {
        self.last_ms.map(|end| end.saturating_sub(self.t0_ms) as f64 / 1000.0).unwrap_or(0.0)
    }

    pub fn average_power_w(&self) -> Option<f32> {
        let elapsed_ms = self.last_ms?.saturating_sub(self.t0_ms);
        (elapsed_ms > 0).then_some(self.wh * 3_600_000.0 / elapsed_ms as f32)
    }

    pub fn energy_wh(&self) -> f32 { self.wh }

    fn trim(&mut self) {
        if self.cap == 0 || self.points.len() <= self.cap {
            return;
        }
        let drop = (self.points.len() / 10).max(2000).min(self.points.len());
        self.points.drain(0..drop);
        self.trimmed = true;
    }
}

// ───────────────────────── 诱骗归属 ─────────────────────────

/// 档位表归属：记录「这张表是哪个协议、第几轮」解出来的
#[derive(Debug, Clone, Default)]
pub struct DecState {
    pub proto: u8,
    pub round: u32,
    pub running: bool,
    pub tiers: Vec<tier::TierRow>,
    pub tiers_proto: u8,
    pub tiers_round: u32,
    pub note: String,
}

impl DecState {
    /// 当前这张表是不是「当前协议 + 当前轮次」解出来的
    ///
    /// 空表一律视为「不归属」—— 清空之后就不该再有归属的说法。
    pub fn tiers_owned(&self) -> bool {
        !self.tiers.is_empty() && self.tiers_round == self.round && self.tiers_proto == self.proto
    }

    pub fn clear(&mut self, note: &str) {
        self.tiers.clear();
        self.note = note.to_string();
        self.tiers_proto = self.proto;
        self.tiers_round = self.round;
    }

    /// 开始 / 停止诱骗：轮次 +1，旧表立即作废
    pub fn set_running(&mut self, on: bool) {
        self.running = on;
        self.round += 1;
        self.clear(if on { "等设备推档位表…" } else { "" });
    }

    /// 切协议：轮次 +1，旧表立即作废
    pub fn switch_proto(&mut self, proto: u8) {
        self.proto = proto;
        self.round += 1;
        self.clear("等设备推档位表…（切换协议后设备未重新上传，旧协议档位已作废）");
    }

    /// 收到 0x15 数据段并解析成功后登记归属
    pub fn ingest(&mut self, data: &[u8]) -> Option<tier::Tiers> {
        // UFCS 的 0x15 是 12 字节一档的可调区间数组（同 Output_Capabilities），
        // 不是 PD 的 3B Fix / 5B PPS 布局。必须先按 UFCS 解析，否则会把这些
        // 字节误读成 42V/136V/248V 的“固定档”。
        if self.proto == 8 {
            let Some(t) = tier::parse_ufcs_tiers(data) else {
                self.note = "UFCS 档位表解析失败：期望 12 字节一档的输出能力数组".into();
                return None;
            };
            self.tiers = t.rows.clone();
            self.tiers_proto = self.proto;
            self.tiers_round = self.round;
            self.note = format!("{} 档（UFCS 可调区间）", t.rows.len());
            return Some(t);
        }
        let head = tier::Head::parse(data)?;
        if data.len() <= 3 {
            return None;
        }
        let t = tier::parse_pd_tiers(&data[3..], head);
        if t.rows.is_empty() {
            self.note = "档位表解析失败".into();
            return None;
        }
        self.tiers = t.rows.clone();
        self.tiers_proto = self.proto;
        self.tiers_round = self.round;
        self.note = if t.fixed.is_empty() {
            format!("{} 档", t.rows.len())
        } else {
            format!("{} 档（头部有误：{}）", t.rows.len(), t.fixed)
        };
        Some(t)
    }

    /// 该协议是否走 0x15 档位表（QC2.0 / FCP / AFC 等不推表，只能用内置档位）
    pub fn uses_builtin(proto: u8) -> bool {
        matches!(proto, 5 | 6 | 7 | 11 | 12 | 13)
    }

    /// 开始/停止诱骗。返回要下发的 0x14 帧。
    ///
    /// 不走 0x15 的协议会立刻用内置档位把界面点亮，避免空窗。
    pub fn dec_frame(&mut self, on: bool) -> Vec<u8> {
        self.set_running(on);
        if on && Self::uses_builtin(self.proto) {
            let b = tier::builtin_tiers(self.proto);
            if !b.is_empty() {
                self.tiers = b;
                self.note = "内置档位（该协议不推 0x15）".into();
                self.tiers_proto = self.proto;
                self.tiers_round = self.round;
            }
        }
        frames::dec(on, self.proto)
    }

    /// 选中某一档，返回 0x16 帧（档位下标从 0 起，电压电流小端）
    pub fn select(&self, idx: usize) -> Option<Vec<u8>> {
        let t = self.tiers.get(idx)?;
        let mv = t.v.min(0xFFFF) as u16;
        let ma = t.i.min(0xFFFF) as u16;
        Some(frames::dec_set(idx as u8, mv, ma))
    }

    /// 可调档按用户填的电压电流下发
    pub fn select_adj(&self, idx: usize, mv: u16, ma: u16) -> Option<Vec<u8>> {
        self.tiers.get(idx)?;
        Some(frames::dec_set(idx as u8, mv, ma))
    }

    /// 收到 0x15 档位表必须回执，否则设备会一直重推
    pub fn ack_frame(&self) -> Vec<u8> {
        frames::ack15()
    }

    /// 「设备 3 秒内没推档位表」的告警文案；未超时返回 None
    pub fn tier_wait_warning(&self, elapsed_ms: u64) -> Option<String> {
        if !self.running || elapsed_ms < 3000 || self.tiers_owned() {
            return None;
        }
        Some(format!(
            "协议 {} 已下发诱骗，但设备 3 秒内没推 0x15 档位表 —— 本单位「档位数据未上传」，界面不再沿用上一协议的旧档位",
            self.proto
        ))
    }
}

// ───────────────────────── 会话 ─────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Disconnected,
    NeedInfo,
    Streaming,
    Iap,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionConfig {
    /// 等 INFO 回帧的超时（ms）
    pub info_timeout_ms: u64,
    /// 心跳间隔（ms）
    pub keep_ms: u64,
    /// 看门狗：多久没测量帧就补发 START（ms）
    pub watchdog_ms: u64,
    /// 看门狗最多补发几次
    pub watchdog_max: u32,
    /// CRC 失败的测量帧是否仍进入积分/记录（默认否）
    pub record_crc_bad_meas: bool,
    /// CRC 失败的 INFO 是否仍允许其参数触发 START（默认否）
    pub trust_crc_bad_info: bool,
}

impl Default for SessionConfig {
    fn default() -> Self {
        SessionConfig {
            info_timeout_ms: 900,
            keep_ms: 1000,
            watchdog_ms: 2000,
            watchdog_max: 3,
            record_crc_bad_meas: false,
            trust_crc_bad_info: false,
        }
    }
}

/// 一次连接会话
pub struct Session {
    pub cfg: SessionConfig,
    pub phase: Phase,
    pub info: Option<info::Info>,
    pub stats: Stats,
    pub rec: Recorder,
    /// 独立实时统计与短时缓存：无论是否点击“开始记录”都跟随测量流更新。
    /// 记录/导出仍只使用 `rec`，不会把未开始的观测混入存档。
    pub live: Recorder,
    pub dec: DecState,
    /// 协议检测会话
    pub det: detect::Detect,
    /// 最近一帧测量
    pub last: Option<meas::Meas>,
    /// 会话开始时间（ms）
    pub started_ms: u64,
    /// 最近一次测量帧时间
    last_meas_ms: u64,
    last_keep_ms: u64,
    watchdog_tries: u32,
    /// 0x03 报文闸门由抓包持有期间为 true。开闸会停测量流，这是设备正常行为；
    /// 此时必须暂停测量看门狗，否则其 INFO 重取回包会再次 GATE off 把抓包闸门关掉。
    pub measurement_watchdog_paused: bool,
    /// 待发命令队列（由调用方真正写出去）
    pub outbox: Vec<Vec<u8>>,
    /// 需要提示用户的告警（CRC 异常、参数不可用等）
    pub warnings: Vec<String>,
}

impl Session {
    pub fn new(cfg: SessionConfig, cap: usize, sample_ms: u64) -> Session {
        let mut live = Recorder::new(20_000, 0);
        live.recording = true;
        Session {
            cfg,
            phase: Phase::Disconnected,
            info: None,
            stats: Stats::new(),
            rec: Recorder::new(cap, sample_ms),
            live,
            dec: DecState::default(),
            det: detect::Detect::new(),
            last: None,
            started_ms: 0,
            last_meas_ms: 0,
            last_keep_ms: 0,
            watchdog_tries: 0,
            measurement_watchdog_paused: false,
            outbox: Vec::new(),
            warnings: Vec::new(),
        }
    }

    /// 发起连接：排入 INFO，进入 `NeedInfo`
    pub fn begin(&mut self, now_ms: u64) {
        self.phase = Phase::NeedInfo;
        self.started_ms = now_ms;
        self.info = None;
        self.live.start(now_ms);
        self.outbox.clear();
        self.outbox.push(frames::info());
    }

    /// 设备处于 IAP 模式（不启流）
    pub fn mark_iap(&mut self) {
        self.phase = Phase::Iap;
        self.outbox.clear();
    }

    /// 处理收到的报告，返回解析出的事件
    pub fn on_report(&mut self, buf: &[u8], now_ms: u64) -> Event {
        self.stats.total_frames += 1;

        let split = frame::split(buf);
        if let Some(f) = &split {
            // Capture command 0x30 has mode-specific CRC8/CRC16 framing.
            // Its protocol decoder owns validation; a CRC16-only check here
            // would count valid RAW/UFCS capture reports as measurement errors.
            if f.cmd != 0x30 && !f.crc_ok {
                self.stats.crc_bad += 1;
            }
            // ── 诱骗档位表（上行 0x15）──
            // 设备推表后必须回执，否则会一直重推。CRC 坏的帧不解表、不回执：
            // 档位表直接决定下发给设备的目标电压/电流，坏数据不能用。
            if f.cmd == 0x15 && f.is_up() {
                if f.crc_ok {
                    if self.dec.ingest(f.data).is_some() {
                        self.outbox.push(self.dec.ack_frame());
                    }
                } else if self.warnings.len() < 8 {
                    self.warnings
                        .push("档位表帧 CRC 失败，已忽略（不回执，等设备重推）".into());
                }
                return Event::Other;
            }
            // PDO capability replies are accepted only for a complete CRC16-valid
            // frame. They remain separate from the passive protocol capture rows.
            if f.cmd == 0x17 && f.is_up() {
                if f.crc_ok {
                    let raw = &buf[f.sync_off..f.sync_off + f.len];
                    if let Ok(table) = rkx3_core::pdo_table::parse(f.data, raw) {
                        return Event::Pdo(table);
                    }
                } else if self.warnings.len() < 8 {
                    self.warnings.push("PDO 0x17 回帧 CRC 失败，已忽略。".into());
                }
                return Event::Other;
            }
            // ── 协议检测上报（0x10 确认 / 0x11 结果 / 0x12 PDO / 0x0E 完成）──
            // 坏帧不喂给检测器：检测结果会写进界面和报告，不能让坏数据污染。
            if matches!(f.cmd, 0x10 | 0x11 | 0x12 | 0x0E) && f.is_up() {
                if f.crc_ok {
                    self.det.on_frame(f.cmd, f.data);
                }
                return Event::Other;
            }
        }

        match meas::Meas::parse(buf) {
            Some(m) => {
                self.stats.on_meas(&m, now_ms);
                self.last_meas_ms = now_ms;
                self.watchdog_tries = 0;
                if self.phase == Phase::NeedInfo {
                    // 情况少见：先来测量帧说明流已在跑
                    self.phase = Phase::Streaming;
                }
                // ★ CRC 失败：「只计数不丢帧」指的是**不要静默丢弃诊断信息**，
                //   不等于允许坏数据进积分/导出。默认只计数并告警。
                if m.crc_ok || self.cfg.record_crc_bad_meas {
                    self.rec.push(now_ms, &m);
                    if m.crc_ok { self.live.push(now_ms, &m); }
                } else if self.warnings.len() < 8 {
                    self.warnings.push(format!(
                        "测量帧 CRC 失败，已跳过记录（VBUS={:.3}V）",
                        m.vbus
                    ));
                }
                self.last = Some(m.clone());
                Event::Meas(m)
            }
            None => {
                if let Some(i) = info::Info::parse(buf) {
                    let params = i.start_params;
                    self.info = Some(i.clone());
                    if let Some((b1, b2)) = params {
                        if i.crc_ok || self.cfg.trust_crc_bad_info {
                            // INFO 到手 → 关闸 + START + 开心跳；但抓包已持有 0x03
                            // 闸门时不能关闸，也不要在闸门开着手动补 START（设备会忽略）。
                            self.phase = Phase::Streaming;
                            self.last_keep_ms = now_ms;
                            self.last_meas_ms = now_ms;
                            if !self.measurement_watchdog_paused {
                                self.outbox.push(frames::gate_off());
                                self.outbox.push(frames::start(b1, b2));
                            }
                        } else if self.warnings.len() < 8 {
                            // ★ 启动参数会触发 GATE+START 这两条控制命令，
                            //   参数本身不可信时绝不能用它去驱动设备。
                            self.warnings.push(
                                "INFO 回帧 CRC 失败，启动参数不可信，已拒绝下发 START".into(),
                            );
                        }
                    }
                    return Event::Info(i);
                }
                Event::Other
            }
        }
    }

    /// 周期驱动：心跳 + 看门狗。`now_ms` 由调用方注入。
    pub fn tick(&mut self, now_ms: u64) {
        if self.phase != Phase::Streaming {
            return;
        }
        if now_ms.saturating_sub(self.last_keep_ms) >= self.cfg.keep_ms {
            self.last_keep_ms = now_ms;
            self.outbox.push(frames::keep());
        }
        // Measurement, detection, and decoy are independent device tasks.
        if !self.measurement_watchdog_paused
            && now_ms.saturating_sub(self.last_meas_ms) >= self.cfg.watchdog_ms
        {
            if self.watchdog_tries < self.cfg.watchdog_max {
                self.watchdog_tries += 1;
                // 第 2 次先重新取 INFO 参数再启动；其余直接补发 START
                if self.watchdog_tries == 2 {
                    self.outbox.push(frames::info());
                } else if let Some(i) = &self.info {
                    if let Some((b1, b2)) = i.start_params {
                        self.outbox.push(frames::start(b1, b2));
                    }
                }
                self.last_meas_ms = now_ms;
            }
        }
    }

    /// Explicitly resume the measurement stream after a temporary protocol operation.
    /// Returns false when the session has no trusted INFO parameters yet.
    pub fn resume_measurements(&mut self, now_ms: u64) -> bool {
        if self.phase != Phase::Streaming {
            return false;
        }
        let Some((b1, b2)) = self.info.as_ref()
            .filter(|info| info.crc_ok || self.cfg.trust_crc_bad_info)
            .and_then(|info| info.start_params) else {
            return false;
        };
        self.watchdog_tries = 0;
        self.last_meas_ms = now_ms;
        self.outbox.push(frames::start(b1, b2));
        true
    }

    /// Request fresh INFO after a stream recovery when this session lacks trusted START parameters.
    /// Device tasks may run concurrently; only a streaming session is required.
    pub fn request_info_recovery(&mut self, now_ms: u64) -> bool {
        if self.phase != Phase::Streaming {
            return false;
        }
        self.watchdog_tries = 0;
        self.last_meas_ms = now_ms;
        self.outbox.push(frames::info());
        true
    }

    /// 取走待发命令
    pub fn take_outbox(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.outbox)
    }

    /// 当前帧率（基于会话时长估算）
    pub fn hz(&self, now_ms: u64) -> f64 {
        let secs = now_ms.saturating_sub(self.started_ms) as f64 / 1000.0;
        if secs > 0.5 {
            self.stats.meas_frames as f64 / secs
        } else {
            0.0
        }
    }
}

/// 解析结果事件
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Meas(meas::Meas),
    Info(info::Info),
    Pdo(rkx3_core::pdo_table::PdoTable),
    Other,
}

// ───────────────────────── 测试：假传输 + 假时钟 ─────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// 把 64 字节测量帧包成 65 字节报告（补 Report ID）
    fn report(frame_bytes: &[u8]) -> Vec<u8> {
        let mut v = vec![0u8; 65];
        let n = frame_bytes.len().min(64);
        v[1..1 + n].copy_from_slice(&frame_bytes[..n]);
        v
    }

    /// 真机 0x20 帧（34 字节）
    fn real_meas() -> Vec<u8> {
        vec![
            0x55, 0x22, 0x20, 0x40, 0x9E, 0x2D, 0x0E, 0x3F, 0x76, 0x26, 0x26, 0x0A, 0x63, 0x0A, 0x32,
            0x01, 0xBD, 0x00, 0x7B, 0x00, 0x26, 0x00, 0x00, 0x15, 0x00, 0x00, 0x00, 0x00, 0x2E, 0xE0,
            0x06, 0x86, 0x71, 0xB1,
        ]
    }

    /// 真机 INFO 回帧
    fn real_info() -> Vec<u8> {
        vec![
            0x55, 0x1A, 0x00, 0x00, 0x10, 0x30, 0xB8, 0x0C, 0x74, 0x80, 0x40, 0x00, 0x07, 0x8C, 0x94,
            0x16, 0x25, 0x07, 0x01, 0x20, 0x0E, 0xCA, 0x71, 0x86, 0x94, 0x0B,
        ]
    }

    #[test]
    fn connect_sequence_from_real_info() {
        let mut s = Session::new(SessionConfig::default(), 1000, 0);
        s.begin(0);
        let first = s.take_outbox();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0], frames::info(), "连接第一步必须是 INFO");

        let ev = s.on_report(&report(&real_info()), 50);
        assert!(matches!(ev, Event::Info(_)));
        assert_eq!(s.phase, Phase::Streaming);

        let out = s.take_outbox();
        assert_eq!(out.len(), 2, "INFO 回帧后应发 GATE off + START");
        assert_eq!(out[0], frames::gate_off());
        assert_eq!(
            out[1],
            frames::start(0x71, 0x86),
            "START 参数必须取自 INFO 回帧"
        );
    }

    /// 把报告里帧的 CRC 两个字节翻转，制造 CRC 失败
    fn break_crc(mut rep: Vec<u8>) -> Vec<u8> {
        // 报告结构：[0]=ReportID，帧从 [1] 开始；LEN 在 [2]
        let len = rep[2] as usize;
        let crc_lo = 1 + len - 1; // 帧末字节
        let crc_hi = crc_lo - 1;
        rep[crc_hi] ^= 0xFF;
        rep[crc_lo] ^= 0xFF;
        rep
    }

    #[test]
    fn crc_bad_info_must_not_trigger_start() {
        let mut s = Session::new(SessionConfig::default(), 1000, 0);
        s.begin(0);
        s.take_outbox();
        let bad = break_crc(report(&real_info()));
        let ev = s.on_report(&bad, 50);
        assert!(matches!(ev, Event::Info(_)), "坏帧仍应可诊断（返回 Info）");
        let out = s.take_outbox();
        assert!(out.is_empty(), "坏 CRC 的 INFO 绝不能触发 GATE/START：{:?}", out);
        assert_eq!(s.phase, Phase::NeedInfo, "不应进入 Streaming");
        assert!(s.warnings.iter().any(|w| w.contains("已拒绝下发 START")), "{:?}", s.warnings);
    }

    #[test]
    fn crc_bad_meas_is_counted_but_not_recorded() {
        let mut s = Session::new(SessionConfig::default(), 1000, 0);
        s.begin(0);
        s.on_report(&report(&real_info()), 10);
        s.take_outbox();
        s.rec.start(100);
        let bad = break_crc(report(&real_meas()));
        s.on_report(&bad, 200);
        assert_eq!(s.stats.meas_frames, 1, "坏帧仍应计入统计（只计数不丢帧）");
        assert_eq!(s.stats.crc_bad, 1);
        assert_eq!(s.rec.points.len(), 0, "坏帧不应进入记录");
        assert!(s.warnings.iter().any(|w| w.contains("跳过记录")), "{:?}", s.warnings);
    }

    #[test]
    fn capture_crc8_does_not_pollute_session_crc16_statistics() {
        let mut s = Session::new(SessionConfig::default(), 1000, 0);
        let mut raw = vec![0x55, 7, 0x30, 0x42, 0x20, 0x30];
        raw.push(rkx3_core::ufcs::crc8(&raw));
        assert!(!frame::split(&raw).unwrap().crc_ok);
        assert!(matches!(s.on_report(&raw, 100), Event::Other));
        assert_eq!(s.stats.total_frames, 1);
        assert_eq!(s.stats.crc_bad, 0);
        assert!(s.last.is_none());
        assert!(s.rec.points.is_empty());
    }

    #[test]
    fn crc_policy_can_be_relaxed_by_config() {
        let mut cfg = SessionConfig::default();
        cfg.trust_crc_bad_info = true;
        let mut s = Session::new(cfg, 1000, 0);
        s.begin(0);
        s.take_outbox();
        s.on_report(&break_crc(report(&real_info())), 50);
        assert_eq!(s.phase, Phase::Streaming, "显式放开后应允许");
    }

    #[test]
    fn keepalive_every_second() {
        let mut s = Session::new(SessionConfig::default(), 1000, 0);
        s.begin(0);
        s.on_report(&report(&real_info()), 10);
        s.take_outbox();

        s.tick(500);
        assert!(s.take_outbox().is_empty(), "未满 1 秒不应发心跳");
        s.tick(1010);
        let out = s.take_outbox();
        assert_eq!(out, vec![frames::keep()], "满 1 秒应发心跳");
    }

    #[test]
    fn watchdog_resends_start() {
        let mut s = Session::new(SessionConfig::default(), 1000, 0);
        s.begin(0);
        s.on_report(&report(&real_info()), 10);
        s.take_outbox();
        s.on_report(&report(&real_meas()), 100);

        // 2 秒没测量帧 → 第一次补发 START
        s.tick(2200);
        let out = s.take_outbox();
        assert!(out.iter().any(|f| f[0] == 0xAA && f[2] == 0xFF), "应补发 START：{:?}", out);

        // 第 2 次先重取 INFO
        s.tick(4400);
        let out = s.take_outbox();
        assert!(out.iter().any(|f| f == &frames::info()), "第 2 次应先重取 INFO：{:?}", out);
    }

    #[test]
    fn capture_gate_hold_pauses_watchdog_and_info_response_keeps_gate_open() {
        let mut s = Session::new(SessionConfig::default(), 1000, 0);
        s.begin(0);
        s.on_report(&report(&real_info()), 10);
        s.take_outbox();
        s.measurement_watchdog_paused = true;

        s.tick(2200);
        let out = s.take_outbox();
        assert!(!out.iter().any(|f| f == &frames::start(0x71, 0x86)),
            "抓包持有闸门时看门狗不应补发 START：{out:?}");
        assert!(!out.iter().any(|f| f == &frames::info()),
            "抓包持有闸门时看门狗不应重取 INFO：{out:?}");
        assert!(out.iter().any(|f| f == &frames::keep()), "心跳仍必须继续：{out:?}");

        s.tick(4400);
        let out = s.take_outbox();
        assert!(!out.iter().any(|f| f == &frames::info()));
        s.on_report(&report(&real_info()), 4400);
        let out = s.take_outbox();
        assert!(!out.contains(&frames::gate_off()),
            "抓包期间 INFO 回包不得把 GATE 关掉：{out:?}");
        assert!(!out.iter().any(|f| f == &frames::start(0x71, 0x86)),
            "闸门开着时不要补发无效的 START：{out:?}");
        assert_eq!(s.phase, Phase::Streaming);
    }

    #[test]
    fn detection_runs_concurrently_with_measurement_watchdog_and_resume() {
        let mut s = Session::new(SessionConfig::default(), 1000, 0);
        s.begin(0);
        s.on_report(&report(&real_info()), 10);
        s.take_outbox();
        s.det.begin(1, 0, false, true);
        s.take_outbox();

        s.tick(2200);
        let during_detection = s.take_outbox();
        assert!(during_detection.iter().any(|f| f == &frames::keep()));
        assert!(during_detection.iter().any(|f| f == &frames::start(0x71, 0x86)),
            "measurement watchdog remains active during detection: {during_detection:?}");
        assert!(s.resume_measurements(2200), "measurement can be resumed during detection");
        assert_eq!(s.take_outbox(), vec![frames::start(0x71, 0x86)]);

        s.det.running = false; // 0x0E completion or explicit stop.
        assert!(s.resume_measurements(2300));
        assert_eq!(s.take_outbox(), vec![frames::start(0x71, 0x86)]);
        s.tick(3299);
        assert!(!s.take_outbox().iter().any(|f| f.get(2) == Some(&0xFF)),
            "explicit resume resets watchdog deadline and retry state");
    }

    #[test]
    fn decoy_runs_concurrently_with_measurement_watchdog_and_resume() {
        let mut s = Session::new(SessionConfig::default(), 1000, 0);
        s.begin(0);
        s.on_report(&report(&real_info()), 10);
        s.take_outbox();
        s.dec.set_running(true);
        s.tick(2200);
        assert!(s.take_outbox().iter().any(|f| f == &frames::start(0x71, 0x86)),
            "measurement watchdog remains active while decoy runs");
        assert!(s.resume_measurements(2200));
        assert_eq!(s.take_outbox(), vec![frames::start(0x71, 0x86)]);
        s.dec.set_running(false);
        assert!(s.resume_measurements(2300));
        assert_eq!(s.take_outbox(), vec![frames::start(0x71, 0x86)]);
    }

    #[test]
    fn info_recovery_is_allowed_during_parallel_device_tasks() {
        let mut s = Session::new(SessionConfig::default(), 1000, 0);
        s.phase = Phase::Streaming;
        assert!(s.request_info_recovery(5000));
        assert_eq!(s.take_outbox(), vec![frames::info()]);
        s.det.running = true;
        assert!(s.request_info_recovery(6000));
        assert_eq!(s.take_outbox(), vec![frames::info()]);
        s.dec.set_running(true);
        assert!(s.request_info_recovery(6500));
        assert_eq!(s.take_outbox(), vec![frames::info()]);
        s.det.running = false;
        s.dec.set_running(false);
        s.phase = Phase::NeedInfo;
        assert!(!s.request_info_recovery(7000));
    }

    #[test]
    fn queued_pre_start_and_out_of_order_reports_do_not_rewind_recording() {
        let mut r = Recorder::new(100, 0);
        let mut m = meas::Meas::parse(&report(&real_meas())).unwrap();
        m.ibus = 2.0;
        m.power = 20.0;
        r.start(1_000);
        for arrival in [970, 980, 990] {
            assert!(r.push(arrival, &m).is_none());
        }
        assert!(r.points.is_empty());
        let first = r.push(1_010, &m).unwrap();
        assert!((first.t - 0.010).abs() < 1e-9);
        assert!((first.wh - 20.0 * 0.010 / 3600.0).abs() < 1e-8);
        assert!(r.push(1_005, &m).is_none());
        let second = r.push(1_020, &m).unwrap();
        assert_eq!(r.points.len(), 2);
        assert!((second.wh - 20.0 * 0.020 / 3600.0).abs() < 1e-8);
    }

    #[test]
    fn recording_only_when_started() {
        let mut s = Session::new(SessionConfig::default(), 1000, 0);
        s.begin(0);
        s.on_report(&report(&real_info()), 10);
        s.on_report(&report(&real_meas()), 100);
        assert_eq!(s.rec.points.len(), 0, "没点开始不应落点");

        s.rec.start(1000);
        s.on_report(&report(&real_meas()), 1100);
        assert_eq!(s.rec.points.len(), 1);
        assert!((s.rec.points[0].t - 0.1).abs() < 1e-6, "相对时间应从 0 起");

        s.rec.stop();
        s.on_report(&report(&real_meas()), 2000);
        assert_eq!(s.rec.points.len(), 1, "停止后不应再落点");
    }

    #[test]
    fn live_statistics_follow_measurements_without_starting_recording() {
        let mut s = Session::new(SessionConfig::default(), 1000, 0);
        s.begin(0);
        s.on_report(&report(&real_info()), 10);
        for at in [100, 200, 300, 400] {
            assert!(matches!(s.on_report(&report(&real_meas()), at), Event::Meas(_)));
        }
        assert!(s.rec.points.is_empty(), "未点开始记录不能污染记录/导出缓存");
        assert_eq!(s.live.points.len(), 4, "未开始记录时实时统计也持续收点");
        assert!(s.live.max_voltage.is_some());
        assert!(s.live.max_current.is_some());
        assert!(s.live.peak_power.is_some());
        assert!((s.live.points.last().unwrap().t - 0.4).abs() < 1e-6);
        assert!(s.live.average_power_w().is_some(), "实时积分达到时长后可显示平均功率");

        let live_before = s.live.points.len();
        s.rec.start(1_000);
        s.on_report(&report(&real_meas()), 1_100);
        assert_eq!(s.rec.points.len(), 1, "记录仍从自己的起点仅收记录帧");
        assert_eq!(s.live.points.len(), live_before + 1, "实时统计不因记录启停而中断");
        assert!((s.rec.points[0].t - 0.1).abs() < 1e-6);
    }

    #[test]
    fn wh_integration_is_sane() {
        let mut s = Session::new(SessionConfig::default(), 1000, 0);
        let mut m = meas::Meas::parse(&report(&real_meas())).unwrap();
        m.vbus = 10.0;
        m.ibus = 2.0;
        m.power = 20.0;
        s.rec.start(0);
        s.rec.push(0, &m);
        s.rec.push(1_800_000, &m); // 30 分钟
        let last = *s.rec.points.last().unwrap();
        // 20W × 0.5h = 10Wh；2A × 0.5h = 1Ah
        assert!((last.wh - 10.0).abs() < 0.1, "Wh 积分不对：{}", last.wh);
        assert!((last.ah - 1.0).abs() < 0.01, "Ah 积分不对：{}", last.ah);
    }

    #[test]
    fn recorder_five_metrics_integrate_irregular_intervals_and_reset() {
        let mut r = Recorder::new(100, 0);
        let mut m = meas::Meas::parse(&report(&real_meas())).unwrap();
        r.start(10_000);

        m.vbus = 5.0;
        m.ibus = 1.0;
        m.power = 10.0;
        r.push(10_000, &m).unwrap();

        // Power is treated as constant over each interval ending at this sample.
        m.vbus = 10.0;
        m.ibus = 2.0;
        m.power = 20.0;
        r.push(11_000, &m).unwrap();
        m.vbus = 15.0;
        m.ibus = 3.0;
        m.power = 40.0;
        let last = r.push(14_000, &m).unwrap();

        assert!((r.elapsed_seconds() - 4.0).abs() < 1e-9);
        // 20W for 1s and 40W for 3s: 140 joules = 140/3600 Wh.
        assert!((r.energy_wh() - 140.0 / 3600.0).abs() < 1e-6);
        assert!((r.average_power_w().unwrap() - 35.0).abs() < 1e-5);
        assert!((last.wh - r.energy_wh()).abs() < 1e-7);
        assert_eq!(r.max_voltage, Some((15.0, 4.0)));
        assert_eq!(r.max_current, Some((3.0, 4.0)));
        assert_eq!(r.peak_power, Some((40.0, 4.0)));

        r.start(20_000);
        assert!(r.points.is_empty());
        assert_eq!(r.max_voltage, None);
        assert_eq!(r.max_current, None);
        assert_eq!(r.peak_power, None);
        assert_eq!(r.elapsed_seconds(), 0.0);
        assert_eq!(r.average_power_w(), None);
        assert_eq!(r.energy_wh(), 0.0);
    }

    #[test]
    fn loading_points_rebuilds_summary_and_stops_recording() {
        let mut r = Recorder::new(100, 0);
        r.start(100);
        r.load_points(vec![
            Point { t: 2.0, v: 5.0, i: 1.0, p: 5.0, ah: 0.01, wh: 0.02, temp: 25.0,
                dp: 0.0, dm: 0.0, cc1: 0.0, cc2: 0.0, phone_power: 0.0 },
            Point { t: 4.0, v: 9.0, i: 2.0, p: 18.0, ah: 0.03, wh: 0.06, temp: 30.0,
                dp: 0.0, dm: 0.0, cc1: 0.0, cc2: 0.0, phone_power: 0.0 },
        ]);
        assert!(!r.recording);
        assert_eq!(r.max_voltage, Some((9.0, 4.0)));
        assert_eq!(r.max_current, Some((2.0, 4.0)));
        assert_eq!(r.peak_power, Some((18.0, 4.0)));
        assert_eq!(r.energy_wh(), 0.06);
        assert_eq!(r.elapsed_seconds(), 4.0);
        assert!((r.average_power_w().unwrap() - 54.0).abs() < 1e-5);
    }

    #[test]
    fn extrema_keep_original_timestamps_after_point_trimming() {
        let mut r = Recorder::new(2_050, 0);
        let mut m = meas::Meas::parse(&report(&real_meas())).unwrap();
        r.start(0);
        m.vbus = 50.0;
        m.ibus = 8.0;
        m.power = 400.0;
        r.push(0, &m).unwrap();

        m.vbus = 5.0;
        m.ibus = 1.0;
        m.power = 5.0;
        for second in 1..=2_050 {
            r.push(second * 1_000, &m).unwrap();
        }

        assert!(r.trimmed);
        assert!(r.points.iter().all(|p| p.t > 0.0), "old points should have been drained");
        assert_eq!(r.max_voltage, Some((50.0, 0.0)));
        assert_eq!(r.max_current, Some((8.0, 0.0)));
        assert_eq!(r.peak_power, Some((400.0, 0.0)));
    }

    #[test]
    fn extrema_include_measurements_skipped_by_downsampling() {
        let mut r = Recorder::new(100, 1_000);
        let mut m = meas::Meas::parse(&report(&real_meas())).unwrap();
        r.start(0);

        m.vbus = 5.0;
        m.ibus = 1.0;
        m.power = 10.0;
        assert!(r.push(0, &m).is_some());

        // This higher sample is integrated but intentionally omitted from points.
        m.vbus = 20.0;
        m.ibus = 9.0;
        m.power = 100.0;
        assert!(r.push(500, &m).is_none());
        m.vbus = 9.0;
        m.ibus = 2.0;
        m.power = 20.0;
        assert!(r.push(1_000, &m).is_some());

        assert_eq!(r.points.len(), 2);
        assert_eq!(r.max_voltage, Some((20.0, 0.5)));
        assert_eq!(r.max_current, Some((9.0, 0.5)));
        assert_eq!(r.peak_power, Some((100.0, 0.5)));
        // Every measurement contributes to energy even when it does not create a point.
        assert!((r.energy_wh() - 60.0 / 3600.0).abs() < 1e-6);
    }

    #[test]
    fn downsample_keeps_interval() {
        let mut s = Session::new(SessionConfig::default(), 1000, 100);
        let m = meas::Meas::parse(&report(&real_meas())).unwrap();
        s.rec.start(0);
        assert!(s.rec.push(0, &m).is_some(), "第一帧应落点");
        assert!(s.rec.push(50, &m).is_none(), "50ms < 100ms 应跳过");
        assert!(s.rec.push(120, &m).is_some(), "120ms 应落点");
    }

    #[test]
    fn trim_caps_points() {
        let mut r = Recorder::new(100, 0);
        let m = meas::Meas::parse(&report(&real_meas())).unwrap();
        r.start(0);
        for k in 0..150 {
            r.push(k * 1000, &m);
        }
        assert!(r.points.len() <= 100, "应被裁剪，实得 {}", r.points.len());
        assert!(r.trimmed);
    }

    #[test]
    fn recorder_preserves_auxiliary_measurement_channels() {
        let mut r = Recorder::new(100, 0);
        let mut m = meas::Meas::parse(&report(&real_meas())).unwrap();
        // 用互不相同的值，确保 D+/D−/CC1/CC2/电量没有串位或被默认清零。
        m.dp = 1.11;
        m.dm = 2.22;
        m.cc1 = 3.33;
        m.cc2 = 4.44;
        m.battery = 55.0;

        r.start(10_000);
        let point = r.push(10_040, &m).expect("开始记录后应落下首点");
        assert_eq!(point.dp, 1.11);
        assert_eq!(point.dm, 2.22);
        assert_eq!(point.cc1, 3.33);
        assert_eq!(point.cc2, 4.44);
        assert_eq!(point.phone_power, 55.0);
        // 本次只验证字段透传；时间与积分语义保持原实现。
        assert_eq!(point.t, 0.04);
    }

    /// 组一帧上行帧（同步头 0x55）
    fn up_frame(cmd: u8, data: &[u8]) -> Vec<u8> {
        let len = data.len() + 5;
        let mut raw = vec![0x55, len as u8, cmd];
        raw.extend_from_slice(data);
        let c = frame::crc16(&raw);
        raw.push((c >> 8) as u8);
        raw.push(c as u8);
        raw
    }

    #[test]
    fn detection_summary_formats_finish_through_crc_checked_session() {
        for nested in [false, true] {
            let mut session = Session::new(SessionConfig::default(), 1000, 0);
            session.det.begin(1, 0, false, false);
            session.on_report(&report(&up_frame(0x11, &[2, 12])), 10);
            assert!(session.det.running && !session.det.done);
            let mut summary = vec![0; 17];
            summary[0] = 1;
            summary[4] = 65;
            summary[11] = 3;
            let cmd = if nested { summary.insert(0, 0x0E); 0x11 } else { 0x0E };
            let valid = up_frame(cmd, &summary);
            let mut bad = valid.clone();
            *bad.last_mut().unwrap() ^= 1;
            session.on_report(&report(&bad), 20);
            assert!(session.det.running && !session.det.done, "bad CRC must not finish detection");
            session.on_report(&report(&valid), 30);
            assert!(!session.det.running && session.det.done);
            assert!(session.det.has("qc2") && session.det.has("dcp") && session.det.has("pd"));
            assert_eq!(session.det.pd_len.unwrap().fixlen, 3);
            assert!(session.det.stop().is_none(), "completed device task needs no stop command");
            session.on_report(&report(&up_frame(0x12, &[5, 0xB8, 0x0B])), 40);
            assert!(!session.det.running && session.det.done, "late details must not restart detection");
        }
    }

    #[test]
    fn valid_pdo17_response_becomes_table_event_and_bad_crc_is_ignored() {
        let body = [0x10, 0x00, 0x00, 5, 0xB8, 0x0B]; // FIX1: 5V/3A
        let mut session = Session::new(SessionConfig::default(), 1000, 0);
        let frame = up_frame(0x17, &body);
        match session.on_report(&report(&frame), 0) {
            Event::Pdo(table) => {
                assert_eq!(table.fixed_count, 1);
                assert_eq!(table.entries[0].summary, "5V · 3.00A");
            }
            other => panic!("expected PDO event, got {other:?}"),
        }
        let mut bad = up_frame(0x17, &body);
        let last = bad.len() - 1;
        bad[last] ^= 0x80;
        assert_eq!(session.on_report(&report(&bad), 1), Event::Other);
        assert_eq!(session.warnings.last().map(String::as_str), Some("PDO 0x17 回帧 CRC 失败，已忽略。"));
    }

    /// 5 个固定档的档位表数据段
    fn tier_body() -> Vec<u8> {
        let mut data = vec![0x50, 0x00, 0x00]; // fixlen=5
        for (v, i) in [(5u8, 3000u16), (9, 3000), (12, 3000), (15, 3000), (20, 2250)] {
            data.push(v);
            data.push((i & 0xFF) as u8);
            data.push((i >> 8) as u8);
        }
        data
    }

    #[test]
    fn session_ingests_tier_table_and_acks() {
        let mut s = Session::new(SessionConfig::default(), 1000, 0);
        s.begin(0);
        let _ = s.take_outbox();

        let f = up_frame(0x15, &tier_body());
        let ev = s.on_report(&report(&f), 100);

        assert!(matches!(ev, Event::Other), "档位表不应被当成测量帧");
        assert_eq!(s.dec.tiers.len(), 5, "应解出 5 个档位");
        assert!(s.dec.tiers_owned(), "刚解出的表归属当前轮");

        let out = s.take_outbox();
        assert_eq!(out.len(), 1, "收到档位表必须回一条 ACK");
        assert_eq!(out[0], frames::ack15(), "回执必须是 0x15/01");
    }

    #[test]
    fn session_ignores_crc_bad_tier_table() {
        let mut s = Session::new(SessionConfig::default(), 1000, 0);
        s.begin(0);
        let _ = s.take_outbox();

        let mut f = up_frame(0x15, &tier_body());
        let n = f.len();
        f[n - 1] ^= 0xFF; // 破坏 CRC

        let _ = s.on_report(&report(&f), 100);
        assert!(s.dec.tiers.is_empty(), "CRC 坏的档位表不能进界面");
        assert!(
            s.take_outbox().is_empty(),
            "CRC 坏时不能回执，否则会让设备误以为已收到"
        );
        assert!(s.stats.crc_bad >= 1);
    }

    #[test]
    fn tier_ownership_invalidated_on_switch() {
        let mut d = DecState::default();
        d.proto = 1;
        d.round = 1;
        // 头：fixlen=5, ppslen=0, spr=0 → 只用固定档
        let mut data = vec![0x50, 0x00, 0x00];
        for (v, i) in [(5u8, 3000u16), (9, 3000), (12, 3000), (15, 3000), (20, 2250)] {
            data.push(v);
            data.push((i & 0xFF) as u8);
            data.push((i >> 8) as u8);
        }
        assert!(d.ingest(&data).is_some());
        assert!(d.tiers_owned(), "刚写入应归属当前轮");
        assert_eq!(d.tiers.len(), 5);

        // 切协议 → 旧表立即作废
        d.switch_proto(3);
        assert!(!d.tiers_owned(), "切协议后旧表必须失效");
    }

    #[test]
    fn dec_flow_uses_builtin_for_qc() {
        let mut d = DecState::default();
        d.proto = 5; // QC2.0，不推 0x15
        let f = d.dec_frame(true);
        assert_eq!(f, frames::dec(true, 5));
        assert!(d.running);
        assert_eq!(d.tiers.len(), 4, "QC2.0 应立刻点亮 4 个内置档");
        assert!(d.tiers_owned(), "内置档位也应归属当前轮");
    }

    #[test]
    fn select_builds_little_endian_16_frame() {
        let mut d = DecState::default();
        d.proto = 3;
        d.round = 1;
        let mut data = vec![0x10, 0x00, 0x00]; // fixlen=1
        // Fix1: 15V / 3000mA
        data.push(15);
        data.push((3000 & 0xFF) as u8);
        data.push((3000 >> 8) as u8);
        assert!(d.ingest(&data).is_some());
        let f = d.select(0).expect("应能选档");
        // AA 0A 16 00 98 3A B8 0B CRC
        assert_eq!(f[0], 0xAA);
        assert_eq!(f[2], 0x16);
        assert_eq!(f[3], 0x00, "档位下标从 0 起");
        assert_eq!((f[4], f[5]), (0x98, 0x3A), "15000mV 小端");
        assert_eq!((f[6], f[7]), (0xB8, 0x0B), "3000mA 小端");
    }

    #[test]
    fn tier_wait_warning_after_3s() {
        let mut d = DecState::default();
        d.proto = 3;
        d.set_running(true);
        assert!(d.tier_wait_warning(1000).is_none(), "未满 3 秒不告警");
        let w = d.tier_wait_warning(3001).expect("3 秒后应告警");
        assert!(w.contains("未上传"), "文案不对：{}", w);

        // 收到属于本轮的表之后不再告警
        let mut data = vec![0x10, 0x00, 0x00, 15, 0xB8, 0x0B];
        data.truncate(6);
        d.ingest(&data);
        assert!(d.tier_wait_warning(9000).is_none(), "表已到手不应再告警");
    }

    #[test]
    fn ack_and_select_adj_guard_index() {
        let d = DecState::default();
        assert!(d.select(0).is_none(), "空表选档应返回 None");
        assert_eq!(d.ack_frame(), frames::ack15());
    }

    #[test]
    fn stats_drop_detection() {
        let mut st = Stats::new();
        for s in [1u8, 2, 3, 4, 5] {
            st.on_seq(s, 100);
        }
        assert_eq!(st.dropped, 0, "连续序号不应算丢帧");
        // 跳 5 → 8：中间丢了 6,7 两帧
        st.on_seq(8, 124);
        assert_eq!(st.dropped, 2);
        assert_eq!(st.seq_jumps, 1);
        assert_eq!(st.last_seq_gap, Some(SeqGap {
            at_ms: 124, previous: 5, current: 8, step: 3, missing: 2,
        }));
    }
}
