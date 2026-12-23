//! WorkBuddy Desktop 会话读取器。
//!
//! 存储位置：
//!   ~/.workbuddy/workbuddy.db → sessions 表（元数据）
//!   ~/.workbuddy/projects/<cwd转义>/<sessionId>.jsonl → 会话 transcript（正文首选）
//!     逐行事件流：session-meta / message(user|assistant) / reasoning /
//!     function_call / function_call_result / file-history-snapshot / ai-title
//!   ~/.workbuddy/traces/<pid>/trace_*.json(l) → 每轮 LLM 调用的原始 trace
//!   ~/.workbuddy/changes-detail/<convId>/cd_*.json → 文件变更检查点
//!
//! 正文优先从 projects transcript 读取：文件名即 sessionId，归属精确、内容完整。
//! 旧会话没有 transcript，从 traces 读取（新版按 sessionId 归属，旧版按工作目录
//! 与创建时间区间归属）。两者都没有时显式报错，不伪造正文。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde_json::{Map, Value};

use super::sqlite::{id_set, open_ro, rows};
use super::{
    FileSignature, Reader, Scan, file_name, file_signature, file_size, first_of, for_each_jsonl, or_untitled,
    sorted_dir,
};
use crate::json::{self, array_of, str_of, text_of};
use crate::model::{Kind, Message, Role, SessionRecord, clip, ts_to_ms};

static USER_QUERY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<user_query>\s*(.*?)\s*</user_query>").unwrap());

/// transcript 里属于系统注入而非用户输入的前缀
const SKIP_PREFIXES: [&str; 6] = [
    "<system-reminder",
    "<task-notification",
    "<command-name>",
    "<local-command",
    "<connector-status",
    "<user_info",
];

pub struct WorkBuddyReader {
    root: PathBuf,
    /// trace 归属信息；按文件时间与大小失效，不把整份 spans 常驻内存
    owners: Mutex<HashMap<FileSignature, TraceOwner>>,
}

#[derive(Clone, Default)]
struct TraceOwner {
    session_id: String,
    started_at: i64,
    workspace: String,
}

#[derive(Default)]
struct TranscriptMeta {
    n_messages: u64,
    n_tool_calls: u64,
    updated_at: i64,
    cwd: String,
    title: String,
    first_user: String,
    model: String,
}

impl WorkBuddyReader {
    pub fn new(home: &Path) -> Self {
        Self { root: home.into(), owners: Mutex::default() }
    }

    fn db(&self) -> PathBuf {
        self.root.join("workbuddy.db")
    }

    /// projects/<cwd转义>/<sessionId>.jsonl；同 ID 多份时取最近修改的。
    fn transcript(&self, session_id: &str) -> Result<Option<PathBuf>> {
        let name = format!("{session_id}.jsonl");
        let projects = sorted_dir(&self.root.join("projects"))?;
        let found = projects.iter().map(|p| p.join(&name)).filter(|p| p.is_file());
        Ok(found.max_by_key(|p| file_signature(p).1))
    }

