//! 方言引擎 v4（39 号）：单 QuickJS 引擎线程 + 会话级状态机 + 主动 emit 推送。
//!
//! 三层契约：
//! - 传输层（本 crate 的宿主 observe）：只派发通用 HTTP 生命周期事件，不懂协议
//! - 方言层（`dialects/*.js`）：懂协议；事件攒状态。会话键由 `routes.json` 里的路由给，
//!   脚本自己不声明（107 号）
//! - 模型层：一次 `handlers.emit(json)` = 一条 calls 记录的投影（§5.2 契约）
//!
//! 线程模型（评审⑤）：**单一引擎线程**跑全部会话（`HashMap<Conv, Session>`），
//! 每命令 interrupt 预算 200ms——一个方言死循环不能阻塞全场（评审未覆盖的
//! 风险控制）。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, sync_channel};

use anyhow::{Context as _, Result, bail};
use rquickjs::{Context, Function, Module, Persistent, Runtime, Value};

/// 通用 HTTP 生命周期事件（宿主 → JS）。零协议语义。
#[derive(Debug, Clone)]
pub enum JsEvent {
    /// 请求可见（宿主在响应开始时派发；body 为当时累积的请求全文）。
    /// 双向流（Connect/gRPC）响应开始后的上行增量走 `RequestChunk`（137 号 H2）
    Request {
        ts: u64,
        flow: u64,
        req_seq: u64,
        method: String,
        url: String,
        body: String,
    },
    /// 请求体增量（137 号 H2）：ResponseStart 之后到达的上行字节 + 请求半关信号。
    /// `req_seq`：连接内请求序号（keep-alive / H2 复用下区分同 flow 的不同请求）；
    /// `fin`：请求体到此为止（宿主侧请求方向流结束）。chunk 可为空（纯 fin 事件）。
    RequestChunk {
        ts: u64,
        flow: u64,
        req_seq: u64,
        chunk: String,
        fin: bool,
    },
    /// 响应体增量（宿主已做传输层 gunzip；chunk 为明文文本；
    /// 二进制 content-type 时为 Latin-1 保真字节串——137 号 H1）
    ResponseChunk {
        ts: u64,
        flow: u64,
        req_seq: u64,
        chunk: String,
    },
    /// 单条 HTTP 请求/响应交换结束（139-A）：`req_seq` 标识连接内请求，
    /// `flow_end` 为真表示由整条 TCP/H2 连接关闭触发。可选回调，供无尾帧的 RPC 收尾。
    RequestComplete {
        ts: u64,
        flow: u64,
        req_seq: u64,
        flow_end: bool,
    },
    /// 一条 HTTP 连接（flow）关闭——JS 据此感知 GET 轮换
    FlowClose { ts: u64, flow: u64 },
    /// 心跳（观察者 flush tick 节流派发）——JS 判时间边界
    Tick { ts: u64 },
    /// 会话超时/全断——flush 残余后由宿主 Drop
    SessionEnd { ts: u64 },
}

enum Cmd {
    /// 事件路由；会话不存在且事件为 Request 时懒建会话
    Dispatch {
        conv: String,
        ev: JsEvent,
    },
    Drop {
        conv: String,
    },
}

/// 一次 JS 主动推送（calls 模型投影的 JSON 串）。
#[derive(Debug, Clone)]
pub struct EmittedCall {
    pub conv: String,
    pub json: String,
}

/// v4 引擎句柄（clone 共享；线程随最后一个 Sender 退出）。
#[derive(Clone)]
pub struct V4Engine {
    cmd_tx: Sender<Cmd>,
    emit_rx: Arc<std::sync::Mutex<Receiver<EmittedCall>>>,
    /// emit 通道满被丢弃的计数（告警用；绝不反压 JS 线程）
    pub emit_dropped: Arc<AtomicU64>,
}

const EMIT_CHANNEL_CAP: usize = 256;
/// 每条命令的 JS 执行预算（评审⑤风险控制：单线程引擎的死循环隔离）
const CMD_BUDGET_MS: u64 = 200;

