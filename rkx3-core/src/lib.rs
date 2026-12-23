//! # rkx3-core
//!
//! RYKEN RK-X3 / X3 SE / X3 Pro USB 功率表的协议核心。
//!
//! 设计原则：
//!
//! 1. **不依赖任何第三方 crate**，也不依赖 GUI 框架 —— 可在 CI 里跑纯命令行测试，
//!    换 UI 框架（Qt / Slint / Win32）时这一层不动。
//! 2. **不信任固件的分类字段**（尤其 0x15 档位头），一律用字节结构反解。
//! 3. **CRC 全部校验**，包括 0x20 测量帧（旧实现漏了）。
//!
//! 协议事实全部来自真机实测，见 `docs/01-帧格式实测.md`。
//!
//! ```
//! use rkx3_core::{frame, info, meas};
//!
//! // 组一条心跳帧
//! assert_eq!(frame::build(0x06, &[0x01]), vec![0xAA,0x06,0x06,0x01,0xA6,0x97]);
//! ```

#![forbid(unsafe_code)]
#![deny(rust_2018_idioms)]

pub mod fmt;
pub mod frame;
pub mod emarker;
pub mod info;
pub mod json;
pub mod meas;
pub mod misc;
pub mod pd;
pub mod pdmsg;
pub mod pdo_table;
pub mod protocol_record;
pub mod record;
pub mod tier;
pub mod ufcs;

/// 设备标识
pub mod ids {
    pub const VID: u16 = 0x2E3C;
    /// 正常模式
    pub const PID: u16 = 0xAF03;
    /// IAP 固件更新模式（枚举成 U 盘卷标 `RKX3iap`）
    pub const PID_IAP: u16 = 0xAF01;
}

/// 下行命令字
pub mod cmd {
    pub const INFO: u8 = 0x00;
    pub const GATE: u8 = 0x03;
    /// IAP 进入命令（官方固件更新第一步，抓包实测）
    pub const IAP: u8 = 0x04;
    /// 启动/续期测量流（IAP 序列第三段也用这个）
    pub const IAP2: u8 = 0x05;
    pub const KEEP: u8 = 0x06;
    pub const OFFLIST: u8 = 0x09;
    pub const OFFGET: u8 = 0x0A;
    pub const OFFACK: u8 = 0x0B;
    pub const EM: u8 = 0x0F;
    pub const DET: u8 = 0x10;
    pub const DETQ: u8 = 0x12;
    pub const DEC: u8 = 0x14;
    pub const ACK15: u8 = 0x15;
    pub const DECSET: u8 = 0x16;
    pub const PDO: u8 = 0x17;
    pub const START: u8 = 0xFF;
}

/// 常用下行帧（全部经真机 / 抓包双重验证）
pub mod frames {
    use crate::cmd;
    use crate::frame::{build, start_frame};

    pub fn info() -> Vec<u8> {
        build(cmd::INFO, &[0x1A, 0x0A, 0x09, 0x0B, 0x0F])
    }
    pub fn keep() -> Vec<u8> {
        build(cmd::KEEP, &[0x01])
    }
    /// 关闸（清掉上次残留的开闸状态）
    pub fn gate_off() -> Vec<u8> {
        build(cmd::GATE, &[0x00, 0x00])
    }
    /// 按当前监听协议关闸；`proto` 0=PD 1=UFCS 2=SVOOC 3=SCP。
    pub fn gate_off_for(proto: u8) -> Vec<u8> {
        build(cmd::GATE, &[0x00, proto & 0xFF])
    }
    /// 开闸；`proto` 0=PD 1=UFCS 2=SVOOC 3=SCP
    pub fn gate_on(proto: u8) -> Vec<u8> {
        build(cmd::GATE, &[0x01, proto & 0xFF])
    }
    pub fn start(b1: u8, b2: u8) -> Vec<u8> {
        start_frame(b1, b2)
    }
    /// 进 IAP：`AA 06 04 01 86 60`
    pub fn iap() -> Vec<u8> {
        build(cmd::IAP, &[0x01])
    }
    /// IAP 第二段：`AA 06 05 01 04 B9`
    pub fn iap2() -> Vec<u8> {
        build(cmd::IAP2, &[0x01])
    }
    /// 诱骗进/出：`on=true` 进、`false` 出。`proto` 1–13
    pub fn dec(on: bool, proto: u8) -> Vec<u8> {
        build(cmd::DEC, &[if on { 0x01 } else { 0x00 }, proto & 0xFF])
    }
    /// 选档：档位下标(0 起) + 电压 mV + 电流 mA，**两路数值低字节在前**
    pub fn dec_set(idx: u8, mv: u16, ma: u16) -> Vec<u8> {
        build(
            cmd::DECSET,
            &[idx, (mv & 0xFF) as u8, (mv >> 8) as u8, (ma & 0xFF) as u8, (ma >> 8) as u8],
        )
    }
    /// 请求协议检测页的 PD 电压/电流档位详情（`AA .. 12 01 ..`）。
    pub fn det_query() -> Vec<u8> { build(cmd::DETQ, &[0x01]) }
    /// 停止检测：`AA 06 0F 00`（与 eMarker 查询 `0F 01` 区分）
    pub fn em_stop() -> Vec<u8> {
        build(cmd::EM, &[0x00])
    }
    /// eMarker 查询：`AA 06 0F 01`
    pub fn em_query() -> Vec<u8> {
        build(cmd::EM, &[0x01])
    }
    /// 开始检测：PD模式 / eMarker 设备序号（0=无） / 充电宝 / 自动PE
    pub fn det(mode: u8, emarker_index: u8, power_bank: bool, auto_pe: bool) -> Vec<u8> {
        build(
            cmd::DET,
            &[mode & 0xFF, emarker_index, power_bank as u8, auto_pe as u8],
        )
    }
    /// 收到 0x15 档位表必须回执，否则设备会一直重推
    pub fn ack15() -> Vec<u8> {
        build(cmd::ACK15, &[0x01])
    }
    pub fn pdo_query() -> Vec<u8> {
        build(cmd::PDO, &[0x01])
    }
}