    fn trace_files(&self) -> Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        for dir in sorted_dir(&self.root.join("traces"))? {
            files.extend(sorted_dir(&dir)?.into_iter().filter(|p| {
                let name = file_name(p);
                name.starts_with("trace_") && (name.ends_with(".json") || name.ends_with(".jsonl"))
            }));
        }
        Ok(files)
    }

    fn trace_owner(&self, path: &Path) -> Result<TraceOwner> {
        let key = file_signature(path);
        if let Some(owner) = self.owners.lock().unwrap().get(&key) {
            return Ok(owner.clone());
        }
        let (trace, spans) = load_trace(path)?;
        let session_id = str_of(&trace, "sessionId").to_string();
        let owner = TraceOwner {
            started_at: ts_to_ms(trace.get("startedAt")),
            workspace: if session_id.is_empty() { trace_workspace(&spans) } else { String::new() },
            session_id,
        };
        self.owners.lock().unwrap().insert(key, owner.clone());
        Ok(owner)
    }

    fn messages_from_traces(&self, session_id: &str, cwd: &str) -> Result<Vec<Message>> {
        let cwd = normalized_dir(cwd);
        // 旧版 trace 没有会话 ID：同一目录下的会话按创建时间切分时间线，
        // trace 归属于开始时间之前最近创建的那个会话
        let mut siblings: Vec<(i64, String)> =
            rows(&open_ro(&self.db())?, "SELECT id, created_at, cwd FROM sessions", [])?
                .iter()
                .filter(|s| normalized_dir(str_of(s, "cwd")) == cwd)
                .map(|s| (ts_to_ms(s.get("created_at")), text_of(s.get("id"))))
                .collect();
        siblings.sort();
        let inferred =
            |t: i64| siblings.iter().rfind(|(created, _)| *created <= t).map(|(_, id)| id.as_str());

        let mut out = Vec::new();
        let (mut seen_users, mut seen_spans) = (HashSet::new(), HashSet::new());
        for path in self.trace_files()? {
            let owner = self.trace_owner(&path)?;
            let is_mine = if owner.session_id.is_empty() {
                !cwd.is_empty()
                    && owner.workspace == cwd
                    && owner.started_at != 0
                    && inferred(owner.started_at) == Some(session_id)
            } else {
                owner.session_id == session_id
            };
            if !is_mine {
                continue;
            }
            for span in &load_trace(&path)?.1 {
                push_span(&mut out, span, &path, &mut seen_users, &mut seen_spans);
            }
        }
        out.sort_by(|a, b| a.timestamp.total_cmp(&b.timestamp));
        Ok(out)
    }
}

impl Reader for WorkBuddyReader {
    fn tool(&self) -> &'static str {
        "workbuddy"
    }

    fn visible_ids(&self) -> Result<Option<HashSet<String>>> {
        if !self.db().exists() {
            return Ok(None);
        }
        Ok(Some(id_set(&open_ro(&self.db())?, "SELECT id FROM sessions WHERE deleted_at IS NULL")?))
    }

    /// 有 transcript 时只看它；否则正文来自 traces，任何 trace 变化都要失效。
    fn signature(&self, rec: &SessionRecord) -> Vec<FileSignature> {
        let db = [self.db(), self.root.join("workbuddy.db-wal")];
        let sources = match self.transcript(&rec.session_id) {
            Ok(Some(path)) => vec![path],
            _ => self.trace_files().unwrap_or_default(),
        };
        db.iter().chain(&sources).map(|p| file_signature(p)).collect()
    }

    fn scan(&self) -> Result<Scan> {
        let db = self.db();
        if !db.exists() {
            return Ok(Scan::default());
        }
        let sessions = rows(
            &open_ro(&db)?,
            "SELECT id, cwd, title, custom_title, created_at, updated_at, model \
             FROM sessions WHERE deleted_at IS NULL ORDER BY updated_at DESC",
            [],
        )?;
        let mut records = Vec::new();
        for s in &sessions {
            let session_id = text_of(s.get("id"));
            let checkpoints = sorted_dir(&self.root.join("changes-detail").join(&session_id))?;
            let n_checkpoints = checkpoints.iter().filter(|p| {
                let name = file_name(p);
                name.starts_with("cd_") && name.ends_with(".json")
            });
            let (custom, title) = (str_of(s, "custom_title"), str_of(s, "title"));
            let mut rec = SessionRecord {
                tool: self.tool().into(),
                title: or_untitled(clip(first_of(&[custom, title]), 60)),
                cwd: str_of(s, "cwd").into(),
                file_path: db.display().to_string(),
                started_at: ts_to_ms(s.get("created_at")),
                updated_at: ts_to_ms(s.get("updated_at")),
                size_bytes: file_size(&db)?,
                extra: Map::from_iter([
                    ("model".into(), str_of(s, "model").into()),
                    ("n_checkpoints".into(), n_checkpoints.count().into()),
                    ("tool_count_status".into(), "unknown".into()),
                    ("deleted".into(), false.into()),
                ]),
                session_id,
                ..Default::default()
            };
            if let Some(path) = self.transcript(&rec.session_id)? {
                let meta = transcript_meta(&path)?;
                rec.extra.insert("source".into(), "transcript".into());
                rec.extra.insert("file_path".into(), path.display().to_string().into());
                rec.size_bytes = file_size(&path)?;
                if !meta.cwd.is_empty() {
                    rec.cwd = meta.cwd;
                }
                // 优先级：用户自定义标题 > transcript 的 AI 标题 > 数据库标题 > 首条用户消息
                let found =
                    if title.is_empty() { first_of(&[&meta.title, &meta.first_user]) } else { &meta.title };
                if custom.is_empty() && !found.is_empty() {
                    rec.title = clip(found, 60);
                }
                if !meta.model.is_empty() {
                    rec.extra.insert("model".into(), meta.model.into());
                }
                if meta.n_messages + meta.n_tool_calls > 0 {
                    rec.n_messages = meta.n_messages;
                    rec.n_tool_calls = meta.n_tool_calls;
                    rec.extra.insert("tool_count_status".into(), "known".into());
                }
                if meta.updated_at != 0 {
                    rec.extra.insert("content_updated_at".into(), meta.updated_at.into());
                }
            }
            records.push(rec);
        }
        Ok(Scan { records, errors: Vec::new() })
    }

    /// 缺少任何正文来源时显式报错，不伪造会话。
    fn read_messages(&self, rec: &SessionRecord) -> Result<Vec<Message>> {
        let sql = "SELECT cwd FROM sessions WHERE id = ? AND deleted_at IS NULL";
        let sessions = rows(&open_ro(&self.db())?, sql, [&rec.session_id])?;
        let Some(session) = sessions.first() else { return Ok(Vec::new()) };
        if let Some(path) = self.transcript(&rec.session_id)? {
            let msgs = transcript_messages(&path)?;
            if !msgs.is_empty() {
                return Ok(msgs);
            }
        }
        let msgs = self.messages_from_traces(&rec.session_id, str_of(session, "cwd"))?;
        if msgs.is_empty() {
            bail!("本地没有可归属的 WorkBuddy 会话正文（transcript 与 trace 均缺失）");
        }
        Ok(msgs)
    }
}

