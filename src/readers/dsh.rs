//! 读取 DSH legacy / v3 / v4 的 zstd JSONL；原始会话始终只读。存储细节见 docs/dsh-storage-notes.md。

use std::collections::HashSet;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use indexmap::IndexMap;
use rayon::prelude::*;
use regex::Regex;
use serde_json::{Map, Value};

use super::{Reader, Scan, file_name, file_size, first_of, or_untitled, sorted_dir};
use crate::json::{self, array_of, str_of, text_of};
use crate::model::{Kind, Message, Role, SessionRecord, clip, split_think, ts_to_ms};

/// 会话文件名，从旧到新；同一目录只用最新的一个。
const VERSIONS: [&str; 3] = ["session.jsonl.zstd", "session.v3.jsonl.zstd", "session.v4.jsonl.zstd"];

/// 与其他工具的系统注入同类，不是任何人说的话：运行时上下文快照 / 工作区指令 / 收件箱拼接记录。
/// v4 桌面版把这些注入也都写成 user/message，与 v3 的 plugin / agent-instructions 一并过滤。
const NOISE_SOURCES: [&str; 7] = [
    "plugin",
    "agent-instructions",
    "runtime-context",
    "skill-catalog",
    "tool-jobs",
    "model-selection",
    "compact-checkpoint",
];
const NOISE_EVENTS: [&str; 2] = ["agent/inbox/spliced", "subagent/descriptor"];
const EVENT_PREFIXES: [&str; 4] = ["agent/", "subagent/", "goal/", "tool-workflow/"];

pub struct DshReader {
    root: PathBuf,
}

impl DshReader {
    pub fn new(home: &Path) -> Self {
        Self { root: home.join("sessions") }
    }

    /// 返回 None 表示空会话：只写了会话头 / 权限 / 沙箱等初始配置，没有任何对话或协作内容。
    fn scan_file(&self, path: &Path) -> Result<Option<SessionRecord>> {
        let mut header = Value::Null;
        let (mut title, mut label, mut model, mut first_user) =
            (String::new(), String::new(), String::new(), String::new());
        let (mut first_ts, mut last_ts) = (0, 0);
        let (mut n_messages, mut anonymous_calls, mut n_events) = (0, 0, 0);
        let mut calls = HashSet::new();
        for_each_event(path, |event| {
            let ts = match ts_to_ms(event.get("time")) {
                0 => ts_to_ms(event.get("createdAt")),
                ts => ts,
            };
            if ts != 0 {
                first_ts = if first_ts == 0 { ts } else { ts.min(first_ts) };
                last_ts = ts.max(last_ts);
            }
            let data = &event["data"];
            let mut count_call = |id: String| {
                if id.is_empty() {
                    anonymous_calls += 1;
                } else {
                    calls.insert(id);
                }
            };
            match str_of(&event, "type") {
                "session" => header = event,
                "session/title" => {
                    // 自动生成的标题偶尔带着模型的 <think>（甚至未闭合），去掉后为空就沿用其他来源
                    let (_, clean) = split_think(str_of(data, "title"));
                    if !clean.is_empty() {
                        title = clean;
                    }
                }
                "request/context" | "model/selection" if !str_of(data, "model").is_empty() => {
                    model = str_of(data, "model").into();
                }
                "subagent/descriptor" => {
                    let found = first_of(&[str_of(data, "label"), str_of(data, "description")]);
                    if !found.is_empty() {
                        label = found.into();
                    }
                }
                "user/message" if str_of(&data["source"], "kind") == "user" => {
                    let text = content_text(&data["content"]);
                    if !text.is_empty() {
                        n_messages += 1;
                        if first_user.is_empty() {
                            first_user = text;
                        }
                    }
                }
                "assistant/message" => {
                    n_messages += 1;
                    for b in array_of(&data["message"], "content") {
                        if str_of(b, "type") == "tool-call" {
                            count_call(text_of(b.get("id")));
                        }
                    }
                }
                "tool/call" => count_call(text_of(data.get("callId"))),
                "system/message" => n_events += 1,
                kind if is_event(kind) => n_events += 1,
                _ => {}
            }
            Ok(())
        })?;
        let id = str_of(&header, "id");
        if id.is_empty() {
            bail!("{}: 缺少 DSH 会话头 / ID", path.display());
        }
        let n_tool_calls = calls.len() as u64 + anonymous_calls;
        if n_messages + n_tool_calls + n_events == 0 {
            return Ok(None);
        }
        let parent = str_of(&header, "parentSession");
        // subagent 是委派出去的子任务；其他带 parentSession 的是从父会话派生（fork/seed）出来的
        let origin = match str_of(&header, "origin") {
            "" if !parent.is_empty() => "fork",
            origin => origin,
        };
        // 子任务的自动标题取自提示词开头，委派描述（label）更能说明它做什么
        let fallback = clip(&first_user, 60);
        let title = if origin == "subagent" {
            first_of(&[&label, &title, &fallback])
        } else {
            first_of(&[&title, &label, &fallback])
        };
        Ok(Some(SessionRecord {
            tool: self.tool().into(),
            session_id: id.into(),
            title: or_untitled(title.into()),
            cwd: str_of(&header, "cwd").into(),
            file_path: path.display().to_string(),
            started_at: first_ts,
            updated_at: last_ts,
            n_messages,
            n_tool_calls,
            size_bytes: file_size(path)?,
            extra: Map::from_iter([
                ("parent_session_id".into(), parent.into()),
                ("origin".into(), origin.into()),
                ("delegation_depth".into(), header.get("delegationDepth").cloned().unwrap_or(0.into())),
                ("label".into(), label.into()),
                ("model".into(), model.into()),
                ("deleted".into(), false.into()),
            ]),
        }))
    }
}

