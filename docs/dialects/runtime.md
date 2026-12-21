# Rust 如何调用 JavaScript

[开发指南](README.md) · [路由规则](routing.md) · [emit 字段](emit.md) · [测试](testing.md)

## 入口与调用约定

```ts
// 类型说明，实际入口必须是可由 QuickJS 直接执行的 JavaScript。
type Handlers = { emit: (json: string) => boolean };
type Instant = { ts: number };
type Flow = Instant & { flowId: number };
type RequestEvent = Flow & { method: string; url: string; body: string };
type ChunkEvent = Flow & { chunk: string };

interface Accumulator {
  onRequest(ev: RequestEvent): void;
  onResponseChunk(ev: ChunkEvent): void;
  onFlowClose(ev: Flow): void;
  onTick(ev: Instant): void;
  onSessionEnd(ev: Instant): void;
}
export declare function createAccumulator(handlers: Handlers): Accumulator | null | undefined;
```

- 使用具名导出 `export function createAccumulator(handlers)`。工厂只有一个参数，里面只有 `emit`。工厂看不到第一条请求，按正文过滤请放在 `onRequest`。
- 同一条启用路由拥有一个引擎。引擎按会话键懒建实例。同键后续请求可复用同一实例。模块顶层的可变变量会被这条路由的多个实例共享，把问答状态放在工厂闭包内。
- 返回 `null` 或 `undefined` 时当次不建实例，后续非请求事件会被忽略，下一个请求可以重试。导入预检只检查模块和导出，运行时才验证返回对象能否处理事件。
- Rust 取出方法再按普通函数调用，**不绑定 `this`**。五个方法都要提供，不使用的写成空方法。缺失或抛异常会记警告，宿主不会替你补发开始或结束消息。
- 回调为同步调用，返回值不参与记录。不要依赖 `async`、Promise 任务调度或定时器。唯一输出通道是 `handlers.emit(JSON.stringify(message))`。

## 一次实际的参数传递

下面按顺序展示同一实例收到的对象。方法名由宿主选择，事件对象没有额外的 `type` 属性。时间用简化的毫秒数。

```js
// 以下变量仅用来说明调用顺序。实际宿主还会根据工厂返回值决定是否保存实例。
const acc = createAccumulator(handlers);
const request = acc.onRequest;
const chunk = acc.onResponseChunk;
const tick = acc.onTick;

request({
  ts: 1000, flowId: 7, method: "POST",
  url: "https://chat.example.invalid/api/chat/lines?sid=a1",
  body: '{"model":"demo-1","session_id":"s-1","prompt":"你好"}'
});
chunk({ ts: 1100, flowId: 7, chunk: '{"id":"m-1","del' });
tick({ ts: 1200 });
chunk({ ts: 1300, flowId: 7, chunk: 'ta":"你好！"}\n{"done":true}\n' });
```

| 回调 | 触发条件 | 插件要做的事 |
| --- | --- | --- |
| `onRequest` | 观察者收到 HTTP 响应开始事件，且状态不是 101。当时已累计的请求体一次交付 | 读取 `method`、`url`、`body`。忽略握手和心跳，必要时开始一轮 |
| `onResponseChunk` | 收到非空解码输出，结束时解码器也可能再吐出尾块 | 按协议重组、解析，遇到结束标志立即结案 |
| `onFlowClose` | 连接结束时仍有活跃的方言请求跟踪器 | 核对 `flowId` 再处理残留。事件可能重复或缺席 |
| `onTick` | 观察者检查时，约每秒向活跃会话派发一次 | 用时间差检测空闲。不能按回调次数计时 |
| `onSessionEnd` | 运行时会话无业务事件超过 10 分钟，宿主在检查时回收 | 尝试消费残留，结束仍在进行的轮次。之后引擎删除实例 |

### 字段有哪些限制

