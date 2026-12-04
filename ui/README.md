# LLM Inspector UI（25 号）

Vite + React + antd 前端 + Tauri v2 桌面壳。数据面 = `inspector serve`
（localhost 只读 HTTP + SSE，`crates/trace-store` 单一真相源）。

## 用法

```bash
# 0. 前置：serve 在跑（数据面）
llm-inspector serve                 # :8642

# 1. 开发模式（热更新）
cd ui && npm install && npm run dev # :5174（5173 常被占）

# 2. 桌面 App（Tauri）
npm run tauri build                 # 产物 src-tauri/target/release/bundle/macos/LLM Inspector.app
npm run tauri dev                   # 桌面壳 + 热更新

# 3. 纯浏览器也行
open http://127.0.0.1:5174
```

## 功能

- **调用列表**：live SSE 推流（新行闪入）、provider 彩签、tokens/耗时/stop、
  「仅 LLM 调用」过滤（默认开）
- **详情抽屉**：usage 四联统计、内容预览、Request/Response **交互式 JSON 树**——
  字段级折叠（▸/▾ + `[n]` 计数）、关键字搜索（命中自动展开 + 高亮 + 计数）、
  智能折叠 / 全部展开 / 全部折叠 / 复制、超长字符串截断展开
- **统计 Dashboard**：小时/天/周/月 切换；调用次数（按 provider 堆叠）+ Tokens
  （输入/输出堆叠）双图；悬浮明细（dataviz 六检通过的 5 色板，dark surface）

## 结构

```
ui/
├── src/            # React（App/Dashboard/JsonView/api/types）
└── src-tauri/      # Tauri 壳（独立 workspace，不进主 crates 树）
    └── tauri.conf.json   # frontendDist=../dist, devUrl=:5174
```

## 设计注记

- 视觉基因来自 claude-tap viewer.css 的深色令牌（#0d1117/#161b22/语义色板）
- 图表调色板过 validate_palette 六检（CVD ΔE 8.4 / normal 19.8 / 对比度 3:1+）
- SSE 直连 8642（vite 代理会缓冲 event-stream）；REST 走绝对地址（Tauri 同源适用）
- 统计现算 GROUP BY（`idx_calls_ts`），十万级再物化聚合表
