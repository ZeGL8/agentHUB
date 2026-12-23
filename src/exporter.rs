//! 通用导出器：任一工具的会话 → 标准 Markdown 交接文档，可直接投喂给任何 agent。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result};
use regex::Regex;

use crate::model::{Kind, Message, Role, SessionRecord, View};

/// 导出范围。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    View(View),
    /// 用户从全部 total 条记录中手工选出的节选，原样全部保留
    Excerpt {
        total: usize,
    },
}

impl Mode {
    /// 接口与文件名中的模式名；未知名称按「仅最终输出」处理。
    pub fn parse(name: &str) -> View {
        match name {
            "full" => View::Full,
            "user" => View::User,
            "ai" => View::Ai,
            _ => View::Chat,
        }
    }

    pub fn name(view: View) -> &'static str {
        match view {
            View::Chat => "final",
            View::Full => "full",
            View::User => "user",
            View::Ai => "ai",
        }
    }

    fn keeps(self, m: &Message) -> bool {
        match self {
            Mode::View(view) => view.keeps(m),
            Mode::Excerpt { .. } => true,
        }
    }

    /// (记录标题后缀, 说明)
    fn describe(self, shown: usize) -> (&'static str, String) {
        let (suffix, text) = match self {
            Mode::Excerpt { total } => {
                return ("（节选）", format!("节选：从 {total} 条记录中手工选出 {shown} 条，按原顺序排列。"));
            }
            Mode::View(View::Chat) => (
                "（仅最终输出）",
                "已按「仅最终输出」模式导出：只含用户消息与每轮助手的最终回复，省略思考、过程说明、工具调用与结果。",
            ),
            Mode::View(View::Full) => {
                ("（完整过程）", "按完整过程导出：含思考、过程说明、工具调用与结果全文。")
            }
            Mode::View(View::User) => ("（只看用户）", "已按「只看用户」导出：只含用户输入。"),
            Mode::View(View::Ai) => ("（只看 AI）", "已按「只看 AI」导出：只含每轮 AI 的最终回答。"),
        };
        (suffix, text.into())
    }
}

/// 渲染会话为 Markdown 交接文档。
pub fn render_markdown(rec: &SessionRecord, msgs: &[Message], mode: Mode) -> String {
    let shown: Vec<&Message> = msgs.iter().filter(|m| mode.keeps(m)).collect();
    let (suffix, description) = mode.describe(msgs.len());
    let heading = if matches!(mode, Mode::Excerpt { .. }) { "会话节选" } else { "会话交接文档" };

    let mut out = vec![
        format!("# {heading}：{}\n", rec.title),
        format!("> 由 agentHUB 从 **{}** 导出。{description}\n", rec.tool),
        "| 项目 | 值 |\n|---|---|".into(),
        format!("| 来源工具 | {} |", rec.tool),
        format!("| 会话 ID | `{}` |", rec.session_id),
    ];
    if !rec.cwd.is_empty() {
        out.push(format!("| 原工作目录 | `{}` |", rec.cwd));
    }
    if rec.started_at != 0 {
        out.push(format!("| 开始时间 | {} |", rec.started_iso()));
    }
    if rec.updated_at != 0 {
        out.push(format!("| 最近活动 | {} |", rec.updated_iso()));
    }
    out.push(format!("| 对话规模 | {} 条消息、{} 次工具调用 |", rec.n_messages, rec.n_tool_calls));
    if !rec.extra_str("model").is_empty() {
        out.push(format!("| 模型 | {} |", rec.extra_str("model")));
    }
    out.push(format!("\n---\n\n## 对话记录{suffix}\n"));
    out.extend(shown.iter().filter_map(|m| message_markdown(m)).map(|block| block + "\n"));

    let texts = shown.iter().filter(|m| m.kind == Kind::Text && !m.text.is_empty());
    let (users, replies): (Vec<&Message>, Vec<&Message>) = texts.partition(|m| m.role == Role::User);
    let cwd = if rec.cwd.is_empty() { "（见元数据）" } else { &rec.cwd };
    out.push(format!(
        "---\n\n## 接手指令（可直接使用）\n\n把本文档连同下面这段话发给接手的 AI agent：\n\n```text\n\
         你将接手一段已在其他工具（{}）中进行的对话工作。\
         请先阅读本交接文档中的对话记录，理解任务目标与已达成结论；\
         再检查工作目录 {cwd} 的当前文件状态，\
         对齐实际进度后继续完成任务。不要重做已完成的部分。\n```\n\n\
         共 {} 条用户消息、{} 条助手回复。",
        rec.tool,
        users.len(),
        replies.len()
    ));
    out.join("\n")
}

