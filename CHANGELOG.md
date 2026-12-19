# 更新日志

[返回首页](./README.zh-CN.md) · [English](./CHANGELOG.en.md) · [Gitee 发行说明](https://gitee.com/tlaic/llm-inspector/releases) · [GitHub Releases](https://github.com/caihuaqian/llm-inspector/releases)

## 0.30.8

### 新增

- **中英双语界面（i18n）**：前端全量接入 `i18next`，覆盖调用记录、详情抽屉、用量统计、流观测和运行设置全部页面；侧栏左下角可即时切换 `中文 / EN`，自动持久化语言偏好并联动组件库与日期格式。
- **中英双语文档与对比说明**：精简仓库首页结构，补充英文版 `README.md`、`CHANGELOG.en.md` 与双语架构示意图，并在首页提供与常见观测路线的对比说明。

## 0.30.7

### 升级提醒

**ChatGPT Web 和 Gemini Web 解析器从主程序拆分为独立插件。** 从 0.30.6 升级后，请在「运行设置 → 方言插件」检查对应插件是否已安装并启用。缺少时请[导入网页方言包](./README.zh-CN.md#网页对话与方言插件)。只使用标准 LLM API 的用户无需安装插件。

### 新增

- 可在运行设置中导入、查看源码、启停、升级和卸载方言插件。升级同名插件时保留自定义域名和启停状态。
- 新增「根证书与运行时信任」设置，可查看本地 CA 指纹、管理登录钥匙串信任，并按需为 Node / Electron 桌面应用开启证书兼容。首次开启后需重开目标应用。

### 修复

- 修复部分网页请求被误识别为 OpenAI Chat Completions、导致调用记录一直显示 Pending 的问题。
- 改进 Anthropic 多轮对话关联。缓存断点 `cache_control` 在轮次间移动时，相同内容仍可复用，减少工具调用历史意外断开的情况。

## 0.30.6 · 首个公开发行版

- 提供 macOS 12 及以上的 Apple Silicon 和 Intel 安装包。可按程序名、路径或 PID 选择观测目标。
- 支持 Anthropic Messages、OpenAI Responses、OpenAI Chat Completions 和 Gemini，内置 ChatGPT Web、Gemini Web 解析器。
- 支持查看多轮上下文、工具调用、流式回复和活跃连接。按时间、模型或协议统计调用次数、Token 用量和缓存命中率。
