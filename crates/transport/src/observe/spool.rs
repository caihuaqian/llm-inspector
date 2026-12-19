//! 46 号：请求/响应体的溢写存储（SpooledTempFile，评审#1/#2/#8）。
//!
//! - `SpooledTempFile(128KB)`：阈值内纯内存（普通请求零 syscall），超出自动
//!   溢写匿名临时文件——**显式目录**（LIS 数据目录，避开 sysext `$TMPDIR`）
//! - 影子头 8KB：协议裁决前先看请求体开头是不是 JSON 对象（零 IO，溢写后仍可用）
//! - 读回（finish 解析）：锁内 seek(0)+read_to_end——4MB+ 大 JSON 完整可解
//! - Drop 自动清理
//! - 45 号真凶B 根治：无截断死角
//!
//! 写路径同步 IO（chunk 到达即 write_all）：单次 write 多为 16KB 级，且观察者
//! 与转发不同线程（tee 在 hyper body poll，观察者在消费 task）——可接受；
//! finish 读回已在 spawn_blocking（46 号 §六-6.3）。

use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Mutex;

use tempfile::SpooledTempFile;

/// 溢写阈值（评审#1：128KB——普通请求零 syscall，大上下文自动落盘）
const SPOOL_THRESHOLD: usize = 128 * 1024;
/// 影子头大小（指纹检测窗口）
const HEAD: usize = 8 * 1024;

static SPOOL_DIR: std::sync::OnceLock<std::sync::RwLock<Option<std::path::PathBuf>>> =
    std::sync::OnceLock::new();

/// 宿主启动时调用：指定溢写目录 + 写探针（评审#2）。
pub fn set_spool_dir(dir: std::path::PathBuf) -> std::io::Result<()> {
    std::fs::create_dir_all(&dir)?;
    let probe = tempfile::NamedTempFile::new_in(&dir)?;
    drop(probe);
    *SPOOL_DIR
        .get_or_init(Default::default)
        .write()
        .unwrap_or_else(|e| e.into_inner()) = Some(dir);
    Ok(())
}

fn new_spool() -> SpooledTempFile {
    let directory = SPOOL_DIR
        .get_or_init(Default::default)
        .read()
        .unwrap_or_else(|e| e.into_inner());
    match directory.as_ref() {
        Some(dir) => tempfile::spooled_tempfile_in(SPOOL_THRESHOLD, dir),
        None => tempfile::spooled_tempfile(SPOOL_THRESHOLD),
    }
}

/// 溢写体。写入端 O(1) 内存；`head()` 指纹零 IO；`read_all()` 全量。
pub(crate) struct SpoolBody {
    spool: Mutex<SpooledTempFile>,
    head: Vec<u8>, // 前 8KB 影子（溢写后仍可用）
    total: usize,
}

impl Default for SpoolBody {
    fn default() -> Self {
        Self::new()
    }
}

impl SpoolBody {
    pub(crate) fn new() -> Self {
        Self {
            spool: Mutex::new(new_spool()),
            head: Vec::new(),
            total: 0,
        }
    }

    pub(crate) fn extend_from_slice(&mut self, bytes: &[u8]) {
        if let Ok(mut s) = self.spool.lock() {
            let _ = s.write_all(bytes);
        }
        if self.head.len() < HEAD {
            let room = HEAD - self.head.len();
            let n = room.min(bytes.len());
            self.head.extend_from_slice(&bytes[..n]);
        }
        self.total += bytes.len();
    }

    /// 全量长度。
    pub(crate) fn len(&self) -> usize {
        self.total
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.total == 0
    }

    /// 影子头（前 8KB）——指纹检测用，零 IO、溢写后可用。
    pub(crate) fn head(&self) -> &[u8] {
        &self.head
    }

    /// 是否已溢写磁盘（诊断/日志用）。
    #[allow(dead_code)]
    pub(crate) fn rolled(&self) -> bool {
        self.spool.lock().map(|s| s.is_rolled()).unwrap_or(false)
    }

