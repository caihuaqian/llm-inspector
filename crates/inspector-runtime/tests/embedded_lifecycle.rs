//! 验证桌面使用的同一启动事务：进程身份、自定义目录、热配置和失败回滚。
use llm_inspector_runtime::{ApplicationRuntime, runtime_config::CliOverrides};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn request(
    address: std::net::SocketAddr,
    method: &str,
    path: &str,
    body: &str,
) -> serde_json::Value {
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream.write_all(format!("{method} {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    let response = String::from_utf8(response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
}

#[tokio::test]
async fn embedded_services_share_pid_directory_and_release_resources_on_shutdown() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    llm_inspector_tls_mitm::CaStore::new(dir.path().join("ca"))
        .init_at()
        .unwrap();
    let overrides = CliOverrides {
        filters: Some(vec![
            llm_inspector_runtime::runtime_config::FilterSpec::Str("codex".into()),
        ]),
        ..Default::default()
    };
    let app = ApplicationRuntime::start(dir.path(), &overrides, 0)
        .await
        .unwrap();
    let address = app.api.local_addr();
    let status = request(address, "GET", "/api/host-status", "").await;
    assert_eq!(status["pid"], std::process::id());
    assert_eq!(status["data_dir"], dir.path().to_str().unwrap());
    assert_eq!(app.core.status().pid, std::process::id());
    assert!(app.core.status().ready);
    assert!(
        ApplicationRuntime::start(dir.path(), &Default::default(), 0)
            .await
            .is_err()
    );
    assert!(app.core.status().running);

    let config = request(address, "GET", "/api/runtime-config", "").await;
    assert_eq!(config["saved"]["filters"][0], "codex");
    let mut updated = config["saved"].clone();
    updated["unknown"] = "full".into();
    let result = request(address, "PUT", "/api/runtime-config", &updated.to_string()).await;
    assert_eq!(result["ok"], true);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    loop {
        let applied = std::fs::read(dir.path().join("runtime-config.applied.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
        if applied.is_some_and(|v| v["unknown"] == "full") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "热配置未应用到同进程观测核心"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    app.core.pause(true).unwrap();
    assert!(app.core.status().paused);
    app.core.pause(false).unwrap();
    assert!(!app.core.status().paused);

    // 保持一个 SSE 客户端，确认它不会阻止主应用收尾。
    let mut events = tokio::net::TcpStream::connect(address).await.unwrap();
    events
        .write_all(format!("GET /api/events HTTP/1.1\r\nHost: {address}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut headers = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !headers.ends_with(b"\r\n\r\n") {
            headers.push(events.read_u8().await.unwrap());
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), app.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert!(!dir.path().join("agent-flow.sock").exists());
    assert!(!dir.path().join("agent-status.json").exists());
    assert!(tokio::net::TcpStream::connect(address).await.is_err());
    let mut byte = [0];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), events.read(&mut byte))
            .await
            .unwrap()
            .unwrap(),
        0
    );

    let restarted = ApplicationRuntime::start(dir.path(), &Default::default(), address.port())
        .await
        .unwrap();
    let config = request(address, "GET", "/api/runtime-config", "").await;
    assert_eq!(config["saved"]["unknown"], "full");
    assert_eq!(config["saved"]["filters"][0], "codex");
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn occupied_api_port_rolls_back_core_and_releases_the_directory_lock() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    llm_inspector_tls_mitm::CaStore::new(dir.path().join("ca"))
        .init_at()
        .unwrap();
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = occupied.local_addr().unwrap().port();
    assert!(
        ApplicationRuntime::start(dir.path(), &Default::default(), port)
            .await
            .is_err()
    );
    assert!(!dir.path().join("agent-flow.sock").exists());
    assert!(!dir.path().join("agent-status.json").exists());
    drop(occupied);
    let app = ApplicationRuntime::start(dir.path(), &Default::default(), port)
        .await
        .unwrap();
    app.shutdown().await.unwrap();
}
