//! Web UI 服务，只监听本机。命令行 `serve` 与桌面版共用。
//!
//! API：
//!   GET  /api/stats                       统计（按工具）
//!   GET  /api/sessions?tool=&q=&cwd=      会话列表（过滤 + 分页）
//!   GET  /api/cwd                         按工作目录聚合
//!   GET  /api/session/{tool}/{id}         会话消息（offset 分页）
//!   GET  /api/export/{tool}/{id}          导出 Markdown 交接文档（落盘 + 返回全文）
//!   POST /api/excerpt/{tool}/{id}         导出选中消息的节选 {"message_ids": [...]}
//!   POST /api/scan                        重扫全部工具并重建索引
//!   POST /api/export-multi                多会话合并导出 {"items": [{tool, id}], "mode"}

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::net::{Ipv4Addr, TcpListener};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use chrono::Local;
use percent_encoding::percent_decode_str;
use rust_embed::RustEmbed;
use serde_json::{Value, json};
use url::form_urlencoded;

use crate::exporter::{self, Mode, export_session, render_markdown};
use crate::hub::{Hub, find_record, key_of, parent_key};
use crate::json::{array_of, str_of};
use crate::model::{Message, SessionRecord, View};
use crate::readers::FileSignature;
use crate::{Error, log};

pub const DEFAULT_PORT: u16 = 8322;
/// 消息接口分页大小
const PAGE: usize = 200;
/// 常驻内存的最近会话数
const CACHED_SESSIONS: usize = 8;
const MAX_BODY: usize = 2_000_000;

type SessionKey = (String, String);
type CacheKey = (SessionKey, Vec<FileSignature>);

#[derive(RustEmbed)]
#[folder = "web/"]
struct Web;

#[derive(Default)]
struct Snapshot {
    records: Arc<Vec<SessionRecord>>,
    /// epoch ms
    last_scan: i64,
    problems: Vec<String>,
}

pub struct App {
    hub: Hub,
    /// 只接受这些 Host / Origin，防止 DNS rebinding 与跨站请求读取本地对话
    allowed_hosts: [String; 2],
    rescan_minutes: u64,
    snapshot: RwLock<Snapshot>,
    /// 定时重扫与手动重扫互斥，避免并发写索引
    scanning: Mutex<()>,
    messages: Mutex<VecDeque<(CacheKey, Arc<Vec<Message>>)>>,
}

/// 端口已占住、首轮扫描已完成的服务，调用 [`Server::run`] 开始响应请求。
pub struct Server {
    app: Arc<App>,
    listener: TcpListener,
}

impl Server {
    /// 占用端口并完成首轮扫描。扫描失败时用上次的索引启动（问题显示在页面顶部），没有旧索引才算启动失败。
    pub fn start(listener: TcpListener) -> Result<Self> {
        let rescan_minutes = match std::env::var("AGENTHUB_RESCAN_MINUTES") {
            Ok(raw) => raw.trim().parse().context("AGENTHUB_RESCAN_MINUTES 必须是非负整数")?,
            Err(_) => 30,
        };
        let app = Arc::new(App::new(Hub::from_env(), listener.local_addr()?.port(), rescan_minutes));
        log("正在扫描本地会话…");
        match app.rescan() {
            Ok(n) => log(format!("扫描完成：{n} 个会话")),
            Err(e) => {
                let Ok(records) = app.hub.load_index() else { return Err(e) };
                log(format!("⚠ 扫描未完成，先用上次的索引启动（{} 个会话）：{e:#}", records.len()));
                app.snapshot.write().unwrap().records = Arc::new(records);
            }
        }
        // 0 表示只手动刷新
        if rescan_minutes > 0 {
            let app = app.clone();
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(rescan_minutes * 60));
                    let now = Local::now().format("%H:%M:%S");
                    match app.rescan() {
                        Ok(n) => log(format!("[auto-rescan {now}] {n} 个会话")),
                        Err(e) => log(format!("[auto-rescan {now}] 失败: {e:#}")),
                    }
                }
            });
        }
        Ok(Self { app, listener })
    }

    /// 阻塞运行，直到进程退出。
    pub fn run(self) -> Result<()> {
        self.listener.set_nonblocking(true)?;
        tokio::runtime::Runtime::new()?.block_on(async {
            let listener = tokio::net::TcpListener::from_std(self.listener)?;
            let router = Router::new().fallback(serve).with_state(self.app);
            Ok(axum::serve(listener, router).await?)
        })
    }
}

