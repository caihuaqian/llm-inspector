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

#[cfg(not(target_os = "macos"))]
mod other {
    pub async fn start(_: &std::path::Path) -> anyhow::Result<()> {
        anyhow::bail!("当前仅接入 macOS 捕获基座")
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
#[cfg(not(target_os = "macos"))]
pub use other::*;
