//! The audit log: one JSON line per change to who may join or reach what
//! (devices joining and removed, invites, access rules, tags, routes, key
//! lifetimes), in `retail.audit.log` next to the server's data. At 1 MiB
//! the file becomes `retail.audit.log.1`, so at most about 2 MiB are kept.
//!
//! Writing it never fails the change it records: a full disk loses a line,
//! not a registration. It holds no secrets (invite ids, never codes).

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use retail_proto::api::AuditEntry;

/// Next to `retail.json` ([`crate::DATA_FILE`])
pub const AUDIT_FILE: &str = "retail.audit.log";
const MAX_BYTES: u64 = 1 << 20;
/// The most entries one read returns
pub const MAX_READ: usize = 10_000;

#[derive(Clone)]
pub struct AuditLog {
    path: PathBuf,
    max_bytes: u64,
}

impl AuditLog {
    pub fn new(path: PathBuf) -> Self {
        AuditLog {
            path,
            max_bytes: MAX_BYTES,
        }
    }

    pub fn record(&self, entry: &AuditEntry) {
        if let Err(e) = self.append(entry) {
            tracing::warn!("writing the audit log {}: {e:#}", self.path.display());
        }
    }

    fn append(&self, entry: &AuditEntry) -> std::io::Result<()> {
        if std::fs::metadata(&self.path).is_ok_and(|m| m.len() >= self.max_bytes) {
            std::fs::rename(&self.path, rotated(&self.path))?;
        }
        let mut line = serde_json::to_vec(entry)?;
        line.push(b'\n');
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        // One write per line, so lines never interleave
        opts.open(&self.path)?.write_all(&line)
    }
}

fn rotated(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".1");
    PathBuf::from(p)
}

/// The newest `limit` entries (at most [`MAX_READ`]), oldest first. Lines
/// that do not parse (a cut-off last line) are skipped.
pub fn read(path: &Path, limit: usize) -> std::io::Result<Vec<AuditEntry>> {
    let limit = limit.min(MAX_READ);
    let mut out = Vec::new();
    for p in [rotated(path), path.to_path_buf()] {
        let f = match std::fs::File::open(&p) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for line in std::io::BufReader::new(f).lines() {
            if let Ok(e) = serde_json::from_str::<AuditEntry>(&line?) {
                out.push(e);
            }
        }
    }
    let skip = out.len().saturating_sub(limit);
    Ok(out.split_off(skip))
}

/// An entry stamped now
pub fn entry(event: &str) -> AuditEntry {
    AuditEntry {
        t: crate::db::now_unix(),
        event: event.to_string(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "retail-audit-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn records_and_reads_back_newest_last() {
        let dir = temp_dir();
        let log = AuditLog::new(dir.join(AUDIT_FILE));
        for i in 0..5 {
            log.record(&AuditEntry {
                node: Some(i),
                ..entry("device_joined")
            });
        }
        let all = read(&dir.join(AUDIT_FILE), 100).unwrap();
        assert_eq!(all.len(), 5);
        assert_eq!(all[0].node, Some(0));
        let last2 = read(&dir.join(AUDIT_FILE), 2).unwrap();
        assert_eq!(
            last2.iter().map(|e| e.node).collect::<Vec<_>>(),
            [Some(3), Some(4)]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rotates_and_reads_across_both_files() {
        let dir = temp_dir();
        let path = dir.join(AUDIT_FILE);
        let log = AuditLog {
            path: path.clone(),
            max_bytes: 200,
        };
        for i in 0..20 {
            log.record(&AuditEntry {
                node: Some(i),
                ..entry("tags_changed")
            });
        }
        assert!(rotated(&path).exists());
        assert!(std::fs::metadata(&path).unwrap().len() < 400);
        let got = read(&path, 1000).unwrap();
        // the newest are all there, in order, and older ones rotated away
        assert_eq!(got.last().unwrap().node, Some(19));
        assert!(got.len() < 20);
        assert!(got.windows(2).all(|w| w[0].node < w[1].node));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_missing_log_is_empty_and_bad_lines_are_skipped() {
        let dir = temp_dir();
        let path = dir.join(AUDIT_FILE);
        assert!(read(&path, 10).unwrap().is_empty());
        std::fs::write(&path, "{\"t\":1,\"event\":\"a\"}\nnot json\n{\"t\":2,\"ev").unwrap();
        let got = read(&path, 10).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].event, "a");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