impl V4Engine {
    /// 装载方言源并启动引擎线程。模块求值或导出检查失败时如实返回错误——
    /// 调用方据此在回执里把方言标成"装载失败"，而不是拿着一个空壳句柄。
    pub fn start(source: &str) -> Result<Self> {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<Cmd>();
        let (emit_tx, emit_rx) = sync_channel::<EmittedCall>(EMIT_CHANNEL_CAP);
        let emit_dropped = Arc::new(AtomicU64::new(0));
        let engine_dropped = Arc::clone(&emit_dropped);
        let source = source.to_string();
        let (ready_tx, ready_rx) = sync_channel::<()>(1);
        std::thread::Builder::new()
            .name("dialect-v4".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || engine_main(source, cmd_rx, emit_tx, engine_dropped, ready_tx))
            .context("v4 引擎线程启动失败")?;
        // 引擎线程在模块求值期间受 200ms 预算保护；留足余量
        match ready_rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(()) => Ok(Self {
                cmd_tx,
                emit_rx: Arc::new(std::sync::Mutex::new(emit_rx)),
                emit_dropped,
            }),
            Err(_) => bail!("方言模块求值失败（语法错误，或没有导出 createAccumulator）"),
        }
    }

    /// 派发事件到会话（无会话且为 Request 事件时懒建）。
    pub fn dispatch(&self, conv: &str, ev: JsEvent) {
        let _ = self.cmd_tx.send(Cmd::Dispatch {
            conv: conv.to_string(),
            ev,
        });
    }

    /// 回收会话（观察者侧超时决策）。
    pub fn drop_session(&self, conv: &str) {
        let _ = self.cmd_tx.send(Cmd::Drop {
            conv: conv.to_string(),
        });
    }

    /// 非阻塞取一条 JS 推送（观察者 flush tick 里轮询）。
    /// Mutex 仅满足 Sync（单消费者语义不变）。
    pub fn try_recv_emit(&self) -> Option<EmittedCall> {
        self.emit_rx.lock().ok().and_then(|rx| rx.try_recv().ok())
    }
}

// ――― 引擎线程 ―――

fn engine_main(
    source: String,
    cmd_rx: Receiver<Cmd>,
    emit_tx: SyncSender<EmittedCall>,
    emit_dropped: Arc<AtomicU64>,
    ready: SyncSender<()>,
) {
    let Ok(rt) = Runtime::new() else {
        tracing::warn!("[v4] Runtime::new 失败");
        return;
    };
    rt.set_memory_limit(crate::MEMORY_LIMIT);
    install_interrupt(&rt);
    budget_reset(); // 启动序列（模块求值/建会话）也在预算保护内——否则 deadline=0 立即中断
    let Ok(ctx) = Context::full(&rt) else {
        tracing::warn!("[v4] Context 失败");
        return;
    };
    // Lis 原生工具集（b64/gunzip/formField…）——与 v3 同源
    let _ = ctx.with(|c| crate::inject_lis(&c));

    // createAccumulator（方言模块导出）
    let create: Option<Persistent<Function<'static>>> = ctx.with(|c| {
        let m = match Module::declare(c.clone(), "dialect-v4", source.as_bytes())
            .and_then(|m| m.eval().map(|(m, _)| m))
        {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!("[v4] 模块求值失败: {e}");
                return None;
            }
        };
        m.get::<_, Function>("createAccumulator")
            .ok()
            .map(|f| Persistent::save(&c, f))
    });
    let Some(create) = create else {
        tracing::warn!("[v4] 方言模块求值或 createAccumulator 导出失败");
        return;
    };
    tracing::debug!("[v4] 引擎已启动");
    // 告诉调用方：这个引擎可用了（没发就说明装载失败，句柄不会被构造出来）
    if ready.send(()).is_err() {
        return;
    }

    let mut sessions: HashMap<String, Persistent<Value<'static>>> = HashMap::new();
    while let Ok(cmd) = cmd_rx.recv() {
        budget_reset();
        match cmd {
            Cmd::Dispatch { conv, ev } => {
                if !sessions.contains_key(&conv) {
                    // 137 号：Request 与 RequestChunk 都能懒建会话（双向流可能
                    // 请求增量先于其他事件到达；无 Request 的会话由后续事件补建）
                    if matches!(ev, JsEvent::Request { .. } | JsEvent::RequestChunk { .. }) {
                        match create_accumulator(&ctx, &create, &conv, &emit_tx, &emit_dropped) {
                            Some(s) => {
                                sessions.insert(conv.clone(), s);
                            }
                            None => continue, // 方言否决（如心跳）——不建会话
                        }
                    } else {
                        continue; // 无会话的非 Request 事件：丢弃
                    }
                }
                if let Some(sess) = sessions.get(&conv) {
                    dispatch_event(&ctx, sess, ev);
                }
            }
            Cmd::Drop { conv } => {
                sessions.remove(&conv);
            }
        }
    }
}

