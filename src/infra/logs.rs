//! Per-Instance log capture and the previous Instance's logs.
//!
//! Logs live under `<state_dir>/logs/<service>/`: `current.log` for the
//! Instance running now and `previous.log` for the one before it (PRD 0001
//! stories 73–75). Each file is capped, keeping the most recent bytes, so a
//! chatty Service cannot fill the Machine's disk.

use anyhow::{Context, Result};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Maximum bytes kept in one Instance log file (the newest bytes win).
pub const LOG_CAP_BYTES: usize = 1024 * 1024;

/// Where one Service's current or previous log is kept.
pub fn log_file(state_dir: &Path, service: &str, previous: bool) -> PathBuf {
    state_dir.join("logs").join(service).join(if previous {
        "previous.log"
    } else {
        "current.log"
    })
}

/// Start a new Instance's log: move the old current log to `previous.log` and
/// return the path the new Instance should write to. The caller creates the
/// file (via [`CappedLog::create`]) when the new Instance starts.
pub fn rotate_instance_log(state_dir: &Path, service: &str) -> Result<PathBuf> {
    let dir = state_dir.join("logs").join(service);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating log directory {}", dir.display()))?;
    let current = dir.join("current.log");
    let previous = dir.join("previous.log");
    if current.exists() {
        if previous.exists() {
            std::fs::remove_file(&previous)
                .with_context(|| format!("removing {}", previous.display()))?;
        }
        std::fs::rename(&current, &previous)
            .with_context(|| format!("rotating {} to {}", current.display(), previous.display()))?;
    }
    Ok(current)
}

/// Read one Service's current or previous log. A missing file reads as empty
/// (an Instance that has not written anything yet, or no previous Instance).
pub fn read_instance_log(state_dir: &Path, service: &str, previous: bool) -> Result<String> {
    let path = log_file(state_dir, service, previous);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Remove a Service's logs when the Service itself is removed.
pub fn remove_instance_logs(state_dir: &Path, service: &str) -> Result<()> {
    let dir = state_dir.join("logs").join(service);
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", dir.display())),
    }
}

/// An append-only log file capped at a fixed size: once full, older bytes are
/// dropped and only the newest bytes are kept.
pub struct CappedLog {
    file: File,
    len: usize,
    cap: usize,
}

impl CappedLog {
    pub fn create(path: &Path, cap: usize) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating log directory {}", parent.display()))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(path)
            .with_context(|| format!("creating log file {}", path.display()))?;
        Ok(CappedLog {
            file,
            len: 0,
            cap: cap.max(1),
        })
    }

    pub fn append(&mut self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if data.len() >= self.cap {
            self.file.set_len(0)?;
            self.file.seek(SeekFrom::Start(0))?;
            self.file.write_all(&data[data.len() - self.cap..])?;
            self.len = self.cap;
            return Ok(());
        }
        if self.len + data.len() <= self.cap {
            self.file.seek(SeekFrom::End(0))?;
            self.file.write_all(data)?;
            self.len += data.len();
            return Ok(());
        }

        // Keep the newest `cap` bytes of the old content followed by `data`.
        self.file.seek(SeekFrom::Start(0))?;
        let mut combined = Vec::with_capacity(self.len);
        self.file.read_to_end(&mut combined)?;
        combined.extend_from_slice(data);
        let start = combined.len() - self.cap;
        self.file.set_len(0)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&combined[start..])?;
        self.len = self.cap;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capped_log_keeps_only_the_newest_bytes() {
        let dir = std::env::temp_dir().join(format!("roddare-logs-test-{}", std::process::id()));
        let path = dir.join("current.log");
        let mut log = CappedLog::create(&path, 10).unwrap();
        log.append(b"123456").unwrap();
        log.append(b"7890").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "1234567890");
        log.append(b"ab").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "34567890ab");
        log.append(b"0123456789xyz").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "3456789xyz");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rotating_keeps_the_previous_instance_log() {
        let dir =
            std::env::temp_dir().join(format!("roddare-logs-rotate-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let current = rotate_instance_log(&dir, "web").unwrap();
        std::fs::write(&current, "first run\n").unwrap();
        let current = rotate_instance_log(&dir, "web").unwrap();
        std::fs::write(&current, "second run\n").unwrap();
        assert_eq!(read_instance_log(&dir, "web", true).unwrap(), "first run\n");
        assert_eq!(
            read_instance_log(&dir, "web", false).unwrap(),
            "second run\n"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Open (or create) a log file for appending, returning a handle the container
/// can inherit as its stdout/stderr. Append mode means concurrent trims never
/// leave a hole: new output always lands at the current end of the file.
pub fn open_log_append(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating log directory {}", parent.display()))?;
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(path)
        .with_context(|| format!("opening log file {}", path.display()))
}

/// Trim a log file in place to its newest `cap` bytes. Safe to call while the
/// container is writing: the container's file description is in append mode.
pub fn trim_log_to_cap(path: &Path, cap: usize) -> Result<()> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .append(true)
        .open(path)
        .with_context(|| format!("opening log file {}", path.display()))?;
    let len = file.metadata()?.len() as usize;
    if len <= cap {
        return Ok(());
    }
    file.seek(SeekFrom::Start((len - cap) as u64))?;
    let mut tail = Vec::with_capacity(cap);
    file.read_to_end(&mut tail)?;
    file.set_len(0)?;
    file.write_all(&tail)?;
    Ok(())
}
