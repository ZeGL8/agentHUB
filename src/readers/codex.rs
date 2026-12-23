//! Codex (Desktop/CLI) 会话读取器。
//!
//! 存储位置：
//!   ~/.codex/sessions/YYYY/MM/DD/rollout-<ts>-<uuid>.jsonl   （活跃）
//!   ~/.codex/archived_sessions/rollout-*.jsonl               （归档）
//!   ~/.codex/session_index.jsonl                             （id → 标题索引）
//!
//! rollout 格式：
//!   首行 type=session_meta（payload 含 cwd / originator / model）
//!   type=response_item：payload.type = message / function_call / function_call_output
//!   message 的 role=user 时 content 数组 [{type:input_text, text}]，
//!   其中 <environment_context> / <permissions 等开头的是系统注入，需过滤。
//!
//! 新版 Codex 还把每个线程的条目投影到 ~/.codex/thread_history_1.sqlite（thread_items，
//! 每条一个类型化 JSON）。rollout 文件被清理后线程仍在 state_5.sqlite 中可见，此时从这里读取。

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use indexmap::IndexMap;
use rayon::prelude::*;
use serde_json::{Map, Value};
use walkdir::WalkDir;

use super::sqlite::{has_table, open_ro, rows};
use super::{Reader, Scan, file_name, file_size, first_of, for_each_jsonl, or_untitled};
use crate::json::{self, array_of, str_of, text_of};
use crate::model::{Kind, Message, Role, SessionRecord, clip, ts_to_ms};

/// thread_history 中算作工具调用的条目类型
const TOOL_ITEMS: [&str; 8] = [
    "commandExecution",
    "fileChange",
    "mcpToolCall",
    "webSearch",
    "dynamicToolCall",
    "imageView",
    "imageGeneration",
    "collabAgentToolCall",
];

/// 系统注入的用户上下文（不是真实用户说的话）
const INJECT_PREFIXES: [&str; 13] = [
    "<environment_context>",
    "<permissions",
    "<user_instructions>",
    "<turn_context>",
    "<AGENTS",
    "<sandbox",
    "<runtime",
    "<recommended_plugins>",
    "# AGENTS.md instructions",
    "<turn_aborted>",
    "<in-app-browser-context",
    "<skill>",
    "# In app browser:",
];

pub struct CodexReader {
    root: PathBuf,
}

impl CodexReader {
    pub fn new(home: &Path) -> Self {
        Self { root: home.into() }
    }

    fn history_db(&self) -> PathBuf {
        self.root.join("thread_history_1.sqlite")
    }

    /// 线程表中的 ID → rollout 路径；库不存在或尚未回填完成时不作为依据。
    fn live_threads(&self) -> Result<Option<HashMap<String, String>>> {
        let db = self.root.join("state_5.sqlite");
        if !db.exists() {
            return Ok(None);
        }
        let conn = open_ro(&db)?;
        if !has_table(&conn, "threads")? || !has_table(&conn, "backfill_state")? {
            return Ok(None);
        }
        let state = rows(&conn, "SELECT status FROM backfill_state LIMIT 1", [])?;
        if state.first().is_none_or(|s| s["status"] != "complete") {
            return Ok(None);
        }
        let threads = rows(&conn, "SELECT id, rollout_path FROM threads", [])?;
        Ok(Some(threads.iter().map(|t| (text_of(t.get("id")), text_of(t.get("rollout_path")))).collect()))
    }

    /// state_5.sqlite 中各线程的元数据（标题、目录、时间、模型、父线程）。
    fn thread_meta(&self) -> Result<HashMap<String, Value>> {
        let db = self.root.join("state_5.sqlite");
        if !db.exists() {
            return Ok(HashMap::new());
        }
        let threads = rows(&open_ro(&db)?, "SELECT * FROM threads", [])?;
        Ok(threads.into_iter().map(|t| (text_of(t.get("id")), t)).collect())
    }

    fn title_index(&self) -> Result<HashMap<String, String>> {
        let path = self.root.join("session_index.jsonl");
        let mut titles = HashMap::new();
        if path.exists() {
            for_each_jsonl(&path, |o| {
                let (id, name) = (str_of(&o, "id"), str_of(&o, "thread_name"));
                if !id.is_empty() && !name.is_empty() {
                    titles.insert(id.into(), name.into());
                }
                Ok(())
            })?;
        }
        Ok(titles)
    }

