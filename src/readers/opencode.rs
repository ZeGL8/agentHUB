//! OpenCode (Desktop / CLI) 会话读取器。存储细节见 docs/opencode-storage-notes.md。
//!
//! 存储位置：~/.local/share/opencode/opencode.db（SQLite，WAL）
//!   XDG：$XDG_DATA_HOME/opencode/opencode.db，可用 AGENTHUB_OPENCODE_HOME 覆盖。
//!
//! 表结构（桌面版 2.x）：
//!   session_v2        会话元数据（title / directory / model / parent_id / 时间戳，epoch ms）
//!   session_message   消息，data 为 JSON：user 在 data.text，assistant 在 data.content 内容块内联
//!       content[]: {type: reasoning|text|tool, ...}
//!         - reasoning / text：text 字段（流式写入时可能是逐 token 的相邻小块，需按序合并；
//!           部分 provider 还把同一段推理内嵌进正文的 <think>…</think>，需去重）
//!         - tool：name / id（或 tool / callID），state {status, input, content|error}
//!
//! 会话删除由原生外键级联（行被移除，无墓碑）；time_archived 只表示归档，不隐藏。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::Result;
use regex::Regex;
use serde_json::{Map, Value};

use super::sqlite::{for_each_row, has_table, id_set, open_ro, rows};
use super::{Reader, Scan, env_path, file_size, first_of, home_dir, or_untitled};
use crate::json::{self, array_of, str_of, text_of};
use crate::model::{Kind, Message, Role, SessionRecord, clip, ts_to_ms};

pub fn default_home() -> PathBuf {
    env_path("AGENTHUB_OPENCODE_HOME").unwrap_or_else(|| {
        env_path("XDG_DATA_HOME").unwrap_or_else(|| home_dir().join(".local/share")).join("opencode")
    })
}

pub struct OpenCodeReader {
    db: PathBuf,
}

impl OpenCodeReader {
    pub fn new(home: &Path) -> Self {
        Self { db: home.join("opencode.db") }
    }

    /// 库不存在，或是没有 session_v2 的旧版本时返回 None。
    fn open(&self) -> Result<Option<rusqlite::Connection>> {
        if !self.db.exists() {
            return Ok(None);
        }
        let conn = open_ro(&self.db)?;
        Ok(has_table(&conn, "session_v2")?.then_some(conn))
    }
}

