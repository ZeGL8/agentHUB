//! 统一索引：扫描全部工具 → index/index.json（机器）+ index/index.md（人读）。

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::Local;
use indexmap::IndexMap;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::model::{Message, SessionRecord, format_ms};
use crate::readers::{FileSignature, Reader, all_readers, normalize};
use crate::{Error, log};

#[derive(Serialize, Deserialize)]
struct Index {
    generated_at: i64,
    total: usize,
    #[serde(default)]
    problems: Vec<String>,
    sessions: Vec<SessionRecord>,
}

/// 会话的唯一身份；DSH 的 ID 可能带或不带 session- 前缀。
pub fn session_key(tool: &str, id: &str) -> (String, String) {
    let id = if tool == "dsh" { id.strip_prefix("session-").unwrap_or(id) } else { id };
    (tool.into(), id.into())
}

/// 记录自身的身份。
pub fn key_of(r: &SessionRecord) -> (String, String) {
    session_key(&r.tool, &r.session_id)
}

/// 父会话的身份；没有父会话时为 None。
pub fn parent_key(r: &SessionRecord) -> Option<(String, String)> {
    match r.extra_str("parent_session_id") {
        "" => None,
        parent => Some(session_key(&r.tool, parent)),
    }
}

pub struct Hub {
    readers: Vec<Box<dyn Reader>>,
    data_dir: PathBuf,
}

impl Hub {
    pub fn new(readers: Vec<Box<dyn Reader>>, data_dir: PathBuf) -> Self {
        Self { readers, data_dir }
    }

    pub fn from_env() -> Self {
        Self::new(all_readers(), crate::data_dir())
    }

    pub fn tools(&self) -> Vec<&'static str> {
        self.readers.iter().map(|r| r.tool()).collect()
    }

    pub fn index_dir(&self) -> PathBuf {
        self.data_dir.join("index")
    }

    pub fn export_dir(&self) -> PathBuf {
        self.data_dir.join("exports")
    }

    fn reader(&self, tool: &str) -> Result<&dyn Reader> {
        match self.readers.iter().find(|r| r.tool() == tool) {
            Some(reader) => Ok(reader.as_ref()),
            None => {
                Err(Error::NotFound(format!("未知工具: {tool}，支持: {}", self.tools().join(", "))).into())
            }
        }
    }

    /// 扫描全部（tools 为空）或指定工具；任意读取失败均报错，不产出残缺结果。
    pub fn scan(&self, tools: &[String]) -> Result<Vec<SessionRecord>> {
        let readers = if tools.is_empty() {
            self.readers.iter().map(AsRef::as_ref).collect()
        } else {
            tools.iter().map(|t| self.reader(t)).collect::<Result<Vec<_>>>()?
        };
        let scans: Vec<_> = readers.par_iter().map(|r| r.scan()).collect();
        let (mut records, mut problems) = (Vec::new(), Vec::new());
        for (reader, scan) in readers.iter().zip(scans) {
            let tool = reader.tool();
            match scan {
                Ok(scan) => {
                    log(format!("  [{tool}] {} 个会话", scan.records.len()));
                    records.extend(scan.records);
                    problems.extend(scan.errors.iter().map(|e| format!("[{tool}] {e}")));
                }
                Err(e) => problems.push(format!("[{tool}] 扫描失败：{e:#}")),
            }
        }
        if !problems.is_empty() {
            bail!("扫描未完成，原索引未替换：{}", problems.join("; "));
        }
        Ok(visible_records(records))
    }

    /// 按各工具当前的删除记录过滤；过滤父任务时一起过滤其子代理。
    pub fn live(&self, records: &[SessionRecord]) -> Result<Vec<SessionRecord>> {
        let mut visible: HashMap<&str, Option<HashSet<String>>> = HashMap::new();
        let mut checked = Vec::with_capacity(records.len());
        for rec in records {
            let mut rec = rec.clone();
            if !rec.file_path.is_empty() {
                let path = Path::new(&rec.file_path);
                let hidden = !path.exists() || {
                    let reader = self.reader(&rec.tool)?;
                    if !visible.contains_key(reader.tool()) {
                        visible.insert(reader.tool(), reader.visible_ids()?);
                    }
                    let ids = &visible[reader.tool()];
                    ids.as_ref().is_some_and(|ids| !ids.contains(&rec.session_id))
                        || reader.is_deleted(path)?
                };
                if hidden {
                    rec.extra.insert("deleted".into(), true.into());
                }
            }
            checked.push(rec);
        }
        Ok(visible_records(checked))
    }

    pub fn read(&self, rec: &SessionRecord) -> Result<Vec<Message>> {
        Ok(normalize(self.reader(&rec.tool)?.read_messages(rec)?))
    }

    /// 源数据的签名：任一变化即表示消息需要重新读取。
    pub fn signature(&self, rec: &SessionRecord) -> Result<Vec<FileSignature>> {
        Ok(self.reader(&rec.tool)?.signature(rec))
    }

    pub fn save_index(&self, records: &[SessionRecord]) -> Result<PathBuf> {
        let dir = self.index_dir();
        fs::create_dir_all(&dir).with_context(|| dir.display().to_string())?;
        let mut sessions = records.to_vec();
        sessions.sort_by_key(|r| Reverse(r.updated_at));
        let markdown = dir.join("index.md");
        write_atomic(&markdown, index_markdown(&sessions).as_bytes())?;
        let index = Index {
            generated_at: Local::now().timestamp_millis(),
            total: sessions.len(),
            problems: Vec::new(),
            sessions,
        };
        write_atomic(&dir.join("index.json"), &serde_json::to_vec_pretty(&index)?)?;
        Ok(markdown)
    }

    pub fn load_index(&self) -> Result<Vec<SessionRecord>> {
        let path = self.index_dir().join("index.json");
        let raw = match fs::read(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(Error::NotFound("索引不存在，请先运行：agenthub scan".into()).into());
            }
            raw => raw.with_context(|| path.display().to_string())?,
        };
        let index: Index = serde_json::from_slice(&raw).with_context(|| path.display().to_string())?;
        self.live(&index.sessions)
    }
}

