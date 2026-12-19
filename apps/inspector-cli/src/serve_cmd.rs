//! 开发用独立读面入口；发布版由 Tauri 直接启动同一 HTTP 模块。
use anyhow::Result;
use std::path::Path;

pub async fn run(data_dir: &Path, port: u16) -> Result<()> {
    for _ in 0..60 {
        if data_dir.join("traces.sqlite").exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    let mut server = llm_inspector_api::HttpServer::start(data_dir, port).await?;
    println!("llm-inspector serve → http://{}", server.local_addr());
    tokio::select! {
        result = server.wait() => result,
        _ = tokio::signal::ctrl_c() => server.shutdown().await,
    }
}
