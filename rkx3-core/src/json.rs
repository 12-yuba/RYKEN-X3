//! 极简 JSON —— 只为 `.rdb` 读写与 fixture 测试服务，零第三方依赖
//!
//! 支持：object / array / string（含 `\" \\ \/ \b \f \n \r \t \uXXXX`）/ number / true / false / null
//!
//! 不支持：注释、尾逗号、大整数精度（一律按 f64 解析）
//!
//! 刻意不引 `serde_json`：协议核心要保持「零依赖、可离线构建」。

use std::collections::BTreeMap;
use std::fmt::Write as _;

/// JSON 值
#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(BTreeMap<String, Json>),
}

impl Json {
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(m) => m.get(key),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Json::Num(n) => Some(*n),
            _ => None,
        }
    }
    pub fn as_arr(&self) -> Option<&Vec<Json>> {
        match self {
            Json::Arr(a) => Some(a),
            _ => None,
        }
    }
    pub fn as_obj(&self) -> Option<&BTreeMap<String, Json>> {
        match self {
            Json::Obj(m) => Some(m),
            _ => None,
        }
    }

    /// 取数值，字符串里的数字也接受（`.rdb` 里字段类型不严格）
    pub fn num(&self, key: &str) -> Option<f64> {
        match self.get(key)? {
            Json::Num(n) => Some(*n),
            Json::Str(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
    pub fn string(&self, key: &str) -> Option<String> {
        match self.get(key)? {
            Json::Str(s) => Some(s.clone()),
            Json::Num(n) => Some(fmt_num(*n)),
            _ => None,
        }
    }
}

/// 数字转字符串（JS 风格：整数不带小数点）
pub fn fmt_num(x: f64) -> String {
    if x == x.trunc() && x.abs() < 1e15 {
        format!("{}", x as i64)
    } else {
        let s = format!("{}", x);
        s
    }
}

/// 字符串转义
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 最大嵌套深度。超过即返回 Err —— 递归下降解析器若无上限，
/// 深层合法 JSON 会耗尽线程栈并 abort。
pub const MAX_DEPTH: usize = 128;

/// 解析
pub fn parse(s: &str) -> Result<Json, String> {
    let b: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    let v = value(&b, &mut i, 0)?;
    skip_ws(&b, &mut i);
    if i != b.len() {
        return Err(format!("多余字符 @{}", i));
    }
    Ok(v)
}

fn skip_ws(b: &[char], i: &mut usize) {
    while *i < b.len() && matches!(b[*i], ' ' | '\t' | '\n' | '\r') {
        *i += 1;
    }
}

fn value(b: &[char], i: &mut usize, depth: usize) -> Result<Json, String> {
    if depth > MAX_DEPTH {
        return Err(format!("JSON 嵌套超过 {} 层", MAX_DEPTH));
    }
    skip_ws(b, i);
    let c = *b.get(*i).ok_or("意外结束")?;
    match c {
        '{' => obj(b, i, depth),
        '[' => arr(b, i, depth),
        '"' => Ok(Json::Str(string(b, i)?)),
        't' => lit(b, i, "true", Json::Bool(true)),
        'f' => lit(b, i, "false", Json::Bool(false)),
        'n' => lit(b, i, "null", Json::Null),
        '-' | '0'..='9' => number(b, i),
        other => Err(format!("非法字符 '{}' @{}", other, i)),
    }
}

fn lit(b: &[char], i: &mut usize, word: &str, v: Json) -> Result<Json, String> {
    for want in word.chars() {
        if b.get(*i) != Some(&want) {
            return Err(format!("期望字面量 {} @{}", word, i));
        }
        *i += 1;
    }
    Ok(v)
}

fn obj(b: &[char], i: &mut usize, depth: usize) -> Result<Json, String> {
    *i += 1; // {
    let mut m = BTreeMap::new();
    skip_ws(b, i);
    if b.get(*i) == Some(&'}') {
        *i += 1;
        return Ok(Json::Obj(m));
    }
    loop {
        skip_ws(b, i);
        let k = string(b, i)?;
        skip_ws(b, i);
        if b.get(*i) != Some(&':') {
            return Err(format!("期望 ':' @{}", i));
        }
        *i += 1;
        let v = value(b, i, depth + 1)?;
        m.insert(k, v);
        skip_ws(b, i);
        match b.get(*i) {
            Some(',') => {
                *i += 1;
            }
            Some('}') => {
                *i += 1;
                return Ok(Json::Obj(m));
            }
            _ => return Err(format!("期望 ',' 或 '}}' @{}", i)),
        }
    }
}

fn arr(b: &[char], i: &mut usize, depth: usize) -> Result<Json, String> {
    *i += 1; // [
    let mut v = Vec::new();
    skip_ws(b, i);
    if b.get(*i) == Some(&']') {
        *i += 1;
        return Ok(Json::Arr(v));
    }
    loop {
        v.push(value(b, i, depth + 1)?);
        skip_ws(b, i);
        match b.get(*i) {
            Some(',') => {
                *i += 1;
            }
            Some(']') => {
                *i += 1;
                return Ok(Json::Arr(v));
            }
            _ => return Err(format!("期望 ',' 或 ']' @{}", i)),
        }
    }
}

fn string(b: &[char], i: &mut usize) -> Result<String, String> {
    if b.get(*i) != Some(&'"') {
        return Err(format!("期望字符串 @{}", i));
    }
    *i += 1;
    let mut out = String::new();
    loop {
        let c = *b.get(*i).ok_or("字符串未闭合")?;
        *i += 1;
        match c {
            '"' => return Ok(out),
            '\\' => {
                let e = *b.get(*i).ok_or("转义未完成")?;
                *i += 1;
                match e {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\u{8}'),
                    'f' => out.push('\u{c}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let mut code = 0u32;
                        for _ in 0..4 {
                            let h = *b.get(*i).ok_or("\\u 未完成")?;
                            *i += 1;
                            let d = h.to_digit(16).ok_or("\\u 含非十六进制")?;
                            code = code * 16 + d;
                        }
                        // 高代理项必须紧跟低代理项，合并成一个 scalar value。
                        // 例：\uD83D\uDE00 → 😀
                        if (0xD800..=0xDBFF).contains(&code) {
                            if b.get(*i) == Some(&'\\') && b.get(*i + 1) == Some(&'u') {
                                let save = *i;
                                *i += 2;
                                let mut low = 0u32;
                                let mut ok = true;
                                for _ in 0..4 {
                                    match b.get(*i).and_then(|c| c.to_digit(16)) {
                                        Some(d) => {
                                            low = low * 16 + d;
                                            *i += 1;
                                        }
                                        None => {
                                            ok = false;
                                            break;
                                        }
                                    }
                                }
                                if ok && (0xDC00..=0xDFFF).contains(&low) {
                                    let scalar = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                                    out.push(
                                        char::from_u32(scalar).unwrap_or('\u{FFFD}'),
                                    );
                                } else {
                                    // 不是合法低代理项：按替换字符处理，并回退游标
                                    *i = save;
                                    out.push('\u{FFFD}');
                                }
                            } else {
                                out.push('\u{FFFD}');
                            }
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            // 孤立低代理项
                            out.push('\u{FFFD}');
                        } else {
                            out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                        }
                    }
                    other => return Err(format!("未知转义 \\{}", other)),
                }
            }
            c if (c as u32) < 0x20 => {
                // 标准 JSON 禁止字符串里出现未转义的控制字符
                return Err(format!("字符串含未转义控制字符 U+{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
}

fn number(b: &[char], i: &mut usize) -> Result<Json, String> {
    let start = *i;
    if b.get(*i) == Some(&'-') {
        *i += 1;
    }
    while let Some(c) = b.get(*i) {
        if c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-') {
            *i += 1;
        } else {
            break;
        }
    }
    let s: String = b[start..*i].iter().collect();
    s.parse::<f64>()
        .map(Json::Num)
        .map_err(|_| format!("非法数字 '{}'", s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_simple() {
        let s = r#"{"a":1,"b":[true,false,null],"c":"x\"y","d":-2.5}"#;
        let v = parse(s).expect("应能解析");
        assert_eq!(v.num("a"), Some(1.0));
        assert_eq!(v.get("b").and_then(|x| x.as_arr()).map(|a| a.len()), Some(3));
        assert_eq!(v.string("c").as_deref(), Some("x\"y"));
        assert_eq!(v.num("d"), Some(-2.5));
    }

    #[test]
    fn escape_and_parse_unicode() {
        let raw = "中文\t\"引号\"";
        let enc = escape(raw);
        let v = parse(&enc).expect("转义结果应可解析");
        assert_eq!(v.as_str(), Some(raw));
    }

    #[test]
    fn rejects_trailing_garbage() {
        assert!(parse("{} x").is_err());
        assert!(parse("[1,]").is_err());
        assert!(parse("{\"a\":}").is_err());
    }

    #[test]
    fn surrogate_pair_becomes_emoji() {
        // \uD83D\uDE00 是 😀 的 UTF-16 代理对
        let v = parse("\"\\uD83D\\uDE00\"").expect("应能解析");
        assert_eq!(v.as_str(), Some("\u{1F600}"), "应合并成 😀");
    }

    #[test]
    fn lone_surrogate_becomes_replacement() {
        let v = parse("\"\\uD83D\"").expect("孤立高代理项不应报错");
        assert_eq!(v.as_str(), Some("\u{FFFD}"));
    }

    #[test]
    fn depth_limit_returns_error_not_overflow() {
        // 200 层嵌套数组：必须返回 Err，而不是栈溢出
        let deep = "[".repeat(200) + &"]".repeat(200);
        let r = parse(&deep);
        assert!(r.is_err(), "超深 JSON 应返回错误");
        assert!(r.unwrap_err().contains("嵌套"), "错误信息应说明嵌套过深");

        // 30 层仍然正常
        let ok = "[".repeat(30) + &"]".repeat(30);
        assert!(parse(&ok).is_ok());
    }

    #[test]
    fn raw_control_char_is_rejected() {
        // 字符串里直接塞 U+0001（未转义）应被拒绝
        let s = "\"a\u{1}b\"";
        assert!(parse(s).is_err(), "未转义控制字符应拒绝");
        // 转义形式可以
        assert_eq!(parse("\"a\\u0001b\"").expect("转义应可解析").as_str(), Some("a\u{1}b"));
    }

    #[test]
    fn fmt_num_matches_js() {
        assert_eq!(fmt_num(1.0), "1");
        assert_eq!(fmt_num(1.5), "1.5");
        assert_eq!(fmt_num(-0.0), "0");
    }
}
