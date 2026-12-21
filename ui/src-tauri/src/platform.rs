//! 平台桥接只在当前主进程内调用系统 API，不启动安装器或观测子进程。
#[cfg(target_os = "macos")]
mod native {
    use std::ffi::{c_char, c_void, CStr, CString};
    use tokio::sync::oneshot;
    type Sender = oneshot::Sender<anyhow::Result<()>>;
    type Callback = extern "C" fn(*mut c_void, i32, *const c_char);
    unsafe extern "C" {
        fn lis_platform_start(directory: *const c_char, callback: Callback, context: *mut c_void);
        fn lis_platform_stop(callback: Callback, context: *mut c_void);
        fn lis_platform_set_login(enabled: i32, callback: Callback, context: *mut c_void);
        fn lis_platform_login_enabled() -> i32;
        fn lis_platform_activate_existing() -> i32;
    }
    extern "C" fn complete(context: *mut c_void, code: i32, message: *const c_char) {
        // 桥接保证每次操作只完成一次；Swift 回调结束前保持字符串有效。
        let sender = unsafe { Box::from_raw(context.cast::<Sender>()) };
        let result = if code == 0 {
            Ok(())
        } else {
            let text = if message.is_null() {
                "平台操作失败".into()
            } else {
                unsafe { CStr::from_ptr(message) }
                    .to_string_lossy()
                    .into_owned()
            };
            Err(anyhow::anyhow!(text))
        };
        let _ = sender.send(result);
    }
    async fn call(operation: impl FnOnce(Callback, *mut c_void)) -> anyhow::Result<()> {
        let (sender, receiver) = oneshot::channel::<anyhow::Result<()>>();
        operation(complete, Box::into_raw(Box::new(sender)).cast());
        receiver
            .await
            .map_err(|_| anyhow::anyhow!("平台回调已关闭"))?
    }
    pub async fn start(directory: &std::path::Path) -> anyhow::Result<()> {
        let directory = CString::new(directory.as_os_str().as_encoded_bytes())?;
        call(|callback, context| unsafe {
            lis_platform_start(directory.as_ptr(), callback, context)
        })
        .await
    }
    pub async fn stop() -> anyhow::Result<()> {
        call(|callback, context| unsafe { lis_platform_stop(callback, context) }).await
    }
    pub async fn set_login(enabled: bool) -> anyhow::Result<()> {
        call(|callback, context| unsafe {
            lis_platform_set_login(enabled.into(), callback, context)
        })
        .await
    }
    pub fn login_enabled() -> i32 {
        unsafe { lis_platform_login_enabled() }
    }
    pub fn activate_existing() -> bool {
        unsafe { lis_platform_activate_existing() != 0 }
    }
}

#[cfg(target_os = "macos")]
pub use native::*;

#[cfg(target_os = "windows")]
mod win {
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const RUN_REG_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    const RUN_REG_VAL: &str = "LLM Inspector";

    static CHILD: OnceLock<Mutex<Option<std::process::Child>>> = OnceLock::new();
    static DATA_DIR: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();

