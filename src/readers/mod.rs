//! 读取器：每个工具一个 [`Reader`]，负责扫描会话与读取消息；[`normalize`] 统一后处理。

mod claude;
mod codex;
mod dsh;
mod hermes;
mod opencode;
mod sqlite;
mod workbuddy;

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::json;
use crate::model::{Kind, Message, Role, SessionRecord, split_think};

pub use claude::ClaudeReader;
pub use codex::CodexReader;
pub use dsh::DshReader;
pub use hermes::HermesReader;
pub use opencode::OpenCodeReader;
pub use workbuddy::WorkBuddyReader;

/// 一次扫描的结果；单个文件损坏记入 errors，不连累其他会话。
#[derive(Default)]
pub struct Scan {
    pub records: Vec<SessionRecord>,
    pub errors: Vec<String>,
}

/// 源文件的 (路径, 修改时间 ns, 大小)，任一变化即视为内容已变。
pub type FileSignature = (PathBuf, u128, u64);

pub trait Reader: Send + Sync {
    fn tool(&self) -> &'static str;

    fn scan(&self) -> Result<Scan>;

    fn read_messages(&self, rec: &SessionRecord) -> Result<Vec<Message>>;

    /// 工具自己仍显示的会话 ID；None 表示没有可靠来源，不据此过滤。
    fn visible_ids(&self) -> Result<Option<HashSet<String>>> {
        Ok(None)
    }

    /// 单个会话文件是否带有工具自己的删除标记。
    fn is_deleted(&self, _path: &Path) -> Result<bool> {
        Ok(false)
    }

    /// 消息缓存的失效依据：默认为会话文件（及 SQLite 的 -wal）。
    fn signature(&self, rec: &SessionRecord) -> Vec<FileSignature> {
        let wal = format!("{}-wal", rec.file_path);
        vec![file_signature(Path::new(&rec.file_path)), file_signature(Path::new(&wal))]
    }
}

/// 全部支持的工具，路径取自环境变量或默认位置。
pub fn all_readers() -> Vec<Box<dyn Reader>> {
    vec![
        Box::new(ClaudeReader::new(&tool_home(".claude", &["AGENTHUB_CLAUDE_HOME", "CLAUDE_CONFIG_DIR"]))),
        Box::new(CodexReader::new(&tool_home(".codex", &["AGENTHUB_CODEX_HOME", "CODEX_HOME"]))),
        Box::new(DshReader::new(&tool_home(".dsh", &["AGENTHUB_DSH_HOME"]))),
        Box::new(HermesReader::new(&tool_home(".hermes", &["AGENTHUB_HERMES_HOME"]))),
        Box::new(OpenCodeReader::new(&opencode::default_home())),
        Box::new(WorkBuddyReader::new(&tool_home(".workbuddy", &["AGENTHUB_WORKBUDDY_HOME"]))),
    ]
}

/// 工具的数据目录：依次取环境变量，否则 ~/<default>。
fn tool_home(default: &str, env_names: &[&str]) -> PathBuf {
    env_names.iter().find_map(|name| env_path(name)).unwrap_or_else(|| home_dir().join(default))
}

/// 环境变量里的路径（支持 ~ 开头）；未设置或为空时返回 None。
pub fn env_path(name: &str) -> Option<PathBuf> {
    let raw = std::env::var(name).ok().filter(|v| !v.is_empty())?;
    Some(match raw.strip_prefix('~') {
        Some("") => home_dir(),
        Some(rest) if rest.starts_with(['/', '\\']) => home_dir().join(&rest[1..]),
        _ => PathBuf::from(raw),
    })
}

pub fn home_dir() -> PathBuf {
    std::env::home_dir().expect("无法确定用户主目录")
}

/// 拆出内嵌思考、回填工具名、补全稳定身份，并标出每轮的最终回答。
pub fn normalize(msgs: Vec<Message>) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::with_capacity(msgs.len());
    for mut m in msgs {
        m.is_final = false;
        if m.kind == Kind::Text && m.role == Role::Assistant && m.text.contains("<think") {
            let (thought, visible) = split_think(&m.text);
            m.text = visible;
            if !thought.is_empty() {
                let mut thinking = Message { kind: Kind::Thinking, text: thought, ..m.clone() };
                if !thinking.message_id.is_empty() {
                    thinking.message_id.push_str(":thinking");
                }
                out.push(thinking);
            }
        }
        if matches!(m.kind, Kind::ToolCall | Kind::ToolResult) || !m.text.trim().is_empty() {
            out.push(m);
        }
    }

    // 工具结果常只带调用 ID（如 DSH）：按 call_id 回填工具名，界面上才看得出是谁的结果
    let names: HashMap<String, String> = out
        .iter()
        .filter(|m| m.kind == Kind::ToolCall && !m.call_id.is_empty())
        .map(|m| (m.call_id.clone(), m.tool_name.clone()))
        .collect();

    let mut seen: HashMap<String, usize> = HashMap::new();
    // 有原生轮次的按轮次，没有的按用户消息划分
    let mut last_by_turn: HashMap<(String, usize), usize> = HashMap::new();
    let mut turn = 0;
    for (i, m) in out.iter_mut().enumerate() {
        if m.kind == Kind::ToolResult && m.tool_name.is_empty() {
            m.tool_name = names.get(&m.call_id).cloned().unwrap_or_default();
        }
        // 内容指纹加出现次数：追加消息不会改变原有选择，同文重复发送也不会被合并。
        if m.message_id.is_empty() {
            m.message_id = fingerprint(m);
        }
        let n = seen.entry(m.message_id.clone()).or_default();
        *n += 1;
        if *n > 1 {
            m.message_id = format!("{}:{n}", m.message_id);
        }
        match (m.kind, m.role) {
            (Kind::Text, Role::User) => turn += 1,
            (Kind::Text, Role::Assistant) => {
                let inferred = if m.turn_id.is_empty() { turn } else { 0 };
                last_by_turn.insert((m.turn_id.clone(), inferred), i);
            }
            _ => {}
        }
    }
    for i in last_by_turn.into_values() {
        out[i].is_final = true;
    }
    out
}