/// 先写临时文件再原子替换，避免读到半截文件。
fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_added_extension("tmp");
    fs::write(&tmp, data).with_context(|| tmp.display().to_string())?;
    fs::rename(&tmp, path).with_context(|| path.display().to_string())
}

/// 身份去重；删除标记优先，已删除子树不重新浮到顶层。
pub fn visible_records(records: Vec<SessionRecord>) -> Vec<SessionRecord> {
    let mut hidden: HashSet<_> =
        records.iter().filter(|r| r.extra_flag("deleted") || r.extra_flag("hidden")).map(key_of).collect();
    let mut chosen: IndexMap<_, SessionRecord> = IndexMap::new();
    for r in records {
        let rank = |r: &SessionRecord| (r.updated_at, r.file_path.clone());
        let key = key_of(&r);
        if chosen.get(&key).is_none_or(|prior| rank(&r) > rank(prior)) {
            chosen.insert(key, r);
        }
    }
    loop {
        let orphans: Vec<_> = chosen
            .iter()
            .filter(|(key, r)| {
                !hidden.contains(*key)
                    && r.extra_str("origin") == "subagent"
                    && parent_key(r).is_some_and(|parent| hidden.contains(&parent))
            })
            .map(|(key, _)| key.clone())
            .collect();
        if orphans.is_empty() {
            break;
        }
        hidden.extend(orphans);
    }
    chosen.into_iter().filter(|(key, _)| !hidden.contains(key)).map(|(_, r)| r).collect()
}

