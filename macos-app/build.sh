#!/bin/bash
# 构建两个核心业务进程：唯一 Tauri 主应用 + 瘦系统扩展。
set -euo pipefail
cd "$(dirname "$0")/.."
EXT_ID="dev.llminspector.app.network-extension"
OUT="${LIS_BUILD_OUT:-macos-app/build}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
TARGET_ROOT="${CARGO_TARGET_DIR:-target}"
mkdir -p "$TARGET_ROOT"
export CARGO_TARGET_DIR="$(cd "$TARGET_ROOT" && pwd)"
export MACOSX_DEPLOYMENT_TARGET=12.0
# 同时用于根 workspace 和 Tauri；避免当前工具链剥离过程宏时损坏动态库。
export CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_STRIP=none
SIGN="${SIGN_IDENTITY:--}"
# 用真实身份签名（Developer ID、Apple Development）时开 hardened runtime、带可信时间戳。
# LIS_PROFILES_DIR 指向放描述文件的目录，里面要有 lis-app.provisionprofile 和
# lis-app-extension.provisionprofile；给了就放进对应的包里。ad-hoc（默认）这两样都不用。
SIGN_OPTS=()
[[ "$SIGN" == "-" ]] || SIGN_OPTS=(--options runtime --timestamp)
PROFILES="${LIS_PROFILES_DIR:-}"
[[ -z "$PROFILES" ]] || PROFILES="$(cd "$PROFILES" && pwd)"
APP_ENT=macos-app/Resources/App.entitlements
EXT_ENT=macos-app/Resources/Extension.entitlements
if [[ -n "$PROFILES" ]]; then
    # 带描述文件签名时，权限里补上 App ID 和团队号，和描述文件里的一致。
    # Xcode 签名会自动带这两项，手工签名要自己加。值直接从描述文件里读，免得对不上
    python3 - "$PROFILES" "$OUT" macos-app/Resources/App.entitlements macos-app/Resources/Extension.entitlements <<'PY'
import plistlib, subprocess, sys
profiles, out, app_ent, ext_ent = sys.argv[1:5]
for name, base in (("lis-app", app_ent), ("lis-app-extension", ext_ent)):
    prof = plistlib.loads(subprocess.run(
        ["security", "cms", "-D", "-i", f"{profiles}/{name}.provisionprofile"],
        capture_output=True, check=True).stdout)
    with open(base, "rb") as f:
        ent = plistlib.load(f)
    ent["com.apple.application-identifier"] = prof["Entitlements"]["com.apple.application-identifier"]
    ent["com.apple.developer.team-identifier"] = prof["TeamIdentifier"][0]
    with open(f"{out}/{name}.entitlements", "wb") as f:
        plistlib.dump(ent, f)
PY
    APP_ENT="$OUT/lis-app.entitlements"; EXT_ENT="$OUT/lis-app-extension.entitlements"
fi
REXT="$OUT/extensions/$EXT_ID.systemextension"
# 架构：默认是本机（arm64）。LIS_TARGET=x86_64-apple-darwin 出 Intel 版
TRIPLE="${LIS_TARGET:-}"
CARGO_TARGET_ARGS=()
REL="$CARGO_TARGET_DIR/release"
SWIFT_ARCH="arm64"
if [[ -n "$TRIPLE" ]]; then
    CARGO_TARGET_ARGS=(--target "$TRIPLE")
    REL="$CARGO_TARGET_DIR/$TRIPLE/release"
    SWIFT_ARCH="${TRIPLE%%-*}"
fi

echo "==> 1/4 构建瘦系统扩展"
cargo build --release --offline -p llm-inspector-capture-macos ${CARGO_TARGET_ARGS[@]+"${CARGO_TARGET_ARGS[@]}"}
swiftc -O -target "${SWIFT_ARCH}-apple-macos12.0" -module-name LISExtension \
    -module-cache-path "$OUT/swift-module-cache" -o "$OUT/network-extension" \
    macos-app/Sources/main.swift macos-app/Sources/LisProvider.swift \
    macos-app/Sources/ProcessInfoCache.swift macos-app/Sources/FlowPump.swift \
    "$REL/libllm_inspector_capture_macos.a" \
    -framework NetworkExtension -framework Foundation -framework OSLog -lresolv -lpthread -lbsm
mkdir -p "$REXT/Contents/MacOS"
cp "$OUT/network-extension" "$REXT/Contents/MacOS/network-extension"
cp macos-app/Resources/ExtensionInfo.plist "$REXT/Contents/Info.plist"
if [[ -n "$PROFILES" ]]; then
    cp "$PROFILES/lis-app-extension.provisionprofile" "$REXT/Contents/embedded.provisionprofile"
fi
codesign --force --sign "$SIGN" ${SIGN_OPTS[@]+"${SIGN_OPTS[@]}"} \
    --entitlements "$EXT_ENT" "$REXT"

echo "==> 2/4 构建唯一 Tauri 主应用（观测核心和 HTTP API 内嵌）"
bash macos-app/render-status-icon.sh
# 通过 Tauri 的目录打包能力携带扩展，不再打包第二个前端 App 或常驻 CLI helper。
python3 - "$OUT/tauri-build.json" "$REXT" <<'PY'
import json,sys
from pathlib import Path
Path(sys.argv[1]).write_text(json.dumps({'bundle':{'macOS':{'files':{
    'Library/SystemExtensions/dev.llminspector.app.network-extension.systemextension':sys.argv[2]
}}}},ensure_ascii=False))
PY
(
    cd ui
    npm run tauri -- build --bundles app ${CARGO_TARGET_ARGS[@]+"${CARGO_TARGET_ARGS[@]}"} --config "$OUT/tauri-build.json" -- --offline
)

echo "==> 3/4 整理发布包"
APP="$OUT/LLM-Inspector.app"
rm -rf "$APP"
cp -R "$REL/bundle/macos/LLM Inspector.app" "$APP"
PACKED_EXT="$APP/Contents/Library/SystemExtensions/$EXT_ID.systemextension"
[[ -x "$PACKED_EXT/Contents/MacOS/network-extension" ]]
[[ ! -d "$APP/Contents/Applications" ]]
[[ ! -f "$APP/Contents/Helpers/llm-inspector" ]]
if [[ -n "$PROFILES" ]]; then
    cp "$PROFILES/lis-app-extension.provisionprofile" "$PACKED_EXT/Contents/embedded.provisionprofile"
    cp "$PROFILES/lis-app.provisionprofile" "$APP/Contents/embedded.provisionprofile"
fi

echo "==> 4/4 签名和完整性检查"
codesign --force --sign "$SIGN" ${SIGN_OPTS[@]+"${SIGN_OPTS[@]}"} \
    --entitlements "$EXT_ENT" "$PACKED_EXT"
codesign --force --sign "$SIGN" ${SIGN_OPTS[@]+"${SIGN_OPTS[@]}"} \
    --entitlements "$APP_ENT" "$APP"
codesign --verify --deep --strict "$APP"
echo "已构建：$APP"
echo "主应用普通用户运行；观测/API/菜单/窗口同进程，系统扩展独立。"