pub fn bind(port: u16) -> Result<TcpListener> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port)).with_context(|| format!("无法监听 127.0.0.1:{port}"))
}

async fn serve(State(app): State<Arc<App>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let reply = match to_bytes(body, MAX_BODY).await {
        Err(_) => Reply::error(StatusCode::PAYLOAD_TOO_LARGE, "请求体过大"),
        // 读文件与解析都是阻塞操作，放到专用线程，不卡住其他请求
        Ok(body) => tokio::task::spawn_blocking(move || {
            let query = parts.uri.query().unwrap_or("");
            app.respond(&parts.method, parts.uri.path(), query, &parts.headers, &body)
        })
        .await
        .unwrap_or_else(|e| Reply::error(StatusCode::INTERNAL_SERVER_ERROR, &format!("内部错误：{e}"))),
    };
    Response::builder()
        .status(reply.status)
        .header(header::CONTENT_TYPE, reply.content_type)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(reply.body))
        .expect("响应头均为合法常量")
}

struct Reply {
    status: StatusCode,
    content_type: String,
    body: Vec<u8>,
}

impl Reply {
    fn json(status: StatusCode, value: &Value) -> Self {
        Self {
            status,
            content_type: "application/json; charset=utf-8".into(),
            body: value.to_string().into(),
        }
    }

    fn error(status: StatusCode, message: &str) -> Self {
        Self::json(status, &json!({"error": message}))
    }
}

struct Params(HashMap<String, String>);

impl Params {
    fn parse(query: &str) -> Self {
        Self(form_urlencoded::parse(query.as_bytes()).into_owned().collect())
    }

    fn get(&self, key: &str) -> &str {
        self.0.get(key).map_or("", String::as_str)
    }

    fn number(&self, key: &str, default: usize) -> Result<usize> {
        match self.0.get(key) {
            None => Ok(default),
            Some(raw) => raw.parse().map_err(|_| invalid(format!("参数错误: {key} 必须是非负整数"))),
        }
    }
}

fn invalid(message: impl Into<String>) -> anyhow::Error {
    Error::Invalid(message.into()).into()
}

impl App {
    fn new(hub: Hub, port: u16, rescan_minutes: u64) -> Self {
        Self {
            hub,
            allowed_hosts: [format!("127.0.0.1:{port}"), format!("localhost:{port}")],
            rescan_minutes,
            snapshot: RwLock::default(),
            scanning: Mutex::new(()),
            messages: Mutex::default(),
        }
    }

    /// 全量重扫并替换快照，返回会话数；失败时原快照不动，只记录问题。
    fn rescan(&self) -> Result<usize> {
        let _guard = self.scanning.lock().unwrap();
        match self.hub.scan(&[]).and_then(|records| self.hub.save_index(&records).map(|_| records)) {
            Ok(records) => {
                let n = records.len();
                *self.snapshot.write().unwrap() = Snapshot {
                    records: Arc::new(records),
                    last_scan: Local::now().timestamp_millis(),
                    problems: Vec::new(),
                };
                Ok(n)
            }
            Err(e) => {
                self.snapshot.write().unwrap().problems = vec![format!("{e:#}")];
                Err(e)
            }
        }
    }

    /// 快照中目前仍存在的会话（各工具里刚删除的立即隐藏）。
    fn records(&self) -> Result<Vec<SessionRecord>> {
        let records = self.snapshot.read().unwrap().records.clone();
        self.hub.live(&records)
    }

    /// 会话消息；最近若干个会话常驻内存，源文件一变即重读。
    fn messages(&self, rec: &SessionRecord) -> Result<Arc<Vec<Message>>> {
        let key = (key_of(rec), self.hub.signature(rec)?);
        {
            let mut cache = self.messages.lock().unwrap();
            if let Some(at) = cache.iter().position(|(k, _)| *k == key) {
                let hit = cache.remove(at).expect("下标刚刚查得");
                let msgs = hit.1.clone();
                cache.push_back(hit);
                return Ok(msgs);
            }
        }
        let msgs = Arc::new(self.hub.read(rec)?);
        let mut cache = self.messages.lock().unwrap();
        cache.retain(|(k, _)| k.0 != key.0);
        cache.push_back((key, msgs.clone()));
        if cache.len() > CACHED_SESSIONS {
            cache.pop_front();
        }
        Ok(msgs)
    }

