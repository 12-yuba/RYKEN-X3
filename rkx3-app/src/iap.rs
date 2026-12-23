//! IAP 固件更新事务（含掉电恢复）
//!
//! 固件更新走**文件系统**，不是 HID 流：
//!
//! ```text
//! ① HID：AA 06 04 01 86 60（进 IAP）→ AA 07 03 00 00 E7 B0（关闸）→ AA 06 05 01 04 B9
//! ② 设备重启，枚举成 U 盘（卷标 RKX3iap）
//! ③ 把固件**原子写**到 U 盘根目录 RKX3.bin：先写 .tmp 再 rename
//! ④ 设备自烧 0x08008000 后重启回 AF03，上位机重连
//! ```
//!
//! ## 为什么必须原子写
//!
//! `copyFileSync` 直接覆盖时若掉电，U 盘上留下**半截 bin**，
//! 设备重启后自动烧录半截固件 = 变砖。FAT 上 `rename` 是原子操作：
//! 设备要么看到完整旧文件、要么看到完整新文件。
//!
//! ## 掉电恢复
//!
//! 事务状态落盘（`iap-state.json`），跨软件重启、跨掉电不丢。
//! 页面重连后据此判断是「续烧」还是「已完成」。

use std::fmt::Write as _;

use rkx3_core::json;

/// U 盘根目录下的固件文件名
pub const FW_NAME: &str = "RKX3.bin";
/// 写入中的临时名
pub const FW_TMP: &str = "RKX3.bin.tmp";
/// 设备进 IAP 后的卷标
pub const IAP_LABEL: &str = "RKX3iap";
/// 固件大小上限（防止把错文件推上去）
pub const FW_MAX_BYTES: u64 = 1024 * 1024;

/// 事务阶段
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// 没有进行中的事务
    Idle,
    /// 固件已原子写入 U 盘，等设备自烧
    Pushed,
    /// 设备已回到正常模式（PID AF03），视为完成
    Done,
    /// 用户主动放弃
    Aborted,
}

impl Phase {
    pub fn as_str(&self) -> &'static str {
        match self {
            Phase::Idle => "idle",
            Phase::Pushed => "pushed",
            Phase::Done => "done",
            Phase::Aborted => "aborted",
        }
    }
    pub fn parse(s: &str) -> Phase {
        match s {
            "pushed" => Phase::Pushed,
            "done" => Phase::Done,
            "aborted" => Phase::Aborted,
            _ => Phase::Idle,
        }
    }
    pub fn is_active(&self) -> bool {
        matches!(self, Phase::Pushed)
    }
}

/// 事务状态（会落盘）
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IapState {
    pub phase: Phase,
    /// 源固件路径
    pub firmware: String,
    pub size: u64,
    /// 文件名（展示用）
    pub name: String,
    /// 时间戳（ms）
    pub ts: u64,
}

impl Default for Phase {
    fn default() -> Self {
        Phase::Idle
    }
}

impl IapState {
    pub fn idle() -> IapState {
        IapState::default()
    }

    pub fn pushed(firmware: &str, size: u64, name: &str, ts: u64) -> IapState {
        IapState {
            phase: Phase::Pushed,
            firmware: firmware.to_string(),
            size,
            name: name.to_string(),
            ts,
        }
    }

    /// 序列化成落盘用的 JSON（手写，保持零依赖、字段顺序稳定）
    pub fn to_json(&self) -> String {
        let mut s = String::with_capacity(160);
        let _ = write!(
            s,
            "{{\"phase\":\"{}\",\"firmware\":{},\"size\":{},\"name\":{},\"ts\":{}}}",
            self.phase.as_str(),
            json::escape(&self.firmware),
            self.size,
            json::escape(&self.name),
            self.ts
        );
        s
    }

    /// 从落盘 JSON 恢复；损坏时返回 None（调用方按 Idle 处理）
    pub fn from_json(text: &str) -> Option<IapState> {
        let v = json::parse(text).ok()?;
        let phase = Phase::parse(v.string("phase").unwrap_or_default().as_str());
        Some(IapState {
            phase,
            firmware: v.string("firmware").unwrap_or_default(),
            size: v.num("size").unwrap_or(0.0) as u64,
            name: v.string("name").unwrap_or_default(),
            ts: v.num("ts").unwrap_or(0.0) as u64,
        })
    }

    /// 固件大小是否可接受
    pub fn size_ok(size: u64) -> bool {
        size > 0 && size <= FW_MAX_BYTES
    }
}