/// content 兼容字符串 / OpenAI content 数组 / 其他形态，拼出完整文本。
fn full_text(content: &Value) -> String {
    let Value::Array(blocks) = content else { return text_of(Some(content)) };
    let part = |b: &Value| if b.is_object() { text_of(b.get("text")) } else { text_of(Some(b)) };
    blocks.iter().map(part).collect::<Vec<_>>().join("\n")
}

// ---------------------------------------------------------------- transcript

/// transcript 中 role=user 行的真人输入；系统注入返回空串。
fn user_text(o: &Value) -> String {
    let text = full_text(&o["content"]);
    let text = text.trim();
    if let Some(query) = USER_QUERY.captures(text) {
        return query[1].trim().into();
    }
    if SKIP_PREFIXES.iter().any(|p| text.starts_with(p)) { String::new() } else { text.into() }
}

/// 只统计与归属信息，不构造消息，便于扫描快速跑完。
fn transcript_meta(path: &Path) -> Result<TranscriptMeta> {
    let mut meta = TranscriptMeta::default();
    for_each_jsonl(path, |o| {
        if meta.cwd.is_empty() {
            meta.cwd = str_of(&o, "cwd").into();
        }
        let ts = ts_to_ms(o.get("timestamp"));
        if ts != 0 {
            meta.updated_at = ts;
        }
        match (str_of(&o, "type"), str_of(&o, "role")) {
            ("message", "user") => {
                let text = user_text(&o);
                if !text.is_empty() {
                    meta.n_messages += 1;
                    if meta.first_user.is_empty() {
                        meta.first_user = text;
                    }
                }
            }
            ("message", "assistant") => {
                if !full_text(&o["content"]).trim().is_empty() {
                    meta.n_messages += 1;
                }
                let model = str_of(&o["providerData"], "model");
                if !model.is_empty() {
                    meta.model = model.into();
                }
            }
            ("function_call", _) => meta.n_tool_calls += 1,
            ("ai-title" | "custom-title", _) => {
                let title = first_of(&[str_of(&o, "title"), str_of(&o, "customTitle")]);
                if !title.is_empty() {
                    meta.title = title.into();
                }
            }
            _ => {}
        }
        Ok(())
    })?;
    Ok(meta)
}

