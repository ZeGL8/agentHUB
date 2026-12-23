//! 桌面版入口：同一套本地服务，外面套一个原生窗口（macOS 用 WKWebView，Windows 用 WebView2）。
//!
//! 首轮扫描可能要几秒，所以窗口先显示启动页，服务在后台线程就绪后再切换到主页面。

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::fs::{self, File};
use std::net::TcpListener;
use std::path::PathBuf;

use agenthub::server::{Server, bind};
use agenthub::{VERSION, data_dir, log};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::{Window, WindowBuilder};
use wry::{NewWindowResponse, WebContext, WebViewBuilder};

/// 优先用固定端口：页面设置（主题）按「地址 + 端口」保存，端口每次都变就会丢失。
const PREFERRED_PORT: u16 = 47822;

const SPLASH: &str = include_str!("splash.html");

/// 供页面调用的「另存为」；对话框是模态的，同一时刻只有一个请求。
const BRIDGE: &str = "
    window.desktopSave = (name, text) => new Promise((resolve) => {
        window.desktopSaved = resolve;
        window.ipc.postMessage(JSON.stringify({ name, text }));
    });
";

enum Message {
    /// 服务已就绪，切换到主页面
    Ready,
    /// 服务启动失败，在启动页上显示原因
    Failed(String),
    /// 页面请求保存文件
    Save(String),
    /// 保存结束，把结果交还页面
    Saved(Value),
}

fn main() {
    if let Err(e) = run() {
        let text = format!("{e:#}");
        log(format!("启动失败：{text}"));
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title("agentHUB 启动失败")
            .set_description(text)
            .show();
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let dir = data_dir();
    fs::create_dir_all(&dir).with_context(|| dir.display().to_string())?;
    let log_path = dir.join("desktop.log");
    agenthub::log_to(
        File::options()
            .create(true)
            .append(true)
            .open(&log_path)
            .with_context(|| log_path.display().to_string())?,
    );
    log(format!("agentHUB {VERSION} 桌面版启动"));

    let event_loop = EventLoopBuilder::<Message>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    report_panics(proxy.clone());

    let listener = bind(PREFERRED_PORT).or_else(|_| bind(0))?;
    let origin = format!("http://{}/", listener.local_addr()?);
    serve(listener, proxy.clone());

    #[cfg(target_os = "macos")]
    let _menu = macos_menu()?;
    let window = WindowBuilder::new()
        .with_title("agentHUB — 会话索引与交接")
        .with_inner_size(LogicalSize::new(1360, 880))
        .with_min_inner_size(LogicalSize::new(960, 620))
        .build(&event_loop)?;

    // 窗口里只显示自己的页面，会话中的外部链接交给系统浏览器
    let (own, own_window) = (origin.clone(), origin.clone());
    let mut context = WebContext::new(Some(dir.join("webview")));
    let webview = WebViewBuilder::new_with_web_context(&mut context)
        .with_html(SPLASH)
        .with_initialization_script(BRIDGE)
        .with_devtools(cfg!(debug_assertions))
        .with_navigation_handler(move |url| {
            let internal = url.starts_with(&own) || url.starts_with("about:") || url.starts_with("data:");
            if !internal {
                open_externally(&url);
            }
            internal
        })
        .with_new_window_req_handler(move |url, _| {
            if !url.starts_with(&own_window) {
                open_externally(&url);
            }
            NewWindowResponse::Deny
        })
        .with_ipc_handler({
            let proxy = proxy.clone();
            move |request| send(&proxy, Message::Save(request.into_body()))
        })
        .build(&window)?;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        let result = match event {
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                *control_flow = ControlFlow::Exit;
                Ok(())
            }
            Event::UserEvent(Message::Ready) => webview.load_url(&origin),
            Event::UserEvent(Message::Failed(reason)) => {
                let text = format!("启动失败：{reason}\n\n日志：{}", log_path.display());
                webview.evaluate_script(&format!("window.fail?.({})", json!(text)))
            }
            Event::UserEvent(Message::Save(request)) => {
                save(&window, &request, proxy.clone());
                Ok(())
            }
            Event::UserEvent(Message::Saved(result)) => {
                webview.evaluate_script(&format!("window.desktopSaved({result})"))
            }
            _ => Ok(()),
        };
        if let Err(e) = result {
            log(format!("窗口操作失败：{e}"));
        }
    })
}

