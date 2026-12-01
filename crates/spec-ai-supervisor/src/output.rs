//! Bounded per-job output logs and cursor-based reads.
//!
//! The guardian drains each stream independently into a log file capped at
//! the job's output limit; bytes beyond the cap are read and counted but not
//! stored, so a chatty process never blocks on a full pipe and a slow reader
//! never blocks the process. Readers page through the logs with an opaque
//! cursor and are told when bytes were dropped.

use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Log file for stdout.
pub const STDOUT_LOG: &str = "stdout.log";
/// Log file for stderr.
pub const STDERR_LOG: &str = "stderr.log";

/// Live counters for one stream.
#[derive(Debug, Default)]
pub struct StreamCounters {
    /// Bytes produced (stored and dropped).
    pub bytes: AtomicU64,
    /// Whether bytes were dropped at the limit.
    pub truncated: AtomicBool,
    /// Whether the stream reached EOF.
    pub closed: AtomicBool,
}

impl StreamCounters {
    /// Bytes produced so far.
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::SeqCst)
    }

    /// Whether output was dropped.
    pub fn truncated(&self) -> bool {
        self.truncated.load(Ordering::SeqCst)
    }

    /// Whether the stream is closed.
    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

/// Creates a file readable and writable only by the owner.
pub fn create_private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Copies `reader` into `path`, storing at most `limit` bytes and draining
/// the rest. Returns when the stream ends.
pub fn drain_to_log<R: Read>(
    mut reader: R,
    path: &Path,
    limit: u64,
    counters: &StreamCounters,
) -> io::Result<()> {
    let mut file = create_private_file(path)?;
    let mut stored: u64 = 0;
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        counters.bytes.fetch_add(n as u64, Ordering::SeqCst);
        let room = limit.saturating_sub(stored) as usize;
        let keep = room.min(n);
        if keep > 0 && file.write_all(&buf[..keep]).is_ok() {
            stored += keep as u64;
        }
        if keep < n {
            counters.truncated.store(true, Ordering::SeqCst);
        }
    }
    let _ = file.flush();
    counters.closed.store(true, Ordering::SeqCst);
    Ok(())
}

/// Spawns a drain thread.
pub fn spawn_drain<R: Read + Send + 'static>(
    name: String,
    reader: R,
    path: PathBuf,
    limit: u64,
    counters: Arc<StreamCounters>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name(name)
        .spawn(move || {
            if drain_to_log(reader, &path, limit, &counters).is_err() {
                counters.closed.store(true, Ordering::SeqCst);
            }
        })
        .expect("spawn output drain thread")
}

/// Position in a job's output logs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutputCursor {
    /// Byte offset in the stdout log.
    pub stdout: u64,
    /// Byte offset in the stderr log.
    pub stderr: u64,
}

impl OutputCursor {
    /// Opaque string form.
    pub fn encode(&self) -> String {
        format!("oc1.{:x}.{:x}", self.stdout, self.stderr)
    }

    /// Parses the opaque form.
    pub fn decode(value: &str) -> Option<Self> {
        let mut parts = value.split('.');
        if parts.next()? != "oc1" {
            return None;
        }
        let stdout = u64::from_str_radix(parts.next()?, 16).ok()?;
        let stderr = u64::from_str_radix(parts.next()?, 16).ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self { stdout, stderr })
    }
}

/// One page of output.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputPage {
    /// Stdout text in this page.
    pub stdout: String,
    /// Stderr text in this page.
    pub stderr: String,
    /// Cursor for the next read.
    pub next_cursor: String,
    /// Whether more stored output follows this page.
    pub more: bool,
    /// Stdout bytes produced but not stored (dropped at the limit).
    pub stdout_dropped_bytes: u64,
    /// Stderr bytes produced but not stored.
    pub stderr_dropped_bytes: u64,
    /// The cursor pointed past stored output (for example a stale or
    /// foreign cursor); reading resumed at the end of what is stored.
    pub gap: bool,
}

