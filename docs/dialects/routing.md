# 插件包与路由

[开发指南](README.md) · [回调](runtime.md) · [输出](emit.md) · [排障](testing.md)

## 从源码到安装目录

| 阶段 | 文件位置 |
| --- | --- |
| 源码 | `dialects/<id>.manifest.json` 与 `dialects/<id>.js` |
| 主仓打包 | `bash scripts/pack-dialects.sh` → `dist/dialects/<id>-<version>.zip` |
| 社区仓打包 | `bash pack.sh` → `dist/<id>-<version>.zip` |
| ZIP 内 | `manifest.json` 和清单指定的脚本，缺省为 `index.js` |
| 默认安装后 | `~/.llm-inspector/dialects/<id>.js`、`<id>.manifest.json`，实际匹配规则在上一级的 `routes.json` |

两个脚本均由 Python 3 打包，可以传第一个参数指定输出目录。脚本按清单中的 id 查找 JS。打包成功只说明文件已写出，导入时 Rust 才校验。不要把整个仓库的源码 ZIP 当插件导入。

## manifest.json

以下示例让发送问题的 POST 和接收回答的 GET 按同一个查询参数共用累积器。

```json
{
  "schema_version": 1,
  "id": "demo-session",
  "name": "示例会话流",
  "version": "1.0.0",
  "author": "demo",
  "description": "按查询参数组合多条连接的消息",
  "entry": "index.js",
  "route": {
    "match": {
      "hosts": ["chat.example.invalid"],
      "methods": ["POST", "GET"],
      "pathPrefix": "/v1/session/"
    },
    "conversation_key": "query:sid",
    "provider": "demo",
    "source": "chat.example.invalid"
  }
}
```

| 字段 | 约束与缺省值 |
| --- | --- |
| `schema_version` | 必填整数，当前只接受 1 |
| `id` | 必填，匹配 `^[a-z0-9][a-z0-9_-]{0,63}$`。既是安装标识，也是脚本文件名主体 |
| `name`、`version` | 必填非空白字符串。建议使用语义化版本，现有导入逻辑不比较版本高低 |
| `author`、`description` | 可选字符串 |
| `entry` | 可选，默认 `index.js`，包内相对路径，必须以 .js 结尾，UTF-8 非空脚本 |
| `route` | 必填对象，包含非空的 match 对象。一个包提供一条默认路由 |
| `route.id`、`route.enabled`、`route.note` | 可选，默认路由 ID 为 `dialect-<id>`，默认启用，备注可省略。路由 ID 在表中必须唯一 |
| `route.target` | 导入时宿主设为 `dialect:<id>`，插件不需要填 |
| `route.conversation_key` | 默认 `flow`，也可写 `query:参数名`。注意这里是下划线命名 |
| `route.provider`、`route.source` | 写入调用记录的提供方和来源。缺省分别为 `dialect:<id>`、空串。二者不参与域名匹配 |

### route.match 的精确语义

`routes.json` 从上到下选第一条命中的启用规则。不同字段之间取交集，同一数组内任一项满足即可。省略条件或传空数组意味着不限制。用具体主机和路径限定范围，避免只写方法。未知键可能被忽略，`match` 非空并不保证约束有效。

| 字段 | 类型 | 对请求的匹配方式 |
| --- | --- | --- |
| `hosts` | string[] | 去掉请求主机的 :80 或 :443 后忽略 ASCII 大小写精确匹配。规则里写裸域名，非默认端口保留。无通配符 |
| `methods` | string[] | 忽略 ASCII 大小写，例 `["GET","POST"]` |
| `path` | string | 去查询串并处理尾斜杠后精确比较 |
| `pathPrefix` | string | 去查询串后按字面前缀匹配。`/api/chat` 也会匹配 `/api/chatty` |
| `pathSuffix` | string[] | 去查询串和末尾斜杠后匹配任一后缀 |
| `pathContains` | string[] | 去查询串后包含任一子串 |

