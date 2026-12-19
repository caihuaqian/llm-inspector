//! 125 号：方言 `.zip` 插件包解析、校验与 QuickJS 预检（零新增外部 crate）。
//!
//! 仅使用已有 `flate2`（含 `DeflateDecoder` 与 `Crc`）实现最小、安全的 ZIP 读取器：
//! - 支持 Stored (0) 与 Deflate (8)
//! - 防 Zip Slip（拒绝 `..`、绝对路径、符号链接）与 Zip Bomb（2 MB 上限）
//! - 兼容 macOS 访达右键压缩自带的唯一顶层目录与 `__MACOSX/` / `.DS_Store`
//! - 落盘前拉起临时 QuickJS 验证语法与 `createAccumulator` 导出

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use flate2::{Crc, read::DeflateDecoder};
use serde::{Deserialize, Serialize};

pub const MAX_ZIP_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_ENTRY_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_ENTRIES: usize = 32;

/// 方言插件包里的 `manifest.json`（schema_version = 1）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DialectManifest {
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    /// 默认路由片段（包含 `match`、`conversation_key`、`provider`、`source`）
    pub route: serde_json::Value,
}

/// 通过校验并预编译成功的方言插件包
#[derive(Debug, Clone)]
pub struct ParsedDialectPackage {
    pub manifest: DialectManifest,
    pub source: String,
}

/// 方言 id 合法性：`[a-z0-9][a-z0-9_-]{0,63}`（直接作为文件名 `<id>.js`，杜绝路径穿越）
pub fn is_valid_dialect_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let first_ok = bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit();
    first_ok
        && bytes
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

pub fn script_path(dialects_dir: &Path, id: &str) -> PathBuf {
    dialects_dir.join(format!("{id}.js"))
}

pub fn manifest_path(dialects_dir: &Path, id: &str) -> PathBuf {
    dialects_dir.join(format!("{id}.manifest.json"))
}

pub fn load_manifest(dialects_dir: &Path, id: &str) -> Option<DialectManifest> {
    let text = std::fs::read_to_string(manifest_path(dialects_dir, id)).ok()?;
    serde_json::from_str(&text).ok()
}

/// 解析、校验并 QuickJS 预检一个方言 `.zip` 插件包
pub fn parse_dialect_zip(zip_bytes: &[u8]) -> Result<ParsedDialectPackage> {
    if zip_bytes.is_empty() {
        bail!("上传的方言包为空");
    }
    if zip_bytes.len() > MAX_ZIP_BYTES {
        bail!(
            "方言包超过体积上限（最大 {} MB）",
            MAX_ZIP_BYTES / 1024 / 1024
        );
    }

    let entries = extract_zip_entries(zip_bytes)?;
    let manifest_bytes = entries
        .get("manifest.json")
        .ok_or_else(|| anyhow!("方言包缺少 manifest.json"))?;
    let manifest: DialectManifest =
        serde_json::from_slice(manifest_bytes).context("manifest.json 解析失败")?;
    validate_manifest(&manifest)?;

    let entry_name = normalize_entry_name(manifest.entry.as_deref().unwrap_or("index.js"))?;
    let js_bytes = entries
        .get(&entry_name)
        .ok_or_else(|| anyhow!("方言包缺少入口脚本 {entry_name}"))?;
    let source =
        String::from_utf8(js_bytes.clone()).map_err(|_| anyhow!("{entry_name} 不是有效的 UTF-8"))?;
    if source.trim().is_empty() {
        bail!("入口脚本 {entry_name} 为空");
    }

    // 预检：拉起临时 QuickJS 验证语法与 createAccumulator 导出，通过即销毁
    let engine = crate::v4::V4Engine::start(&source)
        .with_context(|| format!("入口脚本 {entry_name} 预编译校验失败"))?;
    drop(engine);

    Ok(ParsedDialectPackage { manifest, source })
}