impl Reader for DshReader {
    fn tool(&self) -> &'static str {
        "dsh"
    }

    fn scan(&self) -> Result<Scan> {
        // 先选每个目录的原生最新版本，避免新版损坏时静默回退旧版
        let mut files = Vec::new();
        for project in sorted_dir(&self.root)? {
            for session in sorted_dir(&project)? {
                files.extend(VERSIONS.iter().rev().map(|name| session.join(name)).find(|p| p.exists()));
            }
        }
        let results: Vec<_> = files.par_iter().map(|p| self.scan_file(p)).collect();

        let mut errors = Vec::new();
        let mut records: IndexMap<String, SessionRecord> = IndexMap::new();
        for result in results {
            match result {
                Err(e) => errors.push(format!("{e:#}")),
                Ok(None) => {}
                Ok(Some(rec)) => {
                    let rank = |r: &SessionRecord| {
                        let name = file_name(Path::new(&r.file_path));
                        (VERSIONS.iter().position(|v| *v == name), r.updated_at, r.file_path.clone())
                    };
                    if records.get(&rec.session_id).is_none_or(|prev| rank(&rec) > rank(prev)) {
                        records.insert(rec.session_id.clone(), rec);
                    }
                }
            }
        }
        Ok(Scan { records: records.into_values().collect(), errors })
    }

    fn read_messages(&self, rec: &SessionRecord) -> Result<Vec<Message>> {
        let mut out = Vec::new();
        let mut calls = HashSet::new();
        let (mut turn, mut starts, mut number) = (String::new(), 0, 0);
        for_each_event(Path::new(&rec.file_path), |event| {
            let kind = str_of(&event, "type");
            let data = &event["data"];
            if kind == "turn/start" {
                // 同一轮次号可能被重新开始（重试），用启动序号区分，避免两次尝试被当成一轮
                starts += 1;
                turn = format!("{}#{starts}", text_of(data.get("turn")));
            }
            let native = data.get("message").filter(|m| m.is_object()).unwrap_or(data);
            let native_id = [native.get("id"), event.get("seq")]
                .into_iter()
                .map(text_of)
                .find(|id| !id.is_empty())
                .unwrap_or_else(|| number.to_string());
            number += 1;
            let step = data.get("step").map(|s| format!(":step:{}", text_of(Some(s)))).unwrap_or_default();
            let base = Message {
                timestamp: ts_to_ms(event.get("time")) as f64 / 1000.0,
                turn_id: if turn.is_empty() { text_of(data.get("turn")) } else { turn.clone() },
                source: format!("{kind}{step}"),
                message_id: native_id.clone(),
                ..Default::default()
            };
            match kind {
                "user/message" => out.extend(user_message(data, base)),
                "assistant/message" | "tool/call" | "tool/result" | "system/message" => {
                    let single;
                    let blocks = match (kind, array_of(native, "content")) {
                        ("tool/call", _) => {
                            let mut call = data.clone();
                            call["type"] = "tool-call".into();
                            call["id"] = data["callId"].clone();
                            single = [call];
                            &single[..]
                        }
                        ("tool/result", []) if data.get("output").is_some() => {
                            single = [serde_json::json!({
                                "type": "tool-result", "content": data["output"], "toolCallId": data["callId"],
                            })];
                            &single[..]
                        }
                        (_, blocks) => blocks,
                    };
                    for (index, block) in blocks.iter().enumerate() {
                        let base = Message {
                            role: Role::Assistant,
                            message_id: format!("{native_id}:{index}"),
                            ..base.clone()
                        };
                        out.extend(block_message(block, kind == "system/message", base, &mut calls));
                    }
                }
                _ if is_event(kind) => {
                    let (text, link) = describe(kind, data);
                    out.push(Message { role: Role::System, kind: Kind::Event, text, link, ..base });
                }
                _ => {}
            }
            Ok(())
        })?;
        Ok(out)
    }
}

