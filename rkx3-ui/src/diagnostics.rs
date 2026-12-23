//! Bounded information-page logs and process-local advanced access.
use std::collections::VecDeque;

const MAX_LINE_BYTES: usize = 2048;

#[derive(Default)]
pub struct Diagnostics {
    unlocked_sn: String,
    debug_unlocked: bool,
    operations: VecDeque<String>,
    runtime: VecDeque<String>,
    pub version: u64,
}

fn normalize(sn: &str) -> String {
    sn.chars().filter(|c| !c.is_whitespace() && *c != '-').flat_map(char::to_uppercase).collect()
}

impl Diagnostics {
    pub fn unlocked(&self, sn: Option<&str>) -> bool {
        !self.unlocked_sn.is_empty() && sn.is_some_and(|s| normalize(s) == self.unlocked_sn)
    }

    pub fn lock(&mut self) { self.unlocked_sn.clear(); self.debug_unlocked = false; }

    pub fn debug_unlocked(&self) -> bool { self.debug_unlocked }

    pub fn unlock_debug(&mut self) {
        self.unlocked_sn.clear();
        self.debug_unlocked = true;
        self.run("高级设置已解锁");
    }

    pub fn unlock(&mut self, input: &str, sn: Option<&str>) -> bool {
        let expected = sn.map(normalize).unwrap_or_default();
        let accepted = !expected.is_empty() && normalize(input) == expected;
        if accepted { self.unlocked_sn = expected; }
        self.run(if accepted { "高级设置已解锁（SN 验证通过）" } else { "高级设置解锁失败" });
        accepted
    }

    pub fn operation(&mut self, message: &str) { self.push(false, message); }
    pub fn run(&mut self, message: &str) { self.push(true, message); }

    fn push(&mut self, runtime: bool, message: &str) {
        let mut clean = String::new();
        for ch in message.chars() {
            if clean.len() + ch.len_utf8() > MAX_LINE_BYTES { break; }
            clean.push(if ch.is_control() { ' ' } else { ch });
        }
        let line = format!("{} {}", chrono::Local::now().format("%H:%M:%S"), clean);
        let (queue, limit) = if runtime { (&mut self.runtime, 400) } else { (&mut self.operations, 200) };
        if queue.len() == limit { queue.pop_front(); }
        queue.push_back(line);
        self.version = self.version.wrapping_add(1);
    }

    pub fn text(&self, runtime: bool) -> String {
        if runtime { self.runtime.iter().cloned().collect::<Vec<_>>().join("\n") }
        else { self.operations.iter().rev().cloned().collect::<Vec<_>>().join("\n") }
    }

    pub fn clear(&mut self, runtime: bool) {
        if runtime { self.runtime.clear(); } else { self.operations.clear(); }
        self.version = self.version.wrapping_add(1);
    }

    pub fn copy_text(&self, runtime: bool) -> String {
        format!("RYKEN-X3 {}\n{}\n版本 {}\n\n{}",
            if runtime { "运行日志" } else { "操作记录" },
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S %:z"), crate::APP_VERSION_DISPLAY, self.text(runtime))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_starts_locked_needs_real_nonempty_sn_and_is_bound_to_it() {
        let mut logs = Diagnostics::default();
        assert!(!logs.unlocked(Some("Ab12")));
        assert!(!logs.unlock("", None));
        assert!(!logs.unlock("--", Some("--")));
        assert!(!logs.unlock("wrong", Some("Ab12")));
        assert!(logs.unlock(" aB-1 2\t", Some("Ab12")));
        assert!(logs.unlocked(Some("ab12")));
        assert!(!logs.unlocked(Some("other")));
        assert!(!logs.unlocked(None));
        assert!(!logs.text(true).contains("Ab12"));
        logs.lock();
        assert!(!logs.unlocked(Some("Ab12")));
        assert!(!Diagnostics::default().unlocked(Some("Ab12")));
    }

    #[test]
    fn debug_unlock_bypasses_sn_and_clears_when_locked() {
        let mut logs = Diagnostics::default();
        assert!(!logs.debug_unlocked());
        logs.unlock_debug();
        assert!(logs.debug_unlocked());
        logs.lock();
        assert!(!logs.debug_unlocked());
    }

    #[test]
    fn queues_have_independent_bounds_order_and_clear() {
        let mut logs = Diagnostics::default();
        for n in 0..450 { logs.operation(&format!("op={n}")); logs.run(&format!("rx={n}")); }
        assert_eq!(logs.operations.len(), 200);
        assert_eq!(logs.runtime.len(), 400);
        assert!(logs.text(false).lines().next().unwrap().ends_with("op=449"));
        assert!(logs.text(false).lines().last().unwrap().ends_with("op=250"));
        assert!(logs.text(true).lines().next().unwrap().ends_with("rx=50"));
        assert!(logs.text(true).lines().last().unwrap().ends_with("rx=449"));
        let revision = logs.version;
        logs.clear(false);
        assert!(logs.text(false).is_empty());
        assert_eq!(logs.runtime.len(), 400);
        assert_ne!(logs.version, revision);
        assert!(logs.copy_text(true).starts_with("RYKEN-X3 运行日志\n"));
    }

    #[test]
    fn entries_bound_utf8_size_and_cannot_inject_extra_lines() {
        let mut logs = Diagnostics::default();
        logs.run(&format!("a\r\nb\t{}", "中".repeat(5000)));
        let text = logs.text(true);
        assert_eq!(text.lines().count(), 1);
        assert!(text.len() <= MAX_LINE_BYTES + 9);
        assert!(text.is_char_boundary(text.len()));
    }
}
