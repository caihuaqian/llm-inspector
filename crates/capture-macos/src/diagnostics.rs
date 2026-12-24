//! 扩展仅保留低频生命周期、内存心跳和 panic 留痕，不记录应用载荷。
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
static DIRECTORY: OnceLock<PathBuf> = OnceLock::new();
static LOG_LOCK: Mutex<()> = Mutex::new(());

pub fn record(dir: &Path, event: &str) {
    let Ok(_lock) = LOG_LOCK.lock() else { return };
    let path = dir.join("extension.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 512 * 1024) {
        let previous = dir.join("extension.log.1");
        let _ = std::fs::rename(&path, previous);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(file, "[扩展] ts={now} {event}");
    }
}

pub fn start(dir: &Path, stopped: Arc<AtomicBool>) {
    if DIRECTORY.set(dir.to_path_buf()).is_ok() {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if let Some(dir) = DIRECTORY.get() {
                record(dir, &format!("Rust panic: {info}"));
            }
            previous(info);
        }));
    }
    record(dir, "轻量捕获入口启动");
    let dir = dir.to_path_buf();
    let _ = std::thread::Builder::new()
        .name("lis-ext-heartbeat".into())
        .spawn(move || {
            let mut ticks = 0;
            while !stopped.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(1));
                ticks += 1;
                if ticks % 30 == 0 && !stopped.load(Ordering::Relaxed) {
                    let (accepted, rejected) = crate::runtime_config::claim_counts();
                    let active = crate::runtime_config::active_flows();
                    let pending = crate::runtime_config::pending_flows();
                    let pending_v6 = crate::runtime_config::pending_v6_flows();
                    let saturated = crate::runtime_config::saturated_count();
                    record(
                        &dir,
                        &format!(
                            "心跳 rss={}KB active={active}/{} pending={pending}(v6:{pending_v6}) claimed={accepted} passed={rejected} saturated={saturated}",
                            rss_kb(),
                            crate::runtime_config::max_active_flows(),
                        ),
                    );
                }
            }
        });
}

#[cfg(target_os = "macos")]
fn rss_kb() -> u64 {
    // 安全性：仅在此 FFI 边界提供正确大小的结构及计数给内核填写。
    unsafe {
        let mut info: libc::mach_task_basic_info_data_t = std::mem::zeroed();
        let mut count = (std::mem::size_of_val(&info) / std::mem::size_of::<libc::natural_t>())
            as libc::mach_msg_type_number_t;
        if libc::task_info(
            libc::mach_task_self(),
            libc::MACH_TASK_BASIC_INFO,
            &mut info as *mut _ as libc::task_info_t,
            &mut count,
        ) == libc::KERN_SUCCESS
        {
            info.resident_size / 1024
        } else {
            0
        }
    }
}
#[cfg(not(target_os = "macos"))]
fn rss_kb() -> u64 {
    0
}
