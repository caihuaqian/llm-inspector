#!/bin/bash
# LLM Inspector macOS app 构建（15 号 B2）
# 产出 build/LLM-Inspector.app（含 systemextension，临时签名——正式签名见 humanhandfoo）
set -euo pipefail
cd "$(dirname "$0")/.."

APP_ID="dev.llminspector.app"
EXT_ID="dev.llminspector.app.network-extension"
OUT="macos-app/build"
RM="$OUT/LLM-Inspector.app"
REXT="$RM/Contents/Library/SystemExtensions/$EXT_ID.systemextension"

echo "==> 1/4 Rust staticlib（release）"
# 部署目标统一 12.0（Rust 与 Swift 两侧一致，否则静态库版本高于链接目标报错）
export MACOSX_DEPLOYMENT_TARGET=12.0
cargo build --release -p llm-inspector-capture-macos
RUST_LIB="target/release/libllm_inspector_capture_macos.a"

echo "==> 2/4 Swift 编译（扩展 + 宿主）"
mkdir -p "$OUT"
# 扩展：入口 + provider + 过滤 + 泵 + Rust 管道
swiftc -O -target arm64-apple-macos12.0 -module-name LISExtension \
    -o "$OUT/network-extension" \
    macos-app/Sources/main.swift \
    macos-app/Sources/LisProvider.swift \
    macos-app/Sources/InterceptConf.swift \
    macos-app/Sources/ProcessInfoCache.swift \
    macos-app/Sources/FlowPump.swift \
    "$RUST_LIB" \
    -framework NetworkExtension -framework Foundation -framework OSLog \
    -lresolv -lpthread -lbsm
# 宿主 app：安装器 + tunnel 启动
swiftc -O -target arm64-apple-macos12.0 -module-name LLMInspector \
    -o "$OUT/LLM-Inspector" \
    macos-app/Sources/AppMain.swift \
    -framework NetworkExtension -framework Foundation -framework SystemExtensions -framework OSLog

echo "==> 3/4 组 bundle"
rm -rf "$RM"
mkdir -p "$RM/Contents/MacOS" "$REXT/Contents/MacOS"
cp "$OUT/LLM-Inspector" "$RM/Contents/MacOS/"
cp "$OUT/network-extension" "$REXT/Contents/MacOS/"
cp macos-app/Resources/AppInfo.plist "$RM/Contents/Info.plist"
mkdir -p "$RM/Contents/Resources"
cp ui/src-tauri/icons/AppIcon.icns "$RM/Contents/Resources/AppIcon.icns"
cp macos-app/Resources/ExtensionInfo.plist "$REXT/Contents/Info.plist"

# 签名：默认 ad-hoc（本地编译验证）；正式用 SIGN_IDENTITY="Developer ID Application: ..." 传入
SIGN="${SIGN_IDENTITY:--}"
echo "==> 4/4 签名（无 hardened runtime——dev 证书 + runtime 会被 taskgated 拒杀；分发时再加（identity=${SIGN:0:24}...；激活步骤见 humanhandfoo/03）"
codesign --force --sign "$SIGN" \
    --entitlements macos-app/Resources/Extension.entitlements "$REXT"
codesign --force --sign "$SIGN" \
    --entitlements macos-app/Resources/App.entitlements "$RM"

echo
echo "✅ $RM"
echo "   正式签名/激活步骤：humanhandfoo/03-b2-signing-activation.md"