路径区分大小写，不是正则表达式。匹配时去掉查询串不影响 JS 读取 `ev.url`。例如上表清单会匹配 `GET /v1/session/answer?sid=a`，不会匹配 `POST /v1/session`，因为配置中的最后一个斜杠属于前缀。

方言独占已派发给它的请求。脚本忽略请求不会再把它交给标准解析器。FULL 模式仍可能另存完整样本。若命中规则但引擎不存在，观察者按未装载路径处理，不会调用 JS。

## 哪些事件共享一个实例

| 请求 | flowId | `flow` 分组 | `query:sid` 分组 |
| --- | --- | --- | --- |
| POST /v1/session/send?sid=a | 7 | 7 | a |
| GET /v1/session/answer?sid=a | 9 | 9 | a |
| POST /v1/session/send?sid=b | 7 | 7 | b |
| GET /v1/session/answer | 10 | 10 | 10 |

使用同一条路由、同一代引擎时，表中同列同值复用 JS 实例。第一种默认策略适合一个请求携带问题并流式返回答案的场景。第二种适合跨连接协议，响应回调可能来自另一条 flow。两种策略都不会从 JSON 请求体自动推断会话。

当前查询参数提取按 `&` 和第一个 `=` 分割，原样取第一个同名值，不做百分号解码或加号转换。缺失回退 flow 字符串，`sid=` 会得到空串，前面有无等号的参数可能提前回退。空串或纯数字键可能使无关请求共用状态。不要用凭据做键，键可能出现在内部记录标识中。持久化关联另见 [sessionRef 和父引用](emit.md)。

## 导入、升级和卸载

1. 支持 Stored 和 Deflate。ZIP 最大 2 MiB，最多 32 个条目，每个条目解压上限 2 MiB。建议只放清单和入口。允许统一的单层外目录，会忽略常见 macOS 元数据。拒绝危险路径、符号链接和校验失败的文件。
2. 导入会启动临时 QuickJS 引擎求值模块，检查 `createAccumulator` 具名导出。模块顶层会执行，不代表每个回调已经跑过。只导入可信代码。
3. 首次导入时，默认路由放到第一条 `auto` 之前，没有 auto 就放末尾。更早的 ignore、标准或其他方言规则仍可能先命中。
4. 已有指向该 ID 的路由时，再次导入会更新文件并请求重载，**保留已有路由的全部匹配条件和启停设置**。新版清单新增了路径也不会自动合并，需检查当前路由。插件管理页的默认路由和实际生效路由可能不同。
5. 热更新时，同路由同源码通常复用引擎。强制重载或源码变化会创建新一代，已有活跃调用尽量在旧引擎收尾，空闲后的新请求切换。不要依赖内存状态跨版本迁移。卸载会删除脚本和清单并移除指向该插件的路由。

## 本地管理 API

这些接口供桌面端或管理客户端使用，JS 没有直接访问它们的能力。

| 方法与路径 | 用途 |
| --- | --- |
| `GET /api/dialects` | 查 `dialects`、`routes_version`、`applied_version`。分别核对插件的 enabled、loaded、error、routes |
| `POST /api/dialects/import` | 请求体为原始 ZIP 字节，不是 multipart。成功返回 ok、id、name、version、upgraded、routes_version |
| `GET /api/dialects/<id>/source` | 获取 id、source 和 manifest |
| `POST /api/dialects/<id>/reload` | 推进重载计数，源码未变化也请求换引擎 |
| `DELETE /api/dialects/<id>` | 卸载插件及其关联路由 |

源码入口 · [ZIP 校验](../../crates/dialect-js/src/package.rs) · [规则匹配与更新](../../crates/runtime-config/src/routes.rs) · [导入与查询](../../crates/inspector-api/src/dialects.rs) · [管理接口](../../crates/inspector-api/src/admin.rs) · [会话键与重载](../../crates/transport/src/observe/v4.rs)