fn validate_manifest(m: &DialectManifest) -> Result<()> {
    if m.schema_version != 1 {
        bail!("不支持的 schema_version={}（当前仅支持 1）", m.schema_version);
    }
    if !is_valid_dialect_id(&m.id) {
        bail!(
            "方言 id '{}' 非法（仅允许小写字母/数字开头，含小写字母、数字、-、_，长度 1~64）",
            m.id
        );
    }
    if m.name.trim().is_empty() {
        bail!("manifest.json 缺少 name");
    }
    if m.version.trim().is_empty() {
        bail!("manifest.json 缺少 version");
    }
    let route_obj = m
        .route
        .as_object()
        .ok_or_else(|| anyhow!("manifest.json 的 route 必须是 JSON 对象"))?;
    let match_obj = route_obj
        .get("match")
        .and_then(|v| v.as_object())
        .ok_or_else(|| anyhow!("manifest.json 的 route.match 必须是 JSON 对象"))?;
    if match_obj.is_empty() {
        bail!("manifest.json 的 route.match 不能为空（至少指定一个匹配条件）");
    }
    Ok(())
}

fn normalize_entry_name(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_start_matches("./");
    if trimmed.is_empty()
        || !trimmed.ends_with(".js")
        || trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        bail!("非法入口脚本路径：{raw}");
    }
    Ok(trimmed.to_string())
}

// ――― 最小纯 Rust ZIP 读取器（Stored=0 / Deflate=8 + CRC32 + 防 Zip Slip） ―――

fn u16_le(b: &[u8], off: usize) -> Result<u16> {
    let slice: [u8; 2] = b
        .get(off..off + 2)
        .ok_or_else(|| anyhow!("ZIP 结构截断"))?
        .try_into()?;
    Ok(u16::from_le_bytes(slice))
}

fn u32_le(b: &[u8], off: usize) -> Result<u32> {
    let slice: [u8; 4] = b
        .get(off..off + 4)
        .ok_or_else(|| anyhow!("ZIP 结构截断"))?
        .try_into()?;
    Ok(u32::from_le_bytes(slice))
}

/// 查找 End of Central Directory (PK\x05\x06)
fn find_eocd(data: &[u8]) -> Result<usize> {
    if data.len() < 22 {
        bail!("不是有效的 ZIP 文件");
    }
    let min_pos = data.len().saturating_sub(22 + 65535);
    for pos in (min_pos..=data.len() - 22).rev() {
        if &data[pos..pos + 4] == b"PK\x05\x06" {
            let comment_len = u16_le(data, pos + 20)? as usize;
            if pos + 22 + comment_len == data.len() {
                return Ok(pos);
            }
        }
    }
    bail!("不是有效的 ZIP 文件（未找到目录尾记录）");
}

fn sanitize_zip_path(raw: &str) -> Result<Option<String>> {
    if raw.contains('\0') || raw.starts_with('/') || raw.contains('\\') {
        bail!("ZIP 含非法路径：{raw}");
    }
    if raw.ends_with('/') {
        return Ok(None); // 目录项跳过
    }
    let parts: Vec<&str> = raw.split('/').collect();
    if parts.iter().any(|p| p.is_empty() || *p == "." || *p == "..") {
        bail!("ZIP 含越权路径：{raw}");
    }
    // 跳过 macOS 访达压缩附带元数据
    if parts[0] == "__MACOSX" || parts.last() == Some(&".DS_Store") {
        return Ok(None);
    }
    Ok(Some(raw.to_string()))
}