fn read_stream(path: &Path, offset: u64, budget: usize) -> io::Result<(String, u64, u64, bool)> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((String::new(), 0, 0, false)),
        Err(e) => return Err(e),
    };
    let len = file.metadata()?.len();
    let gap = offset > len;
    let start = offset.min(len);
    file.seek(SeekFrom::Start(start))?;
    // A budget of at least one maximal UTF-8 sequence guarantees progress.
    let mut buf = vec![0u8; budget.max(4).min((len - start) as usize)];
    file.read_exact(&mut buf)?;
    let at_eof = start + buf.len() as u64 == len;
    // Never split a UTF-8 sequence across pages, except a sequence the
    // output limit itself cut off at the end of the log.
    let keep = match std::str::from_utf8(&buf) {
        Ok(_) => buf.len(),
        Err(e) if e.error_len().is_none() && !at_eof => e.valid_up_to(),
        Err(_) => buf.len(),
    };
    buf.truncate(keep);
    let consumed = buf.len() as u64;
    Ok((
        String::from_utf8_lossy(&buf).into_owned(),
        start + consumed,
        len,
        gap,
    ))
}

/// Reads up to `max_bytes` (split across both streams) starting at `cursor`.
/// `produced` is the total byte count per stream reported by the guardian.
pub fn read_output(
    log_dir: &Path,
    cursor: Option<&str>,
    max_bytes: usize,
    produced: (u64, u64),
) -> Result<OutputPage, String> {
    let cursor = match cursor {
        Some(c) => OutputCursor::decode(c).ok_or_else(|| "invalid output cursor".to_string())?,
        None => OutputCursor::default(),
    };
    let half = (max_bytes / 2).max(1);
    let (stdout, out_next, out_len, out_gap) =
        read_stream(&log_dir.join(STDOUT_LOG), cursor.stdout, half).map_err(|e| e.to_string())?;
    let out_room = max_bytes.saturating_sub(stdout.len()).max(1);
    let (stderr, err_next, err_len, err_gap) =
        read_stream(&log_dir.join(STDERR_LOG), cursor.stderr, out_room)
            .map_err(|e| e.to_string())?;
    let next = OutputCursor {
        stdout: out_next,
        stderr: err_next,
    };
    Ok(OutputPage {
        stdout,
        stderr,
        next_cursor: next.encode(),
        more: out_next < out_len || err_next < err_len,
        stdout_dropped_bytes: produced.0.saturating_sub(out_len),
        stderr_dropped_bytes: produced.1.saturating_sub(err_len),
        gap: out_gap || err_gap,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_drain_caps_storage_but_counts_everything() {
        let dir = tempfile::tempdir().unwrap();
        let counters = StreamCounters::default();
        let data = vec![b'x'; 100_000];
        drain_to_log(&data[..], &dir.path().join(STDOUT_LOG), 1000, &counters).unwrap();
        assert_eq!(counters.bytes(), 100_000);
        assert!(counters.truncated());
        assert_eq!(
            std::fs::metadata(dir.path().join(STDOUT_LOG))
                .unwrap()
                .len(),
            1000
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(STDOUT_LOG))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0);
        }
        let page = read_output(dir.path(), None, 10_000, (100_000, 0)).unwrap();
        assert_eq!(page.stdout.len(), 1000);
        assert_eq!(page.stdout_dropped_bytes, 99_000);
        assert!(!page.more);
    }

    #[test]
    fn test_cursor_pages_without_splitting_utf8() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(STDOUT_LOG), "héllo wörld").unwrap();
        let mut cursor: Option<String> = None;
        let mut text = String::new();
        for _ in 0..20 {
            let page = read_output(dir.path(), cursor.as_deref(), 4, (0, 0)).unwrap();
            assert!(!page.stdout.contains('\u{FFFD}'));
            text.push_str(&page.stdout);
            cursor = Some(page.next_cursor.clone());
            if !page.more {
                break;
            }
        }
        assert_eq!(text, "héllo wörld");
    }

    #[test]
    fn test_bad_and_stale_cursors() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(STDOUT_LOG), "abc").unwrap();
        assert!(read_output(dir.path(), Some("nope"), 10, (3, 0)).is_err());
        let stale = OutputCursor {
            stdout: 99,
            stderr: 0,
        }
        .encode();
        let page = read_output(dir.path(), Some(&stale), 10, (3, 0)).unwrap();
        assert!(page.gap);
        assert_eq!(page.stdout, "");
    }
}
