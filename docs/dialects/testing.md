# 离线回放与排障

[开发指南](README.md) · [插件包](routing.md) · [回调](runtime.md) · [输出](emit.md)

## 先用虚构的请求测试 JS

以下命令在主仓根目录运行，需要 Node.js 18 或更高版本。它从本仓文档中提取 [demo-lines.js](README.md) 到内存，直接执行，无需复制文件、启动应用或访问网络。只对自己信任的源码这样做，Node 不提供方言宿主的沙箱。

```bash
node --input-type=module <<'JS'
import { readFileSync } from "node:fs";
import assert from "node:assert/strict";
const doc = readFileSync("docs/dialects/README.md", "utf8");
const source = doc.split("```js\n")[1].split("\n```")[0];
const { createAccumulator } = await import("data:text/javascript," + encodeURIComponent(source));
const out = [];
const acc = createAccumulator({
  emit(s) { assert.equal(typeof s, "string"); out.push(JSON.parse(s)); return true; }
});
const { onRequest, onResponseChunk, onFlowClose, onSessionEnd, onTick } = acc;
const req = {
  ts: 1000, flowId: 7, method: "POST",
  url: "https://chat.example.invalid/api/chat/lines?sid=a1",
  body: '{"model":"demo-1","session_id":"s-1","prompt":"你好"}'
};
onRequest(req);
onResponseChunk({ts: 1050, flowId: 8, chunk: '{"done":true}\n'});
onResponseChunk({ts: 1100, flowId: 7, chunk: '{"id":"m-1","del'});
assert.equal(out.length, 1);
onResponseChunk({ts: 1300, flowId: 7, chunk: 'ta":"你好！"}\n{"done":true}\n'});
onFlowClose({ts: 1400, flowId: 7});
assert.deepEqual(out.map(x => x.type), ["call_start", "call_end"]);
assert.equal(out[0].callId, out[1].callId);
assert.equal(out[0].sessionRef, "demo:s-1");
assert.equal(out[1].responseRef, "demo:m-1");
assert.equal(out[1].text, "你好！");
onRequest({...req, ts: 2000});
onResponseChunk({ts: 2010, flowId: 7, chunk: 'bad\n{"delta":"末行"}'});
onTick({ts: 62010});
assert.equal(out[3].type, "error");
assert.equal(out[4].text, "末行");
assert.equal(out[4].stopReason, "idle");
onRequest({...req, ts: 63000});
onSessionEnd({ts: 64000});
assert.equal(out[6].stopReason, "interrupted");
assert.equal(out.length, 7);
console.log(out);
JS
```

预期得到 3 对开始与结束事件，另有 1 个 error。第一轮验证跨块、同块多行、其他连接干扰和重复收尾。第二轮验证坏行后继续读取、最后一行缺换行、空闲收尾。第三轮没有任何回答，会话回收时主动结束。

此回放不涉及路由匹配、HTTP 解压、QuickJS 内存限制和数据库。Node 不自带宿主的 `Lis`。依赖这些能力时用下面的 Rust 测试方式。

## 用 Rust 宿主验证

在主仓根目录运行。已缓存依赖时可在 `cargo test` 后加 `--offline`。

```bash
cargo test -p llm-inspector-dialect-js
cargo test -p llm-inspector-api dialect_import_upgrade_source_and_delete_lifecycle
cargo test -p llm-inspector-transport --test routes_e2e --test decode_plaintext --test v4_store_e2e
```

| 要验证的环节 | 参考测试 |
| --- | --- |
| JS 具名导出、跨块 SSE、两段 emit | [example_sse.rs](../../crates/dialect-js/tests/example_sse.rs) |
| ZIP 结构、校验、入口预检 | [package.rs](../../crates/dialect-js/src/package.rs) |
| 导入、升级保留路由、卸载 | [dialects.rs](../../crates/inspector-api/src/dialects.rs) |
| 首条匹配、禁用、独占、热切换 | [routes_e2e.rs](../../crates/transport/tests/routes_e2e.rs) |
| 宿主解压与明文 | [decode_plaintext.rs](../../crates/transport/tests/decode_plaintext.rs) |
| 会话串联、生成文件、超时和结案 | [v4_store_e2e.rs](../../crates/transport/tests/v4_store_e2e.rs)，使用仓库测试夹具 |

给自定义脚本写 Rust 测试时，按 example_sse.rs 的结构将脚本传给 `V4Engine::start`，用 `dispatch("同一个键", JsEvent::Request { … })` 开始，再派发 ResponseChunk 等事件。引擎异步运行，像测试里的 `drain_emits` 一样设置有限等待，逐条解析 `try_recv_emit()`。直接调引擎时由测试自己指定会话键，宿主不会替你解析 URL、自动发 tick 或校验入库结果。

## 从症状定位问题

| 现象 | 按顺序检查 |
| --- | --- |
| 导入成功但没启用 | 在管理页检查实际绑定路由、enabled、loaded、error。升级不会开启之前禁用的路由 |
| JS 完全没收到请求 | 进程是否命中、新连接是否建立、TLS 是否绕过、是否先命中其他规则、是否收到了非 101 响应开始 |
| 看见请求却没有调用 | 检查工厂导出和返回对象。确认发的是 JSON 字符串，callId 是非空字符串，prompts 或 rawRequest 至少有一个有效 |
| 一直 Pending | 查 callId 和运行时会话键是否一致，是否丢失终止帧，是否只依赖 onFlowClose。检查回调异常与 emit 返回值 |
| 输出重复或缺字 | 分清流式增量与整段快照。检查跨块分隔符、末行无换行、多字节字符切分和解压失败 |
| 第二轮没有关联 | 对照上一轮 responseRef 和本轮 parentResponseRef，检查 sessionRef 是否稳定。不要把 flowId 当长期对话 ID |
| 对话串在一起 | 查 query 参数是否为空、业务 ID 是否重复、状态是否放在模块全局、同一连接是否并发复用 |
| 更新包后新路径不起作用 | 比较新清单的 default_route 和当前 routes，手动同步新增的匹配条件，确认没有更早的规则先截获 |

调试数据只使用虚构或脱敏样本。不要把真实 URL 查询参数、表单、Cookie、聊天原文或原始附件提交到公开仓库。