impl Reader for OpenCodeReader {
    fn tool(&self) -> &'static str {
        "opencode"
    }

    fn visible_ids(&self) -> Result<Option<HashSet<String>>> {
        self.open()?.map(|conn| id_set(&conn, "SELECT id FROM session_v2")).transpose()
    }

    fn scan(&self) -> Result<Scan> {
        let Some(conn) = self.open()? else { return Ok(Scan::default()) };
        let sessions = rows(&conn, "SELECT * FROM session_v2", [])?;
        let mut counts: HashMap<String, (u64, u64)> = HashMap::new();
        let sql = "SELECT session_id, type, data FROM session_message WHERE type IN ('user', 'assistant')";
        for_each_row(&conn, sql, [], |m| {
            let Ok(data) = json::parse(str_of(&m, "data").as_bytes()) else { return Ok(()) };
            let count = counts.entry(text_of(m.get("session_id"))).or_default();
            if str_of(&m, "type") == "user" {
                count.0 += u64::from(!user_text(&data).is_empty());
                return Ok(());
            }
            for part in group_content(array_of(&data, "content")) {
                match part {
                    Part::Text(_) => count.0 += 1,
                    Part::Tool(_) => count.1 += 1,
                    Part::Thinking(_) => {}
                }
            }
            Ok(())
        })?;
        // 整库是单个文件，「占用」只能显示库文件大小
        let size_bytes = file_size(&self.db)?;
        let records = sessions.iter().map(|s| {
            let session_id = text_of(s.get("id"));
            let parent = text_of(s.get("parent_id"));
            let started_at = ts_to_ms(s.get("time_created"));
            let (n_messages, n_tool_calls) = counts.get(&session_id).copied().unwrap_or_default();
            SessionRecord {
                tool: self.tool().into(),
                session_id,
                title: or_untitled(clip(&text_of(s.get("title")), 60)),
                cwd: text_of(s.get("directory")),
                file_path: self.db.display().to_string(),
                started_at,
                updated_at: Some(ts_to_ms(s.get("time_updated"))).filter(|t| *t != 0).unwrap_or(started_at),
                n_messages,
                n_tool_calls,
                size_bytes,
                extra: Map::from_iter([
                    ("model".into(), model_name(str_of(s, "model")).into()),
                    ("origin".into(), if parent.is_empty() { "" } else { "subagent" }.into()),
                    ("parent_session_id".into(), parent.into()),
                    ("archived".into(), (ts_to_ms(s.get("time_archived")) != 0).into()),
                ]),
            }
        });
        Ok(Scan { records: records.collect(), errors: Vec::new() })
    }

    fn read_messages(&self, rec: &SessionRecord) -> Result<Vec<Message>> {
        let mut out = Vec::new();
        let Some(conn) = self.open()? else { return Ok(out) };
        if !conn.prepare("SELECT 1 FROM session_v2 WHERE id = ?")?.exists([&rec.session_id])? {
            return Ok(out);
        }
        let sql = "SELECT id, type, data FROM session_message WHERE session_id = ? ORDER BY seq";
        for_each_row(&conn, sql, [&rec.session_id], |m| {
            let Ok(data) = json::parse(str_of(&m, "data").as_bytes()) else { return Ok(()) };
            let base = Message {
                message_id: text_of(m.get("id")),
                source: rec.session_id.clone(),
                timestamp: ts_to_ms(data["time"].get("created")) as f64 / 1000.0,
                ..Default::default()
            };
            match str_of(&m, "type") {
                "user" => out.push(Message { text: user_text(&data), ..base }),
                "system" => out.push(Message {
                    role: Role::System,
                    kind: Kind::Event,
                    text: str_of(&data, "text").trim().into(),
                    ..base
                }),
                "assistant" => push_assistant(&mut out, &data, base),
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

fn push_assistant(out: &mut Vec<Message>, data: &Value, base: Message) {
    for (index, part) in group_content(array_of(data, "content")).into_iter().enumerate() {
        let id = format!("{}:{index}", base.message_id);
        let base = Message { role: Role::Assistant, message_id: id.clone(), ..base.clone() };
        match part {
            Part::Thinking(text) => out.push(Message { kind: Kind::Thinking, text, ..base }),
            Part::Text(text) => out.push(Message { text, ..base }),
            Part::Tool(b) => {
                let base = Message {
                    tool_name: first_of(&[str_of(b, "name"), str_of(b, "tool")]).into(),
                    call_id: first_of(&[str_of(b, "id"), str_of(b, "callID")]).into(),
                    ..base
                };
                out.push(Message {
                    kind: Kind::ToolCall,
                    tool_args: text_of(b["state"].get("input")),
                    message_id: format!("{id}:call"),
                    ..base.clone()
                });
                let tool_output = tool_output(&b["state"]);
                if !tool_output.trim().is_empty() {
                    let message_id = format!("{id}:result");
                    out.push(Message { kind: Kind::ToolResult, tool_output, message_id, ..base });
                }
            }
        }
    }
}

/// session_v2.model 是 JSON 文本（{"id":..,"providerID":..}），取模型 ID。
fn model_name(raw: &str) -> String {
    match json::parse(raw.as_bytes()) {
        Ok(o @ Value::Object(_)) => first_of(&[str_of(&o, "id"), str_of(&o, "modelID")]).into(),
        Ok(v) => text_of(Some(&v)),
        Err(_) => raw.into(),
    }
}

/// user 消息正文：data.text，为空时取 metadata.displayText（同一内容的展示形式）。
fn user_text(o: &Value) -> String {
    first_of(&[str_of(o, "text").trim(), str_of(&o["metadata"], "displayText").trim()]).into()
}

/// 工具结果文本：优先 content 文本块，其次 error / output。
fn tool_output(state: &Value) -> String {
    let blocks = array_of(state, "content").iter().filter(|b| str_of(b, "type") == "text");
    let text = blocks.map(|b| str_of(b, "text")).collect::<Vec<_>>().join("\n");
    if !text.trim().is_empty() {
        return text;
    }
    let content = state.get("content").filter(|c| !c.is_array());
    [state.get("error"), state.get("output"), content]
        .into_iter()
        .map(text_of)
        .find(|s| !s.is_empty())
        .unwrap_or_default()
}

enum Part<'a> {
    Thinking(String),
    Text(String),
    Tool(&'a Value),
}

/// assistant 内容块 → 有序分组。
///
/// - 所有 reasoning 块合并为一段思考，放在首个 reasoning 的位置（原生中推理恒在正文/工具之前）。
/// - 若正文内嵌的 <think> 与 reasoning 是同一段内容，则去掉正文里的 <think>，避免思考被重复渲染。
/// - 相邻 text 片段合并（流式写入时正文可能是逐 token 的小块）。
fn group_content(blocks: &[Value]) -> Vec<Part<'_>> {
    static THINK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?si)<think\b[^>]*>(.*?)</think\s*>").unwrap());

    let (mut parts, mut reasoning, mut seen) = (Vec::new(), String::new(), String::new());
    let mut first_reasoning = None;
    for b in blocks {
        let text = str_of(b, "text");
        match str_of(b, "type") {
            "reasoning" => {
                first_reasoning.get_or_insert(parts.len());
                reasoning.push_str(text);
            }
            "text" if !text.is_empty() => {
                seen.push_str(text);
                match parts.last_mut() {
                    Some(Part::Text(last)) => last.push_str(text),
                    _ => parts.push(Part::Text(text.into())),
                }
            }
            "tool" => parts.push(Part::Tool(b)),
            _ => {}
        }
    }
    let reasoning = reasoning.trim();
    if !reasoning.is_empty() {
        let (a, b) = (normalized(reasoning), normalized(&seen));
        let duplicated = !a.is_empty() && !b.is_empty() && (b.contains(&a) || a.contains(&b));
        if seen.contains("<think") && duplicated {
            for part in &mut parts {
                if let Part::Text(text) = part {
                    *text = THINK.replace_all(text, "").trim().into();
                }
            }
        }
        parts.insert(first_reasoning.unwrap_or(0), Part::Thinking(reasoning.into()));
    }
    parts.retain(|p| match p {
        Part::Thinking(text) | Part::Text(text) => !text.trim().is_empty(),
        Part::Tool(_) => true,
    });
    parts
}

/// 去掉 <think> 标记与全部空白，用于判断两段推理是否同一内容。
fn normalized(s: &str) -> String {
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)</?think\b[^>]*>").unwrap());
    TAG.replace_all(s, "").split_whitespace().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::readers::normalize;
    use rusqlite::Connection;
    use serde_json::json;
    use tempfile::TempDir;

    fn fixture() -> (TempDir, OpenCodeReader) {
        let tmp = tempfile::tempdir().unwrap();
        let c = Connection::open(tmp.path().join("opencode.db")).unwrap();
        c.execute_batch(
            r#"CREATE TABLE session_v2(id TEXT PRIMARY KEY, parent_id TEXT, title TEXT, directory TEXT, model TEXT,
                  time_created INTEGER, time_updated INTEGER, time_archived INTEGER);
               CREATE TABLE session_message(id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, data TEXT);
               INSERT INTO session_v2 VALUES
                  ('parent', NULL, '主任务', '/work', '{"id":"deepseek"}', 1000, 5000, NULL),
                  ('child', 'parent', '子代理 (@explore subagent)', '/work', '{"id":"m"}', 2000, 6000, NULL),
                  ('archived', NULL, '归档但保留', '/work', '{"id":"m"}', 1000, 9000, 4000);"#,
        )
        .unwrap();
        let messages = [
            ("m1", "parent", "user", json!({"text": "  你好  ", "time": {"created": 1000}})),
            // 流式写入：reasoning 逐 token 的相邻碎片必须合成一段思考
            (
                "m2",
                "parent",
                "assistant",
                json!({"content": [
                {"type": "reasoning", "text": "Let"}, {"type": "reasoning", "text": " me"},
                {"type": "reasoning", "text": " think"}, {"type": "text", "text": "答案是 42"},
                {"type": "tool", "id": "c1", "name": "read", "state": {"status": "completed",
                    "input": {"path": "/x"}, "content": [{"type": "text", "text": "file body"}]}}]}),
            ),
            (
                "m3",
                "parent",
                "assistant",
                json!({"content": [
                {"type": "reasoning", "text": "again"},
                {"type": "tool", "name": "shell", "callID": "c2", "state": {"status": "error", "input": "ls", "error": "boom"}}]}),
            ),
            ("m4", "parent", "system", json!({"text": "工具已变更"})),
            ("m5", "child", "user", json!({"text": "子任务输入"})),
            // 同一段推理既是 reasoning 碎片、又内嵌进正文的 <think>
            (
                "m6",
                "child",
                "assistant",
                json!({"content": [
                {"type": "reasoning", "text": "Let"},
                {"type": "text", "text": "<think>Let me plan the work</think>\n开始执行"},
                {"type": "reasoning", "text": " me plan"}, {"type": "reasoning", "text": " the work"}]}),
            ),
        ];
        for (seq, (id, session, kind, data)) in messages.iter().enumerate() {
            c.execute(
                "INSERT INTO session_message VALUES (?,?,?,?,?)",
                (id, session, kind, seq as i64, data.to_string()),
            )
            .unwrap();
        }
        let reader = OpenCodeReader::new(tmp.path());
        (tmp, reader)
    }

    fn read(reader: &OpenCodeReader, id: &str) -> Vec<Message> {
        let rec = SessionRecord { session_id: id.into(), ..Default::default() };
        normalize(reader.read_messages(&rec).unwrap())
    }

    #[test]
    fn scan_metadata_tree_and_counts() {
        let (_tmp, reader) = fixture();
        let records: HashMap<_, _> =
            reader.scan().unwrap().records.into_iter().map(|r| (r.session_id.clone(), r)).collect();
        assert_eq!(records.keys().cloned().collect::<HashSet<_>>(), reader.visible_ids().unwrap().unwrap());
        let parent = &records["parent"];
        assert_eq!((parent.title.as_str(), parent.cwd.as_str()), ("主任务", "/work"));
        assert_eq!((parent.extra_str("model"), parent.extra_str("origin")), ("deepseek", ""));
        // 1 user + 1 assistant 正文（m3 只有思考与工具，不计正文）；2 次工具调用
        assert_eq!((parent.n_messages, parent.n_tool_calls), (2, 2));
        let child = &records["child"];
        assert_eq!((child.extra_str("origin"), child.extra_str("parent_session_id")), ("subagent", "parent"));
        assert!(records["archived"].extra_flag("archived")); // 归档不是删除：仍然可见
    }

    #[test]
    fn blocks_are_mapped_and_fragments_merged() {
        let (_tmp, reader) = fixture();
        let msgs = read(&reader, "parent");
        let texts =
            |kind| msgs.iter().filter(|m| m.kind == kind).map(|m| m.text.as_str()).collect::<Vec<_>>();
        assert_eq!(texts(Kind::Text), ["你好", "答案是 42"]);
        assert_eq!(texts(Kind::Thinking), ["Let me think", "again"]);
        assert_eq!(texts(Kind::Event), ["工具已变更"]);
        let calls: Vec<_> = msgs.iter().filter(|m| m.kind == Kind::ToolCall).collect();
        assert_eq!((calls[0].tool_name.as_str(), calls[0].tool_args.as_str()), ("read", r#"{"path": "/x"}"#));
        assert_eq!((calls[1].tool_name.as_str(), calls[1].call_id.as_str()), ("shell", "c2"));
        let results: Vec<_> =
            msgs.iter().filter(|m| m.kind == Kind::ToolResult).map(|m| &m.tool_output).collect();
        assert_eq!(results, ["file body", "boom"]);
        assert_eq!(msgs.iter().map(|m| &m.message_id).collect::<HashSet<_>>().len(), msgs.len());
    }

    #[test]
    fn embedded_reasoning_is_deduplicated() {
        let (_tmp, reader) = fixture();
        let msgs = read(&reader, "child");
        let got: Vec<_> = msgs.iter().map(|m| (m.kind, m.text.as_str())).collect();
        assert_eq!(
            got,
            [(Kind::Text, "子任务输入"), (Kind::Thinking, "Let me plan the work"), (Kind::Text, "开始执行"),]
        );
    }

    #[test]
    fn old_schema_means_no_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        Connection::open(tmp.path().join("opencode.db"))
            .unwrap()
            .execute_batch("CREATE TABLE session(id)")
            .unwrap();
        let reader = OpenCodeReader::new(tmp.path());
        assert!(reader.scan().unwrap().records.is_empty());
        assert_eq!(reader.visible_ids().unwrap(), None);
        assert!(read(&reader, "parent").is_empty());
    }
}