fn transcript_messages(path: &Path) -> Result<Vec<Message>> {
    let mut out = Vec::new();
    for_each_jsonl(path, |o| {
        let base = Message {
            role: Role::Assistant,
            message_id: text_of(o.get("id")),
            source: path.display().to_string(),
            timestamp: ts_to_ms(o.get("timestamp")) as f64 / 1000.0,
            ..Default::default()
        };
        let tool = |kind| Message {
            kind,
            tool_name: str_of(&o, "name").into(),
            call_id: text_of(o.get("callId")),
            ..base.clone()
        };
        let text = || full_text(&o["content"]).trim().to_string();
        let msg = match (str_of(&o, "type"), str_of(&o, "role")) {
            ("message", "user") => Message { role: Role::User, text: user_text(&o), ..base },
            ("message", "assistant") => Message { text: text(), ..base },
            ("reasoning", _) => Message { kind: Kind::Thinking, text: text(), ..base },
            ("function_call", _) => {
                Message { tool_args: text_of(o.get("arguments")), ..tool(Kind::ToolCall) }
            }
            ("function_call_result", _) => {
                let output = &o["output"];
                let tool_output = match output {
                    Value::String(s) => s.clone(),
                    _ => match str_of(output, "text") {
                        "" => full_text(&output["content"]),
                        text => text.into(),
                    },
                };
                Message { tool_output, ..tool(Kind::ToolResult) }
            }
            _ => return Ok(()),
        };
        if matches!(msg.kind, Kind::ToolCall | Kind::ToolResult) || !msg.text.is_empty() {
            out.push(msg);
        }
        Ok(())
    })?;
    Ok(out)
}

// ---------------------------------------------------------------- traces

/// 读取 trace 文件，返回 (trace 元数据, 按开始时间排序的 span)。
///
/// 兼容两种落盘格式：整份 JSON 对象（trace_*.json），以及逐行事件流（trace_*.jsonl，
/// 其中 span_start / span_end 事件携带 span，只取已结束的 span_end 避免重复）。
fn load_trace(path: &Path) -> Result<(Value, Vec<Value>)> {
    let (mut trace, mut spans) = (Value::Null, Vec::new());
    if file_name(path).ends_with(".jsonl") {
        for_each_jsonl(path, |mut event| {
            match str_of(&event, "type") {
                "trace_start" => trace = event["trace"].take(),
                "span_end" if event["span"].is_object() => spans.push(event["span"].take()),
                _ => {}
            }
            Ok(())
        })?;
    } else {
        let context = || format!("无法读取 WorkBuddy trace: {}", path.display());
        let raw = std::fs::read(path).with_context(context)?;
        let mut doc = json::parse(String::from_utf8_lossy(&raw).as_bytes()).with_context(context)?;
        trace = doc.get_mut("trace").map(Value::take).unwrap_or_default();
        spans = array_of(&doc, "spans").iter().filter(|s| s.is_object()).cloned().collect();
    }
    spans.sort_by_cached_key(|s| text_of(s.get("startedAt")));
    Ok((trace, spans))
}

/// trace 所属工作区：取首个 generation 输入里 user 上下文的 "Workspace Folder:"。
fn trace_workspace(spans: &[Value]) -> String {
    static WORKSPACE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"Workspace Folder:\s*([^\n]+)").unwrap());
    spans
        .iter()
        .filter(|s| str_of(s, "type") == "generation")
        .flat_map(|s| input_items(str_of(s, "toolInput")))
        .filter(|item| str_of(item, "role") == "user")
        .find_map(|item| {
            WORKSPACE.captures(&full_text(&item["content"])).map(|m| normalized_dir(m[1].trim()))
        })
        .unwrap_or_default()
}

