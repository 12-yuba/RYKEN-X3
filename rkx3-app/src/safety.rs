//! 两层安全门（原样移植 `index.html` 的判定逻辑）
//!
//! - **第一层**：开局确认使用条款，输入「SN + HHmm」
//! - **第二层**：点危险功能（诱骗/检测）前，**逐字抄写**安全告知 + 末尾接「SN + HHmm」
//!
//! 校验策略（与 JS 一致，宽松但有效）：
//! 把输入与原文都归一化（只留汉字/字母/数字、转小写），
//! 再判断「开头是原文」+「剩下的尾巴正好等于 SN + HHmm」。
//! 这样标点/空格差异能过，但"没抄"和"SN/时间不对"一定过不了。
//!
//! 诚实交代局限：这是**防误用/防无脑点**的护栏，不是加密。
//! 用户改 `prefs.json` 就能绕过，看代码也能算出规则。目标人群是"不看说明就上手的新手"。

/// 第二层要抄写的原文
pub const GATE_NOTICE: &str = "诱骗与协议测试等行为，会触发充电器升压动作，我保证在使用中，不进行风险操作。如产生损坏，财产损失一切风险由我个人承担";

/// 允许的时间容差（分钟）：用户看时间→输入→点确定 可能跨分钟
pub const GATE_TOLERANCE_MIN: i32 = 2;

/// 归一化：只留汉字 / 字母 / 数字，转小写
pub fn norm_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || ('\u{4e00}'..='\u{9fa5}').contains(&ch) {
            out.push(ch);
        }
    }
    out
}

/// SN 归一化：保留字母与数字并转小写（SN 可能含英文字符）
pub fn norm_sn(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        .collect()
}

