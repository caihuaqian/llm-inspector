//! # tls-mitm
//!
//! TLS 拦截层（09 号工单；81 号 1:1 化）。职责：
//!
//! ```text
//! CapturedConnection → peek ClientHello → SNI/ALPN
//!   → 上游先行：open_tcp（原应用选定的 IP，绝不重做 DNS）+ tls_connect
//!     （SNI/ALPN 原样透传，得知上游选定 ALPN）
//!   → 动态叶子证书（rcgen，按上游选定 ALPN 通告客户端）
//!   → 对客户端的 rustls 服务端 + 对上游的 rustls 客户端（H1↔H1 / H2↔H2）
//!   → 交给 transport 明文字节
//! ```
//!
//! 81 号：`probe.rs` 已删除——上游是否说 TLS 由真实的上游握手结果决定，
//! 不再发额外探测连接（一连接一握手）。
//!
//! 参考模式（research/03，不依赖 hudsucker crate）：LazyConfigAcceptor 等
//! ClientHello；RcgenAuthority 式动态证书 + moka 缓存。工程坑见 research/03 §5。

pub mod ca;
pub mod client_hello;
pub mod intercept;
pub mod trust;
pub mod upstream;

pub use ca::{CaMaterial, CaStore, DynamicCertAuthority};
pub use client_hello::{
    ClientHelloSummary, PrefixIo, inspect_client_hello, parse_client_hello,
    read_client_hello_records,
};

/// 对客户端通告的 ALPN（11 号起含 h2；hyper auto server 嗅探 preface 双协议）。
pub const CLIENT_ALPN: &[&[u8]] = &[b"h2", b"http/1.1"];
pub use intercept::{Intercepted, PeekedHello, accept_tls, complete_tls, peek_hello};
