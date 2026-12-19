//! L1 端到端（root-only，`--ignored`）：eBPF connect 改写 → TUN → 重组 → 捕获交付。
//!
//! 形状：本测试进程起一个明文 HTTP 上游（测试进程自身不在选中集——89 §五
//! 自身硬排除）；子进程直接起 `curl`（91 号生命周期钩子落地后短命进程
//! 原生可捕——**exec 事件在 curl 首条用户态指令前就把 TGID 写入集合**，
//! 此前 86 号 #6 竞态时代需要的"先活 1.5s 再发请求"时序构造已删除，
//! 这本身就是竞态根治的自证）。
//! 包路径：curl socket（connect 被 eBPF 改写 FAKE）→ lis0 TUN → 重组栈
//! (SYN 门控) → preconnect 真实目的地 → accept → CapturedConnection 到达
//! 本测试 → 桥接回上游 → curl 拿到 200。
//! 断言（curl 出口 / 捕获目的地 / 进程归属 / 上游所见）齐全才算过。
//!
//! 运行（服务器 root）：LIS_BPF_OBJ=<.o> cargo test -p llm-inspector-capture-linux \
//!   --test e2e_linux -- --ignored --nocapture

#![cfg(target_os = "linux")]

use std::time::Duration;

use llm_inspector_capture_core::{CaptureBackend as _, CaptureFilter};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "需要 root + eBPF/TUN"]
async fn curl_http_roundtrip_through_tun_stack() {
    if !is_root() {
        eprintln!("非 root，跳过");
        return;
    }

    // ① 明文 HTTP 上游（本测试进程，comm=测试名 → 不被拦截）
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_port = upstream.local_addr().unwrap().port();
    let upstream_task = tokio::spawn(async move {
        let (mut sock, _) = upstream.accept().await.unwrap();
        // 读到完整请求头为止（经重组栈桥接的请求可能分多段到达——单次 read 不够）
        let mut req = String::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = sock.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            req.push_str(&String::from_utf8_lossy(&buf[..n]));
            if req.contains("\r\n\r\n") {
                break;
            }
        }
        let resp =
            "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 7\r\n\r\nlis-l1!\r\n";
        sock.write_all(resp.as_bytes()).await.unwrap();
        req
    });

    // ② 捕获会话。data_dir 用独立临时目录（87 号 P0-B：读宿主
    // ~/.llm-inspector/runtime-config.json 会覆盖测试注入的过滤规则）
    let bpf_obj = llm_inspector_capture_linux::resolve_bpf_obj(None).expect("BPF .o 未找到");
    let data_dir = std::env::temp_dir().join(format!("lis-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&data_dir).unwrap();
    let backend = llm_inspector_capture_linux::LinuxBackend::new()
        .with_bpf_obj(bpf_obj)
        .with_data_dir(&data_dir);
    let mut session = backend
        .start(CaptureFilter::ProcessName("curl".into()))
        .await
        .expect("捕获会话启动失败");

    // ③ 子进程 curl 直接起（start() 返回即无盲窗：tracepoint 在 curl 的
    // exec 返回用户态前已推事件、用户态已回写 TGID——91 号四步时序的自证）
    let url = format!("http://127.0.0.1:{upstream_port}/lis-l1");
    let curl_task = tokio::spawn(async move {
        tokio::process::Command::new("curl")
            .args([
                "-s",
                "--max-time",
                "20",
                "-o",
                "/dev/null",
                "-w",
                "%{http_code}",
                &url,
            ])
            .kill_on_drop(true)
            .output()
            .await
            .expect("curl 执行失败")
    });

    // ④ 等捕获连接到达
    let conn = tokio::time::timeout(Duration::from_secs(15), session.next_connection())
        .await
        .expect("等待 CapturedConnection 超时")
        .expect("会话提前结束");
    assert_eq!(conn.destination.host(), "127.0.0.1");
    assert_eq!(conn.destination.port(), upstream_port);
    assert!(conn.process.is_some(), "进程归属应可解析");
    let proc_exe = conn
        .process
        .as_ref()
        .and_then(|p| p.executable.as_ref())
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    assert!(
        proc_exe.ends_with("/curl"),
        "归属应指向 curl（DstEntry.tgid 直取），实得 {proc_exe:?}"
    );

    // ⑤ 桥接（=观测管线的 1:1 语义，此处不解析只转发）
    let mut upstream_conn = conn.preconnected.expect("preconnected 应存在");
    let mut captured = conn.stream;
    let bridge = tokio::spawn(async move {
        let _ = tokio::io::copy_bidirectional(&mut captured, &mut upstream_conn).await;
    });

    // ⑥ curl 的出口结果（-w %{http_code} → "200"）
    let child = curl_task.await.expect("curl 任务 panic");
    let code = String::from_utf8_lossy(&child.stdout).to_string();
    assert_eq!(code.trim(), "200", "curl 应拿到 200，实得 {code:?}");

    // ⑦ 上游真的看到了同一条请求（Host 保留——82 号语义抽查）
    let req = tokio::time::timeout(Duration::from_secs(5), upstream_task)
        .await
        .expect("上游等待超时")
        .unwrap();
    assert!(req.contains("GET /lis-l1"), "上游请求错: {req}");
    assert!(req.contains("Host: 127.0.0.1"), "Host 应保留: {req}");

    bridge.abort();
    session.stop();
    let _ = std::fs::remove_dir_all(&data_dir); // 临时 data_dir 清理（best-effort）
}