    /// 读回全量（seek(0) + read_to_end）。finish/解析用。
    pub(crate) fn read_all(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.total);
        if let Ok(mut s) = self.spool.lock() {
            if s.seek(SeekFrom::Start(0)).is_ok() {
                let _ = s.read_to_end(&mut out);
                let _ = s.seek(SeekFrom::End(0)); // 写位置复位（后续 chunk 续写）
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_read_behavior() {
        let mut b = SpoolBody::new();
        b.extend_from_slice(b"0123456789");
        let r1 = b.read_all();
        b.extend_from_slice(b"AB");
        let r2 = b.read_all();
        assert_eq!(r1, b"0123456789".to_vec(), "首次读回");
        assert_eq!(
            r2,
            b"0123456789AB".to_vec(),
            "续写后读回 {:?} len={}",
            r2,
            r2.len()
        );
    }

    #[test]
    fn small_stays_in_memory_head_covers() {
        let mut b = SpoolBody::new();
        let expect: Vec<u8> = br#"{"model":"GLM-5.3"}"#.to_vec();
        for chunk in expect.chunks(7) {
            b.extend_from_slice(chunk);
        }
        assert_eq!(b.len(), expect.len());
        assert!(!b.rolled());
        let got = b.read_all();
        assert_eq!(got, expect, "分段写读回 head={:?}", b.head());
    }

    #[test]
    fn probe_rolled() {
        let mut b = SpoolBody::new();
        b.extend_from_slice(&vec![b'x'; 64 * 1024]); // 未溢写
        b.extend_from_slice(&vec![b'y'; 64 * 1024]); // 恰到 128KB（仍未/刚溢写边界）
        b.extend_from_slice(&vec![b'z'; 64 * 1024]); // 溢写
        let r = b.read_all();
        assert_eq!(r.len(), 192 * 1024, "跨阈值全量读回 len={}", r.len());
        assert_eq!(&r[..64 * 1024], &vec![b'x'; 64 * 1024][..]);
        assert_eq!(&r[64 * 1024..128 * 1024], &vec![b'y'; 64 * 1024][..]);
        assert_eq!(&r[128 * 1024..], &vec![b'z'; 64 * 1024][..]);
    }

    #[test]
    fn large_rolls_and_reads_back_full() {
        let mut b = SpoolBody::new();
        let chunk = vec![b'x'; 64 * 1024];
        for _ in 0..40 {
            b.extend_from_slice(&chunk); // 2.5MB > 128KB → 溢写
        }
        assert!(b.rolled());
        assert_eq!(b.len(), 40 * 64 * 1024);
        assert_eq!(b.head().len(), HEAD);
        assert_eq!(b.read_all().len(), 40 * 64 * 1024, "全量读回无截断");
        // 续写仍正确（seek 复位后 append）
        b.extend_from_slice(b"tail");
        assert_eq!(b.read_all().len(), 40 * 64 * 1024 + 4);
    }

    /// 45 号真凶B 回归：4MB+ JSON 头部完整（model 可提取）。
    /// 45 号真凶B 回归：4MB+ JSON 头部完整（model 可提取）。
    #[test]
    fn huge_json_head_intact() {
        let mut b = SpoolBody::new();
        let mut big: Vec<u8> = Vec::new();
        big.extend_from_slice(br#"{"model":"GLM-5.3","messages":[""#);
        big.extend_from_slice(&vec![b'a'; 5 * 1024 * 1024]);
        big.extend_from_slice(b"\"]}");
        b.extend_from_slice(&big);
        let all = b.read_all();
        assert_eq!(all.len(), big.len(), "全量读回");
        let v: serde_json::Value = serde_json::from_slice(&all).unwrap();
        assert_eq!(v["model"], "GLM-5.3");
    }
}
