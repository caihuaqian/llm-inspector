# JavaScript 如何提交一轮调用

[开发指南](README.md) · [输入回调](runtime.md) · [路由](routing.md) · [测试](testing.md)

## 输出通道

```js
const accepted = handlers.emit(JSON.stringify({
  type: "call_start", callId: "line-1", flowId: ev.flowId,
  tsStart: ev.ts, prompts: ["你好"]
}));
```

参数必须是 **JSON 字符串**，不是 JS 对象。每次传一个对象的序列化结果。只接受 `call_start`、`call_end`、`error` 三种类型，字段大小写敏感。没有 `delta` 类型，响应分块要先在 JS 里组合成最终结果。

返回 `true` 只表示已进入引擎输出队列。队列容量 256，满或断开时返回 `false`，没有写库确认或自动重试。不要循环重试阻塞引擎。开始事件入队失败就不要为它继续发结束事件。即使返回 true，非法 JSON、未知类型、缺必要字段仍可能在 Rust 消费时被丢弃。

## call_start 建立 Pending 记录

```json
{
  "type": "call_start",
  "callId": "line-2",
  "flowId": 7,
  "tsStart": 2000,
  "model": "demo-1",
  "prompts": ["再举一个例子"],
  "sessionRef": "demo:s-1",
  "parentResponseRef": "demo:m-1",
  "extra": {"mode":"chat"}
}
```

| 字段 | 类型和要求 | Rust 如何使用 |
| --- | --- | --- |
| `type` | 固定字符串 `call_start` | 发送 StoreEvent::CallStart |
| `callId` | 必填，非空字符串 | 按路由 ID、运行时会话键、callId 三者配对。同一组合不能同时启动两次 |
| `flowId` | 应传请求事件中的数字 | 查找 PID、进程名和目的地。缺失、负值或字符串按 0 处理，可能丢失进程归属 |
| `tsStart` | 应传非负整数，毫秒 | 记录开始时间。无效时默认为 0，不会自动补当前时间 |
| `model` | 可选字符串 | 缺失时为空串 |
| `prompts` | 用户提问字符串数组 | 只保留非空字符串，按顺序各写一个 `ur_` 内容引用。不要传带 role 的对象数组 |
| `rawRequest` | 可选非空字符串 | 仅在没有有效 prompts 时使用，整段写一个 `rw_` 引用。两者均无有效值会丢弃开始事件 |
| `sessionRef` | 可选非空字符串 | 外部逻辑会话 ID，供跨轮查找。尽量在开始时提供 |
| `parentResponseRef` | 可选非空字符串 | 指向上一轮结束时上报的 responseRef，优先于按会话查找 |
| `extra` | 可选 JSON 值，建议小对象 | 原样进入请求头数据结构 LisHead.extra，缺省为 `{}`。不参与路由或父记录查找 |

`prompts` 只提交本轮新增问题。无法提取内容时优先跳过，确需保留原始材料时才提供经过筛选的 `rawRequest`。不要把含身份凭据或个人数据的完整请求复制到备注、错误信息或示例文件中。

宿主从路由取得 `provider` 和 `source`，设置 `api = dialect:<id>`、`transport = http`、`params = {}`。即使内容实际是 SSE，这条方言写入路径也固定填 http。向顶层添加自定义同名字段不能覆盖它们。

## call_end 更新原记录

```json
{
  "type": "call_end",
  "callId": "line-2",
  "tsEnd": 2650,
  "responseRef": "demo:m-2",
  "sessionRef": "demo:s-1",
  "text": "示例见附件。",
  "thinking": "已整理出一个例子",
  "stopReason": "done",
  "usage": {"inputTokens": 18, "outputTokens": 7},
  "files": [{"name":"demo.txt","type":"text/plain","content":"示例正文"}]
}
```

