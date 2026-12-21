//! CA 存储与动态证书签发（09 号）。
//!
//! - `CaStore`：磁盘上的 CA（`ca.pem` + `ca.key`，权限 0600/目录 0700）
//! - `DynamicCertAuthority`：按 server name 签发叶子证书并缓存整个 `ServerConfig`
//!
//! 叶子证书策略（hudsucker 模式，research/03）：leaf 的 subject 公钥复用 CA 公钥
//! （`signed_by(issuer.key(), &issuer)`），服务端握手用 CA 私钥——免去每证书生成
//! keypair，`ServerConfig` 可整体缓存。

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, anyhow, bail};
use moka::future::Cache;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, SanType, string::Ia5String,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::aws_lc_rs;

pub const CA_CN: &str = "llm-inspector CA";
const LEAF_TTL_SECS: i64 = 30 * 24 * 3600;
const NOT_BEFORE_OFFSET_SECS: i64 = 300;
const CACHE_MAX_ENTRIES: u64 = 1024;

/// 内存中的 CA 材料（证书 PEM + 私钥 + rcgen Issuer + rustls 私钥）。
pub struct CaMaterial {
    pub cert_pem: String,
    pub key_pem: String,
    pub cert_der: CertificateDer<'static>,
    pub issuer: Issuer<'static, KeyPair>,
    pub private_key: PrivateKeyDer<'static>,
}

impl CaMaterial {
    pub fn generate() -> anyhow::Result<Self> {
        let key = KeyPair::generate().context("生成 CA keypair 失败")?;
        let mut params = CertificateParams::new(Vec::new()).context("CA 参数构造失败")?;
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, CA_CN);
        params.distinguished_name = dn;
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let cert = params.self_signed(&key).context("CA 自签失败")?;

        let cert_pem = cert.pem();
        let key_pem = key.serialize_pem();
        let cert_der = cert.der().clone();
        let private_key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.serialize_der()));
        let issuer =
            Issuer::from_ca_cert_pem(&cert_pem, key).context("构造 Issuer 失败（PEM 解析）")?;
        Ok(Self {
            cert_pem,
            key_pem,
            cert_der,
            issuer,
            private_key,
        })
    }

    /// SHA-256 指纹（hex，冒号分隔）。
    pub fn fingerprint(&self) -> String {
        let digest = Sha256::digest(self.cert_der.as_ref());
        digest
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(":")
    }
}

/// 磁盘 CA 存储。
pub struct CaStore {
    pub dir: PathBuf,
}

impl CaStore {
    pub fn default_dir() -> PathBuf {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_else(|_| ".".into());
        Path::new(&home).join(".llm-inspector").join("ca")
    }

    pub fn new(dir: impl Into<PathBuf>) -> Self {
        CaStore { dir: dir.into() }
    }

    fn ca_pem_path(&self) -> PathBuf {
        self.dir.join("ca.pem")
    }

    fn ca_key_path(&self) -> PathBuf {
        self.dir.join("ca.key")
    }

    /// 生成并落盘新 CA。已存在则报错（不静默覆盖）。
    pub fn init_at(&self) -> anyhow::Result<CaMaterial> {
        if self.ca_pem_path().exists() || self.ca_key_path().exists() {
            bail!(
                "CA 已存在：{}（如需重建请先手动删除目录）",
                self.dir.display()
            );
        }
        let material = CaMaterial::generate()?;
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("创建目录失败 {}", self.dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))?;
        }
        std::fs::write(self.ca_pem_path(), &material.cert_pem)?;
        std::fs::write(self.ca_key_path(), &material.key_pem)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(self.ca_key_path(), std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(material)
    }

    /// 从磁盘加载已有 CA。
    pub fn load_at(&self) -> anyhow::Result<CaMaterial> {
        let cert_pem = std::fs::read_to_string(self.ca_pem_path()).with_context(|| {
            format!(
                "读取 {} 失败（先运行 ca init？）",
                self.ca_pem_path().display()
            )
        })?;
        let key_pem = std::fs::read_to_string(self.ca_key_path())
            .with_context(|| format!("读取 {} 失败", self.ca_key_path().display()))?;
        let key = KeyPair::from_pem(&key_pem).context("解析 CA 私钥失败")?;
        use tokio_rustls::rustls::pki_types::pem::PemObject;
        let cert_der = CertificateDer::pem_slice_iter(cert_pem.as_bytes())
            .next()
            .transpose()
            .context("解析 CA 证书失败")?
            .ok_or_else(|| anyhow!("ca.pem 中无证书"))?;
        let private_key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.serialize_der()));
        let issuer = Issuer::from_ca_cert_pem(&cert_pem, key).context("构造 Issuer 失败")?;
        Ok(CaMaterial {
            cert_pem,
            key_pem,
            cert_der,
            issuer,
            private_key,
        })
    }

    /// 从磁盘加载已有 CA；若全新安装尚未生成本地证书文件，仅生成本地密钥对落盘（绝不自动修改系统钥匙串信任）。
    pub fn load_or_init(&self) -> anyhow::Result<CaMaterial> {
        if !self.ca_pem_path().exists() && !self.ca_key_path().exists() {
            return self.init_at();
        }
        self.load_at()
    }

    pub fn ca_pem(&self) -> PathBuf {
        self.ca_pem_path()
    }
}

