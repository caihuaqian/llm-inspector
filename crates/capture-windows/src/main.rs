#![cfg_attr(
    all(windows, not(debug_assertions)),
    windows_subsystem = "windows"
)]

#[cfg(not(windows))]
fn main() {
    eprintln!("lis-capture-windows 仅支持在 Windows 上运行");
    std::process::exit(1);
}

#[cfg(windows)]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut data_dir = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".llm-inspector");
    let mut parent_pid: Option<u32> = None;
    let mut max_run_secs: Option<u64> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => {
                data_dir = std::path::PathBuf::from(
                    args.next()
                        .ok_or_else(|| anyhow::anyhow!("--data-dir 缺少参数"))?,
                );
            }
            "--parent-pid" => {
                let v = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--parent-pid 缺少参数"))?;
                parent_pid = Some(v.parse()?);
            }
            "--max-run-secs" => {
                let v = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--max-run-secs 缺少参数"))?;
                max_run_secs = Some(v.parse()?);
            }
            _ => anyhow::bail!("未知参数: {arg}"),
        }
    }

    let _ = std::fs::create_dir_all(&data_dir);
    if let Ok(log_file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(data_dir.join("capture-windows.log"))
    {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "info".into()),
            )
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(log_file))
            .try_init();
    }

    llm_inspector_capture_windows::run(llm_inspector_capture_windows::CaptureOptions {
        data_dir,
        parent_pid,
        max_run_secs,
    })
    .await
}