    fn rollout_files(&self) -> Result<Vec<PathBuf>> {
        let mut files = BTreeSet::new();
        for (dir, depth) in [("sessions", usize::MAX), ("archived_sessions", 1)] {
            let dir = self.root.join(dir);
            if !dir.is_dir() {
                continue;
            }
            for entry in WalkDir::new(&dir).max_depth(depth) {
                let path = entry.with_context(|| dir.display().to_string())?.into_path();
                let name = file_name(&path);
                if name.starts_with("rollout-") && name.ends_with(".jsonl") {
                    files.insert(path);
                }
            }
        }
        Ok(files.into_iter().collect())
    }

    fn scan_file(&self, path: &Path, titles: &HashMap<String, String>) -> Result<SessionRecord> {
        let mut rec = SessionRecord {
            tool: self.tool().into(),
            file_path: path.display().to_string(),
            size_bytes: file_size(path)?,
            ..Default::default()
        };
        let (mut first_user, mut model) = (String::new(), String::new());
        for_each_jsonl(path, |o| {
            let ts = ts_to_ms(o.get("timestamp"));
            if ts != 0 {
                rec.updated_at = ts;
                if rec.started_at == 0 {
                    rec.started_at = ts;
                }
            }
            let p = &o["payload"];
            match (str_of(&o, "type"), str_of(p, "type")) {
                ("session_meta", _) => {
                    rec.session_id = first_of(&[str_of(p, "session_id"), str_of(p, "id")]).into();
                    rec.cwd = str_of(p, "cwd").into();
                }
                // 取最后使用的模型
                ("turn_context", _) if !str_of(p, "model").is_empty() => model = str_of(p, "model").into(),
                (_, "message") => match str_of(p, "role") {
                    "user" => {
                        if let Some(text) = user_text(p) {
                            rec.n_messages += 1;
                            if first_user.is_empty() {
                                first_user = text;
                            }
                        }
                    }
                    "assistant" => rec.n_messages += 1,
                    _ => {}
                },
                (_, "function_call" | "custom_tool_call") => rec.n_tool_calls += 1,
                _ => {}
            }
            Ok(())
        })?;
        if rec.session_id.is_empty() {
            rec.session_id = file_name(path).trim_start_matches("rollout-").trim_end_matches(".jsonl").into();
        }
        rec.title = match titles.get(&rec.session_id) {
            Some(title) => title.clone(),
            None => or_untitled(clip(&first_user, 60)),
        };
        if !model.is_empty() {
            rec.extra.insert("model".into(), model.into());
        }
        Ok(rec)
    }

    /// rollout 文件已不存在、但 thread_history 中有条目的线程。
    fn history_records(
        &self,
        meta: &HashMap<String, Value>,
        skip: &IndexMap<String, SessionRecord>,
    ) -> Result<Vec<SessionRecord>> {
        let db = self.history_db();
        if !db.exists() {
            return Ok(Vec::new());
        }
        let groups = rows(
            &open_ro(&db)?,
            "SELECT thread_id, item_type, count(*) AS n, sum(length(item_json)) AS size, \
             min(created_at_ms) AS first, max(created_at_ms) AS last \
             FROM thread_items GROUP BY thread_id, item_type",
            [],
        )?;
        let mut records: IndexMap<String, SessionRecord> = IndexMap::new();
        for g in &groups {
            let id = text_of(g.get("thread_id"));
            // 不在线程表里的视为已被 Codex 删除
            let Some(m) = meta.get(&id).filter(|_| !skip.contains_key(&id)) else { continue };
            let int = |v: &Value, key: &str| v.get(key).and_then(Value::as_i64).unwrap_or(0);
            let rec = records.entry(id.clone()).or_insert_with(|| {
                let title = first_of(&[str_of(m, "name"), str_of(m, "title")]);
                let title =
                    if title.is_empty() { clip(str_of(m, "first_user_message"), 60) } else { title.into() };
                SessionRecord {
                    tool: self.tool().into(),
                    session_id: id,
                    title: or_untitled(title),
                    cwd: str_of(m, "cwd").into(),
                    file_path: db.display().to_string(),
                    updated_at: int(m, "updated_at_ms"),
                    extra: Map::from_iter([
                        ("model".into(), str_of(m, "model").into()),
                        ("read_by_id".into(), true.into()),
                        ("visibility_source".into(), "thread_history".into()),
                    ]),
                    ..Default::default()
                }
            });
            let (n, first) = (int(g, "n") as u64, int(g, "first"));
            match str_of(g, "item_type") {
                "userMessage" | "agentMessage" => rec.n_messages += n,
                t if TOOL_ITEMS.contains(&t) => rec.n_tool_calls += n,
                _ => {}
            }
            rec.size_bytes += int(g, "size") as u64;
            rec.updated_at = rec.updated_at.max(int(g, "last"));
            rec.started_at = match int(m, "created_at_ms") {
                0 if rec.started_at == 0 => first,
                0 => rec.started_at.min(first),
                created => created,
            };
        }
        Ok(records.into_values().collect())
    }

