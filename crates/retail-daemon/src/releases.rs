//! Official releases from GitHub Releases: a release holds one installer per
//! system (`retail-setup-windows-x86_64.exe`, `retail-setup-linux-aarch64.deb`,
//! `retail-setup-macos.package`, ...) with every program inside, compressed,
//! plus `VERSION` and `SHA256SUMS`. Versions before 1.3.2 cannot read those and
//! take the uncompressed ones beside them (`retail-windows-x86_64.exe`, ...).
//! The installer is checked against the checksums and its
//! programs taken out: by the updater for this device, and by a server for
//! client packages of systems it has no programs for (kept in
//! `<state>/clients/<os>-<arch>/` for the next downloads).

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MAX_FILE: u64 = 200 << 20;
const MAX_REDIRECTS: usize = 5;
const TIMEOUT: Duration = Duration::from_secs(300);

/// Where release files are published; `RETAIL_RELEASES` overrides it, and an
/// empty value turns fetching off
pub fn base() -> Option<String> {
    match std::env::var("RETAIL_RELEASES") {
        Ok(v) if v.trim().is_empty() => None,
        Ok(v) => Some(v.trim().trim_end_matches('/').to_string()),
        Err(_) => Some(retail_proto::RELEASES.to_string()),
    }
}

/// Who must have signed a release's `SHA256SUMS`
#[derive(Debug, Clone, PartialEq)]
pub enum Trust {
    /// One of these Ed25519 keys (32 raw bytes each)
    Keys(Vec<[u8; 32]>),
    /// Nobody: a mirror given with `RETAIL_RELEASES` and no
    /// `RETAIL_RELEASE_KEYS` (tests, and mirrors of unsigned builds)
    Unchecked,
}

/// Official releases need one of [`retail_proto::RELEASE_KEYS`]. A mirror
/// (`RETAIL_RELEASES`) is trusted with the keys in `RETAIL_RELEASE_KEYS`
/// (base64, separated by commas or spaces), or unchecked without them:
/// whoever sets the daemon's environment controls the daemon anyway.
pub fn trust() -> Result<Trust> {
    let mirror = std::env::var("RETAIL_RELEASES").is_ok_and(|v| !v.trim().is_empty());
    let extra = std::env::var("RETAIL_RELEASE_KEYS").unwrap_or_default();
    trust_from(mirror, &extra, retail_proto::RELEASE_KEYS)
}

fn trust_from(mirror: bool, extra: &str, builtin: &[&str]) -> Result<Trust> {
    let listed: Vec<&str> = if mirror {
        extra
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        builtin.to_vec()
    };
    if listed.is_empty() {
        if mirror {
            return Ok(Trust::Unchecked);
        }
        bail!("this build has no release signing key, so it installs no official release");
    }
    listed
        .iter()
        .map(|k| parse_key(k).with_context(|| format!("release key {k:?}")))
        .collect::<Result<_>>()
        .map(Trust::Keys)
}

fn parse_key(b64: &str) -> Result<[u8; 32]> {
    use base64::Engine as _;
    let raw = base64::engine::general_purpose::STANDARD.decode(b64.trim())?;
    raw.try_into()
        .map_err(|_| anyhow::anyhow!("an Ed25519 public key is 32 bytes"))
}

/// Checks that `sig` (64 raw bytes, `openssl pkeyutl -sign -rawin`) is a
/// signature of `sums` by a trusted key, and that `sums` belongs to release
/// `version`: it must list `VERSION` with the hash of `"<version>\n"`, so
/// the checksums of an older release cannot be passed off as a newer one's.
pub fn verify_sums(trust: &Trust, sums: &[u8], sig: Option<&[u8]>, version: &str) -> Result<()> {
    let Trust::Keys(keys) = trust else {
        return Ok(());
    };
    let sig = sig.context("the release is not signed (no SHA256SUMS.sig)")?;
    let signed = keys.iter().any(|k| {
        ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, k)
            .verify(sums, sig)
            .is_ok()
    });
    if !signed {
        bail!("the release's signature does not match any trusted release key");
    }
    let want = hex(
        ring::digest::digest(&ring::digest::SHA256, format!("{version}\n").as_bytes()).as_ref(),
    );
    match sum_of(&String::from_utf8_lossy(sums), "VERSION") {
        Some(h) if h == want => Ok(()),
        Some(_) => bail!("the signed checksums belong to another version than v{version}"),
        None => bail!("the signed checksums name no VERSION"),
    }
}

