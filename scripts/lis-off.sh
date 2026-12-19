#!/bin/bash
# 正常退出由唯一主应用收尾；--legacy 只用于首次迁移时清理已确认的旧 CLI。
set -euo pipefail
LIS_STOP_LEGACY=0
LIS_STOP_DATA_DIR="${LIS_DATA_DIR:-$HOME/.llm-inspector}"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --legacy) LIS_STOP_LEGACY=1; shift ;;
    --data-dir)
      [[ $# -ge 2 ]] || { echo "--data-dir 缺少参数" >&2; exit 1; }
      LIS_STOP_DATA_DIR="$2"; shift 2 ;;
    *) echo "未知参数 $1" >&2; exit 1 ;;
  esac
done
# 异步收尾时系统可能先返回取消退出；继续检查实际应用是否结束。
osascript <<'APPLESCRIPT' || true
if application id "dev.llminspector.app" is running then
    tell application id "dev.llminspector.app" to quit
end if
APPLESCRIPT
if [[ "$LIS_STOP_LEGACY" == 1 ]]; then
  osascript <<'APPLESCRIPT' || true
if application id "dev.llminspector.app.ui" is running then
    tell application id "dev.llminspector.app.ui" to quit
end if
APPLESCRIPT
fi
LIS_STOP_DONE=0
for _ in {1..20}; do
  LIS_STOP_RUNNING="$(osascript -e 'return application id "dev.llminspector.app" is running')"
  LIS_STOP_UI_RUNNING=false
  if [[ "$LIS_STOP_LEGACY" == 1 ]]; then
    LIS_STOP_UI_RUNNING="$(osascript -e 'return application id "dev.llminspector.app.ui" is running')"
  fi
  if [[ "$LIS_STOP_RUNNING" == false && "$LIS_STOP_UI_RUNNING" == false ]]; then
    LIS_STOP_DONE=1
    break
  fi
  sleep 1
done
[[ "$LIS_STOP_DONE" == 1 ]] || { echo "主应用尚未退出，请查看菜单/host.log；本脚本未强杀进程。" >&2; exit 1; }
if [[ "$LIS_STOP_LEGACY" == 1 ]]; then
  python3 - "$LIS_STOP_DATA_DIR" <<'PY'
# 仅停止当前用户、指定目录的旧 agent/serve；不使用全局 pkill，也不触碰扩展。
import json,os,re,signal,subprocess,sys,time
from pathlib import Path
directory=Path(sys.argv[1]).expanduser().resolve()
def ps(pid,field):
    p=subprocess.run(['/bin/ps','-p',str(pid),'-o',field+'='],capture_output=True,text=True)
    return p.stdout.strip() if p.returncode == 0 else ''
def belongs(pid,mode):
    if ps(pid,'uid') != str(os.getuid()) or Path(ps(pid,'comm')).name != 'llm-inspector':
        return False
    command=ps(pid,'command')
    if not re.search(r'(?:^|/)llm-inspector '+mode+r'(?: |$)',command):
        return False
    if '--data-dir' in command:
        return bool(re.search(r'--data-dir[= ]+'+re.escape(str(directory))+r'(?: |$)',command))
    return directory == Path.home()/'.llm-inspector'
candidates=set()
try:
    candidates.add((int(json.loads((directory/'agent-status.json').read_text())['pid']),'agent'))
except (OSError,ValueError,KeyError,TypeError):
    pass
listeners=subprocess.run(['/usr/sbin/lsof','-nP','-t','-iTCP:8642','-sTCP:LISTEN'],capture_output=True,text=True)
for line in listeners.stdout.splitlines():
    if line.isdecimal(): candidates.add((int(line),'serve'))
for pid,mode in candidates:
    if not belongs(pid,mode): continue
    try: os.kill(pid,signal.SIGTERM)
    except ProcessLookupError: continue
    deadline=time.monotonic()+5
    while belongs(pid,mode) and time.monotonic()<deadline: time.sleep(.1)
    if belongs(pid,mode): raise SystemExit(f'旧版 {mode} pid={pid} 尚未退出，未继续强杀')
    print(f'迁移：已停止旧版 {mode} pid={pid}')
PY
fi
echo "LLM Inspector 已退出。"
