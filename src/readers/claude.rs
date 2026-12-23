//! Claude Code 会话读取器。
//!
//! 存储位置：~/.claude/projects/<cwd转义>/<sessionId>.jsonl
//! 格式：JSONL 事件流，每行 {type, sessionId, cwd, timestamp, message{role, content}}。
//!   - type=user    content 为字符串 → 真实用户输入；为数组 → tool_result 回传
//!   - type=assistant  content 数组含 thinking / text / tool_use 块
//!   - type=custom-title  会话标题
//!   - type=queue-operation  用户排队消息（与随后 user 行重复，跳过）

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use indexmap::IndexMap;
use rayon::prelude::*;
use serde_json::{Map, Value};

use super::{Reader, Scan, file_name, file_size, first_of, for_each_jsonl, or_untitled, sorted_dir};
use crate::json::{self, array_of, str_of, text_of};
use crate::model::{Kind, Message, Role, SessionRecord, clip, ts_to_ms};

const BASH_PREFIXES: [&str; 3] = ["<bash-input>", "<bash-stdout>", "<bash-stderr>"];
/// 系统注入的 user 行，不是用户说的话
const SKIP_PREFIXES: [&str; 4] =
    ["<system-reminder", "<command-name>", "<local-command", "<task-notification"];

pub struct ClaudeReader {
    root: PathBuf,
}

impl ClaudeReader {
    pub fn new(home: &Path) -> Self {
        Self { root: home.join("projects") }
    }

    fn scan_file(&self, path: &Path) -> Result<SessionRecord> {
        let mut rec = SessionRecord {
            tool: self.tool().into(),
            session_id: file_name(path).trim_end_matches(".jsonl").into(),
            file_path: path.display().to_string(),
            size_bytes: file_size(path)?,
            ..Default::default()
        };
        let (mut first_user, mut model) = (String::new(), String::new());
        for_each_jsonl(path, |o| {
            let kind = str_of(&o, "type");
            let sid = str_of(&o, "sessionId");
            if matches!(kind, "user" | "assistant") && !sid.is_empty() {
                rec.session_id = sid.into();
            }
            let ts = ts_to_ms(o.get("timestamp"));
            if ts != 0 {
                rec.updated_at = ts;
                if rec.started_at == 0 {
                    rec.started_at = ts;
                }
            }
            if rec.cwd.is_empty() {
                rec.cwd = str_of(&o, "cwd").into();
            }
            match kind {
                "custom-title" if !str_of(&o, "customTitle").is_empty() => {
                    rec.title = str_of(&o, "customTitle").into();
                }
                "user" => {
                    if let Some(text) = user_text(&o) {
                        rec.n_messages += 1;
                        if first_user.is_empty() {
                            first_user = text;
                        }
                    }
                }
                "assistant" => {
                    rec.n_messages += 1;
                    let msg = &o["message"];
                    // <synthetic> 是中断 / 报错等合成消息；取最后使用的模型
                    if !matches!(str_of(msg, "model"), "" | "<synthetic>") {
                        model = str_of(msg, "model").into();
                    }
                    rec.n_tool_calls +=
                        array_of(msg, "content").iter().filter(|b| str_of(b, "type") == "tool_use").count()
                            as u64;
                }
                _ => {}
            }
            Ok(())
        })?;
        if rec.title.is_empty() {
            rec.title = or_untitled(clip(&first_user, 60));
        }
        if !model.is_empty() {
            rec.extra.insert("model".into(), model.into());
        }
        Ok(rec)
    }
}