/// The hash `SHA256SUMS` lists for `name` (lower case)
fn sum_of(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let (hash, n) = l.split_once(char::is_whitespace)?;
        (n.trim().trim_start_matches('*') == name).then(|| hash.to_ascii_lowercase())
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The release's installers for `<os>-<arch>`, the preferred one first: the
/// compressed one, then the one releases before 1.3.2 have. macOS has one for
/// both processors, Linux a Debian package per processor.
fn installer_assets(variant: &str) -> [String; 2] {
    match variant.split_once('-').map(|(os, _)| os) {
        Some("windows") => [
            format!("retail-setup-{variant}.exe"),
            format!("retail-{variant}.exe"),
        ],
        // People open `retail-setup-macos.dmg`; its package on its own is
        // what code can read
        Some("macos") => ["retail-setup-macos.package", "retail-macos.dmg"].map(String::from),
        _ => [
            format!("retail-setup-{variant}.deb"),
            format!("retail-{variant}.deb"),
        ],
    }
}

/// The installer to take of those `sums` lists, and its hash
fn installer_in(sums: &str, variant: &str) -> Option<(String, String)> {
    installer_assets(variant)
        .into_iter()
        .find_map(|name| sum_of(sums, &name).map(|hash| (name, hash)))
}

/// Names the version of the programs in a client folder. No program or
/// upload can have this name.
const VERSION_FILE: &str = ".version";

/// Whether the client programs in `dir` are of this daemon's version. A
/// server that updated itself must not hand out what it fetched before.
pub fn is_current(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join(VERSION_FILE))
        .is_ok_and(|v| v.trim() == env!("CARGO_PKG_VERSION"))
}