/// 用于比较的目录：统一斜杠、去掉末尾斜杠；Windows 上不区分大小写。
fn normalized_dir(path: &str) -> String {
    let path = path.replace('\\', "/").trim_end_matches('/').to_string();
    if cfg!(windows) { path.to_lowercase() } else { path }
}

/// 逐项解析 toolInput 的 JSON 数组；超过 100K 会被原生截断，取截断前的完整项。
fn input_items(raw: &str) -> Vec<Value> {
    let mut items = Vec::new();
    let Some(mut rest) = raw.trim().strip_prefix('[') else { return items };
    loop {
        rest = rest.trim_start_matches([' ', '\t', '\n', '\r', ',']);
        let mut stream = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
        let Some(Ok(item)) = stream.next() else { return items };
        rest = &rest[stream.byte_offset()..];
        items.push(item);
    }
}

fn push_span(
    out: &mut Vec<Message>,
    span: &Value,
    path: &Path,
    seen_users: &mut HashSet<(String, usize, String)>,
    seen_spans: &mut HashSet<String>,
) {
    let span_id = text_of(span.get("id").filter(|v| **v != "").or_else(|| span.get("spanId")));
    if !span_id.is_empty() && !seen_spans.insert(span_id.clone()) {
        return;
    }
    let base = Message {
        role: Role::Assistant,
        source: path.display().to_string(),
        turn_id: file_name(path).into(),
        timestamp: ts_to_ms(span.get("startedAt")) as f64 / 1000.0,
        ..Default::default()
    };
    match str_of(span, "type") {
        // 工具实际执行记录：输出完整，不受 generation 输入 100K 截断影响
        "function" => out.push(Message {
            kind: Kind::ToolResult,
            tool_name: first_of(&[str_of(span, "toolName"), str_of(span, "name")]).into(),
            tool_output: function_output(&text_of(span.get("toolOutput"))),
            call_id: text_of(span.get("toolCallId")),
            message_id: span_id,
            ..base
        }),
        "generation" => {
            // user 消息：input 是截至该轮的累积历史，需去重；同文出现在不同位置才是真的重复发送
            for (position, item) in input_items(str_of(span, "toolInput")).iter().enumerate() {
                if str_of(item, "role") != "user" {
                    continue;
                }
                let content = full_text(&item["content"]);
                let Some(query) = USER_QUERY.captures(&content) else { continue };
                let text = query[1].trim().to_string();
                let id = first_of(&[str_of(item, "id"), str_of(item, "message_id")]).to_string();
                let key = if id.is_empty() {
                    (id.clone(), position, text.clone())
                } else {
                    (id.clone(), 0, String::new())
                };
                if !text.is_empty() && seen_users.insert(key) {
                    out.push(Message { role: Role::User, text, message_id: id, ..base.clone() });
                }
            }
            push_response(out, str_of(span, "toolOutput"), &span_id, base);
        }
        _ => {}
    }
}

/// generation 的 toolOutput（OpenAI 响应）→ 助手正文与工具调用。来自当步响应，天然唯一。
fn push_response(out: &mut Vec<Message>, raw: &str, span_id: &str, base: Message) {
    let Ok(response) = json::parse(raw.as_bytes()) else { return };
    let items = match &response {
        Value::Array(items) => items.as_slice(),
        item => std::slice::from_ref(item),
    };
    let messages: Vec<&Value> =
        items.iter().flat_map(|item| array_of(item, "choices")).map(|choice| &choice["message"]).collect();
    let texts: Vec<String> =
        messages.iter().map(|m| full_text(&m["content"])).filter(|t| !t.trim().is_empty()).collect();
    if !texts.is_empty() {
        out.push(Message { text: texts.join("\n"), message_id: span_id.into(), ..base.clone() });
    }
    for call in messages.iter().flat_map(|m| array_of(m, "tool_calls")) {
        out.push(Message {
            kind: Kind::ToolCall,
            tool_name: str_of(&call["function"], "name").into(),
            tool_args: text_of(call["function"].get("arguments")),
            call_id: text_of(call.get("id")),
            ..base.clone()
        });
    }
}