/// 事件循环退出后进程也随之结束，此时发送失败无需处理。
fn send(proxy: &EventLoopProxy<Message>, message: Message) {
    let _ = proxy.send_event(message);
}

fn serve(listener: TcpListener, proxy: EventLoopProxy<Message>) {
    std::thread::spawn(move || {
        let result = Server::start(listener).and_then(|server| {
            send(&proxy, Message::Ready);
            server.run()
        });
        if let Err(e) = result {
            log(format!("服务出错：{e:#}"));
            send(&proxy, Message::Failed(format!("{e:#}")));
        }
    });
}

/// 没有终端可看：崩溃信息写进日志，若还在启动页则直接显示出来。
fn report_panics(proxy: EventLoopProxy<Message>) {
    std::panic::set_hook(Box::new(move |info| {
        log(format!("程序错误：{info}\n{}", std::backtrace::Backtrace::force_capture()));
        send(&proxy, Message::Failed(info.to_string()));
    }));
}

fn open_externally(url: &str) {
    let supported = ["http://", "https://", "mailto:"].iter().any(|scheme| url.starts_with(scheme));
    if supported && let Err(e) = open::that_detached(url) {
        log(format!("无法打开链接：{e}"));
    }
}

/// 弹出系统「另存为」；对话框在主线程创建，等待与写文件放到后台，不阻塞窗口。
fn save(window: &Window, request: &str, proxy: EventLoopProxy<Message>) {
    let request: Value = serde_json::from_str(request).expect("消息只来自本程序注入的脚本");
    let field = |key: &str| request[key].as_str().unwrap_or_default().to_owned();
    let text = field("text");
    let dialog = rfd::AsyncFileDialog::new()
        .set_parent(window)
        .set_file_name(field("name"))
        .add_filter("Markdown", &["md"])
        .save_file();
    std::thread::spawn(move || {
        let result = match pollster::block_on(dialog) {
            None => json!({}),
            Some(file) => write(file.path().into(), &text),
        };
        send(&proxy, Message::Saved(result));
    });
}

fn write(path: PathBuf, text: &str) -> Value {
    match fs::write(&path, text) {
        Ok(()) => json!({"path": path}),
        Err(e) => json!({"error": e.to_string()}),
    }
}

/// macOS 的复制、粘贴、退出等快捷键由菜单提供，没有菜单就不起作用。
#[cfg(target_os = "macos")]
fn macos_menu() -> Result<muda::Menu> {
    use muda::{AboutMetadata, Menu, PredefinedMenuItem as Item, Submenu};
    let about = AboutMetadata { version: Some(VERSION.into()), ..Default::default() };
    let menu = Menu::with_items(&[
        &Submenu::with_items(
            "agentHUB",
            true,
            &[
                &Item::about(Some("关于 agentHUB"), Some(about)),
                &Item::separator(),
                &Item::hide(Some("隐藏 agentHUB")),
                &Item::hide_others(Some("隐藏其他")),
                &Item::show_all(Some("全部显示")),
                &Item::separator(),
                &Item::quit(Some("退出 agentHUB")),
            ],
        )?,
        &Submenu::with_items(
            "编辑",
            true,
            &[
                &Item::undo(Some("撤销")),
                &Item::redo(Some("重做")),
                &Item::separator(),
                &Item::cut(Some("剪切")),
                &Item::copy(Some("拷贝")),
                &Item::paste(Some("粘贴")),
                &Item::select_all(Some("全选")),
            ],
        )?,
        &Submenu::with_items(
            "窗口",
            true,
            &[
                &Item::minimize(Some("最小化")),
                &Item::fullscreen(Some("进入全屏幕")),
                &Item::separator(),
                &Item::close_window(Some("关闭窗口")),
            ],
        )?,
    ])?;
    menu.init_for_nsapp();
    Ok(menu)
}