/// 建累积器实例：createAccumulator({emit}) —— emit 闭包捕获 conv（路由桶）。
fn create_accumulator(
    ctx: &Context,
    create: &Persistent<Function<'static>>,
    conv: &str,
    emit_tx: &SyncSender<EmittedCall>,
    _dropped: &Arc<AtomicU64>,
) -> Option<Persistent<Value<'static>>> {
    ctx.with(|c| {
        let handlers = rquickjs::Object::new(c.clone()).ok()?;
        let tx = emit_tx.clone();
        let conv = conv.to_string();
        let emit = move |arg: String| -> bool {
            match tx.try_send(EmittedCall {
                conv: conv.clone(),
                json: arg,
            }) {
                Ok(()) => true,
                Err(_) => false, // 通道满：丢弃（计数由外层告警聚合）
            }
        };
        let f = Function::new(c.clone(), emit).ok()?;
        handlers.set("emit", f).ok()?;
        let create = create.clone().restore(&c).ok()?;
        let sess: Value = create.call((handlers,)).ok()?;
        if sess.is_null() || sess.is_undefined() {
            None // 方言细筛否决
        } else {
            Some(Persistent::save(&c, sess))
        }
    })
}

/// 事件 → JS 对象 → 会话方法（onRequest/onResponseChunk/onFlowClose/onTick/onSessionEnd）。
fn dispatch_event(ctx: &Context, sess: &Persistent<Value<'static>>, ev: JsEvent) {
    let _: Option<()> = ctx.with(|c| {
        let obj = sess.clone().restore(&c).ok()?.into_object()?;
        let (name, ev_obj): (&str, rquickjs::Object) = match &ev {
            JsEvent::Request {
                ts,
                flow,
                req_seq,
                method,
                url,
                body,
            } => {
                let o = rquickjs::Object::new(c.clone()).ok()?;
                o.set("ts", *ts as f64).ok()?;
                o.set("flowId", *flow).ok()?;
                o.set("reqSeq", *req_seq).ok()?;
                o.set("method", method.as_str()).ok()?;
                o.set("url", url.as_str()).ok()?;
                o.set("body", body.as_str()).ok()?;
                ("onRequest", o)
            }
            JsEvent::RequestChunk {
                ts,
                flow,
                req_seq,
                chunk,
                fin,
            } => {
                let o = rquickjs::Object::new(c.clone()).ok()?;
                o.set("ts", *ts as f64).ok()?;
                o.set("flowId", *flow).ok()?;
                o.set("reqSeq", *req_seq).ok()?;
                o.set("chunk", chunk.as_str()).ok()?;
                o.set("fin", *fin).ok()?;
                ("onRequestChunk", o)
            }
            JsEvent::ResponseChunk {
                ts,
                flow,
                req_seq,
                chunk,
            } => {
                let o = rquickjs::Object::new(c.clone()).ok()?;
                o.set("ts", *ts as f64).ok()?;
                o.set("flowId", *flow).ok()?;
                o.set("reqSeq", *req_seq).ok()?;
                o.set("chunk", chunk.as_str()).ok()?;
                ("onResponseChunk", o)
            }
            JsEvent::RequestComplete {
                ts,
                flow,
                req_seq,
                flow_end,
            } => {
                let o = rquickjs::Object::new(c.clone()).ok()?;
                o.set("ts", *ts as f64).ok()?;
                o.set("flowId", *flow).ok()?;
                o.set("reqSeq", *req_seq).ok()?;
                o.set("flowEnd", *flow_end).ok()?;
                ("onRequestComplete", o)
            }
            JsEvent::FlowClose { ts, flow } => {
                let o = rquickjs::Object::new(c.clone()).ok()?;
                o.set("ts", *ts as f64).ok()?;
                o.set("flowId", *flow).ok()?;
                ("onFlowClose", o)
            }
            JsEvent::Tick { ts } | JsEvent::SessionEnd { ts } => {
                let o = rquickjs::Object::new(c.clone()).ok()?;
                o.set("ts", *ts as f64).ok()?;
                (
                    if matches!(ev, JsEvent::Tick { .. }) {
                        "onTick"
                    } else {
                        "onSessionEnd"
                    },
                    o,
                )
            }
        };
        let f: Function = match obj.get::<_, Function>(name) {
            Ok(f) => f,
            Err(e) => {
                // 137 / 139-A：onRequestChunk / onRequestComplete 是可选回调——旧方言不实现，静默跳过；
                // 方法存在但调用抛异常仍要告警（get 对异常也返回 Err，用类型区分）
                let missing = obj
                    .get::<_, Value>(name)
                    .is_ok_and(|v| !v.is_function());
                if matches!(name, "onRequestChunk" | "onRequestComplete") && missing {
                    return None;
                }
                tracing::warn!("[v4] 取方法 {name} 失败: {e}");
                return None;
            }
        };
        let r = f.call((ev_obj,));
        if let Err(ref e) = r {
            tracing::warn!("[v4] 调 {name} 异常: {e}");
        }
        r.ok()
    });
}