/// 生成 `HHmm` 候选（含 ±容差），用于比对
pub fn time_candidates(hour: u32, minute: u32, tolerance_min: i32) -> Vec<String> {
    let base = (hour as i32) * 60 + minute as i32;
    let mut out = Vec::new();
    for off in -tolerance_min..=tolerance_min {
        let mut m = (base + off).rem_euclid(24 * 60);
        // 只保留 HHmm
        let h = m / 60;
        m %= 60;
        out.push(format!("{:02}{:02}", h, m));
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateResult {
    pub ok: bool,
    pub msg: String,
}

impl GateResult {
    fn ok() -> GateResult {
        GateResult { ok: true, msg: String::new() }
    }
    fn err(m: impl Into<String>) -> GateResult {
        GateResult { ok: false, msg: m.into() }
    }
}

/// 第一层：首次确认也要求完整安全告知 + 「SN + HHmm」
pub fn verify_gate1(input: &str, sn: &str, hhmm: &[String]) -> GateResult {
    verify_gate2(input, sn, hhmm)
}

/// 第二层：抄写安全告知全文 + 末尾「SN + HHmm」
pub fn verify_gate2(input: &str, sn: &str, hhmm: &[String]) -> GateResult {
    let sn_n = norm_sn(sn);
    if sn_n.is_empty() {
        return GateResult::err("请先连接产品（需要读取 SN 才能验证）");
    }
    if input.trim().is_empty() {
        return GateResult::err("请抄写安全告知，并在末尾接上 SN 与时间");
    }
    let notice = norm_text(GATE_NOTICE);
    let got = norm_text(input);
    if got.is_empty() {
        return GateResult::err("请抄写安全告知全文");
    }
    if !got.starts_with(&notice) {
        if got.len() < notice.len() {
            return GateResult::err("安全告知还没抄完（需完整抄一遍）");
        }
        return GateResult::err("抄写内容与安全告知不一致，请照上面原文逐字抄写");
    }
    let tail = &got[notice.len()..];
    if tail.is_empty() {
        return GateResult::err("末尾请接上「SN + 当前时间」");
    }
    if hhmm.iter().any(|t| tail == format!("{}{}", sn_n, t)) {
        return GateResult::ok();
    }
    if tail.len() <= sn_n.len() {
        return GateResult::err("末尾缺少时间。格式：SN + HHmm");
    }
    if !tail.starts_with(&sn_n) {
        return GateResult::err(format!("末尾的 SN 不对（应为 {}），后面接当前时间 HHmm", sn));
    }
    GateResult::err("末尾的时间不对。格式 SN + HHmm")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand() -> Vec<String> {
        time_candidates(17, 21, 1) // 1721 ±1
    }

    #[test]
    fn norm_keeps_only_letters_digits_han() {
        assert_eq!(norm_text("安全告知，ABC-123！"), "安全告知abc123");
        assert_eq!(norm_sn("RK-2A 01"), "rk2a01");
    }

    #[test]
    fn time_candidates_span_tolerance() {
        let c = time_candidates(0, 1, 2);
        assert!(c.contains(&"0001".to_string()));
        assert!(c.contains(&"2359".to_string()), "应回绕到前一天：{:?}", c);
        assert_eq!(c.len(), 5);
    }

    #[test]
    fn gate1_accepts_full_copy_plus_sn_time() {
        assert!(verify_gate1(&format!("{} RK2A 1721", GATE_NOTICE), "RK2A", &cand()).ok);
        assert!(verify_gate1(&format!("{} RK2A1722", GATE_NOTICE), "RK2A", &cand()).ok, "容差内应通过");
    }

    #[test]
    fn gate1_rejects_wrong_sn_or_time() {
        let r = verify_gate1(&format!("{} RK2A1729", GATE_NOTICE), "RK2A", &cand());
        assert!(!r.ok);
        assert!(r.msg.contains("时间不对"), "{}", r.msg);

        let r = verify_gate1(&format!("{} ZZZZ1721", GATE_NOTICE), "RK2A", &cand());
        assert!(!r.ok);
        assert!(r.msg.contains("SN 不对"), "{}", r.msg);

        let r = verify_gate1(&format!("{} RK2A", GATE_NOTICE), "RK2A", &cand());
        assert!(!r.ok);
        assert!(r.msg.contains("缺少时间"), "{}", r.msg);
    }

    #[test]
    fn gate1_requires_device_sn() {
        assert!(!verify_gate1(&format!("{} ABC1721", GATE_NOTICE), "", &cand()).ok);
    }

    #[test]
    fn gate2_accepts_full_copy_with_tolerance() {
        // 抄写时允许标点/空格差异
        let input = format!("诱骗与协议测试等行为，会触发充电器升压动作，我保证在使用中，不进行风险操作。如产生损坏，财产损失一切风险由我个人承担 RK2A 1721");
        assert!(verify_gate2(&input, "RK2A", &cand()).ok);
    }

    #[test]
    fn gate2_rejects_incomplete_copy() {
        let r = verify_gate2("诱骗与协议测试等行为，会触发充电器升压动作", "RK2A", &cand());
        assert!(!r.ok);
        assert!(r.msg.contains("还没抄完"), "{}", r.msg);

        // 长度够但内容不对 → 应报「不一致」（长度不够报的是「还没抄完」）
        let wrong = "错的".repeat(60) + "RK2A1721";
        let r = verify_gate2(&wrong, "RK2A", &cand());
        assert!(!r.ok);
        assert!(r.msg.contains("不一致"), "{}", r.msg);
    }

    #[test]
    fn gate2_rejects_missing_or_wrong_tail() {
        let full = GATE_NOTICE;
        let r = verify_gate2(full, "RK2A", &cand());
        assert!(!r.ok);
        assert!(r.msg.contains("末尾请接上"), "{}", r.msg);

        let r = verify_gate2(&format!("{} RK2A", full), "RK2A", &cand());
        assert!(!r.ok);
        assert!(r.msg.contains("缺少时间"), "{}", r.msg);

        let r = verify_gate2(&format!("{} ZZZZ1721", full), "RK2A", &cand());
        assert!(!r.ok);
        assert!(r.msg.contains("SN 不对"), "{}", r.msg);

        let r = verify_gate2(&format!("{} RK2A1729", full), "RK2A", &cand());
        assert!(!r.ok);
        assert!(r.msg.contains("时间不对"), "{}", r.msg);
    }
}
