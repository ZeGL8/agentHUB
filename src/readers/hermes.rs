//! Hermes Desktop 会话读取器。
//!
//! 存储位置：~/.hermes/state.db（SQLite，WAL 模式）
//!   sessions 表：id / display_name / model / 时间戳（epoch 秒）/ cwd（若存在）
//!   messages 表：session_id / role / content / tool_calls / timestamp

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::Connection;
use serde_json::{Map, Value};

use super::sqlite::{columns, for_each_row, id_set, open_ro, rows};
use super::{Reader, Scan, file_size, or_untitled};
use crate::json::{self, str_of, text_of};
use crate::model::{Kind, Message, Role, SessionRecord, clip, ts_to_ms};

// 同一语义可能分散在多列（display_name 常为空，title 才有值），按序取首个有效值
const TITLE: &[&str] = &["display_name", "title", "name"];
const MODEL: &[&str] = &["model"];
const STARTED: &[&str] = &["created_at", "started_at", "created"];
const UPDATED: &[&str] = &["last_activity_at", "updated_at", "updated", "ended_at"];
const CWD: &[&str] = &["cwd", "workdir"];

pub struct HermesReader {
    db: PathBuf,
}

impl HermesReader {
    pub fn new(home: &Path) -> Self {
        Self { db: home.join("state.db") }
    }
}