/// 流式解压逐行解析；损坏记录必须向调用方报告。
fn for_each_event(path: &Path, handle: impl FnMut(Value) -> Result<()>) -> Result<()> {
    let name = path.display().to_string();
    let file = File::open(path).with_context(|| name.clone())?;
    let decoder = zstd::Decoder::new(file).with_context(|| name.clone())?;
    json::for_each_line(BufReader::with_capacity(1 << 20, decoder), &name, handle)
}

fn is_event(kind: &str) -> bool {
    EVENT_PREFIXES.iter().any(|p| kind.starts_with(p)) && !NOISE_EVENTS.contains(&kind)
}

fn user_message(data: &Value, base: Message) -> Option<Message> {
    static UUID: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").unwrap());
    let from = str_of(&data["source"], "kind");
    let text = content_text(&data["content"]);
    if NOISE_SOURCES.contains(&from) || text.is_empty() {
        return None;
    }
    let source = format!("{}:{from}", base.source);
    if from == "user" {
        return Some(Message { text, source, ..base });
    }
    // 子任务回报 / 主任务来信等：关联到发送方会话，前端可跳转
    let link = match str_of(&data["source"], "senderSessionId") {
        "" => {
            let head: String = text.chars().take(300).collect();
            UUID.find(&head).map(|m| m.as_str().to_string()).unwrap_or_default()
        }
        id => id.into(),
    };
    Some(Message { role: Role::System, kind: Kind::Event, text, link, source, ..base })
}

