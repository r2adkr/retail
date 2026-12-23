//! Streams a client package (see `retail_proto::package`) without holding the
//! program files in memory.

use std::path::{Path, PathBuf};

use axum::body::{Body, Bytes};
use retail_proto::package::{self, Manifest, PackedFile, trailer};
use tokio::io::AsyncReadExt;

const CHUNK: usize = 64 * 1024;

/// Prebuilt client files for one OS and architecture
#[derive(Debug, Clone)]
pub struct ClientSource {
    /// `windows-x86_64` and the like
    pub id: String,
    pub label: String,
    pub os: String,
    /// The tray app, which the package starts as and which installs the rest
    pub tray: PathBuf,
    /// Installed next to it: daemon, CLI, and on Windows `wintun.dll`
    pub files: Vec<(String, PathBuf)>,
    /// Required files that are not there
    pub missing: Vec<String>,
    /// Where the compressed programs are kept for the next package
    pub packed: PathBuf,
    /// The missing files can be fetched from the official release
    pub fetchable: bool,
}

/// The compressed copy of the program `name` at `path`, from `dir` or made
/// now, and the program's own length. A changed program is compressed again.
fn packed(dir: &Path, name: &str, path: &Path) -> std::io::Result<(PathBuf, u64)> {
    let stamp = || {
        let m = std::fs::metadata(path)?;
        let t = m.modified()?.duration_since(std::time::UNIX_EPOCH);
        std::io::Result::Ok((m.len(), t.unwrap_or_default().as_nanos()))
    };
    let (size, time) = stamp()?;
    let kept = dir.join(format!("{name}.{size}-{time}.z"));
    if kept.is_file() {
        return Ok((kept, size));
    }
    std::fs::create_dir_all(dir)?;
    // Those of the program before it
    let old = format!("{name}.");
    for e in std::fs::read_dir(dir)?.flatten() {
        let n = e.file_name().to_string_lossy().into_owned();
        // `retail.exe.…` is not one of `retail`: a stamp has no letters
        if n.strip_prefix(&old)
            .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
        {
            let _ = std::fs::remove_file(e.path());
        }
    }
    let tmp = dir.join(format!("{name}.part"));
    let done = package::compress(path, &tmp).and_then(|n| {
        if n != size || stamp()? != (size, time) {
            return Err(std::io::Error::other(format!("{name} changed meanwhile")));
        }
        std::fs::rename(&tmp, &kept)
    });
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done.map(|()| (kept, size))
}

/// The files as they go into the package: compressed, unless the tray app is
/// of a version that cannot unpack them or there is no room for the copies
async fn payloads(source: &ClientSource) -> Vec<(String, PathBuf, Option<u64>)> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = LOCK.lock().await;
    let s = source.clone();
    let made = tokio::task::spawn_blocking(move || {
        if !package::reads_packed(&s.tray)? {
            return Ok(None);
        }
        s.files
            .iter()
            .map(|(name, path)| {
                packed(&s.packed, name, path).map(|(p, size)| (name.clone(), p, Some(size)))
            })
            .collect::<std::io::Result<Vec<_>>>()
            .map(Some)
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e)));
    match made {
        Ok(Some(files)) => return files,
        Ok(None) => {}
        Err(e) => tracing::warn!("the installer is not compressed: {e}"),
    }
    let plain = |(n, p): &(String, PathBuf)| (n.clone(), p.clone(), None);
    source.files.iter().map(plain).collect()
}

