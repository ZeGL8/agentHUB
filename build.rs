//! Windows 可执行文件的图标与版本信息；其他平台无事可做。

fn main() {
    println!("cargo:rerun-if-changed=packaging/agenthub.ico");
    #[cfg(windows)]
    winresource::WindowsResource::new()
        .set_icon("packaging/agenthub.ico")
        .set("ProductName", "agentHUB 会话索引与交接器")
        .set("FileDescription", "agentHUB 会话索引与交接器")
        .set("CompanyName", "ZeGL8")
        .set("LegalCopyright", "MIT License")
        .compile()
        .expect("写入 Windows 资源失败");
}