fn block_message(
    block: &Value,
    is_system: bool,
    base: Message,
    calls: &mut HashSet<String>,
) -> Option<Message> {
    match str_of(block, "type") {
        kind @ ("text" | "reasoning") => Some(Message {
            kind: match kind {
                _ if is_system => Kind::Event,
                "reasoning" => Kind::Thinking,
                _ => Kind::Text,
            },
            text: str_of(block, "text").into(),
            ..base
        }),
        "tool-call" => {
            // 同一调用会先后出现在 assistant/message 与 tool/call 中
            let call_id = text_of(block.get("id"));
            if !call_id.is_empty() && !calls.insert(call_id.clone()) {
                return None;
            }
            Some(Message {
                kind: Kind::ToolCall,
                call_id,
                tool_name: str_of(block, "name").into(),
                tool_args: text_of(block.get("arguments")),
                ..base
            })
        }
        "tool-result" => Some(Message {
            kind: Kind::ToolResult,
            call_id: text_of(block.get("toolCallId")),
            tool_output: match &block["content"] {
                content @ Value::Array(_) => content_text(content),
                content => text_of(Some(content)),
            },
            ..base
        }),
        _ => None,
    }
}

/// 协作事件 → (一句话说明, 关联会话 ID)。未知事件保留原始 JSON，不丢信息。
fn describe(kind: &str, d: &Value) -> (String, String) {
    let child = str_of(d, "childId");
    match kind {
        "subagent/catalog" => {
            (format!("创建子任务：{}", first_of(&[str_of(d, "label"), child])), child.into())
        }
        "goal/change" => {
            let op = match str_of(d, "operation") {
                "create" => "设定",
                "update" => "更新",
                "complete" => "完成",
                "clear" => "清除",
                "" => "变化",
                other => other,
            };
            let objective = match &d["goal"] {
                goal @ Value::Object(_) => str_of(goal, "objective").to_string(),
                goal => text_of(Some(goal)),
            };
            (format!("目标{op}：{objective}"), String::new())
        }
        "tool-workflow/run-start" => (format!("工作流开始：{}", str_of(d, "name")), String::new()),
        "tool-workflow/run-end" => (format!("工作流结束：{}", str_of(d, "stopReason")), String::new()),
        "tool-workflow/agent-start" => {
            let phase = match str_of(d, "phase") {
                "" => String::new(),
                phase => format!("（{phase}）"),
            };
            (format!("工作流派发子任务：{}{phase}", str_of(d, "label")), child.into())
        }
        "tool-workflow/agent-end" => (format!("工作流子任务结束：{}", str_of(d, "outcome")), String::new()),
        _ => (text_of(Some(d)), String::new()),
    }
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => {
            let texts = blocks.iter().filter(|b| str_of(b, "type") == "text").map(|b| str_of(b, "text"));
            texts.collect::<Vec<_>>().join("\n")
        }
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use serde_json::json;
    use std::fs;
    use tempfile::TempDir;

    struct Fixture {
        tmp: TempDir,
        reader: DshReader,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let reader = DshReader::new(tmp.path());
            Self { tmp, reader }
        }

        fn write(&self, dir: &str, version: &str, events: &[Value]) -> SessionRecord {
            let raw: String = events.iter().map(|e| format!("{e}\n")).collect();
            self.write_raw(dir, version, &zstd::encode_all(raw.as_bytes(), 3).unwrap())
        }

        fn write_raw(&self, dir: &str, version: &str, raw: &[u8]) -> SessionRecord {
            let path = self.tmp.path().join(format!("sessions/project/{dir}/session{version}.jsonl.zstd"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, raw).unwrap();
            SessionRecord { file_path: path.display().to_string(), ..Default::default() }
        }

        fn scan(&self) -> BTreeMap<String, SessionRecord> {
            self.reader.scan().unwrap().records.into_iter().map(|r| (r.session_id.clone(), r)).collect()
        }

        fn read(&self, rec: &SessionRecord) -> Vec<Message> {
            self.reader.read_messages(rec).unwrap()
        }
    }

    fn head(id: &str) -> Value {
        json!({"type": "session", "id": id})
    }

    fn said(kind: &str, text: &str) -> Value {
        json!({"type": "user/message", "data": {"source": {"kind": kind}, "content": [{"type": "text", "text": text}]}})
    }

    fn reply(turn: u32, text: &str) -> Value {
        json!({"type": "assistant/message", "data": {"turn": turn, "message": {"content": [{"type": "text", "text": text}]}}})
    }

    #[test]
    fn versions_and_relationships() {
        let f = Fixture::new();
        f.write("a", "", &[head("a"), said("user", "hi")]);
        f.write("a", ".v3", &[
            json!({"type": "session", "id": "a", "origin": "subagent", "parentSession": "p", "delegationDepth": 2}),
            said("user", "hi"),
        ]);
        f.write(
            "fork",
            "",
            &[json!({"type": "session", "id": "fork", "parentSession": "p"}), said("user", "hi")],
        );
        let records = f.scan();
        assert_eq!(records.len(), 2);
        assert!(records["a"].file_path.contains(".v3."));
        assert_eq!(records["a"].extra_str("parent_session_id"), "p");
        assert_eq!(records["a"].extra["delegation_depth"], 2);
        assert_eq!(records["fork"].extra_str("origin"), "fork");
    }

    #[test]
    fn v4_is_preferred() {
        let f = Fixture::new();
        f.write("a", ".v3", &[head("a")]);
        let v4 = f.write(
            "a",
            ".v4",
            &[
                json!({"type": "session", "id": "a", "createdAt": 1000, "cwd": "/w"}),
                said("user", "hi"),
                reply(1, "v4 reply"),
            ],
        );
        let records = f.scan();
        assert_eq!(
            (records["a"].file_path.as_str(), records["a"].cwd.as_str()),
            (v4.file_path.as_str(), "/w")
        );
        assert!(f.read(&v4).iter().any(|m| m.text == "v4 reply"));
    }

    #[test]
    fn full_messages_and_unique_calls() {
        let f = Fixture::new();
        let long = "hello\n".repeat(500);
        let rec = f.write("a", "", &[
            head("a"),
            json!({"type": "turn/start", "data": {"turn": 2}}),
            said("agent", &long),
            json!({"type": "assistant/message", "seq": 2, "data": {"turn": 2, "step": 3, "message": {"id": "m", "content": [
                {"type": "tool-call", "id": "c", "name": "exec", "arguments": {"cmd": long}}]}}}),
            json!({"type": "tool/call", "seq": 3, "data": {"turn": 2, "step": 3, "callId": "c", "name": "exec", "arguments": {"cmd": long}}}),
            json!({"type": "tool/call", "seq": 4, "data": {"callId": "standalone", "name": "exec", "arguments": long}}),
            json!({"type": "tool/result", "seq": 5, "data": {"message": {"id": "r", "content": [
                {"type": "tool-result", "toolCallId": "c", "content": [{"type": "text", "text": long}]}]}}}),
            json!({"type": "goal/change", "seq": 6, "data": {"goal": long}}),
        ]);
        assert_eq!(f.scan()["a"].n_tool_calls, 2);
        let msgs = f.read(&rec);
        let calls: Vec<_> = msgs.iter().filter(|m| m.kind == Kind::ToolCall).collect();
        assert_eq!(calls.len(), 2);
        assert_eq!(json::parse(calls[0].tool_args.as_bytes()).unwrap()["cmd"], long);
        assert!(calls[0].turn_id.starts_with("2#")); // 轮次号 + 启动序号（区分重试）
        assert!(calls[0].source.contains("step:3"));
        assert_eq!(msgs.iter().find(|m| m.kind == Kind::ToolResult).unwrap().tool_output, long);
        let agent = msgs.iter().find(|m| m.source.ends_with(":agent")).unwrap();
        assert_eq!((agent.role, agent.kind, &agent.text), (Role::System, Kind::Event, &long));
        assert!(msgs.iter().any(|m| m.source.starts_with("goal/change")));
    }

    #[test]
    fn noise_is_filtered_and_children_linked() {
        let f = Fixture::new();
        let child = "11111111-2222-3333-4444-555555555555";
        let mut events = vec![head("a")];
        events.extend(NOISE_SOURCES.iter().map(|kind| said(kind, "injected")));
        events.extend([
            json!({"type": "agent/inbox/spliced", "data": {"inserted": []}}),
            json!({"type": "subagent/catalog", "data": {"childId": child, "label": "读测试"}}),
            said("agent-message", &format!("Agent {child} sent a message:\n# 报告")),
            json!({"type": "user/message", "data": {"source": {"kind": "subagent-report", "senderSessionId": "session-x"},
                "content": "done"}}),
        ]);
        let rec = f.write("a", ".v4", &events);
        let msgs = f.read(&rec);
        assert_eq!(msgs.iter().map(|m| m.link.as_str()).collect::<Vec<_>>(), [child, child, "session-x"]);
        assert_eq!(msgs[0].text, "创建子任务：读测试");
    }

    #[test]
    fn title_drops_think() {
        let f = Fixture::new();
        let title = json!({"type": "session/title", "data": {"title": "<think>The user asks: x"}});
        f.write("a", "", &[head("a"), title, said("user", "真实问题")]);
        assert_eq!(f.scan()["a"].title, "真实问题");
    }

    #[test]
    fn corruption_is_reported_without_falling_back_to_old_version() {
        let f = Fixture::new();
        f.write("a", "", &[head("a"), said("user", "hi")]);
        let broken = f.write_raw("a", ".v3", b"broken");
        f.write("b", "", &[head("b"), said("user", "hi")]);
        let scan = f.reader.scan().unwrap();
        assert_eq!(scan.records.iter().map(|r| r.session_id.as_str()).collect::<Vec<_>>(), ["b"]);
        assert!(scan.errors[0].contains(&broken.file_path));
        let bad_json = f.write_raw("c", "", &zstd::encode_all(&b"{bad}\n"[..], 3).unwrap());
        assert!(f.reader.read_messages(&bad_json).is_err());
    }

    #[test]
    fn unfinished_frame_keeps_complete_lines() {
        // 对方正在写入：zstd 帧尚未收尾，末行可能只写了一半
        use std::io::Write;
        let f = Fixture::new();
        let mut encoder = zstd::Encoder::new(Vec::new(), 3).unwrap();
        write!(encoder, "{}\n{}\n{{\"type\": \"us", head("a"), said("user", "hi")).unwrap();
        encoder.flush().unwrap();
        let rec = f.write_raw("a", "", encoder.get_ref());
        assert_eq!(f.scan()["a"].title, "hi");
        assert_eq!(f.read(&rec).len(), 1);
    }

    #[test]
    fn restarted_turns_are_distinct() {
        let f = Fixture::new();
        let start = json!({"type": "turn/start", "data": {"turn": 1}});
        let rec = f.write(
            "a",
            "",
            &[
                head("a"),
                json!({"type": "subagent/descriptor", "data": {"label": "reader"}}),
                start.clone(),
                reply(1, "first"),
                start,
                reply(1, "second"),
            ],
        );
        let msgs = f.read(&rec);
        assert_eq!(msgs.len(), 2);
        assert_ne!(msgs[0].turn_id, msgs[1].turn_id);
        assert_eq!(f.scan()["a"].extra_str("label"), "reader");
    }

    #[test]
    fn blank_session_is_skipped_but_event_only_is_kept() {
        let f = Fixture::new();
        f.write(
            "blank",
            ".v4",
            &[
                head("blank"),
                json!({"type": "permission/preset", "data": {"preset": "workspace-write"}}),
                json!({"type": "session/end-seed", "data": {}}),
            ],
        );
        f.write(
            "evt",
            ".v4",
            &[head("evt"), json!({"type": "subagent/catalog", "data": {"childId": "c", "label": "读文件"}})],
        );
        assert_eq!(f.scan().into_keys().collect::<Vec<_>>(), ["evt"]);
    }
}