    fn child_slot() -> &'static Mutex<Option<std::process::Child>> {
        CHILD.get_or_init(|| Mutex::new(None))
    }

    fn dir_slot() -> &'static Mutex<Option<PathBuf>> {
        DATA_DIR.get_or_init(|| Mutex::new(None))
    }

    fn is_elevated() -> bool {
        use windows_sys::Win32::UI::Shell::IsUserAnAdmin;
        // SAFETY: Win32 Shell32 helper checking whether current process token belongs to Administrators.
        unsafe { IsUserAnAdmin() != 0 }
    }

    fn wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn capture_exe_path() -> anyhow::Result<PathBuf> {
        let cur = std::env::current_exe()?;
        let dir = cur
            .parent()
            .ok_or_else(|| anyhow::anyhow!("无法定位主程序所在目录"))?;
        let candidate = dir.join("lis-capture-windows.exe");
        if candidate.is_file() {
            return Ok(candidate);
        }
        anyhow::bail!("未找到捕获组件：{}", candidate.display())
    }

    fn status_fresh_pid(directory: &Path) -> Option<u32> {
        let bytes = std::fs::read(directory.join("capture-status.json")).ok()?;
        let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        let ts = v["ts_ms"].as_u64()?;
        let pid = v["pid"].as_u64()? as u32;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        (now.saturating_sub(ts) < 3_500 && pid > 0).then_some(pid)
    }

    pub async fn start(directory: &Path) -> anyhow::Result<()> {
        *dir_slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(directory.to_path_buf());
        if status_fresh_pid(directory).is_some() {
            return Ok(());
        }
        let exe = capture_exe_path()?;
        let exe_dir = exe.parent().unwrap_or_else(|| Path::new("."));
        let self_pid = std::process::id();

        if is_elevated() {
            let child = std::process::Command::new(&exe)
                .current_dir(exe_dir)
                .args([
                    "--data-dir",
                    &directory.to_string_lossy(),
                    "--parent-pid",
                    &self_pid.to_string(),
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .map_err(|e| anyhow::anyhow!("启动 lis-capture-windows.exe 失败：{e}"))?;
            *child_slot().lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
        } else {
            use windows_sys::Win32::UI::Shell::{SE_ERR_ACCESSDENIED, ShellExecuteW};
            use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;
            let verb = wide_null("runas");
            let file = wide_null(&exe.to_string_lossy());
            let params = wide_null(&format!(
                "--data-dir \"{}\" --parent-pid {}",
                directory.display(),
                self_pid
            ));
            let cwd = wide_null(&exe_dir.to_string_lossy());
            // SAFETY: invoking ShellExecuteW with null-terminated UTF-16 buffers that outlive the call.
            let ret = unsafe {
                ShellExecuteW(
                    std::ptr::null_mut(),
                    verb.as_ptr(),
                    file.as_ptr(),
                    params.as_ptr(),
                    cwd.as_ptr(),
                    SW_HIDE,
                )
            } as isize;
            if ret == SE_ERR_ACCESSDENIED as isize {
                anyhow::bail!("未授予管理员（UAC）权限，无法加载 WinDivert 透明捕获驱动");
            }
            if ret <= 32 {
                anyhow::bail!("拉起 lis-capture-windows.exe 失败（code={ret}）");
            }
        }

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if status_fresh_pid(directory).is_some() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        anyhow::bail!(
            "等待 WinDivert 捕获前端就绪超时，请检查同目录是否包含 WinDivert.dll 与 WinDivert64.sys"
        )
    }

    pub async fn stop() -> anyhow::Result<()> {
        if let Some(mut child) = child_slot().lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let dir = dir_slot().lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(d) = dir {
            if let Some(pid) = status_fresh_pid(&d) {
                use windows_sys::Win32::Foundation::CloseHandle;
                use windows_sys::Win32::System::Threading::{
                    OpenProcess, PROCESS_TERMINATE, TerminateProcess,
                };
                // SAFETY: best-effort termination of our own capture helper process recorded in capture-status.json.
                unsafe {
                    let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
                    if !h.is_null() {
                        let _ = TerminateProcess(h, 0);
                        CloseHandle(h);
                    }
                }
            }
            let _ = std::fs::remove_file(d.join("capture-status.json"));
        }
        Ok(())
    }

    pub async fn set_login(enabled: bool) -> anyhow::Result<()> {
        if enabled {
            let exe = std::env::current_exe()?;
            let val = format!("\"{}\"", exe.display());
            let out = std::process::Command::new("reg")
                .creation_flags(CREATE_NO_WINDOW)
                .args([
                    "add",
                    RUN_REG_KEY,
                    "/v",
                    RUN_REG_VAL,
                    "/t",
                    "REG_SZ",
                    "/d",
                    &val,
                    "/f",
                ])
                .output()?;
            if !out.status.success() {
                anyhow::bail!("写入开机自启注册表项失败");
            }
        } else {
            let _ = std::process::Command::new("reg")
                .creation_flags(CREATE_NO_WINDOW)
                .args(["delete", RUN_REG_KEY, "/v", RUN_REG_VAL, "/f"])
                .output();
        }
        Ok(())
    }

    pub fn login_enabled() -> i32 {
        std::process::Command::new("reg")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["query", RUN_REG_KEY, "/v", RUN_REG_VAL])
            .output()
            .map(|o| if o.status.success() { 1 } else { 0 })
            .unwrap_or(-1)
    }

    pub fn activate_existing() -> bool {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            FindWindowW, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
        };
        let title = wide_null("LLM Inspector");
        // SAFETY: querying existing top-level window by title and bringing it to foreground if present.
        unsafe {
            let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
            if hwnd.is_null() {
                return false;
            }
            ShowWindow(hwnd, SW_SHOW);
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
            true
        }
    }
}

#[cfg(target_os = "windows")]
pub use win::*;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod other {
    pub async fn start(_: &std::path::Path) -> anyhow::Result<()> {
        anyhow::bail!("当前平台暂未接入桌面捕获基座")
    }
    pub async fn stop() -> anyhow::Result<()> {
        Ok(())
    }
    pub async fn set_login(_: bool) -> anyhow::Result<()> {
        anyhow::bail!("当前平台未接入登录自启")
    }
    pub fn login_enabled() -> i32 {
        -1
    }
    pub fn activate_existing() -> bool {
        false
    }
}
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub use other::*;