    fn is_allowed(&self, headers: &HeaderMap) -> bool {
        let text = |name| headers.get(name).map(|v| v.to_str().unwrap_or(""));
        let known = |host: &str| self.allowed_hosts.iter().any(|h| h == host);
        text(header::HOST).is_some_and(known)
            && text(header::ORIGIN).is_none_or(|origin| origin.strip_prefix("http://").is_some_and(known))
    }

    fn respond(&self, method: &Method, path: &str, query: &str, headers: &HeaderMap, body: &[u8]) -> Reply {
        if !self.is_allowed(headers) {
            return Reply::error(StatusCode::FORBIDDEN, "forbidden host/origin");
        }
        if *method == Method::GET && !path.starts_with("/api/") {
            return static_file(path);
        }
        match self.api(method, path, &Params::parse(query), body) {
            Ok(value) => Reply::json(StatusCode::OK, &value),
            Err(e) => {
                let status = match e.downcast_ref() {
                    Some(Error::NotFound(_)) => StatusCode::NOT_FOUND,
                    Some(Error::Invalid(_)) => StatusCode::BAD_REQUEST,
                    None => StatusCode::INTERNAL_SERVER_ERROR,
                };
                Reply::error(status, &format!("{e:#}"))
            }
        }
    }

    fn api(&self, method: &Method, path: &str, params: &Params, body: &[u8]) -> Result<Value> {
        let parts = path
            .trim_start_matches("/api/")
            .split('/')
            .map(|p| percent_decode_str(p).decode_utf8())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| invalid("路径不是合法 UTF-8"))?;
        let parts: Vec<&str> = parts.iter().map(AsRef::as_ref).collect();
        match (method.as_str(), &parts[..]) {
            ("GET", ["stats"]) => self.stats(),
            ("GET", ["sessions"]) => list_sessions(&self.records()?, params),
            ("GET", ["cwd"]) => Ok(group_by_cwd(&self.records()?)),
            ("GET", ["session", tool, id]) => self.session(tool, id, params),
            ("GET", ["export", tool, id]) => self.export(tool, id, params),
            ("POST", ["scan"]) => {
                Ok(json!({"total": self.rescan()?, "index": self.hub.index_dir().join("index.md")}))
            }
            ("POST", ["export-multi"]) => self.export_multi(&parse_body(body)?),
            ("POST", ["excerpt", tool, id]) => self.excerpt(tool, id, &parse_body(body)?),
            _ => Err(Error::NotFound("not found".into()).into()),
        }
    }

    fn stats(&self) -> Result<Value> {
        let mut by_tool: BTreeMap<String, [u64; 3]> = BTreeMap::new();
        for r in self.records()? {
            let sums = by_tool.entry(r.tool).or_default();
            sums[0] += 1;
            sums[1] += r.n_messages;
            sums[2] += r.n_tool_calls;
        }
        let total = |i: usize| by_tool.values().map(|sums| sums[i]).sum::<u64>();
        let tools: serde_json::Map<_, _> = by_tool
            .iter()
            .map(|(tool, [n, msg, calls])| (tool.clone(), json!({"n": n, "msg": msg, "tool": calls})))
            .collect();
        let snapshot = self.snapshot.read().unwrap();
        Ok(json!({
            "total": total(0),
            "total_messages": total(1),
            "total_tool_calls": total(2),
            "by_tool": tools,
            "generated_at": Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            "last_scan": snapshot.last_scan,
            "auto_rescan_minutes": self.rescan_minutes,
            "problems": snapshot.problems,
        }))
    }

    fn session(&self, tool: &str, id: &str, params: &Params) -> Result<Value> {
        let records = self.records()?;
        let rec = find_record(&records, tool, id)?;
        let all = self.messages(rec)?;
        let view = match params.get("view") {
            "chat" => View::Chat,
            "user" => View::User,
            "ai" => View::Ai,
            _ => View::Full,
        };
        let mut msgs: Vec<(usize, &Message)> =
            all.iter().enumerate().filter(|(_, m)| view.keeps(m)).collect();
        let order = if params.get("order") == "desc" { "desc" } else { "asc" };
        if order == "desc" {
            msgs.reverse();
        }
        let query = params.get("q").to_lowercase();
        let matches: Vec<&str> = msgs
            .iter()
            .filter(|(_, m)| {
                let fields = [&m.text, &m.tool_name, &m.tool_args, &m.tool_output];
                !query.is_empty() && fields.iter().any(|f| f.to_lowercase().contains(&query))
            })
            .map(|(_, m)| m.message_id.as_str())
            .collect();
        // 指定了锚点，或刚开始搜索时，直接翻到目标所在页
        let mut offset = params.number("offset", 0)?;
        let target = match params.get("anchor") {
            "" if offset == 0 => matches.first().copied(),
            "" => None,
            anchor => Some(anchor),
        };
        if let Some(at) = target.and_then(|t| msgs.iter().position(|(_, m)| m.message_id == t)) {
            offset = at / PAGE * PAGE;
        }
        // 直接子任务（DSH 子代理 / 派生会话），供头部列表跳转
        let key = key_of(rec);
        let mut children: Vec<_> = records.iter().filter(|c| parent_key(c).as_ref() == Some(&key)).collect();
        children.sort_by_key(|c| c.started_at);
        let mut session = record_json(rec);
        session["children"] = children
            .iter()
            .map(|c| {
                json!({"tool": c.tool, "session_id": c.session_id, "title": c.title, "iso": c.updated_iso(),
                       "origin": c.extra_str("origin"), "n_messages": c.n_messages})
            })
            .collect();
        let page: Vec<_> = msgs.iter().skip(offset).take(PAGE).map(|(i, m)| message_json(*i, m)).collect();
        Ok(json!({"session": session, "total": msgs.len(), "offset": offset, "order": order,
                  "matches": matches, "messages": page}))
    }

    fn export(&self, tool: &str, id: &str, params: &Params) -> Result<Value> {
        let records = self.records()?;
        let rec = find_record(&records, tool, id)?;
        let view = Mode::parse(params.get("mode"));
        let (path, markdown) = export_session(rec, &self.messages(rec)?, &self.hub.export_dir(), view)?;
        Ok(json!({
            "filename": exporter::file_name(rec, Mode::name(view)),
            "path": path,
            "mode": Mode::name(view),
            "size": markdown.len(),
            "markdown": markdown,
        }))
    }

    /// 按稳定消息 ID 导出节选（与视图、分页、排序无关）。
    fn excerpt(&self, tool: &str, id: &str, body: &Value) -> Result<Value> {
        let wanted: Option<HashSet<&str>> = array_of(body, "message_ids").iter().map(Value::as_str).collect();
        let wanted = wanted.ok_or_else(|| invalid("message_ids 必须为字符串数组"))?;
        let records = self.records()?;
        let rec = find_record(&records, tool, id)?;
        let msgs = self.messages(rec)?;
        let chosen: Vec<Message> =
            msgs.iter().filter(|m| wanted.contains(m.message_id.as_str())).cloned().collect();
        if chosen.is_empty() || chosen.len() != wanted.len() {
            return Err(invalid("所选消息已变化或不存在，请重新选择"));
        }
        Ok(json!({
            "filename": exporter::file_name(rec, &format!("节选{}条", chosen.len())),
            "mode": "excerpt",
            "count": chosen.len(),
            "markdown": render_markdown(rec, &chosen, Mode::Excerpt { total: msgs.len() }),
        }))
    }

    /// 多个会话（可跨工具）按选择顺序合并成一份交接文档。
    fn export_multi(&self, body: &Value) -> Result<Value> {
        let items = array_of(body, "items");
        if items.is_empty() {
            return Err(invalid("没有选择有效会话"));
        }
        let view = if str_of(body, "mode") == "full" { View::Full } else { View::Chat };
        let records = self.records()?;
        let mut seen = HashSet::new();
        let (mut toc, mut docs) = (Vec::new(), Vec::new());
        for item in items {
            let rec = find_record(&records, str_of(item, "tool"), str_of(item, "id"))?;
            if !seen.insert(key_of(rec)) {
                return Err(invalid("会话重复，请刷新后重新选择"));
            }
            let cwd = if rec.cwd.is_empty() { "未知目录" } else { &rec.cwd };
            toc.push(format!("{}. [{}] {}（`{cwd}`）", toc.len() + 1, rec.tool, rec.title));
            docs.push(render_markdown(rec, &self.messages(rec)?, Mode::View(view)));
        }
        let n = docs.len();
        let markdown = format!(
            "# 多会话交接文档（{n} 个会话）\n\n> 由 agentHUB 合并导出，各会话按选择顺序排列。\n\n{}\n\n---\n\n{}",
            toc.join("\n"),
            docs.join("\n\n---\n\n")
        );
        let filename = format!("multi__{n}个会话__{}.md", Local::now().format("%Y%m%d-%H%M"));
        Ok(json!({"filename": filename, "mode": "multi", "count": n, "markdown": markdown}))
    }
}

