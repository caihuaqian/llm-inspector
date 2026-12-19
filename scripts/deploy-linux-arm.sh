#!/bin/bash
# 85 号：本地交叉编译 → 部署 47 服务器（llm-inspector 主二进制 + eBPF .o）
# 前置：服务器已装 nightly+rust-src、bpf-linker（LLVM 21）、llvm-dev
# 用法：LIS_DEPLOY_SRV=root@<server-ip> bash scripts/deploy-linux-arm.sh [仅同步源码: --src-only]
set -euo pipefail
cd "$(dirname "$0")/.."

SRV="${LIS_DEPLOY_SRV:?请先设置目标服务器，例如：export LIS_DEPLOY_SRV=root@<your-server-ip>}"
DST=/root/llm-inspector

echo "== ① 同步源码到服务器 =="
rsync -a --delete -e ssh \
  --exclude target --exclude .git --exclude refs --exclude node_modules \
  --exclude macos-app --exclude "ui/dist" --exclude samples --exclude "*.log*" \
  ./ "$SRV:/root/llm-inspector-src/"

if [ "${1:-}" = "--src-only" ]; then echo "仅源码同步，完成"; exit 0; fi

echo "== ② 服务器编译 eBPF .o（nightly + bpf-linker）=="
ssh "$SRV" 'source $HOME/.cargo/env && cd /root/llm-inspector-src/crates/capture-linux/ebpf && cargo build --release 2>&1 | tail -2'
ssh "$SRV" 'test -f /root/llm-inspector-src/crates/capture-linux/ebpf/target/bpfel-unknown-none/release/capture-linux-ebpf'

echo "== ③ 本地交叉编译主二进制（zig + 1.100.1 + llvm-ar）=="
LLVMAR=$HOME/.rustup/toolchains/1.100.1-aarch64-apple-darwin/lib/rustlib/aarch64-apple-darwin/bin/llvm-ar
CC_aarch64_unknown_linux_gnu=$HOME/.local/bin/zigcc-aarch64-linux \
CXX_aarch64_unknown_linux_gnu=$HOME/.local/bin/zigcxx-aarch64-linux \
AR_aarch64_unknown_linux_gnu=$LLVMAR \
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=$HOME/.local/bin/zigcc-aarch64-linux \
rustup run 1.100.1 cargo build --release -p inspector-cli --target aarch64-unknown-linux-gnu 2>&1 | grep -E "^error|Finished" || true

echo "== ④ 部署 =="
ssh "$SRV" "mkdir -p $DST"
scp -q target/aarch64-unknown-linux-gnu/release/llm-inspector "$SRV:$DST/llm-inspector"
scp -q "$SRV":/root/llm-inspector-src/crates/capture-linux/ebpf/target/bpfel-unknown-none/release/capture-linux-ebpf \
     "$SRV:$DST/capture-linux-ebpf.bpf.o" 2>/dev/null \
  || ssh "$SRV" "cp /root/llm-inspector-src/crates/capture-linux/ebpf/target/bpfel-unknown-none/release/capture-linux-ebpf $DST/capture-linux-ebpf.bpf.o"
scp -q scripts/lis-off-linux.sh "$SRV:$DST/lis-off-linux.sh"
ssh "$SRV" "chmod +x $DST/llm-inspector $DST/lis-off-linux.sh; ls -lh $DST/"

echo "== 完成。服务器用法：=="
echo "  cd /root/llm-inspector"
echo "  ./llm-inspector capture --process curl        # BPF .o 在同目录自动发现"
echo "  curl --cacert ~/.llm-inspector/ca/ca.pem https://<api>   # 另一终端"
echo "  出问题：bash lis-off-linux.sh"
