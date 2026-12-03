//! # tls-mitm
//!
//! TLS 拦截层（09 号工单实现）。职责（`docs/05-architecture-decision.md` §五串联图）：
//!
//! ```text
//! CapturedConnection → peek ClientHello → SNI/ALPN
//!   → 动态叶子证书（rcgen，CA 生命周理由 CLI ca 子命令管理）
//!   → 对客户端的 rustls 服务端 + 对上游的 rustls 客户端
//!   → 交给 transport 明文字节
//! ```
//!
//! 参考模式（research/03，不依赖 hudsucker crate）：
//! - `LazyConfigAcceptor` 等 ClientHello（tokio-rustls 公开 API）
//! - RcgenAuthority 的动态证书 + moka 缓存模式
//! - ALPN `[h2, http/1.1]`
//!
//! 工程坑见 research/03 §5（rcgen 0.14 API / CA-as-end-entity / webpki 根）。