/// 页面与前端库都内嵌在程序里，只能取到打包进来的文件。
fn static_file(path: &str) -> Reply {
    let name = match path {
        "/" => "index.html",
        path => path.strip_prefix("/web/").unwrap_or(path.trim_start_matches('/')),
    };
    let Some(file) = Web::get(name) else { return Reply::error(StatusCode::NOT_FOUND, "not found") };
    let content_type = match name.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    };
    Reply { status: StatusCode::OK, content_type: content_type.into(), body: file.data.into_owned() }
}

fn parse_body(body: &[u8]) -> Result<Value> {
    match serde_json::from_slice(body) {
        Ok(v @ Value::Object(_)) => Ok(v),
        _ => Err(invalid("请求体应为 JSON 对象")),
    }
}

fn record_json(rec: &SessionRecord) -> Value {
    let mut v = serde_json::to_value(rec).expect("记录可序列化");
    let started = rec.started_iso();
    v["iso"] = match rec.updated_iso() {
        iso if iso.is_empty() => started.clone(),
        iso => iso,
    }
    .into();
    v["iso2"] = started.into();
    v
}

/// i 是在整个会话中的序号，与视图和分页无关。
fn message_json(i: usize, m: &Message) -> Value {
    json!({
        "i": i, "role": m.role.as_str(), "kind": m.kind.as_str(), "text": m.text,
        "tool_name": m.tool_name, "tool_args": m.tool_args, "tool_output": m.tool_output,
        "ts": m.display_ts(), "final": m.is_final, "id": m.message_id, "turn_id": m.turn_id,
        "call_id": m.call_id, "source": m.source, "link": m.link,
    })
}