fn fingerprint(m: &Message) -> String {
    let raw = json::to_json(&(
        m.role.as_str(),
        m.kind.as_str(),
        m.timestamp,
        &m.text,
        &m.tool_name,
        &m.tool_args,
        &m.tool_output,
        &m.call_id,
    ));
    Sha256::digest(raw.as_bytes()).iter().take(12).map(|b| format!("{b:02x}")).collect()
}

fn file_signature(path: &Path) -> FileSignature {
    let (mtime, size) = path.metadata().map_or((0, 0), |meta| {
        let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
        (mtime.map_or(0, |d| d.as_nanos()), meta.len())
    });
    (path.to_path_buf(), mtime, size)
}

fn file_size(path: &Path) -> Result<u64> {
    Ok(path.metadata().with_context(|| path.display().to_string())?.len())
}

fn for_each_jsonl(path: &Path, handle: impl FnMut(Value) -> Result<()>) -> Result<()> {
    let name = path.display().to_string();
    let file = File::open(path).with_context(|| name.clone())?;
    json::for_each_line(BufReader::with_capacity(1 << 20, file), &name, handle)
}

/// 目录下的条目，按名称排序；目录不存在时为空。
fn sorted_dir(dir: &Path) -> Result<Vec<PathBuf>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut paths = std::fs::read_dir(dir)
        .and_then(|entries| entries.map(|e| Ok(e?.path())).collect::<std::io::Result<Vec<_>>>())
        .with_context(|| dir.display().to_string())?;
    paths.sort();
    Ok(paths)
}

fn file_name(path: &Path) -> &str {
    path.file_name().and_then(|n| n.to_str()).unwrap_or("")
}

/// 首个非空字符串。
fn first_of<'a>(options: &[&'a str]) -> &'a str {
    options.iter().find(|s| !s.is_empty()).copied().unwrap_or("")
}

fn or_untitled(title: String) -> String {
    if title.is_empty() { "(无标题)".into() } else { title }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: Role, text: &str) -> Message {
        Message { role, text: text.into(), ..Default::default() }
    }

    #[test]
    fn last_reply_of_each_turn_is_final() {
        let call = Message { role: Role::Assistant, kind: Kind::ToolCall, ..Default::default() };
        let out = normalize(vec![
            msg(Role::User, "问1"),
            msg(Role::Assistant, "我先看看"),
            call,
            msg(Role::Assistant, "<think>推理</think>结论1"),
            msg(Role::User, "问2"),
            msg(Role::Assistant, ""),
            msg(Role::Assistant, "结论2"),
        ]);
        let texts = |f: fn(&Message) -> bool| -> Vec<&str> {
            out.iter().filter(|m| f(m)).map(|m| m.text.as_str()).collect()
        };
        assert_eq!(texts(Message::is_chat), ["问1", "结论1", "问2", "结论2"]);
        assert_eq!(texts(|m| m.kind == Kind::Thinking), ["推理"]);
        assert_eq!(texts(|m| m.kind == Kind::Text && m.text.is_empty()), [""; 0]);
    }

    #[test]
    fn tool_name_is_filled_from_call_id() {
        let call = Message {
            kind: Kind::ToolCall,
            tool_name: "read".into(),
            call_id: "c1".into(),
            ..Default::default()
        };
        let result = Message { kind: Kind::ToolResult, call_id: "c1".into(), ..Default::default() };
        assert_eq!(normalize(vec![call, result])[1].tool_name, "read");
    }

    #[test]
    fn native_turns_and_stable_identity() {
        let native = |turn: &str, id: &str, text: &str| Message {
            turn_id: turn.into(),
            message_id: id.into(),
            ..msg(Role::Assistant, text)
        };
        let out = normalize(vec![native("1", "a", "first"), native("2", "b", "<think>reason</think>second")]);
        let chat: Vec<_> = out.iter().filter(|m| m.is_chat()).map(|m| m.text.as_str()).collect();
        assert_eq!(chat, ["first", "second"]);
        assert_eq!(out.iter().map(|m| &m.message_id).collect::<HashSet<_>>().len(), 3);

        // 追加消息不改变已有消息的 ID；同文重复发送各有各的 ID
        let ids = |msgs| normalize(msgs).into_iter().map(|m| m.message_id).collect::<Vec<_>>();
        let one = || msg(Role::User, "one");
        let short = ids(vec![one(), msg(Role::Assistant, "two")]);
        let long = ids(vec![one(), msg(Role::Assistant, "two"), one()]);
        assert_eq!(short[..], long[..2]);
        assert_ne!(long[0], long[2]);
    }
}
