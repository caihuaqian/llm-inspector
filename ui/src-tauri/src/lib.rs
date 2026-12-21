//! 唯一用户态主应用：菜单、窗口、观测核心与 HTTP API 均在此进程内运行。
mod host;
mod platform;

use std::sync::{atomic::Ordering, Arc};
use tauri::{
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem},
    tray::TrayIconBuilder,
    Manager,
};

fn show_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(unix)]
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("请以普通用户启动 LLM Inspector，不要使用 sudo");
        return;
    }
    // 仅唤起已有应用；重复启动不能进入其代理/服务退出流程。
    if platform::activate_existing() {
        return;
    }
    let options = match host::Options::parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("启动参数无效：{error:#}");
            return;
        }
    };
    let host = Arc::new(host::Host::new(options));
    let setup_host = Arc::clone(&host);
    let app = tauri::Builder::default()
        .manage(Arc::clone(&host))
        .setup(move |app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            let open = MenuItem::with_id(app, "open", "打开 LLM Inspector", true, None::<&str>)?;
            let state = MenuItem::with_id(app, "state", "正在启动观测服务", false, None::<&str>)?;
            let pause = MenuItem::with_id(app, "pause", "暂停观测", true, None::<&str>)?;
            let login_status = platform::login_enabled();
            let login = CheckMenuItem::with_id(
                app,
                "login",
                "登录时启动",
                login_status >= 0,
                login_status == 1,
                None::<&str>,
            )?;
            let quit =
                MenuItem::with_id(app, "quit", "退出 LLM Inspector", true, Some("CmdOrCtrl+Q"))?;
            let separator = PredefinedMenuItem::separator(app)?;
            let menu = Menu::with_items(app, &[&open, &separator, &state, &pause, &login, &quit])?;
            let login_action = login.clone();
            let tray_builder = TrayIconBuilder::with_id("inspector");
            #[cfg(target_os = "macos")]
            let tray_builder =
                tray_builder.icon_templated(tauri::include_image!("icons/status-template.png"));
            #[cfg(not(target_os = "macos"))]
            let tray_builder = tray_builder.icon(tauri::include_image!("icons/32x32.png"));
            tray_builder
                .tooltip("LLM Inspector · 正在启动")
                .menu(&menu)
                .show_menu_on_left_click(true)
                .on_menu_event(move |app, event| {
                    let host = Arc::clone(app.state::<Arc<host::Host>>().inner());
                    match event.id.as_ref() {
                        "open" => show_window(app),
                        "pause" => {
                            tauri::async_runtime::spawn(async move {
                                host.toggle_pause().await;
                            });
                        }
                        "login" => {
                            let enabled = login_action.is_checked().unwrap_or(false);
                            let item = login_action.clone();
                            tauri::async_runtime::spawn(async move {
                                if let Err(error) = platform::set_login(enabled).await {
                                    let _ = item.set_checked(!enabled);
                                    host.error(format!("登录自启设置失败：{error:#}"));
                                }
                            });
                        }
                        "quit" => app.exit(0),
                        _ => {}
                    }
                })
                .build(app)?;
            setup_host.launch(app.handle().clone(), state, pause);
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .build(tauri::generate_context!());
    let app = match app {
        Ok(app) => app,
        Err(error) => {
            eprintln!("主应用创建失败：{error}");
            return;
        }
    };
    app.run(move |app, event| match event {
        tauri::RunEvent::ExitRequested { api, .. } => {
            if !host.finished.load(Ordering::Relaxed) {
                api.prevent_exit();
                let host = Arc::clone(&host);
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    host.shutdown(app).await;
                });
            }
        }
        #[cfg(target_os = "macos")]
        tauri::RunEvent::Reopen { .. } => show_window(app),
        _ => {}
    });
}