/// 按 server name 动态签发叶子证书的签发器（ServerConfig 整体缓存）。
pub struct DynamicCertAuthority {
    issuer: Issuer<'static, KeyPair>,
    private_key: PrivateKeyDer<'static>,
    provider: Arc<tokio_rustls::rustls::crypto::CryptoProvider>,
    alpn: Vec<Vec<u8>>,
    cache: Cache<String, Arc<ServerConfig>>,
}

impl DynamicCertAuthority {
    /// `alpn`：对客户端通告的协议列表（09 号 = `["http/1.1"]`；11 号加 `h2`）。
    /// 按值消费 `CaMaterial`（Issuer 不可克隆；指纹等请在调用前取用）。
    pub fn new(material: CaMaterial, alpn: &[&[u8]]) -> Self {
        DynamicCertAuthority {
            issuer: material.issuer,
            private_key: material.private_key,
            provider: Arc::new(aws_lc_rs::default_provider()),
            alpn: alpn.iter().map(|p| p.to_vec()).collect(),
            cache: Cache::builder().max_capacity(CACHE_MAX_ENTRIES).build(),
        }
    }

    /// 取（或签发并缓存）指定 server name 的 TLS 服务端配置。
    pub async fn server_config(&self, name: &str) -> anyhow::Result<Arc<ServerConfig>> {
        if let Some(cfg) = self.cache.get(name).await {
            return Ok(cfg);
        }
        let cfg = Arc::new(self.build_config(name, &self.alpn)?);
        self.cache.insert(name.to_string(), Arc::clone(&cfg)).await;
        Ok(cfg)
    }

    /// 81 号：按 (server name, ALPN) 取配置——延迟 ServerHello 后，向客户端
    /// 通告的协议必须与上游协商结果一致（H1↔H1 / H2↔H2，不跨协议强转）。
    /// ALPN 组合至多 3 种（h2 / http/1.1 / 空），缓存键带 ALPN 不会膨胀。
    pub async fn server_config_for(
        &self,
        name: &str,
        alpn: &[Vec<u8>],
    ) -> anyhow::Result<Arc<ServerConfig>> {
        let key = format!(
            "{name}\u{0}{}",
            alpn.iter()
                .map(|p| String::from_utf8_lossy(p).to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
        if let Some(cfg) = self.cache.get(&key).await {
            return Ok(cfg);
        }
        let cfg = Arc::new(self.build_config(name, alpn)?);
        self.cache.insert(key, Arc::clone(&cfg)).await;
        Ok(cfg)
    }

    /// 默认通告的 ALPN（`accept_tls` 一步到位路径用）。
    pub fn default_alpn(&self) -> Vec<Vec<u8>> {
        self.alpn.clone()
    }

    fn build_config(&self, name: &str, alpn: &[Vec<u8>]) -> anyhow::Result<ServerConfig> {
        let leaf = self.gen_leaf(name)?;
        let mut cfg = ServerConfig::builder_with_provider(self.provider.clone())
            .with_safe_default_protocol_versions()
            .context("TLS 版本配置失败")?
            .with_no_client_auth()
            .with_single_cert(vec![leaf], self.private_key.clone_key())
            .context("装配叶子证书失败")?;
        cfg.alpn_protocols = alpn.to_vec();
        Ok(cfg)
    }

    /// 签发叶子：CN/SAN 支持 DNS 与 IP（无 SNI 回落 IP 场景）。
    fn gen_leaf(&self, name: &str) -> anyhow::Result<CertificateDer<'static>> {
        let mut params = CertificateParams::default();
        let now = OffsetDateTime::now_utc();
        let serial: u64 = now.unix_timestamp_nanos().max(0) as u64;
        params.serial_number = Some(serial.into());
        params.not_before = now - Duration::seconds(NOT_BEFORE_OFFSET_SECS);
        params.not_after = now + Duration::seconds(LEAF_TTL_SECS);

        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, name);
        params.distinguished_name = dn;

        match name.parse::<IpAddr>() {
            Ok(ip) => params.subject_alt_names.push(SanType::IpAddress(ip)),
            Err(_) => params.subject_alt_names.push(SanType::DnsName(
                Ia5String::try_from(name.to_string()).context("server name 不是合法 DNS 名")?,
            )),
        }
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.use_authority_key_identifier_extension = true;

        // hudsucker 模式：subject 公钥 = CA 公钥（服务端用 CA 私钥完成握手）
        Ok(params.signed_by(self.issuer.key(), &self.issuer)?.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn authority() -> DynamicCertAuthority {
        let m = CaMaterial::generate().unwrap();
        DynamicCertAuthority::new(m, &[b"http/1.1"])
    }

    #[tokio::test]
    async fn leaf_for_dns_and_ip_names() {
        let a = authority();
        for name in ["api.anthropic.com", "127.0.0.1"] {
            a.server_config(name).await.expect("签发失败");
        }
    }

    #[tokio::test]
    async fn config_cache_hit() {
        let a = authority();
        let c1 = a.server_config("example.org").await.unwrap();
        let c2 = a.server_config("example.org").await.unwrap();
        assert!(Arc::ptr_eq(&c1, &c2), "同名应命中缓存");
    }

    #[test]
    fn fingerprint_is_stable_format() {
        let m = CaMaterial::generate().unwrap();
        let fp = m.fingerprint();
        assert_eq!(fp.split(':').count(), 32);
    }
}