/// 按工具 + 会话 ID 查记录：精确匹配优先，否则前缀匹配（兼容 dsh 的 session- 前缀）。
///
/// 前缀命中多条时报错，而不是静默挑一条。
pub fn find_record<'a>(records: &'a [SessionRecord], tool: &str, id: &str) -> Result<&'a SessionRecord> {
    let of_tool = || records.iter().filter(|r| r.tool == tool);
    if let Some(exact) = of_tool().find(|r| r.session_id == id) {
        return Ok(exact);
    }
    let (_, prefix) = session_key(tool, id);
    let found: Vec<_> = of_tool().filter(|r| key_of(r).1.starts_with(&prefix)).collect();
    match found[..] {
        [] => Err(Error::NotFound(format!("找不到 {tool} 的会话 {id}")).into()),
        [only] => Ok(only),
        _ => {
            let ids: Vec<_> = found.iter().take(5).map(|r| r.session_id.as_str()).collect();
            let (n, ids) = (found.len(), ids.join(", "));
            Err(Error::NotFound(format!("{tool} 会话 ID 前缀 {id} 有 {n} 条匹配（{ids}…），请给出更长的 ID"))
                .into())
        }
    }
}

/// records 须已按最近活动倒序。
fn index_markdown(records: &[SessionRecord]) -> String {
    let mut by_tool: BTreeMap<&str, Vec<&SessionRecord>> = BTreeMap::new();
    let mut by_cwd: IndexMap<&str, Vec<&SessionRecord>> = IndexMap::new();
    for r in records {
        by_tool.entry(&r.tool).or_default().push(r);
        by_cwd.entry(if r.cwd.is_empty() { "(未知目录)" } else { &r.cwd }).or_default().push(r);
    }
    let mut out = format!(
        "# agentHUB 统一会话索引\n\n生成时间：{}  \n会话总数：**{}**\n\n\
         ## 一、按工具统计\n\n| 工具 | 会话数 | 消息总数 | 工具调用总数 |\n|---|---:|---:|---:|\n",
        Local::now().format("%Y-%m-%d %H:%M:%S"),
        records.len()
    );
    // 写入 String 不会失败
    macro_rules! line { ($($arg:tt)*) => { writeln!(out, $($arg)*).unwrap() } }
    for (tool, rs) in &by_tool {
        let messages: u64 = rs.iter().map(|r| r.n_messages).sum();
        let calls: u64 = rs.iter().map(|r| r.n_tool_calls).sum();
        line!("| {tool} | {} | {messages} | {calls} |", rs.len());
    }
    line!("\n## 二、按工作目录聚合（跨工具迁移工作用）\n");
    line!("| 工作目录 | 涉及工具 | 会话数 | 最近活动 |\n|---|---|---:|---|");
    for (cwd, rs) in &by_cwd {
        let tools: BTreeSet<_> = rs.iter().map(|r| r.tool.as_str()).collect();
        let tools = tools.into_iter().collect::<Vec<_>>().join(", ");
        let latest = format_ms(rs[0].updated_at, "%Y-%m-%d");
        line!("| `{cwd}` | {tools} | {} | {} |", rs.len(), if latest.is_empty() { "-" } else { &latest });
    }
    line!("\n## 三、会话明细");
    for (tool, rs) in &by_tool {
        line!("\n### {tool}（{}）\n", rs.len());
        line!("| 最近活动 | 标题 | 消息 | 工具调用 | 大小 | 会话ID |\n|---|---|---:|---:|---:|---|");
        for r in rs.iter().take(80) {
            let id: String = r.session_id.chars().take(12).collect();
            let (when, size) = (r.updated_iso(), r.human_size());
            line!("| {when} | {} | {} | {} | {size} | `{id}` |", r.title, r.n_messages, r.n_tool_calls);
        }
        if rs.len() > 80 {
            line!("\n（仅显示最近 80 条，共 {} 条，完整数据见 index.json）", rs.len());
        }
    }
    line!("\n---\n> 导出任一会话：`agenthub export --tool <工具> --id <会话ID>`");
    out
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::readers::Scan;
    use serde_json::{Map, json};
    use std::sync::Mutex;

    pub fn record(tool: &str, id: &str) -> SessionRecord {
        SessionRecord { tool: tool.into(), session_id: id.into(), ..Default::default() }
    }

    pub fn child(tool: &str, id: &str, parent: &str) -> SessionRecord {
        let extra = Map::from_iter([
            ("origin".into(), "subagent".into()),
            ("parent_session_id".into(), parent.into()),
        ]);
        SessionRecord { extra, ..record(tool, id) }
    }

    /// 可编排的读取器：扫描结果、消息与可见 ID 都由测试给定。
    #[derive(Default)]
    pub struct FakeReader {
        pub records: Vec<SessionRecord>,
        pub messages: Vec<Message>,
        pub visible: Option<HashSet<String>>,
        pub scan_error: Mutex<Option<String>>,
    }

    impl Reader for FakeReader {
        fn tool(&self) -> &'static str {
            "dsh"
        }
        fn scan(&self) -> Result<Scan> {
            let errors = self.scan_error.lock().unwrap().iter().cloned().collect();
            Ok(Scan { records: self.records.clone(), errors })
        }
        fn read_messages(&self, _rec: &SessionRecord) -> Result<Vec<Message>> {
            Ok(self.messages.clone())
        }
        fn visible_ids(&self) -> Result<Option<HashSet<String>>> {
            Ok(self.visible.clone())
        }
    }

    fn ids(records: &[SessionRecord]) -> Vec<(&str, &str)> {
        records.iter().map(|r| (r.tool.as_str(), r.session_id.as_str())).collect()
    }

    #[test]
    fn dedup_by_identity_and_hide_deleted_subtree() {
        let titled =
            |title: &str, updated_at| SessionRecord { title: title.into(), updated_at, ..record("dsh", "a") };
        let mut dead = record("dsh", "session-dead");
        dead.extra.insert("deleted".into(), json!(true));
        let out = visible_records(vec![
            titled("old", 1),
            titled("new", 2),
            record("dsh", "b"),
            child("dsh", "grandchild", "child"),
            child("dsh", "child", "dead"),
            dead,
            record("claude", "a"),
        ]);
        assert_eq!(ids(&out), [("dsh", "a"), ("dsh", "b"), ("claude", "a")]);
        assert_eq!(out[0].title, "new");
    }

    #[test]
    fn find_by_exact_id_or_unique_prefix() {
        let rs = [record("dsh", "session-abc123"), record("dsh", "session-abd456"), record("claude", "abc")];
        assert_eq!(find_record(&rs, "dsh", "abc").unwrap().session_id, "session-abc123");
        assert_eq!(find_record(&rs, "dsh", "session-abd").unwrap().session_id, "session-abd456");
        assert_eq!(find_record(&rs, "claude", "abc").unwrap().session_id, "abc");
        // 歧义前缀 / 不存在都应报错，而不是静默挑一条
        for bad in ["ab", "zzz"] {
            assert!(find_record(&rs, "dsh", bad).is_err());
        }
    }

    #[test]
    fn index_round_trip_hides_sessions_deleted_since() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        fs::write(&source, "").unwrap();
        let at = |r: SessionRecord| SessionRecord { file_path: source.display().to_string(), ..r };
        let records =
            vec![at(record("dsh", "parent")), at(child("dsh", "kid", "parent")), at(record("dsh", "other"))];
        let hub = |visible: &[&str]| {
            let visible = Some(visible.iter().map(|s| s.to_string()).collect());
            Hub::new(vec![Box::new(FakeReader { visible, ..Default::default() })], tmp.path().into())
        };
        let all = hub(&["parent", "kid", "other"]);
        assert!(all.load_index().is_err()); // 尚无索引
        all.save_index(&records).unwrap();
        assert_eq!(all.load_index().unwrap(), records);
        // 父会话被删除：子代理虽在，也一起隐藏
        assert_eq!(ids(&hub(&["kid", "other"]).load_index().unwrap()), [("dsh", "other")]);
        fs::remove_file(&source).unwrap();
        assert!(all.load_index().unwrap().is_empty());
    }

    #[test]
    fn failed_scan_produces_no_partial_result() {
        let reader = FakeReader { records: vec![record("dsh", "a")], ..Default::default() };
        *reader.scan_error.lock().unwrap() = Some("坏文件".into());
        let err = Hub::new(vec![Box::new(reader)], PathBuf::new()).scan(&[]).unwrap_err();
        assert!(err.to_string().contains("原索引未替换：[dsh] 坏文件"), "{err}");
    }
}