/// Makes `dir` a folder for this version's programs, without any `files` of
/// another version
pub fn renew(dir: &Path, files: &[String]) -> std::io::Result<()> {
    if is_current(dir) {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    for f in files {
        match std::fs::remove_file(dir.join(f)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    std::fs::write(dir.join(VERSION_FILE), env!("CARGO_PKG_VERSION"))
}

/// Fetches `files` of `variant` for this daemon's own version into `dir`,
/// unless they are all there. What is there stays until the new ones are
/// checked.
pub async fn fetch(variant: &str, files: &[String], dir: &Path) -> Result<()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = LOCK.lock().await;
    if is_current(dir) && files.iter().all(|f| dir.join(f).is_file()) {
        return Ok(());
    }
    // Next to `dir`, under a name that is no `<os>-<arch>`
    let staging = dir.with_file_name(format!(".{variant}"));
    let _ = tokio::fs::remove_dir_all(&staging).await;
    let fetched = async {
        fetch_version(env!("CARGO_PKG_VERSION"), variant, files, &staging).await?;
        renew(dir, files)?;
        for f in files {
            std::fs::rename(staging.join(f), dir.join(f))?;
        }
        anyhow::Ok(())
    }
    .await;
    let _ = tokio::fs::remove_dir_all(&staging).await;
    fetched
}

/// The newest published version. Releases carry a `VERSION` file, and
/// GitHub redirects `releases/latest/download/<file>` to the newest release's.
pub async fn latest_version() -> Result<String> {
    let base = base().context("update checks are turned off (RETAIL_RELEASES)")?;
    let url = match base.strip_suffix("/releases/download") {
        Some(repo) => format!("{repo}/releases/latest/download/VERSION"),
        None => format!("{base}/latest/VERSION"),
    };
    let body = tokio::time::timeout(Duration::from_secs(60), get(&url, None))
        .await
        .context("checking took too long")??
        .1;
    let v = String::from_utf8_lossy(&body)
        .trim()
        .trim_start_matches('v')
        .to_string();
    if parse_version(&v).is_none() {
        bail!("the release's VERSION is not a version: {v:?}");
    }
    Ok(v)
}

/// `1.2.3` as numbers, for comparing
pub fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v.split('.').map(|p| p.parse::<u64>().ok());
    let out = (it.next()??, it.next()??, it.next()??);
    it.next().is_none().then_some(out)
}

/// Whether `latest` is newer than `current`
pub fn newer(latest: &str, current: &str) -> bool {
    matches!((parse_version(latest), parse_version(current)), (Some(l), Some(c)) if l > c)
}

/// Fetches the installer of `variant` from release `version`, checks it, and
/// writes `files` from it into `dir`
pub async fn fetch_version(
    version: &str,
    variant: &str,
    files: &[String],
    dir: &Path,
) -> Result<()> {
    fetch_version_with(version, variant, files, dir, &|_, _| {}, || {}).await
}

/// `fetch_version`, telling `progress` how the installer's download goes and
/// `checking` when it is checked and unpacked
pub async fn fetch_version_with(
    version: &str,
    variant: &str,
    files: &[String],
    dir: &Path,
    progress: &(dyn Fn(u64, Option<u64>) + Sync),
    checking: impl FnOnce(),
) -> Result<()> {
    // One fetch at a time: two clicks must not race on the same files
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = LOCK.lock().await;
    let base = base().context("fetching official releases is turned off (RETAIL_RELEASES)")?;
    let release = format!("{base}/v{version}");
    let trust = trust()?;
    tokio::time::timeout(TIMEOUT, async {
        let sums = get(&format!("{release}/SHA256SUMS"), None)
            .await
            .context("reading the release's checksums")?
            .1;
        let sig = match &trust {
            Trust::Keys(_) => Some(
                get(&format!("{release}/SHA256SUMS.sig"), None)
                    .await
                    .context("reading the release's signature")?
                    .1,
            ),
            Trust::Unchecked => {
                tracing::warn!(
                    "release signatures are not checked for this mirror (no RETAIL_RELEASE_KEYS)"
                );
                None
            }
        };
        verify_sums(&trust, &sums, sig.as_deref(), version)?;
        let sums = String::from_utf8_lossy(&sums);
        let (name, want) = installer_in(&sums, variant)
            .with_context(|| format!("release v{version} has no installer for {variant}"))?;
        tokio::fs::create_dir_all(dir).await?;
        let download = dir.join(format!("{name}.download"));
        let got = get_with(&format!("{release}/{name}"), Some(&download), progress)
            .await
            .with_context(|| format!("downloading {name}"))?
            .0;
        checking();
        if got != want {
            let _ = tokio::fs::remove_file(&download).await;
            bail!("{name} does not match the release checksum");
        }
        let (dir2, files2, download2) = (dir.to_path_buf(), files.to_vec(), download.clone());
        let unpacked =
            tokio::task::spawn_blocking(move || unpack(&download2, &dir2, &files2)).await?;
        let _ = tokio::fs::remove_file(&download).await;
        unpacked.with_context(|| format!("taking the programs out of {name}"))?;
        tracing::info!(%name, "official release fetched");
        anyhow::Ok(())
    })
    .await
    .context("fetching took too long")?
}

/// Writes `files` out of the installer at `path`: in front of a disk image
/// (macOS before 1.3.2), in a Debian package (Linux), or the file itself
fn unpack(path: &Path, dir: &Path, files: &[String]) -> Result<()> {
    use retail_proto::package::{
        DEB_INSTALLER, Window, deb_entry, dmg_prefix, extract, read_manifest,
    };
    let mut f = std::fs::File::open(path)?;
    let name = path.to_string_lossy();
    let (start, len) = if name.ends_with(".dmg.download") {
        (
            0,
            dmg_prefix(&mut f).context("the disk image carries no installer")?,
        )
    } else if name.ends_with(".deb.download") {
        deb_entry(&mut f, DEB_INSTALLER).context("the package carries no installer")?
    } else {
        (0, f.metadata()?.len())
    };
    let mut w = Window::new(f, start, len);
    let m = read_manifest(&mut w).context("not a retail installer")?;
    let written = extract(&mut w, &m, dir, |n| files.iter().any(|f| f == n))?;
    if let Some(missing) = files.iter().find(|f| !written.contains(f)) {
        bail!("the installer has no {missing}");
    }
    Ok(())
}

/// GETs `url`, following redirects, into `to` or memory. Returns the SHA-256
/// (hex) and, without `to`, the body.
pub(crate) async fn get(url: &str, to: Option<&Path>) -> Result<(String, Vec<u8>)> {
    get_with(url, to, &|_, _| {}).await
}

/// `get`, telling `progress` the bytes so far and in all (when known)
pub(crate) async fn get_with(
    url: &str,
    to: Option<&Path>,
    progress: &(dyn Fn(u64, Option<u64>) + Sync),
) -> Result<(String, Vec<u8>)> {
    let mut url = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let u = crate::http::parse_url(&url)?;
        if !u.tls {
            bail!("refusing a plain-HTTP download");
        }
        let io = open(u.host, u.port).await?;
        let name = rustls::pki_types::ServerName::try_from(u.host.to_string())?;
        let mut tls = tokio_rustls::TlsConnector::from(crate::http::tls_config())
            .connect(name, io)
            .await?;
        let path = url
            .split_once("://")
            .and_then(|(_, r)| r.find('/').map(|i| &r[i..]))
            .unwrap_or("/");
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nUser-Agent: retaild/{}\r\nAccept: */*\r\nConnection: close\r\n\r\n",
            u.authority_string(),
            env!("CARGO_PKG_VERSION")
        );
        tls.write_all(req.as_bytes()).await?;
        let (head, rest) = read_head(&mut tls).await?;
        let status: u16 = head
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .context("malformed answer")?;
        let header = |k: &str| {
            head.lines().skip(1).find_map(|l| {
                let (n, v) = l.split_once(':')?;
                n.trim()
                    .eq_ignore_ascii_case(k)
                    .then(|| v.trim().to_string())
            })
        };
        if (300..400).contains(&status) {
            url = header("location").context("redirect without a location")?;
            continue;
        }
        if status == 404 {
            bail!("not published (HTTP 404): this version may not be released yet");
        }
        if status != 200 {
            bail!("HTTP {status}");
        }
        let length: Option<u64> = header("content-length").and_then(|v| v.parse().ok());
        if length.is_some_and(|n| n > MAX_FILE) {
            bail!("file too large");
        }
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        let mut body = Vec::new();
        let mut file = match to {
            Some(p) => Some(tokio::fs::File::create(p).await?),
            None => None,
        };
        let mut total = 0u64;
        progress(0, length);
        let mut chunk = rest;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            if !chunk.is_empty() {
                total += chunk.len() as u64;
                if total > MAX_FILE {
                    bail!("file too large");
                }
                hash.update(&chunk);
                match file.as_mut() {
                    Some(f) => f.write_all(&chunk).await?,
                    None => body.extend_from_slice(&chunk),
                }
                progress(total, length);
            }
            let n = tls.read(&mut buf).await.or_else(|e| {
                // Servers often close without a TLS close_notify after `Connection: close`
                if e.kind() == std::io::ErrorKind::UnexpectedEof {
                    Ok(0)
                } else {
                    Err(e)
                }
            })?;
            if n == 0 {
                break;
            }
            chunk = buf[..n].to_vec();
        }
        if let Some(f) = file.as_mut() {
            f.flush().await?;
        }
        if length.is_some_and(|n| n != total) {
            bail!("download cut short");
        }
        let hex = hash
            .finish()
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        return Ok((hex, body));
    }
    bail!("too many redirects")
}

/// Directly, or through the first proxy that works
async fn open(host: &str, port: u16) -> Result<retail_control::BoxIo> {
    let direct = tokio::time::timeout(
        Duration::from_secs(10),
        crate::happy::connect_many(host, port, &[]),
    )
    .await;
    let why = match direct {
        Ok(Ok(tcp)) => return Ok(Box::new(tcp)),
        Ok(Err(e)) => e.to_string(),
        Err(_) => "no answer (timed out)".into(),
    };
    for p in crate::proxy::current() {
        if let Ok(io) = p.connect(host, port).await {
            return Ok(io);
        }
    }
    bail!("cannot reach {host} ({why})")
}

async fn read_head<S: tokio::io::AsyncRead + Unpin>(s: &mut S) -> Result<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..i]).to_string();
            return Ok((head, buf[i + 4..].to_vec()));
        }
        if buf.len() > 32 * 1024 {
            bail!("answer header too large");
        }
        let n = s.read(&mut chunk).await?;
        if n == 0 {
            bail!("connection closed early");
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installer_names() {
        let old =
            "aa  retail-linux-x86_64.deb\nbb  retail-macos.dmg\ncc  retail-windows-x86_64.exe\n";
        let new = format!(
            "{old}dd  retail-setup-linux-x86_64.deb\nee  retail-setup-macos.dmg\n\
             ff  retail-setup-macos.package\n00  retail-setup-windows-x86_64.exe\n"
        );
        let pick = |sums: &str, v: &str| installer_in(sums, v).map(|(n, h)| format!("{h} {n}"));
        for (variant, before, now) in [
            (
                "linux-x86_64",
                "aa retail-linux-x86_64.deb",
                "dd retail-setup-linux-x86_64.deb",
            ),
            (
                "windows-x86_64",
                "cc retail-windows-x86_64.exe",
                "00 retail-setup-windows-x86_64.exe",
            ),
            (
                "macos-aarch64",
                "bb retail-macos.dmg",
                "ff retail-setup-macos.package",
            ),
            (
                "macos-x86_64",
                "bb retail-macos.dmg",
                "ff retail-setup-macos.package",
            ),
        ] {
            assert_eq!(pick(old, variant).as_deref(), Some(before));
            assert_eq!(pick(&new, variant).as_deref(), Some(now));
        }
        assert_eq!(pick(&new, "linux-riscv64"), None);
    }

    fn key_pair() -> (ring::signature::Ed25519KeyPair, [u8; 32]) {
        use ring::signature::KeyPair as _;
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let public = kp.public_key().as_ref().try_into().unwrap();
        (kp, public)
    }

    fn sums_for(version: &str) -> Vec<u8> {
        let v = hex(
            ring::digest::digest(&ring::digest::SHA256, format!("{version}\n").as_bytes()).as_ref(),
        );
        format!(
            "{}  retail-linux-x86_64.deb\n{v}  VERSION\n",
            "ab".repeat(32)
        )
        .into_bytes()
    }

    #[test]
    fn signed_sums_are_accepted() {
        let (kp, public) = key_pair();
        let sums = sums_for("1.2.0");
        let sig = kp.sign(&sums);
        let trust = Trust::Keys(vec![public]);
        verify_sums(&trust, &sums, Some(sig.as_ref()), "1.2.0").unwrap();
        // any one of several keys will do
        let (_, other) = key_pair();
        let trust = Trust::Keys(vec![other, public]);
        verify_sums(&trust, &sums, Some(sig.as_ref()), "1.2.0").unwrap();
    }

    #[test]
    fn unsigned_or_wrongly_signed_sums_are_refused() {
        let (kp, public) = key_pair();
        let (other_kp, _) = key_pair();
        let sums = sums_for("1.2.0");
        let trust = Trust::Keys(vec![public]);
        assert!(verify_sums(&trust, &sums, None, "1.2.0").is_err());
        let sig = other_kp.sign(&sums);
        assert!(verify_sums(&trust, &sums, Some(sig.as_ref()), "1.2.0").is_err());
        // a changed byte breaks the signature
        let sig = kp.sign(&sums);
        let mut changed = sums.clone();
        changed[0] = b'c';
        assert!(verify_sums(&trust, &changed, Some(sig.as_ref()), "1.2.0").is_err());
    }

    #[test]
    fn an_older_release_cannot_pose_as_a_newer_one() {
        let (kp, public) = key_pair();
        let old = sums_for("1.1.0");
        let sig = kp.sign(&old);
        let trust = Trust::Keys(vec![public]);
        let err = verify_sums(&trust, &old, Some(sig.as_ref()), "1.2.0").unwrap_err();
        assert!(err.to_string().contains("another version"), "{err}");
        let no_version = b"ab  retail-linux-x86_64.deb\n".to_vec();
        let sig = kp.sign(&no_version);
        assert!(verify_sums(&trust, &no_version, Some(sig.as_ref()), "1.2.0").is_err());
    }

    #[test]
    fn trust_follows_the_source() {
        use base64::Engine as _;
        let (_, public) = key_pair();
        let b64 = base64::engine::general_purpose::STANDARD.encode(public);
        // official releases: the built-in keys, and none means no updates
        assert_eq!(
            trust_from(false, "", &[&b64]).unwrap(),
            Trust::Keys(vec![public])
        );
        assert!(trust_from(false, "", &[]).is_err());
        // the environment's keys do not apply to official releases
        assert!(trust_from(false, &b64, &[]).is_err());
        // a mirror: its own keys, or unchecked without any
        assert_eq!(trust_from(true, "", &[&b64]).unwrap(), Trust::Unchecked);
        assert_eq!(
            trust_from(true, &format!(" {b64},{b64}"), &[]).unwrap(),
            Trust::Keys(vec![public, public])
        );
        assert!(trust_from(true, "bm90IGEga2V5", &[]).is_err());
        assert!(trust_from(false, "", &["%%%"]).is_err());
    }

    #[test]
    fn versions_compare_as_numbers() {
        assert!(newer("0.10.0", "0.9.3"));
        assert!(newer("1.0.0", "0.99.99"));
        assert!(!newer("0.2.0", "0.2.0"));
        assert!(!newer("0.1.9", "0.2.0"));
        assert!(!newer("0.2", "0.1.0"));
        assert!(!newer("v0.3.0", "0.1.0"));
    }
}