/// The package's length and a stream of its bytes
pub async fn build(
    source: &ClientSource,
    invite: &str,
    network: &str,
) -> std::io::Result<(u64, Body)> {
    let base_len = tokio::fs::metadata(&source.tray).await?.len();
    let mut offset = base_len;
    let mut files = Vec::new();
    let payloads = payloads(source).await;
    for (name, path, size) in &payloads {
        let len = tokio::fs::metadata(path).await?.len();
        files.push(PackedFile {
            name: name.clone(),
            offset,
            len,
            size: *size,
        });
        offset += len;
    }
    let manifest = Manifest {
        invite: invite.to_string(),
        network: network.to_string(),
        files,
        base_len,
    };
    let tail = trailer(&manifest);
    let total = offset + tail.len() as u64;
    let paths: Vec<PathBuf> = std::iter::once(source.tray.clone())
        .chain(payloads.into_iter().map(|(_, p, _)| p))
        .collect();
    let stream = futures_util::stream::unfold(
        (paths.into_iter(), None::<tokio::fs::File>, Some(tail)),
        |(mut paths, mut file, mut tail)| async move {
            loop {
                if let Some(f) = file.as_mut() {
                    let mut buf = vec![0u8; CHUNK];
                    match f.read(&mut buf).await {
                        Ok(0) => drop(file.take()),
                        Ok(n) => {
                            buf.truncate(n);
                            return Some((
                                Ok::<Bytes, std::io::Error>(Bytes::from(buf)),
                                (paths, file, tail),
                            ));
                        }
                        Err(e) => return Some((Err(e), (paths, None, None))),
                    }
                }
                match paths.next() {
                    Some(p) => match tokio::fs::File::open(&p).await {
                        Ok(f) => file = Some(f),
                        Err(e) => return Some((Err(e), (paths, None, None))),
                    },
                    None => {
                        return tail
                            .take()
                            .map(|t| (Ok(Bytes::from(t)), (paths, None, None)));
                    }
                }
            }
        },
    );
    Ok((total, Body::from_stream(stream)))
}

/// `retail-family-windows.exe` and the like
pub fn file_name(source: &ClientSource, network: &str) -> String {
    let label: String = network
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string();
    let name = if label.is_empty() {
        format!("retail-{}", source.os)
    } else {
        format!("retail-{label}-{}", source.os)
    };
    if source.os == "windows" {
        format!("{name}.exe")
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a downloaded package installs, and its size
    async fn unpacked(s: &ClientSource, to: &Path) -> (Manifest, u64) {
        let (len, body) = build(s, "retail1.x", "home").await.unwrap();
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(len, bytes.len() as u64, "the length told to the browser");
        let mut r = std::io::Cursor::new(bytes);
        let m = package::read_manifest(&mut r).unwrap();
        assert_eq!(m.invite, "retail1.x");
        package::extract(&mut r, &m, to, |_| true).unwrap();
        (m, len)
    }

    #[tokio::test]
    async fn programs_are_compressed_once() {
        let dir = std::env::temp_dir().join(format!("retail-web-package-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        let files = ["retaild", "retail"].map(|n| (n.to_string(), dir.join(n)));
        let source = ClientSource {
            id: "linux-x86_64".into(),
            label: "Linux".into(),
            os: "linux".into(),
            tray: dir.join("retail-tray"),
            files: files.to_vec(),
            missing: Vec::new(),
            packed: dir.join("packed"),
            fetchable: false,
        };
        std::fs::write(&source.tray, "a tray app of before").unwrap();
        std::fs::write(dir.join("retaild"), vec![7u8; 500_000]).unwrap();
        std::fs::write(dir.join("retail"), vec![8u8; 300_000]).unwrap();
        let same = || {
            for n in ["retail-tray", "retaild", "retail"] {
                let (a, b) = (std::fs::read(dir.join(n)), std::fs::read(out.join(n)));
                assert!(a.unwrap() == b.unwrap(), "{n}");
            }
        };
        let kept = || {
            let mut all: Vec<_> = std::fs::read_dir(&source.packed)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            all.sort();
            all
        };

        // One that cannot unpack them gets the programs as they are
        let (m, len) = unpacked(&source, &out).await;
        assert!(m.files.iter().all(|f| f.size.is_none()) && len > 800_000);
        same();

        let tray = [b"a tray app ", &package::MAGIC_PACKED[..]].concat();
        std::fs::write(&source.tray, tray).unwrap();
        let (m, len) = unpacked(&source, &out).await;
        assert!(m.files.iter().all(|f| f.size.is_some()) && len < 10_000);
        same();
        let first = kept();
        assert_eq!(first.len(), 2, "{first:?}");
        unpacked(&source, &out).await;
        assert_eq!(kept(), first);

        // An updated program takes the place of the one before it
        std::fs::write(dir.join("retail"), vec![9u8; 300_001]).unwrap();
        unpacked(&source, &out).await;
        same();
        let second = kept();
        assert_eq!(second.len(), 2, "{second:?}");
        assert_ne!(second, first);

        // Nowhere to keep them: still an installer
        std::fs::remove_dir_all(&source.packed).unwrap();
        std::fs::write(&source.packed, "").unwrap();
        let (m, _) = unpacked(&source, &out).await;
        assert!(m.files.iter().all(|f| f.size.is_none()));
        same();
        let _ = std::fs::remove_dir_all(dir);
    }
}
