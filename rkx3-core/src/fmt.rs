//! 与 JS 语义一致的数值格式化
//!
//! Rust 的 `{:.2}` 用**四舍六入五成双**（banker's rounding），
//! JS 的 `toFixed` 用「取使 |n/10^f − x| 最小的 n，等距时取**较大**的 n」。
//!
//! ```text
//! 194.25 → JS "194.3"   Rust "{:.1}" → "194.2"
//! 16.325 → JS "16.32"   （二进制里其实是 16.324999999999999289…，不是等距）
//! -1.25  → JS "-1.3"    （Node 实测；对**绝对值**等距取大，与正负号无关）
//! -0.5   → JS "-1"
//! ```
//!
//! 实现要点：**不能先乘 10^f 再四舍五入** —— 那一乘就引入新的误差
//! （`16.3249999999999993 × 100` 会进位到 1632.5000000000002，判定就反了）。
//! 正确做法是取 f64 的**精确十进制展开**，在十进制字符串上做进位。
//!
//! 这个差异会被 fixture 集成测试逐条抓出来，所以统一走 [`fixed`]。

/// 模拟 `Number.prototype.toFixed(n)`
pub fn fixed(x: f64, n: usize) -> String {
    if !x.is_finite() {
        return "NaN".to_string();
    }
    // 40 位小数足以判定任何 f64 的第 n+1 位（f64 最多约 17 位有效数字）
    let s = format!("{:.*}", 40, x.abs());
    let (int_part, frac_part) = s.split_once('.').unwrap_or((s.as_str(), ""));
    let mut digits: Vec<u8> = int_part
        .bytes()
        .chain(frac_part.bytes())
        .map(|b| b - b'0')
        .collect();

    let cut = int_part.len() + n;
    while digits.len() <= cut {
        digits.push(0);
    }

    // JS 的 toFixed 对**绝对值**做「等距取大」（等价于四舍五入远离零），
    // 与正负号无关。Node 实测：(-1.25).toFixed(1) === "-1.3"、(-0.5).toFixed(0) === "-1"。
    let probe = digits[cut];
    let round_up = probe >= 5;

    let mut out: Vec<u8> = digits[..cut].to_vec();
    if round_up {
        let mut i = out.len();
        loop {
            if i == 0 {
                out.insert(0, 1);
                break;
            }
            i -= 1;
            if out[i] == 9 {
                out[i] = 0;
            } else {
                out[i] += 1;
                break;
            }
        }
    }

    let int_len = out.len() - n;
    let mut body = String::with_capacity(out.len() + 2);
    for d in &out[..int_len] {
        body.push(char::from(b'0' + d));
    }
    if n > 0 {
        body.push('.');
        for d in &out[int_len..] {
            body.push(char::from(b'0' + d));
        }
    }

    // 舍入后为 0 时不要输出 "-0"
    let all_zero = out.iter().all(|&d| d == 0);
    if x < 0.0 && !all_zero {
        format!("-{}", body)
    } else {
        body
    }
}

/// 模拟 JS 的数字转字符串：整数不带小数点，其余取最短往返表示
pub fn num(x: f64) -> String {
    if x == x.trunc() && x.abs() < 1e15 {
        format!("{}", x as i64)
    } else {
        format!("{}", x)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ties_go_up_like_js() {
        assert_eq!(fixed(194.25, 1), "194.3"); // Rust {:.1} 会给 194.2
        assert_eq!(fixed(-1.25, 1), "-1.3"); // Node 实测：-1.3（不是 -1.2）
        assert_eq!(fixed(0.5, 0), "1");
        assert_eq!(fixed(-0.5, 0), "-1"); // Node 实测：-1
        assert_eq!(fixed(2.5, 0), "3");
        assert_eq!(fixed(-194.25, 1), "-194.3");
        assert_eq!(fixed(-9.995, 1), "-10.0");
        assert_eq!(fixed(-0.05, 1), "-0.1");
    }

    #[test]
    fn binary_float_not_tie() {
        // 16.325 的二进制实际是 16.324999999999999289…，不是等距，应向下
        assert_eq!(fixed(16.325, 2), "16.32");
        assert_eq!(fixed(5.0, 2), "5.00");
        assert_eq!(fixed(80.625, 2), "80.63");
        assert_eq!(fixed(9.995, 2), "9.99"); // 9.995 二进制略小于 9.995
    }

    #[test]
    fn carries_across_integer() {
        assert_eq!(fixed(0.999, 2), "1.00");
        assert_eq!(fixed(99.999, 2), "100.00");
        assert_eq!(fixed(9.99, 1), "10.0");
    }

    #[test]
    fn num_strips_trailing() {
        assert_eq!(num(43.5), "43.5");
        assert_eq!(num(30.0), "30");
    }
}
