//! 进程生命周期事件消费（91 §2.2：独立任务跑 RingBuf，绝不塞进扫描循环）。
//!
//! ```text
//! eBPF tracepoint(sched_process_{exec,exit}) → PROC_EVENTS(RingBuf 256KB)
//!   → 本任务（独立 tokio::spawn）:
//!       EXEC(tgid) → eval_one_proc(tgid, 当前规则)
//!           命中   → SELECTED_TGIDS.insert(tgid)   （~50-150µs 完成回写）
//!           未命中 → SELECTED_TGIDS.remove(tgid)   （exec 换程序要摘牌——91 §2.1）
//!       EXIT(tgid) → SELECTED_TGIDS.remove(tgid)   （防 PID 复用误抓）
//! ```
//!
//! 两条铁律（91 §2.2）：
//! 1. **独立消费任务**：1s 配置热检/5s 对账/写盘都不在本任务路径上；
//!    `TgidMap` 锁只在 insert/remove 的微秒级瞬间持有。
//! 2. **边缘触发排空**：`AsyncFd`(EPOLLET) 每次 readable 唤醒后必须
//!    `while let Some(item) = next()` 读空到 `None` 再 `clear_ready()`——
//!    只读一条就清标志会让同批事件卡到下个新进程才吐出。

use std::sync::Arc;
use std::sync::Mutex;

use llm_inspector_runtime_config::CompiledRule;
use tokio::io::unix::AsyncFd;

use crate::bpf::{ProcEventBuf, TgidMap};
use crate::config::CurrentRules;
use capture_linux_ebpf_common::{PROC_EVENT_EXEC, PROC_EVENT_EXIT};

pub(crate) fn spawn(
    buf: ProcEventBuf,
    map: Arc<Mutex<TgidMap>>,
    current: Arc<CurrentRules>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut fd = AsyncFd::new(buf).expect("PROC_EVENTS AsyncFd 注册失败");
        tracing::info!("proc-events 消费任务启动（exec/exit → TGID 集合，µs 级）");
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                guard = fd.readable_mut() => {
                    let mut guard = guard.expect("PROC_EVENTS AsyncFd 出错");
                    // 排空铁律：读空到 None 才 clear_ready
                    while let Some(item) = guard.get_inner_mut().next() {
                        handle_event(&item, &map, &current);
                    }
                    guard.clear_ready();
                }
            }
        }
    });
}

/// 单事件处理（8 字节 {tgid, kind}，零 unsafe 解码）。
fn handle_event(item: &[u8], map: &Arc<Mutex<TgidMap>>, current: &Arc<CurrentRules>) {
    if item.len() < 8 {
        return;
    }
    let tgid = u32::from_ne_bytes([item[0], item[1], item[2], item[3]]);
    let kind = u32::from_ne_bytes([item[4], item[5], item[6], item[7]]);
    match kind {
        PROC_EVENT_EXEC => {
            let rules = current.read().map(|c| c.clone()).unwrap_or_default();
            // 空规则 = 全拒（红线）——统一走 eval_one_proc（内含自身/netns 门）
            let hit = eval_and_log(tgid, &rules);
            let mut m = map.lock().unwrap();
            if hit {
                let _ = m.insert(tgid, 1, 0);
            } else {
                let _ = m.remove(&tgid);
            }
        }
        PROC_EVENT_EXIT => {
            let mut m = map.lock().unwrap();
            let _ = m.remove(&tgid);
        }
        _ => {}
    }
}

fn eval_and_log(tgid: u32, rules: &[CompiledRule]) -> bool {
    let hit = crate::proc::eval_one_proc(tgid, rules);
    if hit {
        tracing::debug!("PROC_EVENT EXEC {tgid} → 选中");
    }
    hit
}