impl Reader for ClaudeReader {
    fn tool(&self) -> &'static str {
        "claude"
    }

    fn scan(&self) -> Result<Scan> {
        let mut files = Vec::new();
        for project in sorted_dir(&self.root)? {
            files.extend(sorted_dir(&project)?.into_iter().filter(|p| file_name(p).ends_with(".jsonl")));
        }
        let results: Vec<_> = files
            .par_iter()
            .map(|p| Ok((self.scan_file(p)?, self.is_deleted(p)?)))
            .collect::<Vec<Result<(SessionRecord, bool)>>>();

        let mut errors = Vec::new();
        let mut deleted = HashSet::new();
        let mut records: IndexMap<String, SessionRecord> = IndexMap::new();
        for result in results {
            match result {
                // 单个文件坏了只跳过它并报告，不连累其他会话
                Err(e) => errors.push(format!("{e:#}")),
                Ok((rec, true)) => {
                    deleted.insert(rec.session_id);
                }
                Ok((rec, false)) => {
                    let rank = |r: &SessionRecord| (r.updated_at, r.size_bytes);
                    if records.get(&rec.session_id).is_none_or(|prev| rank(&rec) > rank(prev)) {
                        records.insert(rec.session_id.clone(), rec);
                    }
                }
            }
        }
        records.retain(|sid, _| !deleted.contains(sid));
        Ok(Scan { records: records.into_values().collect(), errors })
    }

    /// 桌面版无法安全清除会话文件时，会在旁边写下这个删除标记。
    fn is_deleted(&self, path: &Path) -> Result<bool> {
        let marker = path.with_extension("desktop-released.json");
        if !marker.exists() {
            return Ok(false);
        }
        let raw = std::fs::read(&marker).with_context(|| marker.display().to_string())?;
        let released = json::parse(&raw).with_context(|| marker.display().to_string())?;
        Ok(released["v"] == 1 && released["reason"] == "delete")
    }

    fn read_messages(&self, rec: &SessionRecord) -> Result<Vec<Message>> {
        let path = Path::new(&rec.file_path);
        let mut out = Vec::new();
        if self.is_deleted(path)? {
            return Ok(out);
        }
        for_each_jsonl(path, |o| {
            let msg = &o["message"];
            let base = Message {
                message_id: first_of(&[str_of(&o, "uuid"), str_of(msg, "id")]).into(),
                source: rec.file_path.clone(),
                timestamp: ts_to_ms(o.get("timestamp")) as f64 / 1000.0,
                ..Default::default()
            };
            match str_of(&o, "type") {
                "user" => push_user(&mut out, &o, base),
                "assistant" => push_assistant(&mut out, msg, base),
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

fn push_user(out: &mut Vec<Message>, o: &Value, base: Message) {
    if let Some(text) = user_text(o) {
        out.push(Message { text, ..base });
    } else if let Some(text) = bash_text(o) {
        let source = "claude:bash".into();
        out.push(Message { role: Role::System, kind: Kind::Event, text, source, ..base });
    } else {
        for b in array_of(&o["message"], "content") {
            if str_of(b, "type") == "tool_result" {
                out.push(Message {
                    kind: Kind::ToolResult,
                    tool_output: match b.get("content") {
                        Some(Value::String(s)) => s.clone(),
                        _ => joined_text(array_of(b, "content").iter()),
                    },
                    call_id: str_of(b, "tool_use_id").into(),
                    ..base.clone()
                });
            }
        }
    }
}

fn push_assistant(out: &mut Vec<Message>, msg: &Value, base: Message) {
    let base = Message { role: Role::Assistant, ..base };
    for b in array_of(msg, "content") {
        match str_of(b, "type") {
            "text" => out.push(Message { text: str_of(b, "text").into(), ..base.clone() }),
            "thinking" if !str_of(b, "thinking").is_empty() => {
                out.push(Message { kind: Kind::Thinking, text: str_of(b, "thinking").into(), ..base.clone() })
            }
            "tool_use" => out.push(Message {
                kind: Kind::ToolCall,
                tool_name: str_of(b, "name").into(),
                tool_args: json::to_json(b.get("input").unwrap_or(&Value::Object(Map::new()))),
                call_id: text_of(b.get("id")),
                ..base.clone()
            }),
            _ => {}
        }
    }
}

/// type=user 行中真人输入的正文；工具结果 / 系统注入 / 压缩摘要返回 None。
///
/// content 可能是字符串，也可能是 [{type:text}, {type:image}] 数组（带图片的输入）。
fn user_text(o: &Value) -> Option<String> {
    let flag = |key| o.get(key).and_then(Value::as_bool).unwrap_or(false);
    if flag("isMeta") || flag("isCompactSummary") {
        return None;
    }
    let text = match &o["message"]["content"] {
        Value::String(s) => s.clone(),
        Value::Array(blocks) if blocks.iter().all(|b| str_of(b, "type") != "tool_result") => {
            // 系统提醒会作为单独的块，附在用户的话前后
            let own = blocks.iter().filter(|b| !str_of(b, "text").starts_with("<system-reminder"));
            joined_text(own)
        }
        _ => return None,
    };
    let injected = SKIP_PREFIXES.iter().chain(&BASH_PREFIXES).any(|p| text.starts_with(p));
    (!text.is_empty() && !injected).then_some(text)
}

/// 用户在 Claude Code 里用「!」直接执行的终端命令（不是对 AI 说的话）→ 可读文本。
fn bash_text(o: &Value) -> Option<String> {
    let raw = o["message"]["content"].as_str()?;
    if !BASH_PREFIXES.iter().any(|p| raw.starts_with(p)) {
        return None;
    }
    let part = |name: &str| {
        let (_, rest) = raw.split_once(&format!("<bash-{name}>"))?;
        let (body, _) = rest.split_once(&format!("</bash-{name}>"))?;
        Some(body.trim()).filter(|s| !s.is_empty())
    };
    let input = part("input").map(|s| format!("$ {s}"));
    let lines: Vec<String> = input
        .into_iter()
        .chain(part("stdout").map(Into::into))
        .chain(part("stderr").map(Into::into))
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn joined_text<'a>(blocks: impl Iterator<Item = &'a Value>) -> String {
    let texts: Vec<_> = blocks.filter(|b| str_of(b, "type") == "text").map(|b| str_of(b, "text")).collect();
    texts.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn write(path: &Path, events: &[Value]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, events.iter().map(|e| format!("{e}\n")).collect::<String>()).unwrap();
    }

    fn user(content: Value) -> Value {
        json!({"type": "user", "message": {"role": "user", "content": content}})
    }

    #[test]
    fn user_text_excludes_injections() {
        let text = |v| user_text(&user(v));
        assert_eq!(text(json!("你好")).as_deref(), Some("你好"));
        // 带图片的输入是数组形态，文字不能丢
        let with_image = json!([{"type": "image"}, {"type": "text", "text": "问题依然存在"}]);
        assert_eq!(text(with_image).as_deref(), Some("问题依然存在"));
        assert_eq!(text(json!([{"type": "tool_result", "content": "x"}])), None);
        assert_eq!(text(json!("<task-notification>done")), None);
        // 系统提醒与用户的话同在一条记录里：只去掉提醒
        let reminder = json!({"type": "text", "text": "<system-reminder>x</system-reminder>"});
        assert_eq!(text(json!([reminder, {"type": "text", "text": "继续"}])).as_deref(), Some("继续"));
        assert_eq!(text(json!([reminder])), None);
        for flag in ["isMeta", "isCompactSummary"] {
            let mut o = user(json!("注入"));
            o[flag] = json!(true);
            assert_eq!(user_text(&o), None);
        }
    }

    #[test]
    fn bash_is_an_event_unless_quoted_by_user() {
        let bash = "<bash-input>ls</bash-input><bash-stdout>a.txt</bash-stdout><bash-stderr></bash-stderr>";
        assert_eq!(user_text(&user(json!(bash))), None);
        assert_eq!(bash_text(&user(json!(bash))).as_deref(), Some("$ ls\na.txt"));
        assert!(user_text(&user(json!(format!("【{bash}】这里识别错了")))).is_some());
    }

    #[test]
    fn scan_counts_and_title() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("projects/p/sid.jsonl");
        write(
            &path,
            &[
                json!({"type": "assistant", "timestamp": "2026-01-01T00:00:00Z", "message": {"content": [
                {"type": "tool_use", "name": "Bash", "input": {}}, {"type": "tool_use", "name": "Read", "input": {}}]}}),
                user(json!([{"type": "tool_result", "content": "ok"}])),
                json!({"type": "user", "cwd": "/w", "message": {"content": [{"type": "image"}, {"type": "text", "text": "看图"}]}}),
            ],
        );
        let reader = ClaudeReader::new(tmp.path());
        let rec = reader.scan().unwrap().records.remove(0);
        assert_eq!((rec.n_tool_calls, rec.n_messages), (2, 2));
        assert_eq!((rec.session_id.as_str(), rec.title.as_str(), rec.cwd.as_str()), ("sid", "看图", "/w"));
        let texts: Vec<_> = reader
            .read_messages(&rec)
            .unwrap()
            .into_iter()
            .filter(|m| m.kind == Kind::Text)
            .map(|m| m.text)
            .collect();
        assert_eq!(texts, ["看图"]);
    }

    #[test]
    fn deleted_marker_and_same_id() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("projects");
        for project in ["a", "b"] {
            write(
                &root.join(format!("{project}/{project}.jsonl")),
                &[json!({"type": "user", "sessionId": "live", "message": {"content": "same"}})],
            );
        }
        write(&root.join("a/dead.jsonl"), &[user(json!("same"))]);
        write(&root.join("a/dead.desktop-released.json"), &[json!({"v": 1, "reason": "delete"})]);
        let scan = ClaudeReader::new(tmp.path()).scan().unwrap();
        assert_eq!(scan.records.iter().map(|r| r.session_id.as_str()).collect::<Vec<_>>(), ["live"]);
    }

    #[test]
    fn tool_payloads_are_kept_in_full() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("c.jsonl");
        let (x, y) = ("x".repeat(900), "y".repeat(900));
        write(
            &path,
            &[
                json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "c1", "name": "t", "input": {"a": x}}]}}),
                user(json!([{"type": "tool_result", "tool_use_id": "c1", "content": y}])),
            ],
        );
        let rec = SessionRecord { file_path: path.display().to_string(), ..Default::default() };
        let msgs = ClaudeReader::new(tmp.path()).read_messages(&rec).unwrap();
        assert!(msgs[0].tool_args.contains(&x));
        assert_eq!(msgs[1].tool_output, y);
        assert_eq!([&msgs[0].call_id, &msgs[1].call_id], ["c1", "c1"]);
    }

    #[test]
    fn corrupt_file_is_reported_without_losing_others() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("projects/p");
        write(&root.join("good.jsonl"), &[user(json!("hi"))]);
        fs::write(root.join("bad.jsonl"), "{}\n{bad}\n{}\n").unwrap();
        let scan = ClaudeReader::new(tmp.path()).scan().unwrap();
        assert_eq!(scan.records.len(), 1);
        assert!(scan.errors[0].contains("bad.jsonl:2:"), "{:?}", scan.errors);
    }
}