impl Reader for HermesReader {
    fn tool(&self) -> &'static str {
        "hermes"
    }

    fn visible_ids(&self) -> Result<Option<HashSet<String>>> {
        if !self.db.exists() {
            return Ok(None);
        }
        let conn = open_ro(&self.db)?;
        let filter = visible_filter(&conn)?;
        Ok(Some(id_set(&conn, &format!("SELECT id FROM sessions WHERE {filter}"))?))
    }

    fn scan(&self) -> Result<Scan> {
        if !self.db.exists() {
            return Ok(Scan::default());
        }
        let conn = open_ro(&self.db)?;
        let filter = visible_filter(&conn)?;
        let sessions = rows(&conn, &format!("SELECT * FROM sessions WHERE {filter}"), [])?;
        let mut counts: HashMap<String, (u64, u64)> = HashMap::new();
        let sql = "SELECT session_id, role, tool_calls FROM messages \
                   WHERE role IN ('user', 'assistant') OR tool_calls IS NOT NULL";
        for_each_row(&conn, sql, [], |m| {
            let count = counts.entry(text_of(m.get("session_id"))).or_default();
            if matches!(str_of(&m, "role"), "user" | "assistant") {
                count.0 += 1;
            }
            if !m["tool_calls"].is_null() {
                count.1 += tool_calls(str_of(&m, "tool_calls")).len() as u64;
            }
            Ok(())
        })?;
        let size_bytes = file_size(&self.db)?;
        let records = sessions.iter().map(|s| {
            let session_id = text_of(s.get("id"));
            let started_at = ts_to_ms(first_value(s, STARTED));
            let (n_messages, n_tool_calls) = counts.get(&session_id).copied().unwrap_or_default();
            SessionRecord {
                tool: self.tool().into(),
                session_id,
                title: or_untitled(clip(&text_of(first_value(s, TITLE)), 60)),
                cwd: text_of(first_value(s, CWD)),
                file_path: self.db.display().to_string(),
                started_at,
                updated_at: Some(ts_to_ms(first_value(s, UPDATED))).filter(|t| *t != 0).unwrap_or(started_at),
                n_messages,
                n_tool_calls,
                size_bytes,
                extra: Map::from_iter([("model".into(), text_of(first_value(s, MODEL)).into())]),
            }
        });
        Ok(Scan { records: records.collect(), errors: Vec::new() })
    }

    fn read_messages(&self, rec: &SessionRecord) -> Result<Vec<Message>> {
        let conn = open_ro(&self.db)?;
        let sql = format!("SELECT 1 FROM sessions WHERE id = ? AND {}", visible_filter(&conn)?);
        let mut out = Vec::new();
        if !conn.prepare(&sql)?.exists([&rec.session_id])? {
            return Ok(out);
        }
        let sql = "SELECT * FROM messages WHERE session_id = ? ORDER BY timestamp, id";
        for_each_row(&conn, sql, [&rec.session_id], |m| {
            let base = Message {
                role: Role::Assistant,
                message_id: text_of(m.get("id")),
                source: rec.session_id.clone(),
                timestamp: ts_to_ms(m.get("timestamp")) as f64 / 1000.0,
                ..Default::default()
            };
            let content = text_of(m.get("content"));
            if str_of(&m, "role") == "tool" {
                out.push(Message {
                    kind: Kind::ToolResult,
                    tool_name: text_of(m.get("tool_name")),
                    tool_output: content,
                    call_id: text_of(m.get("tool_call_id")),
                    ..base
                });
                return Ok(());
            }
            // 思考内容可能在 reasoning_content 或 reasoning 列（按版本不同）
            let thinking = text_of(first_value(&m, &["reasoning_content", "reasoning"]));
            if !thinking.trim().is_empty() {
                out.push(Message { kind: Kind::Thinking, text: thinking, ..base.clone() });
            }
            // 同一条 assistant 消息可能既有正文又有工具调用，两者都要保留
            if !content.is_empty() {
                let role = match str_of(&m, "role") {
                    "assistant" => Role::Assistant,
                    "system" => Role::System,
                    _ => Role::User,
                };
                out.push(Message { role, text: content, ..base.clone() });
            }
            for (tool_name, tool_args, call_id) in tool_calls(str_of(&m, "tool_calls")) {
                out.push(Message { kind: Kind::ToolCall, tool_name, tool_args, call_id, ..base.clone() });
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// hidden 只表示不在原生默认列表中，归档后仍可见，不等于删除。
fn visible_filter(conn: &Connection) -> Result<&'static str> {
    let cols = columns(conn, "sessions")?;
    let has = |name: &str| cols.iter().any(|c| c == name);
    Ok(match (has("hidden"), has("archived")) {
        (false, _) => "1",
        (true, false) => "COALESCE(hidden, 0) = 0",
        (true, true) => "(COALESCE(hidden, 0) = 0 OR COALESCE(archived, 0) <> 0)",
    })
}

/// 首个存在且非空（非 NULL / 空串 / 0）的列。
fn first_value<'a>(row: &'a Value, names: &[&str]) -> Option<&'a Value> {
    let is_set = |v: &&Value| !v.is_null() && *v != "" && v.as_f64() != Some(0.0);
    names.iter().filter_map(|name| row.get(*name)).find(is_set)
}

/// tool_calls 为 OpenAI 格式 JSON 数组 → [(name, arguments, call_id)]；解析失败时原样保留。
fn tool_calls(raw: &str) -> Vec<(String, String, String)> {
    if raw.is_empty() {
        return Vec::new();
    }
    let calls = match json::parse(raw.as_bytes()) {
        Ok(Value::Array(calls)) => calls,
        Ok(call) => vec![call],
        Err(_) => return vec![(String::new(), raw.into(), String::new())],
    };
    let parts = |c: &Value| {
        let function = &c["function"];
        (str_of(function, "name").into(), text_of(function.get("arguments")), text_of(c.get("id")))
    };
    calls.iter().map(parts).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_calls_tolerate_odd_entries() {
        let raw = r#"[{"id": "call_1", "function": {"name": "terminal", "arguments": "{\"c\":1}"}}, null]"#;
        let own = |a: &str, b: &str, c: &str| (a.to_string(), b.to_string(), c.to_string());
        assert_eq!(tool_calls(raw), [own("terminal", "{\"c\":1}", "call_1"), own("", "", "")]);
        assert_eq!(tool_calls("oops"), [own("", "oops", "")]);
    }

    #[test]
    fn reasoning_columns_and_visibility() {
        for column in ["", ", reasoning TEXT", ", reasoning_content TEXT"] {
            let tmp = tempfile::tempdir().unwrap();
            let c = Connection::open(tmp.path().join("state.db")).unwrap();
            c.execute_batch(&format!(
                "CREATE TABLE sessions(id TEXT PRIMARY KEY, title TEXT, started_at REAL, hidden INTEGER, archived INTEGER);
                 INSERT INTO sessions VALUES ('live','same',1,0,0), ('archived','same',1,0,1),
                    ('hidden','same',1,1,0), ('both','same',1,1,1);
                 CREATE TABLE messages(id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT,
                    tool_calls TEXT, tool_name TEXT, timestamp REAL, tool_call_id TEXT{column});
                 INSERT INTO messages(id, session_id, role, content, timestamp) VALUES (1, 'live', 'user', 'hello', 1);"
            ))
            .unwrap();
            let reader = HermesReader::new(tmp.path());
            let expected = HashSet::from(["live", "archived", "both"].map(String::from));
            assert_eq!(reader.visible_ids().unwrap(), Some(expected.clone()));
            let records = reader.scan().unwrap().records;
            assert_eq!(records.iter().map(|r| r.session_id.clone()).collect::<HashSet<_>>(), expected);
            let live = records.iter().find(|r| r.session_id == "live").unwrap();
            assert_eq!((live.started_at, live.updated_at, live.n_messages), (1000, 1000, 1));
            assert_eq!(reader.read_messages(live).unwrap()[0].text, "hello");
        }
    }
}