/// function span 的 toolOutput 形如 {"content": ...}；其他形态返回原文。
fn function_output(raw: &str) -> String {
    match json::parse(raw.as_bytes()) {
        Ok(o @ Value::Object(_)) => full_text(&o["content"]),
        _ => raw.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::readers::normalize;
    use rusqlite::Connection;
    use serde_json::json;
    use std::fs;
    use tempfile::TempDir;

    fn fixture(sessions: &str) -> (TempDir, WorkBuddyReader) {
        let tmp = tempfile::tempdir().unwrap();
        let c = Connection::open(tmp.path().join("workbuddy.db")).unwrap();
        c.execute_batch(&format!(
            "CREATE TABLE sessions(id TEXT PRIMARY KEY, cwd TEXT, title TEXT, custom_title TEXT, created_at INT,
                updated_at INT, model TEXT, deleted_at INT);
             INSERT INTO sessions VALUES {sessions};"
        ))
        .unwrap();
        let reader = WorkBuddyReader::new(tmp.path());
        (tmp, reader)
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn record(id: &str) -> SessionRecord {
        SessionRecord { session_id: id.into(), ..Default::default() }
    }

    #[test]
    fn deleted_is_hidden_and_checkpoints_are_not_calls() {
        let (tmp, reader) =
            fixture("('live','/tmp','same',NULL,1,2,'m',NULL), ('dead','/tmp','same',NULL,1,2,'m',3)");
        write(&tmp.path().join("changes-detail/live/cd_1.json"), "{}");
        let records = reader.scan().unwrap().records;
        assert_eq!(records.len(), 1);
        assert_eq!((records[0].session_id.as_str(), records[0].n_tool_calls), ("live", 0));
        assert_eq!(records[0].extra["n_checkpoints"], 1);
        assert_eq!(reader.visible_ids().unwrap(), Some(HashSet::from(["live".to_string()])));
        assert!(reader.read_messages(&record("dead")).unwrap().is_empty());
        assert!(reader.read_messages(&record("live")).is_err()); // 没有正文来源：报错而非空会话
    }

    #[test]
    fn transcript_messages_and_titles() {
        let (tmp, reader) =
            fixture("('a','/w','数据库标题',NULL,1000,2000,'m',NULL), ('b','/w','',NULL,1000,2000,'m',NULL)");
        let events = [
            json!({"type": "message", "role": "user", "content": "<system-reminder>注入</system-reminder>"}),
            json!({"type": "message", "role": "user", "content": [{"type": "text", "text": "<user_query>真实问题</user_query>"}]}),
            json!({"type": "reasoning", "content": "想"}),
            json!({"type": "function_call", "name": "ls", "arguments": {"p": "."}, "callId": "c"}),
            json!({"type": "function_call_result", "name": "ls", "output": {"text": "a.txt"}, "callId": "c"}),
            json!({"type": "message", "role": "assistant", "content": "回答"}),
        ];
        let raw: String = events.iter().map(|e| format!("{e}\n")).collect();
        for id in ["a", "b"] {
            write(&tmp.path().join(format!("projects/w/{id}.jsonl")), &raw);
        }
        let titles: HashMap<_, _> =
            reader.scan().unwrap().records.into_iter().map(|r| (r.session_id, r.title)).collect();
        assert_eq!(titles["a"], "数据库标题"); // 有数据库标题时不被首条消息覆盖
        assert_eq!(titles["b"], "真实问题"); // 无标题才用首条用户消息
        let msgs = normalize(reader.read_messages(&record("a")).unwrap());
        assert_eq!(
            msgs.iter().map(|m| m.kind).collect::<Vec<_>>(),
            [Kind::Text, Kind::Thinking, Kind::ToolCall, Kind::ToolResult, Kind::Text,]
        );
        let chat: Vec<_> = msgs.iter().filter(|m| m.is_chat()).map(|m| m.text.as_str()).collect();
        assert_eq!(chat, ["真实问题", "回答"]);
        assert_eq!(msgs[3].tool_output, "a.txt");
    }

    fn trace(session_id: Option<&str>, span_id: &str, reply: &str) -> String {
        let output = json!({"choices": [{"message": {"content": [{"text": reply}]}}]}).to_string();
        let mut trace = json!({"startedAt": "2026-09-27T10:11:59Z"});
        if let Some(id) = session_id {
            trace["sessionId"] = id.into();
        }
        // 截断的 toolInput：只取完整项
        let input =
            r#"[{"role":"user","content":"Workspace Folder: /w/\n<user_query>问</user_query>"},{"role":"us"#;
        json!({"trace": trace, "spans": [{"spanId": span_id, "sessionId": "decoy", "type": "generation",
            "startedAt": "2026-09-27T10:11:59Z", "toolInput": input, "toolOutput": output}]})
        .to_string()
    }

    #[test]
    fn traces_follow_native_identity_and_file_changes() {
        let (tmp, reader) =
            fixture("('live','',NULL,NULL,1,1,'m',NULL), ('other','',NULL,NULL,1,1,'m',NULL)");
        let path = tmp.path().join("traces/pid/trace_a.json");
        let texts = |id: &str| -> Vec<String> {
            reader.messages_from_traces(id, "").unwrap().into_iter().map(|m| m.text).collect()
        };
        write(&path, &trace(Some("live"), "a", "complete"));
        assert_eq!(texts("live"), ["问", "complete"]);
        assert!(texts("other").is_empty());
        let before = reader.signature(&record("live"));
        write(&path, &trace(Some("live"), "a", "changed and longer"));
        assert_ne!(reader.signature(&record("live")), before);
        assert_eq!(texts("live"), ["问", "changed and longer"]);
        // 每个 trace 是一轮，各有最终回答；累积历史里的同一条用户消息只出现一次
        write(&path.with_file_name("trace_b.json"), &trace(Some("live"), "b", "next reply"));
        let msgs = normalize(reader.messages_from_traces("live", "").unwrap());
        assert_eq!(msgs.iter().filter(|m| m.is_final).count(), 2);
        assert_eq!(msgs.iter().filter(|m| m.role == Role::User).count(), 1);
        // span 里的 sessionId 不能当成 trace 的归属
        fs::remove_file(path.with_file_name("trace_b.json")).unwrap();
        write(&path, &trace(None, "a", "x"));
        assert!(texts("live").is_empty());
    }

    #[test]
    fn old_traces_are_attributed_by_directory_and_time() {
        // 2026-09-27T10:11:59Z = 1790503919 秒；会话 b 在 trace 开始前最近创建
        let (tmp, reader) = fixture(
            "('a','/w',NULL,NULL,1790500000,1,'m',NULL), ('b','/w',NULL,NULL,1790503000,1,'m',NULL),
             ('c','/w',NULL,NULL,1790509999,1,'m',NULL), ('d','/x',NULL,NULL,1790503001,1,'m',NULL)",
        );
        write(&tmp.path().join("traces/pid/trace_a.json"), &trace(None, "a", "reply"));
        for (id, cwd, n) in [("a", "/w", 0), ("b", "/w", 2), ("c", "/w", 0), ("d", "/x", 0)] {
            assert_eq!(reader.messages_from_traces(id, cwd).unwrap().len(), n, "{id}");
        }
    }

    #[test]
    fn corrupt_trace_is_reported() {
        let (tmp, reader) = fixture("('live','',NULL,NULL,1,1,'m',NULL)");
        write(&tmp.path().join("traces/pid/trace_a.json"), "{broken");
        assert!(reader.read_messages(&record("live")).is_err());
    }
}