fn list_sessions(records: &[SessionRecord], params: &Params) -> Result<Value> {
    let (tool, q) = (params.get("tool").trim(), params.get("q").trim().to_lowercase());
    // 目录参数为空串表示「未知目录」，不传才是不限目录
    let cwd = params.0.get("cwd");
    let matches = |r: &SessionRecord| {
        (tool.is_empty() || r.tool == tool)
            && cwd.is_none_or(|cwd| r.cwd == *cwd)
            && (q.is_empty() || format!("{} {} {}", r.title, r.cwd, r.session_id).to_lowercase().contains(&q))
    };
    let mut sorted: Vec<&SessionRecord> = records.iter().collect();
    sorted.sort_by_key(|r| Reverse(r.updated_at));

    let rows: Vec<Value> = if params.get("group") == "roots" {
        let known: HashSet<SessionKey> = records.iter().map(key_of).collect();
        let mut children: HashMap<SessionKey, Vec<&SessionRecord>> = HashMap::new();
        let mut roots = Vec::new();
        for r in sorted {
            let parent = parent_key(r).filter(|p| r.extra_str("origin") == "subagent" && known.contains(p));
            match parent.filter(|p| *p != key_of(r)) {
                Some(parent) => children.entry(parent).or_default().push(r),
                None => roots.push(r),
            }
        }
        // 每条记录只有一个父会话，从根出发走不到的必然在环里
        let mut reached = 0;
        let mut pending = roots.clone();
        while let Some(r) = pending.pop() {
            reached += 1;
            pending.extend(children.get(&key_of(r)).into_iter().flatten());
        }
        if reached != records.len() {
            return Err(invalid("任务父子关系存在循环，请切换全部平铺并检查原生记录"));
        }
        roots.into_iter().filter_map(|r| tree(r, &children, &matches)).collect()
    } else {
        sorted.into_iter().filter(|r| matches(r)).map(record_json).collect()
    };

    let (offset, limit) = (params.number("offset", 0)?, params.number("limit", 100)?.min(500));
    if limit == 0 {
        return Err(invalid("limit 必须为正数"));
    }
    let page: Vec<_> = rows.iter().skip(offset).take(limit).collect();
    Ok(json!({"total": rows.len(), "offset": offset, "sessions": page}))
}

