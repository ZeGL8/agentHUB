//! agentHUB — 本地 AI agent 工具的统一会话索引与导出器。

pub mod exporter;
pub mod hub;
pub mod json;
pub mod model;
pub mod readers;
pub mod server;

use std::fmt::Display;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// agentHUB 自己的数据目录（索引、导出），可用 AGENTHUB_HOME 覆盖。
pub fn data_dir() -> PathBuf {
    readers::env_path("AGENTHUB_HOME").unwrap_or_else(|| readers::home_dir().join(".agenthub"))
}

static LOG_FILE: OnceLock<File> = OnceLock::new();

/// 桌面版没有终端，日志改写到文件。
pub fn log_to(file: File) {
    LOG_FILE.set(file).expect("日志文件只设置一次");
}

pub fn log(message: impl Display) {
    match LOG_FILE.get() {
        // 日志写不进去（如磁盘已满）不应影响主流程
        Some(mut file) => {
            let _ = writeln!(file, "[{}] {message}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
        }
        None => println!("{message}"),
    }
}

/// 需要与其他错误区分处理的情形（HTTP 状态码、命令行提示）。
#[derive(Debug)]
pub enum Error {
    NotFound(String),
    Invalid(String),
}

impl Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let (Error::NotFound(msg) | Error::Invalid(msg)) = self;
        f.write_str(msg)
    }
}

impl std::error::Error for Error {}
