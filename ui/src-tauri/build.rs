use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=icons/status-template.png");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../..");
        let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
        let bridge = root.join("macos-app/Sources/PlatformBridge.swift");
        let diagnostics = root.join("macos-app/Sources/HostDiagnostics.swift");
        for path in [&bridge, &diagnostics] {
            println!("cargo:rerun-if-changed={}", path.display());
        }
        let target = if env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("aarch64") {
            "arm64-apple-macos12.0"
        } else {
            "x86_64-apple-macos12.0"
        };
        let status = Command::new("xcrun")
            .args([
                "swiftc",
                "-parse-as-library",
                "-emit-library",
                "-static",
                "-O",
                "-target",
                target,
                "-module-name",
                "LISPlatform",
                "-module-cache-path",
            ])
            .arg(out.join("swift-module-cache"))
            .arg("-o")
            .arg(out.join("liblis_platform.a"))
            .arg(&bridge)
            .arg(&diagnostics)
            .status()
            .expect("无法启动 Swift 编译器");
        assert!(status.success(), "macOS 扩展桥接编译失败");
        println!("cargo:rustc-link-search=native={}", out.display());
        println!("cargo:rustc-link-lib=static=lis_platform");
        let info = Command::new("xcrun")
            .args(["swiftc", "-print-target-info"])
            .output()
            .expect("无法查询 Swift 运行库");
        let info: serde_json::Value =
            serde_json::from_slice(&info.stdout).expect("Swift 运行库路径无效");
        for path in info["paths"]["runtimeLibraryPaths"]
            .as_array()
            .expect("缺少 Swift 运行库路径")
        {
            println!("cargo:rustc-link-search=native={}", path.as_str().unwrap());
        }
        for library in [
            "swiftCore",
            "swiftFoundation",
            "swift_Concurrency",
            "swiftDispatch",
            "swiftDarwin",
            "swiftObjectiveC",
        ] {
            println!("cargo:rustc-link-lib=dylib={library}");
        }
        for framework in [
            "AppKit",
            "Foundation",
            "NetworkExtension",
            "SystemExtensions",
            "OSLog",
            "ServiceManagement",
        ] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
        println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
    }
    tauri_build::build()
}
