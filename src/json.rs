//! JSON 工具：JSONL 逐行解析、宽松取值、易读的单行序列化。

use std::io::{self, BufRead};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;

/// 逐行解析 JSONL。中间行损坏即报错；末行没有换行符视为对方工具正在写入，忽略该行。
pub fn for_each_line(
    mut reader: impl BufRead,
    name: &str,
    mut handle: impl FnMut(Value) -> Result<()>,
) -> Result<()> {
    let mut line = Vec::new();
    for number in 1.. {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(_) => {}
            // zstd 帧尚未收尾：对方仍在写入，已解出的完整行照常使用
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {}
            Err(e) => return Err(e).with_context(|| format!("{name}:{number}: 读取失败")),
        }
        if line.is_empty() {
            break;
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let value = match parse(&line) {
            Ok(v) => v,
            Err(_) if !line.ends_with(b"\n") => break,
            Err(e) => return Err(e).with_context(|| format!("{name}:{number}: JSONL 记录损坏")),
        };
        if !value.is_object() {
            bail!("{name}:{number}: JSONL 记录必须是对象");
        }
        handle(value)?;
    }
    Ok(())
}

/// 解析 JSON。会话记录里偶有被截断的表情（孤立的 UTF-16 代理项），标准解析会拒绝，换成 U+FFFD 再解析。
pub fn parse(raw: &[u8]) -> serde_json::Result<Value> {
    serde_json::from_slice(raw).or_else(|e| match replace_lone_surrogates(raw) {
        Some(fixed) => serde_json::from_slice(&fixed),
        None => Err(e),
    })
}

fn replace_lone_surrogates(raw: &[u8]) -> Option<Vec<u8>> {
    let unit = |at: usize| -> Option<u16> {
        let hex = raw.get(at..at + 6)?.strip_prefix(b"\\u")?;
        u16::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()
    };
    let (mut out, mut i, mut changed) = (Vec::with_capacity(raw.len()), 0, false);
    while i < raw.len() {
        let len = match unit(i) {
            Some(0xD800..=0xDBFF) if matches!(unit(i + 6), Some(0xDC00..=0xDFFF)) => 12,
            Some(0xD800..=0xDFFF) => {
                out.extend_from_slice(b"\\ufffd");
                changed = true;
                i += 6;
                continue;
            }
            // 其余转义整体跳过，避免把 "\\ud800"（字面反斜杠）误认成转义
            _ if raw[i] == b'\\' => 2,
            _ => 1,
        };
        out.extend_from_slice(&raw[i..raw.len().min(i + len)]);
        i += len;
    }
    changed.then_some(out)
}

/// 字符串字段；缺失或类型不符时为空串。
pub fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

pub fn array_of<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// 任意值 → 文本：字符串原样，空值为空串，其余为 JSON 文本。
pub fn text_of(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => to_json(v),
    }
}

/// 分隔符带空格的单行 JSON（`{"a": 1, "b": 2}`），工具参数在页面上更易读。
pub fn to_json(v: &impl Serialize) -> String {
    let mut out = Vec::new();
    v.serialize(&mut serde_json::Serializer::with_formatter(&mut out, Spaced)).expect("序列化到内存不会失败");
    String::from_utf8(out).expect("serde_json 只输出 UTF-8")
}

struct Spaced;

impl serde_json::ser::Formatter for Spaced {
    fn begin_array_value<W: ?Sized + io::Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }

    fn begin_object_key<W: ?Sized + io::Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }

    fn begin_object_value<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        w.write_all(b": ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lines(raw: &str) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        for_each_line(raw.as_bytes(), "t", |v| {
            out.push(v);
            Ok(())
        })?;
        Ok(out)
    }

    #[test]
    fn partial_last_line_is_ignored_but_corruption_is_reported() {
        assert_eq!(lines("{\"a\": 1}\n{\"b\": ").unwrap().len(), 1);
        assert_eq!(lines("{\"a\": 1}\n\n{\"b\": 2}").unwrap().len(), 2);
        let err = lines("{}\n{bad}\n{}\n").unwrap_err();
        assert!(format!("{err:#}").contains("t:2:"), "{err:#}");
        assert!(lines("[1]\n").is_err());
    }

    #[test]
    fn lone_surrogates_are_replaced_and_pairs_kept() {
        let v = parse(br#"["a\ud83d", "\ud83d\ude00", "\\ud800", "\ude00b"]"#).unwrap();
        assert_eq!(v, json!(["a\u{fffd}", "😀", "\\ud800", "\u{fffd}b"]));
        assert!(parse(br#"{"a": "#).is_err());
    }

    #[test]
    fn spaced_json_keeps_key_order() {
        let v = json!({"b": [1, 2.0], "a": {"x": "中\n"}});
        assert_eq!(to_json(&v), r#"{"b": [1, 2.0], "a": {"x": "中\n"}}"#);
    }
}