fn extract_zip_entries(data: &[u8]) -> Result<HashMap<String, Vec<u8>>> {
    let eocd = find_eocd(data)?;
    let total_entries = u16_le(data, eocd + 10)? as usize;
    let cd_size = u32_le(data, eocd + 12)? as usize;
    let cd_off = u32_le(data, eocd + 16)? as usize;

    if total_entries > MAX_ENTRIES {
        bail!("ZIP 文件条目过多（最多 {MAX_ENTRIES} 个）");
    }
    if cd_off.checked_add(cd_size).is_none_or(|end| end > eocd) {
        bail!("ZIP 中央目录越界");
    }

    let mut raw_entries: Vec<(String, Vec<u8>)> = Vec::new();
    let mut pos = cd_off;
    for _ in 0..total_entries {
        if pos + 46 > cd_off + cd_size || &data[pos..pos + 4] != b"PK\x01\x02" {
            bail!("ZIP 中央目录记录损坏");
        }
        let method = u16_le(data, pos + 10)?;
        let expected_crc = u32_le(data, pos + 16)?;
        let comp_size = u32_le(data, pos + 20)? as usize;
        let uncomp_size = u32_le(data, pos + 24)? as usize;
        let name_len = u16_le(data, pos + 28)? as usize;
        let extra_len = u16_le(data, pos + 30)? as usize;
        let comment_len = u16_le(data, pos + 32)? as usize;
        let ext_attr = u32_le(data, pos + 38)?;
        let local_off = u32_le(data, pos + 42)? as usize;

        let name_end = pos + 46 + name_len;
        let name_bytes = data
            .get(pos + 46..name_end)
            .ok_or_else(|| anyhow!("ZIP 文件名越界"))?;
        let raw_name =
            std::str::from_utf8(name_bytes).map_err(|_| anyhow!("ZIP 文件名不是 UTF-8"))?;
        pos = name_end + extra_len + comment_len;

        // 拒绝 Unix 符号链接（mode 0o120000）
        let unix_mode = (ext_attr >> 16) & 0o170000;
        if unix_mode == 0o120000 {
            bail!("ZIP 不允许包含符号链接：{raw_name}");
        }

        let Some(clean_name) = sanitize_zip_path(raw_name)? else {
            continue;
        };
        if uncomp_size > MAX_ENTRY_BYTES || comp_size > MAX_ZIP_BYTES {
            bail!("ZIP 条目 {clean_name} 超过大小上限");
        }

        // 定位本地文件头 (PK\x03\x04)
        if local_off + 30 > data.len() || &data[local_off..local_off + 4] != b"PK\x03\x04" {
            bail!("ZIP 本地文件头损坏：{clean_name}");
        }
        let l_name_len = u16_le(data, local_off + 26)? as usize;
        let l_extra_len = u16_le(data, local_off + 28)? as usize;
        let data_start = local_off + 30 + l_name_len + l_extra_len;
        let data_end = data_start
            .checked_add(comp_size)
            .ok_or_else(|| anyhow!("ZIP 数据区溢出"))?;
        let comp = data
            .get(data_start..data_end)
            .ok_or_else(|| anyhow!("ZIP 数据区越界：{clean_name}"))?;

        let content = match method {
            0 => comp.to_vec(),
            8 => {
                let mut dec = DeflateDecoder::new(comp).take((MAX_ENTRY_BYTES + 1) as u64);
                let mut out = Vec::with_capacity(uncomp_size.min(MAX_ENTRY_BYTES));
                dec.read_to_end(&mut out)
                    .with_context(|| format!("解压 {clean_name} 失败"))?;
                if out.len() > MAX_ENTRY_BYTES {
                    bail!("解压后 {clean_name} 超过大小上限");
                }
                out
            }
            other => bail!("ZIP 条目 {clean_name} 使用了不支持的压缩方式 {other}"),
        };

        if content.len() != uncomp_size {
            bail!("ZIP 条目 {clean_name} 解压长度与声明不符");
        }
        let mut crc = Crc::new();
        crc.update(&content);
        if crc.sum() != expected_crc {
            bail!("ZIP 条目 {clean_name} CRC32 校验失败");
        }
        raw_entries.push((clean_name, content));
    }

    // 兼容单层外包目录：全部有效文件共享同一首个目录段且存在 <dir>/manifest.json 时剥离
    let shared_prefix = {
        let first_dir = raw_entries
            .first()
            .and_then(|(k, _)| k.split_once('/').map(|(d, _)| d.to_string()));
        match first_dir {
            Some(dir)
                if raw_entries
                    .iter()
                    .all(|(k, _)| k.starts_with(&format!("{dir}/")))
                    && raw_entries.iter().any(|(k, _)| k == &format!("{dir}/manifest.json")) =>
            {
                Some(format!("{dir}/"))
            }
            _ => None,
        }
    };

    let mut map = HashMap::new();
    for (k, v) in raw_entries {
        let key = match &shared_prefix {
            Some(p) => k.strip_prefix(p).unwrap_or(&k).to_string(),
            None => k,
        };
        if map.insert(key.clone(), v).is_some() {
            bail!("ZIP 含重复文件：{key}");
        }
    }
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::DeflateEncoder};
    use std::io::Write;

    /// 测试用最小 ZIP 构造器（支持 Stored / Deflate / 自定义错误 CRC）
    fn build_zip(files: &[(&str, &[u8], u16, Option<u32>)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, content, method, override_crc) in files {
            let local_off = out.len() as u32;
            let mut crc = Crc::new();
            crc.update(content);
            let crc_val = override_crc.unwrap_or_else(|| crc.sum());
            let comp = if method == 8 {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                enc.write_all(content).unwrap();
                enc.finish().unwrap()
            } else {
                content.to_vec()
            };
            // Local file header
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&crc_val.to_le_bytes());
            out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            out.extend_from_slice(&(content.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&comp);

            // Central directory header
            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&crc_val.to_le_bytes());
            cd.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(content.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&local_off.to_le_bytes());
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_off = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        // EOCD
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    const VALID_MANIFEST: &[u8] = br#"{
        "schema_version": 1,
        "id": "demo-web",
        "name": "Demo Web",
        "version": "1.0.0",
        "author": "tester",
        "description": "demo",
        "route": {
            "match": { "hosts": ["demo.example.com"], "methods": ["POST"], "path": "/chat" },
            "conversation_key": "flow",
            "provider": "demo",
            "source": "demo.example.com"
        }
    }"#;
    const VALID_JS: &[u8] = b"export function createAccumulator(h) { return { onRequest() {} }; }";

    #[test]
    fn accepts_deflated_and_nested_finder_zip() {
        let zip = build_zip(&[
            ("demo-web/manifest.json", VALID_MANIFEST, 8, None),
            ("demo-web/index.js", VALID_JS, 8, None),
            ("__MACOSX/._manifest.json", b"junk", 0, None),
            ("demo-web/.DS_Store", b"junk", 0, None),
        ]);
        let pkg = parse_dialect_zip(&zip).unwrap();
        assert_eq!(pkg.manifest.id, "demo-web");
        assert_eq!(pkg.manifest.version, "1.0.0");
        assert!(pkg.source.contains("createAccumulator"));
    }

    #[test]
    fn rejects_zip_slip_path() {
        let zip = build_zip(&[
            ("../evil.js", VALID_JS, 0, None),
            ("manifest.json", VALID_MANIFEST, 0, None),
        ]);
        let err = parse_dialect_zip(&zip).unwrap_err().to_string();
        assert!(err.contains("越权") || err.contains("非法"), "{err}");
    }

    #[test]
    fn rejects_corrupt_crc() {
        let zip = build_zip(&[
            ("manifest.json", VALID_MANIFEST, 8, Some(0xdeadbeef)),
            ("index.js", VALID_JS, 8, None),
        ]);
        let err = parse_dialect_zip(&zip).unwrap_err().to_string();
        assert!(err.contains("CRC32"), "{err}");
    }

    #[test]
    fn rejects_js_syntax_error_or_missing_export() {
        let bad_syntax = build_zip(&[
            ("manifest.json", VALID_MANIFEST, 0, None),
            ("index.js", b"export function {{{", 0, None),
        ]);
        assert!(parse_dialect_zip(&bad_syntax).is_err());

        let missing_export = build_zip(&[
            ("manifest.json", VALID_MANIFEST, 0, None),
            ("index.js", b"export const x = 1;", 0, None),
        ]);
        assert!(parse_dialect_zip(&missing_export).is_err());
    }
}
