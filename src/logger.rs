use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tracing_appender::non_blocking::{NonBlockingBuilder, WorkerGuard};
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt};

use crate::config::{LogLevel, global_log_level};
use crate::sandbox::guest::is_sandbox_guest;

// Bound the eagerly allocated queue while retaining room for log bursts.
// A full queue drops new logs rather than blocking the caller.
const LOG_BUFFERED_LINES_LIMIT: usize = 4096;

const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

fn log_filter() -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new(match global_log_level().unwrap_or(LogLevel::Info) {
            LogLevel::Off => "off",
            LogLevel::Error => "error",
            LogLevel::Warn => "warn",
            LogLevel::Info => "info",
            LogLevel::Debug => "debug",
            LogLevel::Trace => "trace",
        })
    })
}

pub fn init() -> Result<Option<WorkerGuard>> {
    // Skip file logging in sandbox guests - they're thin RPC clients and the
    // host supervisor handles all real logging. Also avoids needing to create
    // ~/.local/state/ in containers.
    if is_sandbox_guest() {
        return Ok(None);
    }

    let env_filter = log_filter();
    if env_filter.max_level_hint() == Some(tracing::level_filters::LevelFilter::OFF) {
        return Ok(None);
    }
    let Ok(log) = LogFile::host() else {
        return Ok(None);
    };
    // Even quiet invocations retire an oversized log. Never wait for another writer here.
    if fs::symlink_metadata(&log.0).is_ok_and(|m| m.len() >= MAX_LOG_BYTES) {
        let _ = log.append(&[], false);
    }
    let (non_blocking, guard) = NonBlockingBuilder::default()
        .buffered_lines_limit(LOG_BUFFERED_LINES_LIMIT)
        .lossy(true)
        .finish(log);

    tracing_subscriber::registry()
        .with(env_filter)
        .with(
            fmt::layer()
                .with_writer(non_blocking)
                .with_ansi(false)
                .with_target(false),
        )
        .try_init()
        .context("Failed to initialize tracing subscriber")?;

    Ok(Some(guard))
}

struct LogFile(PathBuf);

impl LogFile {
    fn host() -> io::Result<Self> {
        let dir = crate::xdg::state_dir().map_err(io::Error::other)?;
        fs::create_dir_all(&dir)?;
        Ok(Self(dir.join("workmux.log")))
    }

    fn open(path: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(io::Error::other("expected an unshared regular log file"));
        }
        Ok(file)
    }

    // The lock must survive replacement of the active log. Startup never waits,
    // and writers can still append if a stalled process holds the lock.
    fn rotation_lock(&self, retries: usize) -> Option<File> {
        let lock = Self::open(&self.0.with_file_name("workmux.log.lock")).ok()?;
        for attempt in 0..=retries {
            match lock.try_lock() {
                Ok(()) => return Some(lock),
                Err(fs::TryLockError::WouldBlock) if attempt < retries => {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(_) => return None,
            }
        }
        None
    }

    fn append(&self, bytes: &[u8], durable: bool) -> io::Result<()> {
        let lock = self.rotation_lock(if bytes.is_empty() { 0 } else { 10 });
        if lock.is_none() && bytes.is_empty() {
            return Ok(());
        }
        // Reopen for every record to follow rotations performed by other writers.
        let mut file = Self::open(&self.0)?;
        if lock.is_some() {
            let size = file.metadata()?.len();
            if size > 0
                && (size >= MAX_LOG_BYTES
                    || size.saturating_add(bytes.len() as u64) > MAX_LOG_BYTES)
                && fs::rename(&self.0, self.0.with_file_name("workmux.log.1")).is_ok()
            {
                // If creating the new log fails, the old handle can still
                // preserve the record in the backup.
                file = Self::open(&self.0).unwrap_or(file);
            }
        }
        file.write_all(bytes)?;
        if durable {
            file.sync_data()?;
        }
        Ok(())
    }
}

impl Write for LogFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.append(buf, false)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn record_deferred_cleanup_failure(
    handle: &str,
    worktree_path: &Path,
    error: &anyhow::Error,
) -> Result<()> {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let cause = format!("{error:#}").replace(['\r', '\n'], " ");
    let mut record = Vec::new();
    write_deferred_cleanup_record(&mut record, timestamp, handle, worktree_path, &cause)?;
    LogFile::host()?.append(&record, true)?;
    Ok(())
}

fn write_deferred_cleanup_record(
    writer: &mut impl Write,
    timestamp: u64,
    handle: &str,
    worktree_path: &Path,
    cause: &str,
) -> std::io::Result<()> {
    // Format before appending so concurrent log writers cannot split the fields
    // across separate writes performed by write_fmt.
    let record = format!(
        "{timestamp} ERROR deferred cleanup worker failed handle={handle:?} worktree={worktree_path:?} cause={cause}\n"
    );
    writer.write_all(record.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writers_follow_each_other_across_rotations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workmux.log");
        let previous = dir.path().join("workmux.log.1");
        let mut writer = LogFile(path.clone());
        writer.write_all(b"first").unwrap();
        for marker in [b"second", b"third!"] {
            LogFile::open(&path)
                .unwrap()
                .set_len(MAX_LOG_BYTES - 1)
                .unwrap();
            LogFile(path.clone()).append(marker, true).unwrap();
            writer.write_all(b" continued").unwrap();
            assert_eq!(
                fs::read(&path).unwrap(),
                [marker.as_slice(), b" continued"].concat()
            );
            assert_eq!(previous.metadata().unwrap().len(), MAX_LOG_BYTES - 1);
        }
        assert!(!dir.path().join("workmux.log.2").exists());
    }

    #[test]
    fn failed_rotation_preserves_append_and_rejects_symlink_targets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workmux.log");
        fs::create_dir(dir.path().join("workmux.log.1")).unwrap();
        File::create(&path).unwrap().set_len(MAX_LOG_BYTES).unwrap();
        let log = LogFile(path.clone());
        log.append(b"error", true).unwrap();
        assert_eq!(path.metadata().unwrap().len(), MAX_LOG_BYTES + 5);
        fs::remove_file(&path).unwrap();
        let target = dir.path().join("target");
        fs::write(&target, b"private").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(log.append(b"error", true).is_err());
        assert_eq!(fs::read(target).unwrap(), b"private");
    }

    #[derive(Default)]
    struct RecordingWriter {
        writes: Vec<Vec<u8>>,
    }

    impl Write for RecordingWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.writes.push(bytes.to_vec());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn deferred_cleanup_record_is_appended_in_one_write() {
        let mut writer = RecordingWriter::default();
        write_deferred_cleanup_record(
            &mut writer,
            123,
            "deferred-a",
            Path::new("/tmp/deferred-a"),
            "Worktree identity changed before quarantine",
        )
        .unwrap();
        assert_eq!(writer.writes.len(), 1);
        assert_eq!(
            String::from_utf8(writer.writes.pop().unwrap()).unwrap(),
            "123 ERROR deferred cleanup worker failed handle=\"deferred-a\" worktree=\"/tmp/deferred-a\" cause=Worktree identity changed before quarantine\n"
        );
    }
}