/// 自身或任一后代匹配时保留；matched 标明是否自身匹配。
fn tree(
    r: &SessionRecord,
    children: &HashMap<SessionKey, Vec<&SessionRecord>>,
    matches: &dyn Fn(&SessionRecord) -> bool,
) -> Option<Value> {
    let nested = children.get(&key_of(r)).into_iter().flatten();
    let nested: Vec<Value> = nested.filter_map(|c| tree(c, children, matches)).collect();
    let matched = matches(r);
    if !matched && nested.is_empty() {
        return None;
    }
    let mut v = record_json(r);
    v["children"] = nested.into();
    v["matched"] = matched.into();
    Some(v)
}

fn group_by_cwd(records: &[SessionRecord]) -> Value {
    let mut groups: BTreeMap<&str, Vec<&SessionRecord>> = BTreeMap::new();
    for r in records {
        groups.entry(&r.cwd).or_default().push(r);
    }
    let mut groups: Vec<_> = groups
        .into_iter()
        .map(|(cwd, rs)| {
            let latest = rs.iter().max_by_key(|r| r.updated_at).expect("分组非空");
            let tools: BTreeSet<_> = rs.iter().map(|r| &r.tool).collect();
            let row = json!({
                "cwd": cwd, "tools": tools, "n_sessions": rs.len(),
                "n_messages": rs.iter().map(|r| r.n_messages).sum::<u64>(),
                "last_active": latest.updated_iso(), "last_ts": latest.updated_at,
            });
            (latest.updated_at, row)
        })
        .collect();
    groups.sort_by_key(|(ts, _)| Reverse(*ts));
    json!({"groups": groups.into_iter().map(|(_, row)| row).collect::<Vec<_>>()})
}