/// 单条消息的 Markdown 片段；没有可显示内容时为 None。
fn message_markdown(m: &Message) -> Option<String> {
    let text = m.text.trim();
    Some(match m.kind {
        Kind::Text if m.text.is_empty() => return None,
        Kind::Text => {
            let who = if m.role == Role::User { "用户" } else { "助手" };
            let when = match m.display_ts() {
                ts if ts.is_empty() => ts,
                ts => format!("  \n*{ts}*"),
            };
            format!("### {who}{when}\n\n{text}")
        }
        Kind::Event => {
            let source = if m.source.is_empty() { "系统" } else { &m.source };
            format!("### 协作事件 · {source}\n\n{text}")
        }
        Kind::Thinking => format!("<details><summary>思考</summary>\n\n{text}\n\n</details>"),
        Kind::ToolCall => format!("### 工具调用 `{}`\n\n{}", m.tool_name, quote(&m.tool_args)),
        Kind::ToolResult if m.tool_output.is_empty() => return None,
        Kind::ToolResult => {
            let name = if m.tool_name.is_empty() { &m.call_id } else { &m.tool_name };
            format!("### 工具结果 `{name}`\n\n{}", quote(&m.tool_output))
        }
    })
}

/// 逐行加引用标记。单独的 \r（终端进度条）在 Markdown 中也算换行，同样要拆开。
fn quote(text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    text.lines().map(|line| format!("> {line}")).collect::<Vec<_>>().join("\n")
}

/// 可用于文件名的文本片段。
pub fn safe_name(s: &str, max_chars: usize) -> String {
    static UNSAFE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"[\s/\\:*?"<>|]+"#).unwrap());
    let name: String = UNSAFE.replace_all(s.trim(), "_").chars().take(max_chars).collect();
    if name.is_empty() { "untitled".into() } else { name }
}

/// `<tool>__<id>__<标题>__<后缀>.md`
pub fn file_name(rec: &SessionRecord, suffix: &str) -> String {
    format!("{}__{}__{}__{suffix}.md", rec.tool, safe_name(&rec.session_id, 12), safe_name(&rec.title, 40))
}

/// 导出一条会话到目录，返回 (文件路径, Markdown)。
pub fn export_session(
    rec: &SessionRecord,
    msgs: &[Message],
    dir: &Path,
    view: View,
) -> Result<(PathBuf, String)> {
    let markdown = render_markdown(rec, msgs, Mode::View(view));
    let path = dir.join(file_name(rec, Mode::name(view)));
    fs::create_dir_all(dir)
        .and_then(|()| fs::write(&path, &markdown))
        .with_context(|| path.display().to_string())?;
    Ok((path, markdown))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::readers::normalize;

    #[test]
    fn views_filter_messages() {
        let msg = |role, text: &str| Message { role, text: text.into(), ..Default::default() };
        let msgs = normalize(vec![
            msg(Role::User, "问1"),
            msg(Role::Assistant, "中间步骤"),
            msg(Role::Assistant, "答1"),
            Message {
                kind: Kind::ToolCall,
                tool_name: "sh".into(),
                tool_args: "a\r\nb\rc".into(),
                ..Default::default()
            },
        ]);
        let rec = SessionRecord { title: "t".into(), tool: "dsh".into(), ..Default::default() };
        let doc = |view| render_markdown(&rec, &msgs, Mode::View(view));
        let has = |doc: &str| ["问1", "中间步骤", "答1", "> a\n> b\n> c"].map(|s| doc.contains(s));
        assert_eq!(has(&doc(View::Chat)), [true, false, true, false]);
        assert_eq!(has(&doc(View::User)), [true, false, false, false]);
        assert_eq!(has(&doc(View::Ai)), [false, false, true, false]);
        assert_eq!(has(&doc(View::Full)), [true; 4]);
        assert!(doc(View::User).contains("只看用户"));
        let excerpt = render_markdown(&rec, &msgs[1..2], Mode::Excerpt { total: 4 });
        assert!(excerpt.contains("从 4 条记录中手工选出 1 条") && excerpt.contains("中间步骤"));
    }

    #[test]
    fn safe_names() {
        assert_eq!(safe_name(" a/b: c?\u{3000}d ", 40), "a_b_c_d");
        assert_eq!(safe_name("一二三", 2), "一二");
        assert_eq!(safe_name("", 9), "untitled");
    }
}
