#!/bin/bash
# 125 号：将 dialects/<id>.js + <id>.manifest.json 打成独立分发的 .zip 方言插件包。
# 产物落在 dist/dialects/<id>-<version>.zip（不进入官方主程序包）。
set -euo pipefail
cd "$(dirname "$0")/.."

OUT="${1:-dist/dialects}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"

python3 - "$OUT" <<'PY'
import json, pathlib, sys, zipfile

out_dir = pathlib.Path(sys.argv[1])
src_dir = pathlib.Path("dialects")
count = 0

for manifest_path in sorted(src_dir.glob("*.manifest.json")):
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    did = manifest["id"]
    ver = manifest["version"]
    entry = manifest.get("entry") or "index.js"
    js_path = src_dir / f"{did}.js"
    if not js_path.exists():
        raise SystemExit(f"缺少脚本：{js_path}")
    zip_path = out_dir / f"{did}-{ver}.zip"
    with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.writestr("manifest.json", json.dumps(manifest, ensure_ascii=False, indent=2) + "\n")
        zf.writestr(entry, js_path.read_text(encoding="utf-8"))
    print(f"已打包：{zip_path} ({zip_path.stat().st_size} bytes)")
    count += 1

if count == 0:
    raise SystemExit("dialects/ 下未找到任何 *.manifest.json")
PY
