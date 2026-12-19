//! 链值计算（LIS-Call/1 §3.1）：沿 contentId 序列的累积哈希，`th_` 跳过。
//!
//! 100 号补充带种子的增量形态：靠引用挂载的行（请求只带"上一轮响应 id"和
//! 本轮新输入）从父行的链值续算。`H(seed ‖ id)` 的递推与"把父链全部条目和
//! 本轮条目拼成一个全量序列再从头计算"逐比特相同——所以一条先增量、后因
//! 断线重连改发全量历史的会话，两边的链值能对上。

use sha2::{Digest, Sha256};

use crate::canonical::{TYPE_ARRAY, hash_participates};

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 链值：沿 contentId 序列累积哈希（`th_` 跳过），无种子。
/// 返回 (chain_id, 各步链值)；空序列的 chain_id 定义为空哈希。
pub fn chain_values(content_ids: &[String]) -> (String, Vec<String>) {
    chain_values_with_seed(None, content_ids)
}

/// 带种子的链值。`seed = Some(父行链值摘要)` 时第一步即 `H(seed ‖ id_1)`。
/// 序列为空（或只有 `th_`）时返回空步序列，chain_id 为空哈希——**不回落到
/// 种子本身**（否则与父行撞 `chain_id UNIQUE`）；调用方按需兜底。
pub fn chain_values_with_seed(
    seed: Option<[u8; 32]>,
    content_ids: &[String],
) -> (String, Vec<String>) {
    let mut c = seed;
    let mut steps = Vec::new();
    for id in content_ids {
        let prefix = &id[..3.min(id.len())]; // "sy_" 等 3 字符
        if !hash_participates(prefix) {
            continue;
        }
        let mut hasher = Sha256::new();
        if let Some(prev) = &c {
            hasher.update(prev);
        }
        hasher.update(id.as_bytes());
        c = Some(hasher.finalize().into());
        steps.push(format!("{TYPE_ARRAY}{}", hex(&c.unwrap())));
    }
    let chain_id = steps
        .last()
        .cloned()
        .unwrap_or_else(|| format!("{TYPE_ARRAY}{}", hex(&Sha256::digest(b""))));
    (chain_id, steps)
}

/// `"ar_<64 hex>"` → 32 字节摘要。其他形态（历史兜底链值 `ar:fallback:…`、
/// 方言旧键 `web:…`）返回 `None`，调用方退回无种子计算。
///
/// 118 号：同一段历史再来一次的那一行，链值写成 `<64 hex>_retry:<runtime_key>`，
/// 摘要还是前面 64 位——它照样能当父行，子行从它续算出来的仍是内容哈希。
pub fn decode_chain_digest(chain_id: &str) -> Option<[u8; 32]> {
    let h = chain_id.strip_prefix(TYPE_ARRAY)?.as_bytes();
    let retry = h.len() > 64 && h[64..].starts_with(b"_retry:");
    if h.len() != 64 && !retry {
        return None;
    }
    let nib = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            _ => None,
        }
    };
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = (nib(h[i * 2])? << 4) | nib(h[i * 2 + 1])?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("ur_{i:064}")).collect()
    }

    /// 种子续算 == 全量序列从头算（100 号的核心等式）。
    #[test]
    fn seeded_equals_unseeded_over_concat() {
        let head = ids(3);
        let tail = ids(2);
        let (prefix_chain, _) = chain_values(&head);
        let (full_chain, full_steps) = chain_values(&[head.clone(), tail.clone()].concat());
        let seed = decode_chain_digest(&prefix_chain).expect("ar_ 链值可解出摘要");
        let (seeded_chain, seeded_steps) = chain_values_with_seed(Some(seed), &tail);
        assert_eq!(seeded_chain, full_chain);
        // 各步也与全量序列的对应步一致——前缀索引写入的就是这些值
        let full_tail: Vec<String> = full_steps[3..].to_vec();
        assert_eq!(seeded_steps, full_tail);
    }

    #[test]
    fn no_seed_matches_legacy() {
        let v = ids(4);
        assert_eq!(chain_values_with_seed(None, &v), chain_values(&v));
    }

    #[test]
    fn empty_seeded_does_not_return_seed() {
        let seed = [7u8; 32];
        let (chain, steps) = chain_values_with_seed(Some(seed), &[]);
        assert!(steps.is_empty());
        assert_ne!(
            chain,
            format!("{TYPE_ARRAY}{}", hex(&seed)),
            "空序列不得回落到种子本身（会与父行撞键）"
        );
        // th_ 不参与链哈希——同样视为空
        let (_c2, steps2) = chain_values_with_seed(Some(seed), &["th_abc".into()]);
        assert!(steps2.is_empty());
    }

    #[test]
    fn decode_roundtrip_and_rejects() {
        let (chain, _) = chain_values(&ids(1));
        assert!(decode_chain_digest(&chain).is_some());
        assert!(decode_chain_digest("ar:fallback:rt:1").is_none());
        assert!(decode_chain_digest("web:gemini-web").is_none());
        assert!(decode_chain_digest("ar_zzzz").is_none());
        // 非十六进制字符不 panic
        assert!(decode_chain_digest(&format!("ar_{}", "g".repeat(64))).is_none());
        // 118 号：重试后缀不改变摘要
        let (chain, _) = chain_values(&ids(3));
        assert_eq!(
            decode_chain_digest(&format!("{chain}_retry:rt:1")),
            decode_chain_digest(&chain)
        );
        assert!(decode_chain_digest(&format!("{chain}_retry")).is_none(), "后缀要完整");
        assert!(decode_chain_digest(&format!("{chain}x")).is_none());
    }
}