// ――― interrupt 预算（评审⑤补充）―――

static CMD_DEADLINE_MS: AtomicU64 = AtomicU64::new(0);

fn install_interrupt(rt: &Runtime) {
    rt.set_interrupt_handler(Some(Box::new(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        now >= CMD_DEADLINE_MS.load(Ordering::Relaxed)
    })));
}

fn budget_reset() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    CMD_DEADLINE_MS.store(now + CMD_BUDGET_MS, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_V4: &str = r#"
export function createAccumulator(handlers) {
  let prompt = "", acc = "", lastTs = 0, answered = false, seq = 0;
  return {
    onRequest(ev) { if (ev.method === "POST") prompt = ev.body; },
    onResponseChunk(ev) { acc += ev.chunk; lastTs = ev.ts; },
    onTick(ev) {
      const ts = ev.ts;
      if (!answered && acc && ts - lastTs >= 8000) {
        answered = true; seq += 1;
        handlers.emit(JSON.stringify({ type: "call_start", callId: "c" + seq,
          session: "s1", source: "test.example.com",
          request: prompt, tsStart: lastTs, flowId: 1, model: "M" }));
        handlers.emit(JSON.stringify({ type: "call_end", callId: "c" + seq,
          session: "s1", response: acc, tsEnd: ts, stopReason: "done" }));
      }
    },
  };
}
"#;
    #[test]
    fn one_round_one_emit() {
        let eng = V4Engine::start(TEST_V4).unwrap();
        // T0 GET 通道挂机（Request 建会话）
        eng.dispatch(
            "c1",
            JsEvent::Request {
                ts: 1000,
                flow: 1,
                req_seq: 1,
                method: "GET".into(),
                url: "https://x/v1/s?sid=c1".into(),
                body: String::new(),
            },
        );
        // T1 POST 提问
        eng.dispatch(
            "c1",
            JsEvent::Request {
                ts: 2000,
                flow: 2,
                req_seq: 1,
                method: "POST".into(),
                url: "https://x/v1/s?sid=c1".into(),
                body: "什么是记忆引擎?".into(),
            },
        );
        // T1' GET 上推回答
        eng.dispatch(
            "c1",
            JsEvent::ResponseChunk {
                ts: 3000,
                flow: 1,
                req_seq: 1,
                chunk: "记忆是状态机".into(),
            },
        );
        eng.dispatch(
            "c1",
            JsEvent::ResponseChunk {
                ts: 3500,
                flow: 1,
                req_seq: 1,
                chunk: "，知识库是函数".into(),
            },
        );
        // 未到 8s：tick 不 emit
        eng.dispatch("c1", JsEvent::Tick { ts: 6000 });
        wait_no_emit(&eng, 1500);
        assert!(eng.try_recv_emit().is_none(), "8s 内不该 emit");
        // 超时 tick → 恰一对（call_start + call_end）
        eng.dispatch("c1", JsEvent::Tick { ts: 12000 });
        let mut start = None;
        let mut end = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline && (start.is_none() || end.is_none()) {
            if let Some(c) = eng.try_recv_emit() {
                let v: serde_json::Value = serde_json::from_str(&c.json).unwrap();
                match v["type"].as_str() {
                    Some("call_start") => start = Some(v),
                    Some("call_end") => end = Some(v),
                    _ => panic!("意外消息类型"),
                }
            } else {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        let (start, end) = (start.expect("call_start 未到"), end.expect("call_end 未到"));
        assert_eq!(start["request"], "什么是记忆引擎?");
        assert_eq!(start["tsStart"], 3500);
        assert_eq!(start["source"], "test.example.com");
        assert_eq!(end["response"], "记忆是状态机，知识库是函数");
        assert_eq!(end["stopReason"], "done");
        assert_eq!(end["tsEnd"], 12000);
        assert_eq!(start["callId"], end["callId"], "两段同一 callId");
        // 再 tick 不重复
        eng.dispatch("c1", JsEvent::Tick { ts: 30000 });
        wait_no_emit(&eng, 1500);
        assert!(eng.try_recv_emit().is_none());
    }

    /// 静默确认：quiet_ms 内无新 emit（供"不该 emit"的断言）。
    fn wait_no_emit(eng: &V4Engine, quiet_ms: u64) {
        use std::time::{Duration, Instant};
        let deadline = Instant::now() + Duration::from_millis(2500);
        let mut quiet = Instant::now();
        while Instant::now() < deadline {
            if eng.try_recv_emit().is_some() {
                panic!("静默期出现意外 emit");
            }
            if quiet.elapsed() >= Duration::from_millis(quiet_ms) {
                return;
            }
            std::thread::sleep(Duration::from_millis(15));
            quiet = Instant::now();
        }
    }

    /// 装载失败要如实报出来（语法错误 / 缺导出），不能给一个起不来的引擎句柄
    #[test]
    fn start_reports_load_failures() {
        let bad = V4Engine::start("export function createAccumulator( {");
        assert!(bad.is_err(), "语法错误");
        match V4Engine::start("export function somethingElse() {}") {
            Err(e) => assert!(e.to_string().contains("createAccumulator"), "{e}"),
            Ok(_) => panic!("缺导出的模块不该起得来"),
        }
        assert!(V4Engine::start(TEST_V4).is_ok());
    }

    #[test]
    fn non_request_event_without_session_is_ignored() {
        let eng = V4Engine::start(TEST_V4).unwrap();
        eng.dispatch(
            "ghost",
            JsEvent::ResponseChunk {
                ts: 1,
                flow: 9,
                req_seq: 1,
                chunk: "x".into(),
            },
        );
        eng.dispatch("ghost", JsEvent::Tick { ts: 99999 });
        assert!(eng.try_recv_emit().is_none());
    }

    #[test]
    fn dialect_veto_skips_session() {
        // createSession 返回 null = 否决 → 后续事件全忽略
        let src = r#"
export function createAccumulator(h) { return null; }
"#;
        let eng = V4Engine::start(src).unwrap();
        eng.dispatch(
            "c1",
            JsEvent::Request {
                ts: 1,
                flow: 1,
                req_seq: 1,
                method: "POST".into(),
                url: "https://x/?sid=c1".into(),
                body: "ping".into(),
            },
        );
        eng.dispatch("c1", JsEvent::Tick { ts: 999999 });
        assert!(eng.try_recv_emit().is_none());
    }
}