- `ts` 是 Rust 观察者处理事件时的 Unix 毫秒数。`onRequest.ts` 对应响应开始附近，不代表客户端发出首字节的时刻。用它计算的耗时可能少算等待首个响应之前的时间。
- `flowId` 是连接编号，JS 收到 number。按原值传回。它既不等于数据库行号，也不是 HTTP/2 流编号。没有在 JS 中额外传入 `req`、请求头、响应头、HTTP 状态码、PID、进程名或会话键。
- `url` 由 scheme、host 和请求路径构造，可包含查询串。`method` 是请求方法字符串。`body` 是字符串，可能为空，JSON 和表单需要自己解析。没等到响应开始的连接不保证有请求回调。
- `chunk` 是文本片段。Rust 按 HTTP Content-Encoding 处理 gzip、x-gzip、br、zstd、deflate。压缩实体解压有 32 MiB 保护上限，失败可能只见部分数据或没有数据。不要把 `chunk` 再解压一次。
- 请求整体、响应每个解码输出分别使用有损 UTF-8 转换。若多字节字符正好跨输出边界，可能已经变成 `�`，JS 拼接字符串不能恢复原字节。此接口适合文本或文本封装的二进制载荷。
- 当前方言桥不向 JS 交付 WebSocket 帧。101 升级和内置 WebSocket 解析另走 Rust 路径。没有 `onResponseStart`、`onResponseEnd`、`onRequestComplete` 或 `onWebSocketFrame`。

### 结束与并发

正常的 HTTP `RequestComplete` 只冲刷解码器尾部并移除请求跟踪器。**即使随后 TCP 连接关闭，也可能收不到 `onFlowClose`。** 优先依赖业务终止帧，再用空闲、下一轮到来和会话回收兜底。没有任何正文时也要能超时，把初始活动时间设为请求时间。不要让无意义的心跳无限延长等待。

同一会话键可以跨连接，也可以覆盖同一连接上的多个请求。Rust 内部用 `(flow, req)` 查请求，但回调只带 `flowId`。同一连接上的并发响应若没有业务层可区分的标识，不能只靠 JS 的到达顺序可靠配对。可按业务 ID 分流时用 Map 管理多轮，否则缩窄支持范围，不要把不同回答合并。

`FlowClose` 和超时清理中存在按会话键字符串跨引擎派发的路径，`error` 计数也按该字符串聚合。多个路由使用相同短键时要留意交叉影响。结案函数应能重复调用，先检查是否还有未结束轮次。

## 全局对象 Lis

名称区分大小写。下表的「字节串」指每个字符的数值为 0 到 255、每字符代表一个字节的 JS 字符串。它和普通 Unicode 文本使用相同的 JS 类型，但解释方式不同。

| 函数 | 输入 → 输出 | 注意 |
| --- | --- | --- |
| `Lis.utf8encode(text)` | 文本 → 字节串 | 编码中文后再做 Base64 |
| `Lis.utf8decode(bytes)` | 字节串 → 文本 | 非法 UTF-8 用替换字符表示 |
| `Lis.b64encode(bytes)` | 字节串 → 标准 Base64 | 不要直接传中文 |
| `Lis.b64decode(s)` | 标准 Base64 → 字节串 | 去首尾空白，失败返回空串，不能仅靠 catch 判断 |
| `Lis.gunzip(bytes)` | 完整 gzip 字节串 → 字节串 | 用于字段内嵌的 gzip，损坏时可能返回部分输出。只处理可信且大小可控的载荷 |
| `Lis.formField(body, name)` | URL 编码表单 → 字符串或 `undefined` | 返回首个原始键名匹配的值，将 + 变为空格，解码 %XX。空值是空串，缺失才是 undefined |

```js
const encoded = Lis.b64encode(Lis.utf8encode("你好")); // 5L2g5aW9
const text = Lis.utf8decode(Lis.b64decode(encoded));  // 你好
const q = Lis.formField("q=A%2BB+C&q=D", "q");      // A+B C
// 若表单字段内确实是 Base64 包裹的 gzip 文本，按封装的逆序解码。
function unpack(field) {
  return Lis.utf8decode(Lis.gunzip(Lis.b64decode(field)));
}
```

## 运行边界

宿主没有注册文件和网络模块，也没有承诺 Node、DOM、fetch、console、TextDecoder、URLSearchParams 或第三方包加载器。使用标准 JS、JSON、闭包和 `Lis`。有依赖时先打成单文件 ES 模块，保留具名导出。

每个 QuickJS runtime 的内存限制为 32 MiB，同路由实例共享。启动和命令执行会重设约 200 ms 的中断预算，当前截止时间变量为全局共享，不是严格的每次回调隔离计时。限制缓冲区、及时丢弃已消费的帧，不要在回调里忙等。

源码入口 · [消费 HTTP 事件](../../crates/transport/src/observe/consumer.rs) · [解码](../../crates/transport/src/observe/decode.rs) · [会话调度](../../crates/transport/src/observe/v4.rs) · [QuickJS 桥](../../crates/dialect-js/src/v4.rs) · [Lis 工具](../../crates/dialect-js/src/lib.rs)