/// 诱骗协议号（1–13）
pub const DEC_NAMES: [&str; 14] = [
    "", "PD2.0-3.0", "PD3.1", "PD3.2", "私有PPS", "QC2.0", "QC3.0", "QC3+",
    "UFCS", "VFCP", "SCP", "FCP", "AFC", "SVOOC",
];

/// 上行帧分派：把一帧交给对应解析器
pub fn dispatch(buf: &[u8]) -> Option<Event> {
    let f = frame::split(buf)?;
    let ev = match (f.sync, f.cmd) {
        (frame::SYNC_UP, 0x20) => Event::Meas(meas::Meas::parse(buf)?),
        (frame::SYNC_UP, 0x00) => Event::Info(info::Info::parse(buf)?),
        (frame::SYNC_UP, c) => Event::Other(c),
        (_, c) => Event::Down(c),
    };
    Some(ev)
}

/// 单帧解析结果
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Meas(meas::Meas),
    Info(info::Info),
    /// 未实现的上行指令（保留原始命令字）
    Other(u8),
    /// 下行回显
    Down(u8),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_frames_match_capture() {
        assert_eq!(frames::info(), vec![0xAA, 0x0A, 0x00, 0x1A, 0x0A, 0x09, 0x0B, 0x0F, 0x5A, 0x45]);
        assert_eq!(frames::keep(), vec![0xAA, 0x06, 0x06, 0x01, 0xA6, 0x97]);
        assert_eq!(frames::gate_off(), vec![0xAA, 0x07, 0x03, 0x00, 0x00, 0xE7, 0xB0]);
        assert_eq!(frames::gate_on(0), vec![0xAA, 0x07, 0x03, 0x01, 0x00, 0x65, 0x49]);
        assert_eq!(frames::iap(), vec![0xAA, 0x06, 0x04, 0x01, 0x86, 0x60]);
        assert_eq!(frames::iap2(), vec![0xAA, 0x06, 0x05, 0x01, 0x04, 0xB9]);
        assert_eq!(frames::ack15(), vec![0xAA, 0x06, 0x15, 0x01, 0x27, 0xF8]);
        let dynamic_det = frames::det(3, 4, true, false);
        let split = frame::split(&dynamic_det).expect("det frame");
        assert_eq!(split.data, &[3, 4, 1, 0], "dynamic eMarker index must reach the 0x10 payload unchanged");
    }

    #[test]
    fn dec_set_is_little_endian() {
        // 档 7 / 15000mV / 1800mA → AA 0A 16 07 98 3A 08 07 BE BB
        assert_eq!(
            frames::dec_set(7, 15000, 1800),
            vec![0xAA, 0x0A, 0x16, 0x07, 0x98, 0x3A, 0x08, 0x07, 0xBE, 0xBB]
        );
    }

    #[test]
    fn dec_off_is_unconditional_panic() {
        assert_eq!(frames::dec(false, 0), vec![0xAA, 0x07, 0x14, 0x00, 0x00, 0xAE, 0xA8]);
    }

    #[test]
    fn dispatch_routes_by_cmd() {
        let mut b = [0u8; 64];
        b[0] = 0x55;
        b[1] = 0x22;
        b[2] = 0x20;
        assert!(matches!(dispatch(&b), Some(Event::Meas(_))), "0x20 应进测量解析");

        let mut c = [0u8; 64];
        c[0] = 0x55;
        c[1] = 0x1A;
        c[2] = 0x00;
        assert!(matches!(dispatch(&c), Some(Event::Info(_))), "0x00 应进信息解析");

        // 非帧数据
        assert!(dispatch(&[0x00; 4]).is_none());
    }
}
