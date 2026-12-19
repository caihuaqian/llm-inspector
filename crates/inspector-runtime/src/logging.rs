//! agent 日志按大小轮转，避免长时间观测使日志无限增长。
pub struct RollingFile {
    path: std::path::PathBuf,
    max_bytes: u64,
    keep: usize,
    file: Option<std::fs::File>,
    written: u64,
}

impl RollingFile {
    pub fn new(path: std::path::PathBuf, max_bytes: u64, keep: usize) -> Self {
        let written = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok();
        RollingFile {
            path,
            max_bytes,
            keep,
            file,
            written,
        }
    }

    fn rotate(&mut self) {
        self.file = None;
        // .keep-1 → 删除；.i → .i+1；当前 → .1
        for i in (1..self.keep).rev() {
            let from = self.path.with_extension(format!("log.{i}"));
            let to = self.path.with_extension(format!("log.{}", i + 1));
            let _ = std::fs::rename(&from, &to);
        }
        let _ = std::fs::rename(&self.path, self.path.with_extension("log.1"));
        self.written = 0;
        self.file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .ok();
    }
}

impl std::io::Write for RollingFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.written >= self.max_bytes {
            self.rotate();
        }
        let f = self.file.as_mut().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::Other, "log file unavailable")
        })?;
        let n = f.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.file.as_mut().map_or(Ok(()), |f| f.flush())
    }
}