| 字段 | 类型和要求 | Rust 如何使用 |
| --- | --- | --- |
| `type`、`callId` | `call_end` 和开始时的字符串 ID | 查找并移除在途记录。无匹配、跨会话、重复结束都会被丢弃 |
| `tsEnd` | 应传非负整数，毫秒 | 耗时为 tsEnd 减 tsStart。这里是 650 ms |
| `text`、`thinking` | 可选字符串 | 最终回答和协议实际提供的思考摘要，缺失为空串。快照取最新，增量才拼接 |
| `responseRef` | 可选非空字符串 | 服务端本轮回答 ID。下一轮可通过 parentResponseRef 引用 |
| `sessionRef` | 可选非空字符串 | 首轮的会话 ID 可能到响应才出现。只补空值，不覆盖开始时已有的 ID，也不重算本行父链 |
| `stopReason` | 字符串 | 插件约定常用 `done`、`idle`、`superseded`、`interrupted`，宿主没有强制枚举。缺失为空串 |
| `usage.inputTokens`、`usage.outputTokens` | 可选非负整数 | 缺失或类型不符写 0。未知时省略，不自行估算。该路径不读取缓存计数 |
| `files` | 可选对象数组 | 只接收 name 为字符串的条目。推荐提供非空 name、type 和文本 content。对象整体按内容写 `gf_` Blob，响应只存 ID 数组 |

一个 call_end 可以只附带文件。生成文件不作为下一轮输入加入 delta。`files` 不会读取插件传入的本机路径。没有通用的工具调用、工具定义或任意角色消息写入字段，额外字段不会自动生成这些视图。

Rust 写入 `lis-response/1`，包含 `response_ref`、`thinking`、`text` 和可选 `files`。正常匹配的结束事件会把 Pending 更新为 Complete，`stopReason` 另记。Complete 表示这行已结案，具体是否中断还要看原因。

## error 记录解析异常

```js
handlers.emit(JSON.stringify({ type: "error" }));
```

每次增加一次计数，下一次成功配对的 call_end 带走计数，写入 `parser_errors`。它不自动结束调用、不创建记录、不保存错误文字。当前计数键只用运行时会话键字符串，不能保证按 callId 或路由分别统计。遇到半包先等待更多数据，确认完整帧损坏后再报错。

## 五个 ID 如何配合

| 标识 | 谁负责 | 示例 |
| --- | --- | --- |
| `flowId` | Rust 分配连接号 | 连接 7 可以先后承载多轮 |
| `conversation_key` | 路由决定如何选 JS 实例 | flow 或 query:sid，同键复用闭包状态 |
| `callId` | JS 为每轮生成 | line-1、line-2，只在同一运行时会话内配对 |
| `sessionRef` | JS 从业务协议提取 | demo:s-1，换连接后依然可用 |
| `responseRef` / `parentResponseRef` | JS 提取当前回答 ID 和父回答 ID | 本轮产出 demo:m-1，下一轮引用 demo:m-1 |

**例子**：第一轮通过连接 7 发出，开头不知道会话 ID。结束时补 `sessionRef=demo:s-1`、`responseRef=demo:m-1`。第二轮换到连接 9，使用新的累积器，但在 call_start 携带相同的 sessionRef 和 `parentResponseRef=demo:m-1`。Rust 先按回答引用找父行，找不到可用父行时再按 sessionRef 找最近一行。两个都没有时本轮独立记录。仅配置 `query:sid` 不会自动生成 sessionRef。

当前数据库查找这些外部引用时没有按站点单独分区。短 ID 可能跨插件相撞，建议为会话和回答引用加稳定的服务前缀，必要时加入租户范围。父引用和被引用的回答必须采用同样的格式。多分支会话优先给精确父引用，最近一行未必是用户选中的那条分支。

源码入口 · [consume_emit](../../crates/transport/src/observe/v4.rs) · [父行选择](../../crates/trace-store/src/store/mount.rs) · [两阶段写库](../../crates/trace-store/src/store/mod.rs) · [内容寻址](../../crates/llm-protocol/src/canonical.rs)
