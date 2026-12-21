//! 使用真实本地 IPC 和 HTTP 上游验证 agent 管道，不启动系统扩展。
use llm_inspector_capture_ipc as ipc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_receives_metadata_and_forwards_a_real_request() {
    #[cfg(unix)]
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    #[cfg(not(unix))]
    let dir = tempfile::tempdir().unwrap();
    llm_inspector_tls_mitm::CaStore::new(dir.path().join("ca"))
        .init_at()
        .unwrap();
    let data_dir = dir.path().to_path_buf();
    let agent = tokio::spawn(async move { llm_inspector_runtime::run(&data_dir).await });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !dir.path().join("agent-status.json").exists() {
        assert!(!agent.is_finished(), "agent unexpectedly exited");
        assert!(tokio::time::Instant::now() < deadline, "agent not ready");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        loop {
            let b = socket.read_u8().await.unwrap();
            request.push(b);
            if request.ends_with(b"\r\n\r\n") {
                break;
            }
            assert!(request.len() < 8192);
        }
        assert!(request.starts_with(b"GET /agent-test HTTP/1.1"));
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nagent-ok")
            .await
            .unwrap();
    });
    let mut pipe = ipc::connect_endpoint(dir.path()).await.unwrap();
    ipc::open_flow(
        &mut pipe,
        &ipc::FlowOpen {
            flow: 1,
            pid: 42,
            process_path: Some("test-agent".into()),
            source: "127.0.0.1:1234".parse().unwrap(),
            host: address.ip().to_string(),
            port: address.port(),
        },
    )
    .await
    .unwrap();
    pipe.write_all(b"GET /agent-test HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), pipe.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.ends_with(b"agent-ok"));
    assert!(dir.path().join("traces.sqlite").exists());
    server.await.unwrap();
    // 第二个实例不得接管仍存活实例的套接字或数据库。
    assert!(llm_inspector_runtime::run(dir.path()).await.is_err());
    #[cfg(unix)]
    assert!(ipc::socket_path(dir.path()).exists());
    // 暂停时拒绝新的观测握手，捕获侧可在未交付应用字节时走直连。
    std::fs::write(dir.path().join("agent.paused"), b"").unwrap();
    let mut paused_pipe = ipc::connect_endpoint(dir.path()).await.unwrap();
    let rejected = tokio::time::timeout(
        Duration::from_secs(3),
        ipc::open_flow(
            &mut paused_pipe,
            &ipc::FlowOpen {
                flow: 2,
                pid: 42,
                process_path: None,
                source: "127.0.0.1:1".parse().unwrap(),
                host: "127.0.0.1".into(),
                port: 443,
            },
        ),
    )
    .await
    .unwrap();
    assert!(rejected.is_err());
    agent.abort();
    let _ = agent.await;
    // 包装入口取消后，内嵌核心在自己的任务被调度取消时完成清理。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while ipc::socket_path(dir.path()).exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!ipc::socket_path(dir.path()).exists());
}