/// 命令行 `serve`：启动并阻塞。
pub fn main(port: u16) -> Result<()> {
    if port == 0 {
        return Err(anyhow!("端口必须在 1–65535 之间"));
    }
    let server = Server::start(bind(port)?)?;
    log(format!("agentHUB Web UI → http://127.0.0.1:{port}  (Ctrl+C 停止)"));
    server.run()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::tests::{FakeReader, child, record};
    use crate::model::{Kind, Role};
    use tempfile::TempDir;

    fn app(reader: FakeReader) -> (TempDir, App) {
        let tmp = tempfile::tempdir().unwrap();
        let app = App::new(Hub::new(vec![Box::new(reader)], tmp.path().into()), 8322, 30);
        app.rescan().unwrap();
        (tmp, app)
    }

    fn conversation() -> FakeReader {
        let msg = |role, text: &str| Message { role, text: text.into(), ..Default::default() };
        FakeReader {
            records: vec![SessionRecord { title: "测试".into(), ..record("dsh", "session-a") }],
            messages: vec![
                msg(Role::User, "问1"),
                msg(Role::Assistant, "过程"),
                Message { kind: Kind::Thinking, ..msg(Role::Assistant, "想") },
                msg(Role::Assistant, "答1"),
                msg(Role::User, "问2"),
                msg(Role::Assistant, "Needle 答2"),
            ],
            ..Default::default()
        }
    }

    fn call(app: &App, method: &str, uri: &str, body: &Value) -> (u16, Value) {
        let headers = HeaderMap::from_iter([(header::HOST, "127.0.0.1:8322".parse().unwrap())]);
        let (path, query) = uri.split_once('?').unwrap_or((uri, ""));
        let method = method.parse().unwrap();
        let reply = app.respond(&method, path, query, &headers, body.to_string().as_bytes());
        (reply.status.as_u16(), serde_json::from_slice(&reply.body).unwrap_or(Value::Null))
    }

    fn get(app: &App, uri: &str) -> Value {
        let (status, value) = call(app, "GET", uri, &Value::Null);
        assert_eq!(status, 200, "{uri}: {value}");
        value
    }

    fn list<'a>(v: &'a Value, items: &str, key: &str) -> Vec<&'a str> {
        array_of(v, items).iter().map(|x| str_of(x, key)).collect()
    }

    #[test]
    fn foreign_host_and_origin_are_rejected() {
        let (_tmp, app) = app(FakeReader::default());
        let status = |host: &str, origin: Option<&str>| {
            let mut headers = HeaderMap::from_iter([(header::HOST, host.parse().unwrap())]);
            if let Some(origin) = origin {
                headers.insert(header::ORIGIN, origin.parse().unwrap());
            }
            app.respond(&Method::GET, "/api/stats", "", &headers, b"").status.as_u16()
        };
        assert_eq!(status("127.0.0.1:8322", None), 200);
        assert_eq!(status("localhost:8322", Some("http://localhost:8322")), 200);
        assert_eq!(status("evil.com:8322", None), 403);
        assert_eq!(status("127.0.0.1:9999", None), 403);
        for origin in ["http://evil.com", "null", "http://127.0.0.1:8322.evil.com"] {
            assert_eq!(status("127.0.0.1:8322", Some(origin)), 403, "{origin}");
        }
    }

    #[test]
    fn static_files_are_served_from_the_bundle_only() {
        for (path, content_type) in [
            ("/", "text/html; charset=utf-8"),
            ("/web/app.js", "text/javascript; charset=utf-8"),
            ("/web/app.css", "text/css; charset=utf-8"),
            ("/web/vendor/fonts/KaTeX_Main-Regular.woff2", "font/woff2"),
        ] {
            let reply = static_file(path);
            assert_eq!((reply.status.as_u16(), reply.content_type.as_str()), (200, content_type), "{path}");
        }
        for path in ["/web/../Cargo.toml", "/web/nope", "/etc/passwd"] {
            assert_eq!(static_file(path).status.as_u16(), 404, "{path}");
        }
    }

    #[test]
    fn views_order_and_search() {
        let (_tmp, app) = app(conversation());
        let texts = |query: &str| -> Vec<String> {
            let v = get(&app, &format!("/api/session/dsh/a?{query}"));
            list(&v, "messages", "text").into_iter().map(String::from).collect()
        };
        assert_eq!(texts("view=chat"), ["问1", "答1", "问2", "Needle 答2"]);
        assert_eq!(texts("view=user"), ["问1", "问2"]);
        assert_eq!(texts("view=ai&order=desc"), ["Needle 答2", "答1"]);
        assert_eq!(texts("view=full").len(), 6);
        let found = get(&app, "/api/session/dsh/a?view=chat&q=needle");
        assert_eq!(found["matches"], json!([found["messages"][3]["id"]]));
        assert_eq!(call(&app, "GET", "/api/session/dsh/zzz", &Value::Null).0, 404);
        assert_eq!(call(&app, "GET", "/api/session/dsh/a?offset=-1", &Value::Null).0, 400);
    }

    #[test]
    fn exports() {
        let (tmp, app) = app(conversation());
        let saved = get(&app, "/api/export/dsh/a?mode=user");
        let markdown = str_of(&saved, "markdown");
        assert!(markdown.contains("问2") && !markdown.contains("答1"));
        assert_eq!(std::fs::read_to_string(str_of(&saved, "path")).unwrap(), markdown);
        assert!(str_of(&saved, "path").starts_with(tmp.path().to_str().unwrap()));

        let session = get(&app, "/api/session/dsh/a?view=full");
        let pick = json!({"message_ids": [session["messages"][5]["id"]]});
        let (status, excerpt) = call(&app, "POST", "/api/excerpt/dsh/a", &pick);
        assert_eq!((status, &excerpt["count"]), (200, &json!(1)));
        assert!(
            str_of(&excerpt, "markdown").contains("Needle") && !str_of(&excerpt, "markdown").contains("问1")
        );
        for bad in [
            json!({"message_ids": []}),
            json!({"message_ids": ["gone"]}),
            json!({"message_ids": [1]}),
            json!([]),
        ] {
            assert_eq!(call(&app, "POST", "/api/excerpt/dsh/a", &bad).0, 400, "{bad}");
        }

        let item = json!({"tool": "dsh", "id": "a"});
        let (status, multi) = call(&app, "POST", "/api/export-multi", &json!({"items": [item]}));
        assert_eq!(status, 200);
        assert!(str_of(&multi, "markdown").contains("1. [dsh] 测试（`未知目录`）"));
        assert_eq!(call(&app, "POST", "/api/export-multi", &json!({"items": [item, item]})).0, 400);
        assert_eq!(call(&app, "POST", "/api/export-multi", &json!({"items": []})).0, 400);
    }

    #[test]
    fn session_tree_and_directory_filter() {
        let at = |cwd: &str, r: SessionRecord| SessionRecord { cwd: cwd.into(), ..r };
        let needle = SessionRecord { title: "Needle".into(), ..child("dsh", "kid", "root") };
        let records = vec![
            at("/work", record("dsh", "session-root")),
            at("/work", needle),
            at("/workspace", record("dsh", "other")),
            record("dsh", "unknown"),
        ];
        let (_tmp, app) = app(FakeReader { records, ..Default::default() });
        let ids = |uri: &str| -> Vec<String> {
            list(&get(&app, uri), "sessions", "session_id").into_iter().map(String::from).collect()
        };
        assert_eq!(ids("/api/sessions?group=roots&cwd=%2Fwork"), ["session-root"]);
        assert_eq!(ids("/api/sessions?cwd="), ["unknown"]);
        assert_eq!(ids("/api/sessions").len(), 4);
        // 子任务命中时带出父任务，但父任务标为未匹配
        let found = get(&app, "/api/sessions?group=roots&q=needle");
        let root = &found["sessions"][0];
        assert_eq!((&root["matched"], &root["children"][0]["session_id"]), (&json!(false), &json!("kid")));
        assert_eq!(get(&app, "/api/session/dsh/root")["session"]["children"][0]["session_id"], "kid");
        assert_eq!(call(&app, "GET", "/api/sessions?limit=0", &Value::Null).0, 400);
        assert_eq!(get(&app, "/api/cwd")["groups"].as_array().unwrap().len(), 3);
        assert_eq!(get(&app, "/api/stats")["by_tool"]["dsh"]["n"], 4);
    }

    #[test]
    fn cycles_are_reported() {
        let records = vec![child("dsh", "a", "b"), child("dsh", "b", "a"), record("dsh", "c")];
        let (_tmp, app) = app(FakeReader { records, ..Default::default() });
        let (status, body) = call(&app, "GET", "/api/sessions?group=roots", &Value::Null);
        assert_eq!(status, 400);
        assert!(str_of(&body, "error").contains("循环"));
        assert_eq!(get(&app, "/api/sessions")["total"], 3);
    }

    #[test]
    fn failed_rescan_keeps_snapshot_and_reports() {
        struct Shared(Arc<FakeReader>);
        impl crate::readers::Reader for Shared {
            fn tool(&self) -> &'static str {
                "dsh"
            }
            fn scan(&self) -> Result<crate::readers::Scan> {
                self.0.scan()
            }
            fn read_messages(&self, rec: &SessionRecord) -> Result<Vec<Message>> {
                self.0.read_messages(rec)
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let reader = Arc::new(conversation());
        let app = App::new(Hub::new(vec![Box::new(Shared(reader.clone()))], tmp.path().into()), 8322, 30);
        app.rescan().unwrap();
        *reader.scan_error.lock().unwrap() = Some("坏文件".into());
        assert_eq!(call(&app, "POST", "/api/scan", &Value::Null).0, 500);
        let stats = get(&app, "/api/stats");
        assert_eq!(stats["total"], 1); // 原快照不动
        assert!(stats["problems"][0].as_str().unwrap().contains("坏文件")); // 页面顶部可见
        *reader.scan_error.lock().unwrap() = None;
        assert_eq!(call(&app, "POST", "/api/scan", &Value::Null).0, 200);
        assert_eq!(get(&app, "/api/stats")["problems"], json!([]));
    }
}