/// 重连设备时该做什么
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnConnect {
    /// 无进行中事务
    Nothing,
    /// 设备还在 IAP 模式、事务未完成 → 提示续烧
    Resume,
    /// 设备已回正常模式 → 事务完成，清状态
    Complete,
    /// 事务指向的固件文件不见了 → 清状态并告警
    Stale(String),
}

/// 重连时的恢复决策（纯逻辑，便于测试掉电场景）
///
/// - `device_pid`：0xAF01 = IAP，0xAF03 = 正常
/// - `fw_exists`：事务里记录的固件文件是否还在
pub fn on_connect(state: &IapState, device_pid: u16, fw_exists: bool) -> OnConnect {
    if !state.phase.is_active() {
        return OnConnect::Nothing;
    }
    if device_pid != 0xAF01 {
        // 已经从 IAP 模式出来了 → 这轮烧录走完了
        return OnConnect::Complete;
    }
    if !fw_exists {
        return OnConnect::Stale(format!(
            "事务记录的固件已不存在：{}",
            state.firmware
        ));
    }
    OnConnect::Resume
}

/// 推送前的校验
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushCheck {
    Ok,
    TooLarge(u64),
    Empty,
}

pub fn check_push_size(size: u64) -> PushCheck {
    if size == 0 {
        PushCheck::Empty
    } else if size > FW_MAX_BYTES {
        PushCheck::TooLarge(size)
    } else {
        PushCheck::Ok
    }
}

/// 推送后的读回校验：U 盘上的字节数必须与源一致
pub fn verify_readback(src: u64, dst: u64) -> Result<(), String> {
    if src == dst {
        Ok(())
    } else {
        Err(format!("写回校验失败：源 {}B / 目标 {}B", src, dst))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_roundtrip() {
        let s = IapState::pushed("C:\\fw\\RKX3_v202.bin", 550_072, "RKX3_v202.bin", 1_763_000_000_000);
        let j = s.to_json();
        assert!(j.contains("\"phase\":\"pushed\""));
        let back = IapState::from_json(&j).expect("应能解回");
        assert_eq!(back, s);
    }

    #[test]
    fn json_tolerates_garbage() {
        assert!(IapState::from_json("not json").is_none());
        assert!(IapState::from_json("{}").is_some(), "空对象应容忍");
        let z = IapState::from_json("{}").unwrap();
        assert_eq!(z.phase, Phase::Idle);
    }

    #[test]
    fn size_guard() {
        assert!(!IapState::size_ok(0));
        assert!(IapState::size_ok(550_072));
        assert!(!IapState::size_ok(FW_MAX_BYTES + 1));
        assert_eq!(check_push_size(0), PushCheck::Empty);
        assert_eq!(check_push_size(FW_MAX_BYTES + 1), PushCheck::TooLarge(FW_MAX_BYTES + 1));
        assert_eq!(check_push_size(588_480), PushCheck::Ok);
    }

    #[test]
    fn readback_mismatch_is_error() {
        assert!(verify_readback(100, 100).is_ok());
        let e = verify_readback(550_072, 12_345).unwrap_err();
        assert!(e.contains("写回校验失败"), "{}", e);
    }

    #[test]
    fn power_loss_recovery_resumes_or_completes() {
        let st = IapState::pushed("C:\\fw\\a.bin", 588_480, "a.bin", 1);

        // 设备还在 IAP、文件在 → 续烧
        assert_eq!(on_connect(&st, 0xAF01, true), OnConnect::Resume);

        // 设备已回正常模式 → 完成
        assert_eq!(on_connect(&st, 0xAF03, true), OnConnect::Complete);

        // 还在 IAP 但文件没了 → 告警并清状态
        match on_connect(&st, 0xAF01, false) {
            OnConnect::Stale(m) => assert!(m.contains("已不存在"), "{}", m),
            other => panic!("应为 Stale，实得 {:?}", other),
        }

        // 没有进行中事务
        assert_eq!(on_connect(&IapState::idle(), 0xAF03, true), OnConnect::Nothing);
    }

    #[test]
    fn phase_strings_roundtrip() {
        for p in [Phase::Idle, Phase::Pushed, Phase::Done, Phase::Aborted] {
            assert_eq!(Phase::parse(p.as_str()), p);
        }
        assert!(Phase::Pushed.is_active());
        assert!(!Phase::Done.is_active());
    }
}