    fn read_history(&self, thread_id: &str) -> Result<Vec<Message>> {
        let items = rows(
            &open_ro(&self.history_db())?,
            "SELECT turn_id, item_json, created_at_ms FROM thread_items WHERE thread_id = ? \
             ORDER BY rollout_ordinal, created_at_ms",
            [thread_id],
        )?;
        if items.is_empty() {
            bail!("thread_history 中没有线程 {thread_id}");
        }
        let mut out = Vec::new();
        for item in &items {
            let body = json::parse(str_of(item, "item_json").as_bytes())
                .with_context(|| format!("thread_history 线程 {thread_id} 的条目损坏"))?;
            let ms = item["created_at_ms"].as_i64().unwrap_or(0);
            push_history_item(&mut out, &body, str_of(item, "turn_id"), ms as f64 / 1000.0);
        }
        Ok(out)
    }
}

impl Reader for CodexReader {
    fn tool(&self) -> &'static str {
        "codex"
    }

    fn visible_ids(&self) -> Result<Option<HashSet<String>>> {
        Ok(self.live_threads()?.map(|live| live.into_keys().collect()))
    }

    fn scan(&self) -> Result<Scan> {
        let titles = self.title_index()?;
        let live = self.live_threads()?;
        let files = self.rollout_files()?;
        let results: Vec<_> = files.par_iter().map(|p| self.scan_file(p, &titles)).collect();

        let mut errors = Vec::new();
        let mut records: IndexMap<String, SessionRecord> = IndexMap::new();
        let source = if live.is_some() { "state_threads" } else { "rollout_files_unverified" };
        for result in results {
            let mut rec = match result {
                Ok(rec) => rec,
                Err(e) => {
                    errors.push(format!("{e:#}"));
                    continue;
                }
            };
            let preferred = match &live {
                Some(live) => match live.get(&rec.session_id) {
                    Some(path) => path.as_str(),
                    None => continue, // 已在 Codex 中删除
                },
                None => "",
            };
            let rank = |r: &SessionRecord| (r.file_path == preferred, r.updated_at, r.size_bytes);
            if records.get(&rec.session_id).is_none_or(|prev| rank(&rec) > rank(prev)) {
                rec.extra.insert("visibility_source".into(), source.into());
                records.insert(rec.session_id.clone(), rec);
            }
        }

        let meta = self.thread_meta()?;
        let history = self.history_records(&meta, &records)?;
        let mut records: Vec<_> = records.into_values().chain(history).collect();
        for r in &mut records {
            // 子代理线程挂到父线程下（与 DSH 共用任务树）
            let Some(m) = meta.get(&r.session_id).filter(|m| m["thread_source"] == "subagent") else {
                continue;
            };
            let label = first_of(&[str_of(m, "agent_nickname"), str_of(m, "agent_path")]);
            r.extra.insert("origin".into(), "subagent".into());
            r.extra.insert("parent_session_id".into(), parent_thread(m).into());
            r.extra.insert("label".into(), label.into());
        }
        Ok(Scan { records, errors })
    }

    fn read_messages(&self, rec: &SessionRecord) -> Result<Vec<Message>> {
        if rec.extra_flag("read_by_id") {
            return self.read_history(&rec.session_id);
        }
        let mut out = Vec::new();
        for_each_jsonl(Path::new(&rec.file_path), |o| {
            if str_of(&o, "type") == "response_item" {
                let ts = ts_to_ms(o.get("timestamp")) as f64 / 1000.0;
                out.extend(response_item(&o["payload"], ts, &rec.file_path));
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// 线程的 source 列是 JSON（子代理）或普通文本（如 vscode）。
fn parent_thread(meta: &Value) -> String {
    json::parse(str_of(meta, "source").as_bytes())
        .map(|s| str_of(&s["subagent"]["thread_spawn"], "parent_thread_id").to_string())
        .unwrap_or_default()
}

fn response_item(p: &Value, timestamp: f64, source: &str) -> Option<Message> {
    let base = Message {
        role: Role::Assistant,
        timestamp,
        message_id: text_of(p.get("id")),
        call_id: text_of(p.get("call_id")),
        source: source.into(),
        ..Default::default()
    };
    match (str_of(p, "type"), str_of(p, "role")) {
        ("message", "user") => user_text(p).map(|text| Message { role: Role::User, text, ..base }),
        ("message", "assistant") => {
            Some(Message { text: message_text(p), ..base }).filter(|m| !m.text.is_empty())
        }
        ("reasoning", _) => {
            // 推理正文是加密的，只有 summary 可读（常为空）
            let text = texts(p.get("summary"));
            (!text.is_empty()).then_some(Message { kind: Kind::Thinking, text, ..base })
        }
        ("function_call" | "custom_tool_call", _) => Some(Message {
            kind: Kind::ToolCall,
            tool_name: str_of(p, "name").into(),
            tool_args: text_of(p.get("arguments").or_else(|| p.get("input"))),
            ..base
        }),
        ("function_call_output" | "custom_tool_call_output", _) => {
            Some(Message { kind: Kind::ToolResult, tool_output: text_of(p.get("output")), ..base })
        }
        _ => None,
    }
}

fn message_text(p: &Value) -> String {
    let parts: Vec<_> = array_of(p, "content")
        .iter()
        .filter(|b| matches!(str_of(b, "type"), "input_text" | "output_text" | "text"))
        .map(|b| str_of(b, "text"))
        .collect();
    parts.join("\n").trim().to_string()
}

fn user_text(p: &Value) -> Option<String> {
    let text = message_text(p);
    (!text.is_empty() && !INJECT_PREFIXES.iter().any(|x| text.starts_with(x))).then_some(text)
}

/// [{text}, ...] 或字符串 → 纯文本。
fn texts(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => {
            items.iter().map(|x| str_of(x, "text")).collect::<Vec<_>>().join("\n").trim().to_string()
        }
        _ => String::new(),
    }
}

/// thread_history 的一条类型化条目 → 统一消息（工具类拆成调用 + 结果两条）。
fn push_history_item(out: &mut Vec<Message>, it: &Value, turn_id: &str, timestamp: f64) {
    let id = text_of(it.get("id"));
    let base = Message {
        role: Role::Assistant,
        timestamp,
        turn_id: turn_id.into(),
        message_id: id.clone(),
        call_id: id.clone(),
        source: "thread_history".into(),
        ..Default::default()
    };
    let text = |key: &str| text_of(it.get(key));
    let call = |name: &str, args: String| Message {
        kind: Kind::ToolCall,
        tool_name: name.into(),
        tool_args: args,
        ..base.clone()
    };
    let result = |name: &str, output: String| Message {
        kind: Kind::ToolResult,
        tool_name: name.into(),
        tool_output: output,
        message_id: format!("{id}:result"),
        ..base.clone()
    };
    let event = |text: String, link: &str, source: &str| Message {
        role: Role::System,
        kind: Kind::Event,
        text,
        link: link.into(),
        source: source.into(),
        ..base.clone()
    };
    match str_of(it, "type") {
        "userMessage" => out.push(Message { role: Role::User, text: texts(it.get("content")), ..base }),
        "agentMessage" => out.push(Message { text: text("text"), ..base }),
        "reasoning" => {
            let summary = texts(it.get("summary"));
            let text = if summary.is_empty() { texts(it.get("content")) } else { summary };
            out.push(Message { kind: Kind::Thinking, text, ..base });
        }
        "commandExecution" => {
            let mut output = text("aggregatedOutput");
            if let Some(code) = it.get("exitCode").and_then(Value::as_i64).filter(|c| *c != 0) {
                output = format!("[exit {code}]\n{output}");
            }
            out.extend([call("shell", text("command")), result("shell", output)]);
        }
        "fileChange" => {
            let paths: Vec<_> = array_of(it, "changes").iter().map(|c| str_of(c, "path")).collect();
            out.extend([call("apply_patch", paths.join("\n")), result("apply_patch", text("status"))]);
        }
        "mcpToolCall" => {
            let name = format!("{}.{}", str_of(it, "server"), str_of(it, "tool"));
            let error = text("error");
            let output = if error.is_empty() { text("result") } else { error };
            out.extend([call(&name, text("arguments")), result(&name, output)]);
        }
        "dynamicToolCall" => {
            // 内置工具没有命名空间
            let name = match (str_of(it, "namespace"), str_of(it, "tool")) {
                ("", tool) => tool.into(),
                (namespace, tool) => format!("{namespace}.{tool}"),
            };
            out.extend([call(&name, text("arguments")), result(&name, texts(it.get("contentItems")))]);
        }
        "webSearch" => out.push(call("web_search", text("query"))),
        "imageView" => out.push(call("view_image", text("path"))),
        // result 是整张图片的 base64，只保留保存路径
        "imageGeneration" => out.extend([
            call("image_generation", text("revisedPrompt")),
            result("image_generation", first_of(&[str_of(it, "savedPath"), str_of(it, "status")]).into()),
        ]),
        "collabAgentToolCall" => out.push(call(&format!("agent.{}", str_of(it, "tool")), text("prompt"))),
        "subAgentActivity" => {
            let action = match str_of(it, "kind") {
                "started" => "启动",
                other => other,
            };
            let text = format!("子代理{action}：{}", str_of(it, "agentPath"));
            out.push(event(text, str_of(it, "agentThreadId"), "codex:subagent-activity"));
        }
        "contextCompaction" => out.push(event("上下文已压缩".into(), "", "codex:context-compaction")),
        _ => {} // sleep 等无内容条目
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::readers::normalize;
    use rusqlite::Connection;
    use serde_json::json;
    use std::fs;

    fn write(path: &Path, events: &[Value]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, events.iter().map(|e| format!("{e}\n")).collect::<String>()).unwrap();
    }

    fn state_db(root: &Path, status: &str) {
        let c = Connection::open(root.join("state_5.sqlite")).unwrap();
        c.execute_batch(
            "CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT, archived INTEGER);
             CREATE TABLE backfill_state(status TEXT);",
        )
        .unwrap();
        c.execute("INSERT INTO backfill_state VALUES (?)", [status]).unwrap();
        let live = root.join("archived_sessions/rollout-live.jsonl");
        c.execute("INSERT INTO threads VALUES ('live', ?, 1)", [live.to_str().unwrap()]).unwrap();
    }

    fn meta(id: &str) -> Value {
        json!({"type": "session_meta", "payload": {"id": id}})
    }

    #[test]
    fn thread_table_keeps_archive_and_excludes_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        state_db(tmp.path(), "complete");
        for (dir, id) in
            [("sessions/2026/01/02", "dead"), ("sessions", "live"), ("archived_sessions", "live")]
        {
            write(&tmp.path().join(format!("{dir}/rollout-{id}.jsonl")), &[meta(id)]);
        }
        let reader = CodexReader::new(tmp.path());
        let records = reader.scan().unwrap().records;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].session_id, "live");
        assert!(records[0].file_path.contains("archived_sessions"));
        assert_eq!(reader.visible_ids().unwrap(), Some(HashSet::from(["live".to_string()])));
    }

    #[test]
    fn incomplete_thread_table_is_not_authority() {
        let tmp = tempfile::tempdir().unwrap();
        state_db(tmp.path(), "pending");
        write(&tmp.path().join("sessions/rollout-new.jsonl"), &[meta("new")]);
        let reader = CodexReader::new(tmp.path());
        assert_eq!(reader.visible_ids().unwrap(), None);
        assert_eq!(reader.scan().unwrap().records[0].session_id, "new");
    }

    #[test]
    fn custom_tools_are_kept_in_full_and_injections_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("c.jsonl");
        let (x, y) = ("x".repeat(900), "y".repeat(900));
        let item = |p: Value| json!({"type": "response_item", "payload": p});
        let user = |t: &str| {
            item(json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": t}]}))
        };
        write(
            &path,
            &[
                user("# AGENTS.md instructions for /x"),
                user("<recommended_plugins>\n"),
                item(json!({"type": "custom_tool_call", "name": "patch", "call_id": "call", "input": x})),
                item(json!({"type": "custom_tool_call_output", "call_id": "call", "output": y})),
            ],
        );
        let rec = SessionRecord { file_path: path.display().to_string(), ..Default::default() };
        let msgs = CodexReader::new(tmp.path()).read_messages(&rec).unwrap();
        assert_eq!(msgs.iter().map(|m| m.kind).collect::<Vec<_>>(), [Kind::ToolCall, Kind::ToolResult]);
        assert_eq!((&msgs[0].tool_args, &msgs[1].tool_output), (&x, &y));
        assert_eq!([&msgs[0].call_id, &msgs[1].call_id], ["call", "call"]);
    }

    #[test]
    fn dynamic_tool_names() {
        let name = |item: Value| {
            let mut out = Vec::new();
            push_history_item(&mut out, &item, "turn", 0.0);
            out[0].tool_name.clone()
        };
        let item = json!({"type": "dynamicToolCall", "namespace": null, "tool": "read"});
        assert_eq!(name(item), "read");
        assert_eq!(name(json!({"type": "dynamicToolCall", "namespace": "app", "tool": "read"})), "app.read");
    }

    #[test]
    fn history_threads_are_scanned_and_read() {
        let tmp = tempfile::tempdir().unwrap();
        let c = Connection::open(tmp.path().join("state_5.sqlite")).unwrap();
        c.execute_batch(
            "CREATE TABLE backfill_state (status TEXT);
             INSERT INTO backfill_state VALUES ('complete');
             CREATE TABLE threads (id TEXT, rollout_path TEXT, name TEXT, title TEXT, cwd TEXT, created_at_ms INT,
                updated_at_ms INT, model TEXT, first_user_message TEXT, thread_source TEXT, source TEXT,
                agent_nickname TEXT, agent_path TEXT);
             INSERT INTO threads VALUES
                ('p', '/gone/p', '主线程', '', '/w', 1000, 2000, 'gpt', '', 'user', 'vscode', NULL, NULL),
                ('c', '/gone/c', '', '子线程', '/w', 1500, 1600, 'gpt', '', 'subagent',
                 '{\"subagent\": {\"thread_spawn\": {\"parent_thread_id\": \"p\"}}}', 'Boole', '/root/x');",
        )
        .unwrap();
        let h = Connection::open(tmp.path().join("thread_history_1.sqlite")).unwrap();
        h.execute_batch(
            "CREATE TABLE thread_items (thread_id TEXT, turn_id TEXT, rollout_ordinal INT, created_at_ms INT,
                item_json TEXT, item_type TEXT)",
        )
        .unwrap();
        let items = [
            (
                "p",
                "t1",
                json!({"type": "userMessage", "id": "u", "content": [{"type": "text", "text": "问题"}]}),
            ),
            ("p", "t1", json!({"type": "agentMessage", "id": "a1", "text": "我先看看"})),
            (
                "p",
                "t1",
                json!({"type": "commandExecution", "id": "x", "command": "ls", "aggregatedOutput": "f", "exitCode": 1}),
            ),
            (
                "p",
                "t1",
                json!({"type": "subAgentActivity", "id": "s", "kind": "started", "agentThreadId": "c", "agentPath": "/root/x"}),
            ),
            ("p", "t1", json!({"type": "agentMessage", "id": "a2", "text": "结论"})),
            ("c", "t9", json!({"type": "agentMessage", "id": "a3", "text": "子线程结果"})),
            ("gone", "t0", json!({"type": "agentMessage", "id": "a4", "text": "线程表里已删除"})),
        ];
        for (n, (thread, turn, item)) in items.iter().enumerate() {
            h.execute(
                "INSERT INTO thread_items VALUES (?,?,?,?,?,?)",
                (thread, turn, n as i64, 1000 + n as i64, item.to_string(), str_of(item, "type")),
            )
            .unwrap();
        }

        let reader = CodexReader::new(tmp.path());
        let records: HashMap<_, _> =
            reader.scan().unwrap().records.into_iter().map(|r| (r.session_id.clone(), r)).collect();
        assert_eq!(records.len(), 2);
        let (p, c) = (&records["p"], &records["c"]);
        assert_eq!((p.title.as_str(), p.n_messages, p.n_tool_calls), ("主线程", 3, 1));
        assert_eq!((p.started_at, p.updated_at), (1000, 2000));
        assert_eq!((c.extra_str("origin"), c.extra_str("parent_session_id")), ("subagent", "p"));
        let msgs = normalize(reader.read_messages(p).unwrap());
        let chat: Vec<_> = msgs.iter().filter(|m| m.is_chat()).map(|m| m.text.as_str()).collect();
        assert_eq!(chat, ["问题", "结论"]);
        let find = |kind| msgs.iter().find(|m| m.kind == kind).unwrap();
        assert_eq!(find(Kind::Event).link, "c");
        assert!(find(Kind::ToolResult).tool_output.starts_with("[exit 1]"));
    }
}
