//! 统一数据模型：所有工具的会话与消息都归一到这两个结构。

use std::sync::LazyLock;

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Role {
    #[default]
    User,
    Assistant,
    System,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::System => "system",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Text,
    Thinking,
    ToolCall,
    ToolResult,
    Event,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Text => "text",
            Kind::Thinking => "thinking",
            Kind::ToolCall => "tool_call",
            Kind::ToolResult => "tool_result",
            Kind::Event => "event",
        }
    }
}

/// 一条归一化的对话消息。
#[derive(Clone, Debug, Default)]
pub struct Message {
    pub role: Role,
    pub kind: Kind,
    /// 正文（text 类消息的完整文本）
    pub text: String,
    pub tool_name: String,
    /// 工具调用参数全文
    pub tool_args: String,
    /// 工具结果全文
    pub tool_output: String,
    /// epoch 秒
    pub timestamp: f64,
    /// 该轮对话中助手的最后一条正文（对话视图 / 仅最终输出只显示它）
    pub is_final: bool,
    pub message_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub source: String,
    /// 关联的另一个会话 ID（如 DSH 子任务），前端据此提供跳转
    pub link: String,
}

impl Message {
    pub fn display_ts(&self) -> String {
        format_ms((self.timestamp * 1000.0) as i64, "%Y-%m-%d %H:%M:%S")
    }

    /// 对话视图 / 「仅最终输出」只保留：用户正文 + 每轮助手最终正文。
    pub fn is_chat(&self) -> bool {
        self.kind == Kind::Text && (self.role == Role::User || self.is_final)
    }
}

/// 消息视图：页面标签与导出模式共用。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    /// 用户 + 每轮最终回答
    Chat,
    User,
    Ai,
    Full,
}

impl View {
    pub fn keeps(self, m: &Message) -> bool {
        match self {
            View::Chat => m.is_chat(),
            View::User => m.is_chat() && m.role == Role::User,
            View::Ai => m.is_chat() && m.role != Role::User,
            View::Full => true,
        }
    }
}

/// 一条会话的索引记录。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionRecord {
    pub tool: String,
    pub session_id: String,
    pub title: String,
    pub cwd: String,
    /// 会话文件（或数据库）路径
    pub file_path: String,
    /// epoch ms
    pub started_at: i64,
    /// epoch ms
    pub updated_at: i64,
    /// 归一化消息数（user + assistant 文本）
    pub n_messages: u64,
    pub n_tool_calls: u64,
    pub size_bytes: u64,
    pub extra: Map<String, Value>,
}

impl SessionRecord {
    pub fn extra_str(&self, key: &str) -> &str {
        self.extra.get(key).and_then(Value::as_str).unwrap_or("")
    }

    pub fn extra_flag(&self, key: &str) -> bool {
        self.extra.get(key).and_then(Value::as_bool).unwrap_or(false)
    }

    pub fn updated_iso(&self) -> String {
        format_ms(self.updated_at, "%Y-%m-%d %H:%M")
    }

    pub fn started_iso(&self) -> String {
        format_ms(self.started_at, "%Y-%m-%d %H:%M")
    }

    pub fn human_size(&self) -> String {
        if self.size_bytes < 1024 {
            return format!("{}B", self.size_bytes);
        }
        let mut n = self.size_bytes as f64 / 1024.0;
        for unit in ["KB", "MB"] {
            if n < 1024.0 {
                return format!("{n:.1}{unit}");
            }
            n /= 1024.0;
        }
        format!("{n:.1}GB")
    }
}

/// epoch 毫秒 → 本地时间文本；0 表示未知，返回空串。
pub fn format_ms(ms: i64, fmt: &str) -> String {
    match Local.timestamp_millis_opt(ms).single() {
        Some(t) if ms != 0 => t.format(fmt).to_string(),
        _ => String::new(),
    }
}

/// 把各种时间戳（秒 / 毫秒 / ISO 字符串）统一成 epoch 毫秒；无法识别时为 0。
pub fn ts_to_ms(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().map_or(0, number_to_ms),
        Some(Value::String(s)) => {
            iso_to_ms(s).or_else(|| s.trim().parse().ok().map(number_to_ms)).unwrap_or(0)
        }
        _ => 0,
    }
}

fn number_to_ms(n: f64) -> i64 {
    if n > 1e12 { n as i64 } else { (n * 1000.0) as i64 }
}

fn iso_to_ms(s: &str) -> Option<i64> {
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Some(t.timestamp_millis());
    }
    // 不带时区的时间按本地时间理解
    let naive = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f"))
        .ok()
        .or_else(|| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()?.and_hms_opt(0, 0, 0))?;
    Some(Local.from_local_datetime(&naive).earliest()?.timestamp_millis())
}

/// 把正文里内嵌的 <think>…</think> 拆出来，返回 (思考, 可见正文)。未闭合的标签视为思考到结尾。
pub fn split_think(text: &str) -> (String, String) {
    static OPEN: LazyLock<Regex> = LazyLock::new(|| Regex::new("<(think|thinking)>").unwrap());
    let (mut thoughts, mut visible, mut rest) = (Vec::new(), String::new(), text);
    while let Some(open) = OPEN.captures(rest) {
        let tag = open.get(0).unwrap();
        visible.push_str(&rest[..tag.start()]);
        let body = &rest[tag.end()..];
        let close = format!("</{}>", &open[1]);
        let (thought, after) = body.split_once(close.as_str()).unwrap_or((body, ""));
        if !thought.trim().is_empty() {
            thoughts.push(thought.trim());
        }
        rest = after;
    }
    visible.push_str(rest);
    (thoughts.join("\n\n"), visible.trim().to_string())
}

/// 压平空白并截断，用于标题等摘要展示。
pub fn clip(s: &str, n: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= n {
        return flat;
    }
    flat.chars().take(n - 1).chain(['…']).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn timestamps_in_all_units() {
        let ms = |v: Value| ts_to_ms(Some(&v));
        assert_eq!(ms(json!("2026-04-27T13:23:35.712Z")), 1_777_296_215_712);
        assert_eq!(ms(json!("2026-04-27T21:23:35.712+08:00")), 1_777_296_215_712);
        assert_eq!(ms(json!(1_777_296_215)), 1_777_296_215_000);
        assert_eq!(ms(json!(1_777_296_215_712_i64)), 1_777_296_215_712);
        assert_eq!(ms(json!("1777296215")), 1_777_296_215_000);
        assert_eq!(ms(json!("昨天")), 0);
        assert_eq!(ts_to_ms(None), 0);
    }

    #[test]
    fn think_tags() {
        let split = |s| {
            let (thought, visible) = split_think(s);
            [thought, visible]
        };
        assert_eq!(split("<think>想</think>答"), ["想", "答"]);
        assert_eq!(split("前<think>未闭合的思考"), ["未闭合的思考", "前"]);
        assert_eq!(split("<thinking>a</think>b</thinking>c<think>d</think>"), ["a</think>b\n\nd", "c"]);
    }

    #[test]
    fn clip_flattens_and_counts_chars() {
        assert_eq!(clip(" 你 \n 好 ", 5), "你 好");
        assert_eq!(clip("一二三四五六", 4), "一二三…");
    }
}
