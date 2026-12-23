//! agentHUB 命令行入口。

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use agenthub::exporter::export_session;
use agenthub::hub::{Hub, find_record};
use agenthub::model::View;
use agenthub::{Error, server};
use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};

/// 本地 agent 会话统一索引与导出器
#[derive(Parser)]
#[command(version, arg_required_else_help = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 扫描全部工具并生成索引
    Scan {
        /// 逗号分隔的工具列表，默认全部
        #[arg(long, value_delimiter = ',')]
        tools: Vec<String>,
    },
    /// 列出索引中的会话
    List {
        /// 按工具过滤
        #[arg(long)]
        tool: Option<String>,
        /// 按工作目录关键词过滤
        #[arg(long, default_value = "")]
        cwd: String,
        /// 按标题关键词过滤
        #[arg(long, default_value = "")]
        title: String,
        #[arg(long, default_value_t = 30)]
        limit: usize,
    },
    /// 导出会话为 Markdown 交接文档（默认仅最终输出）
    Export {
        /// 工具名
        #[arg(long)]
        tool: String,
        #[command(flatten)]
        target: Target,
        /// 包含工具调用与结果的完整过程（默认仅对话正文）
        #[arg(long)]
        full: bool,
        /// 输出目录，默认 ~/.agenthub/exports
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// 索引统计
    Stats,
    /// 启动 Web UI（只监听 127.0.0.1）
    Serve {
        #[arg(long, env = "AGENTHUB_PORT", default_value_t = server::DEFAULT_PORT)]
        port: u16,
    },
}

#[derive(Args)]
#[group(required = true, multiple = false)]
struct Target {
    /// 会话 ID（支持前缀匹配）
    #[arg(long)]
    id: Option<String>,
    /// 会话文件路径（直接扫描，不查索引）
    #[arg(long)]
    path: Option<PathBuf>,
}

fn main() -> ExitCode {
    match run(Cli::parse().command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("❌ {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(command: Command) -> Result<()> {
    let hub = Hub::from_env();
    match command {
        Command::Scan { tools } => scan(&hub, &tools),
        Command::List { tool, cwd, title, limit } => list(&hub, tool.as_deref(), &cwd, &title, limit),
        Command::Export { tool, target, full, out } => export(&hub, &tool, target, full, out),
        Command::Stats => stats(&hub),
        Command::Serve { port } => server::main(port),
    }
}

fn scan(hub: &Hub, tools: &[String]) -> Result<()> {
    println!("agentHUB v{} — 扫描本地 agent 会话存储…\n", agenthub::VERSION);
    let mut records = hub.scan(tools)?;
    if !tools.is_empty() {
        // 只扫了部分工具：其他工具沿用原索引，不能被冲掉
        match hub.load_index() {
            Ok(previous) => records.extend(previous.into_iter().filter(|r| !tools.contains(&r.tool))),
            Err(e) if matches!(e.downcast_ref(), Some(Error::NotFound(_))) => {}
            Err(e) => return Err(e),
        }
    }
    let path = hub.save_index(&records)?;
    println!("\n✅ 索引完成，共 {} 个会话：{}", records.len(), path.display());
    println!("   机器可读：{}", path.with_extension("json").display());
    Ok(())
}

fn list(hub: &Hub, tool: Option<&str>, cwd: &str, title: &str, limit: usize) -> Result<()> {
    let contains = |text: &str, part: &str| text.to_lowercase().contains(&part.to_lowercase());
    let mut records = hub.load_index()?;
    records
        .retain(|r| tool.is_none_or(|t| r.tool == t) && contains(&r.cwd, cwd) && contains(&r.title, title));
    records.sort_by_key(|r| Reverse(r.updated_at));
    if records.is_empty() {
        println!("（无匹配会话）");
        return Ok(());
    }
    println!("{:<10} {:<17} {:>5} {:<38} 会话ID", "工具", "最近活动", "消息", "标题");
    println!("{}", "-".repeat(100));
    for r in records.iter().take(limit) {
        let (title, id) =
            (agenthub::model::clip(&r.title, 37), r.session_id.chars().take(12).collect::<String>());
        println!("{:<10} {:<17} {:>5} {title:<38} {id}", r.tool, r.updated_iso(), r.n_messages);
    }
    if records.len() > limit {
        println!("…共 {} 条，仅显示前 {limit} 条（--limit 调整）", records.len());
    }
    Ok(())
}

fn export(hub: &Hub, tool: &str, target: Target, full: bool, out: Option<PathBuf>) -> Result<()> {
    let records;
    let rec = if let Some(path) = target.path {
        let path = std::path::absolute(&path).with_context(|| path.display().to_string())?;
        records = hub.scan(&[tool.into()])?;
        let missing = || Error::NotFound("该文件不属于当前可见会话，不能导出已删除或未识别的记录".into());
        records.iter().find(|r| path.as_os_str() == r.file_path.as_str()).ok_or_else(missing)?
    } else {
        records = hub.load_index()?;
        find_record(&records, tool, &target.id.unwrap_or_default())?
    };
    let (view, label) = if full { (View::Full, "完整过程") } else { (View::Chat, "仅最终输出") };
    let dir = out.unwrap_or_else(|| hub.export_dir());
    let (path, _) = export_session(rec, &hub.read(rec)?, &dir, view)?;
    println!("✅ 已导出（{label}）：{}", path.display());
    Ok(())
}

fn stats(hub: &Hub) -> Result<()> {
    let mut by_tool: BTreeMap<String, [u64; 3]> = BTreeMap::new();
    for r in hub.load_index()? {
        for key in [r.tool, "合计".into()] {
            let sums = by_tool.entry(key).or_default();
            sums[0] += 1;
            sums[1] += r.n_messages;
            sums[2] += r.n_tool_calls;
        }
    }
    println!("{:<12} {:>6} {:>8} {:>10}", "工具", "会话", "消息", "工具调用");
    println!("{}", "-".repeat(44));
    // 「合计」按字节序排在全部英文工具名之后
    for (tool, [n, messages, calls]) in &by_tool {
        println!("{tool:<12} {n:>6} {messages:>8} {calls:>10}");
    }
    Ok(())
}
