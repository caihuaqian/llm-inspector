//! # tls-mitm
//!
//! TLS 拦截层（09 号工单）。职责（`docs/05-architecture-decision.md` §五串联图）：
//!
//! ```text
//! CapturedConnection → peek ClientHello → SNI/ALPN
//!   → 动态叶子证书（rcgen，CA 生命周理由 CLI `ca` 子命令管理）
//!   → 对客户端的 rustls 服务端 + 对上游的 rustls 客户端
//!   → 交给 transport 明文字节
//! ```
//!
//! 参考模式（research/03，不依赖 hudsucker crate）：LazyConfigAcceptor 等
//! ClientHello；RcgenAuthority 式动态证书 + moka 缓存。工程坑见 research/03 §5。

pub mod ca;
pub mod intercept;
pub mod upstream;

pub use ca::{CaMaterial, CaStore, DynamicCertAuthority};

/// 对客户端通告的 ALPN（11 号起含 h2；hyper auto server 嗅探 preface 双协议）。
pub const CLIENT_ALPN: &[&[u8]] = &[b"h2", b"http/1.1"];
pub use intercept::{Intercepted, accept_tls};
pub use upstream::upstream_connector;
