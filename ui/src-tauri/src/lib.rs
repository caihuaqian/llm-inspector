//! LLM Inspector 桌面壳（25 号阶段 2，Tauri v2）。
//! 数据通道 = inspector serve 的 localhost HTTP API（读面单一真相源），
//! 不开额外端口、不做本地 IPC——Rust 侧极薄。

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
