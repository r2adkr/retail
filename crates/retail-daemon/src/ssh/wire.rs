//! What two daemons say to each other before a terminal opens, and the keys
//! made for it. Every line carries a MAC only the two devices can make, from
//! their WireGuard keys. The tunnel alone proves an address, which the server
//! may give to another device while a request waits, and which every program on
//! the sending device has.

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rand::RngCore;
use retail_proto::Key;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// What the secret of two devices is for (`Engine::secret_with`)
pub const LABEL: &str = "retail ssh 1";
const MAX_LINE: usize = 2048;

/// The first line, from whoever wants a terminal
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ask {
    /// Different each time, so an answer belongs to one request
    pub nonce: Key,
    /// The public half of the key made for this connection
    pub key: Key,
    /// `commit` of the code this one adds to what both show. Missing before
    /// 1.7.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<Key>,
}

/// Follows `Reply::Compare`: what the `commit` was made from
#[derive(Serialize, Deserialize)]
pub struct Reveal {
    pub part: Key,
}

/// What a code is made of: without the letters I, L, O and U, which look like
/// another sign
const SIGNS: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// The two devices, as one of them sees it, for the code both show.
///
/// The server hands out the keys, so it could stand between two devices, or
/// have one of its own ask under a familiar name. The codes are then made
/// from other keys, and differ. Who asks is bound to its part before it sees
/// the other's, and shows its own only after that: neither can try parts until
/// a code fits.
pub struct Both<'a> {
    pub from: Key,
    pub to: Key,
    pub ask: &'a Ask,
}

impl Both<'_> {
    pub fn code(&self, mine: &Key, theirs: &Key) -> String {
        let (nonce, key) = (&self.ask.nonce, &self.ask.key);
        let all = [&self.from, &self.to, nonce, key, mine, theirs];
        signs(b"retail ssh code 1", &all)
    }
}

/// A code made from all of these
pub fn signs(what: &[u8], parts: &[&Key]) -> String {
    let d = digest(what, parts);
    // 5 bits of a byte for each
    let mut code: String = (d.0[..6].iter())
        .map(|b| char::from(SIGNS[usize::from(b % 32)]))
        .collect();
    code.insert(3, ' ');
    code
}

/// Says nothing about `part`, and fits no other
pub fn commit(from: &Key, to: &Key, part: &Key) -> Key {
    digest(b"retail ssh commit 1", &[from, to, part])
}

fn digest(what: &[u8], parts: &[&Key]) -> Key {
    let mut d = ring::digest::Context::new(&ring::digest::SHA256);
    d.update(what);
    parts.iter().for_each(|p| d.update(&p.0));
    let mut out = [0; 32];
    out.copy_from_slice(d.finish().as_ref());
    Key(out)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    /// Someone is asked. Another line follows.
    Wait,
    /// Both are to show a code, made with this part of the receiver's. A
    /// `Reveal` is expected, and `Wait` follows. Only for an `Ask` with a
    /// `commit`.
    Compare { part: Key },
    /// The connection is `sshd`'s from here on
    Open { account: String, host_key: Key },
    /// Not allowed: said the same whether by the user, a block or a group
    No,
    /// Too much going on at once
    Busy,
    /// `sshd` does not start
    Broken,
}

#[derive(Serialize, Deserialize)]
struct Line {
    from: Key,
    body: String,
    mac: Key,
}

/// One direction between two devices
#[derive(Clone, Copy)]
pub struct Seal<'a> {
    pub secret: &'a [u8; 32],
    pub from: Key,
    pub to: Key,
    /// Of the request this answers
    pub nonce: Option<Key>,
}

impl Seal<'_> {
    fn data(&self, body: &str) -> Vec<u8> {
        let nonce = self.nonce.map_or([0; 32], |n| n.0);
        let role: &[u8] = if self.nonce.is_some() {
            b"answer"
        } else {
            b"ask"
        };
        // All but the last are of a fixed length, given the first
        [role, &self.from.0, &self.to.0, &nonce, body.as_bytes()].concat()
    }

    fn key(&self) -> ring::hmac::Key {
        ring::hmac::Key::new(ring::hmac::HMAC_SHA256, self.secret)
    }

    pub fn line(&self, body: &impl Serialize) -> Result<Vec<u8>> {
        let body = serde_json::to_string(body)?;
        let tag = ring::hmac::sign(&self.key(), &self.data(&body));
        let line = Line {
            from: self.from,
            mac: Key(tag.as_ref().try_into().context("a MAC of another size")?),
            body,
        };
        let mut out = serde_json::to_vec(&line)?;
        out.push(b'\n');
        Ok(out)
    }

    pub fn open<T: serde::de::DeserializeOwned>(&self, line: &[u8]) -> Result<T> {
        let line: Line = serde_json::from_slice(line).context("not a request")?;
        let ok = line.from == self.from
            && ring::hmac::verify(&self.key(), &self.data(&line.body), &line.mac.0).is_ok();
        if !ok {
            bail!("not from the device it says");
        }
        serde_json::from_str(&line.body).context("not a request this version knows")
    }
}

/// Which device a line says it is from, to know which secret to check it with
pub fn sender(line: &[u8]) -> Result<Key> {
    let line: Line = serde_json::from_slice(line).context("not a request")?;
    Ok(line.from)
}

/// Byte by byte: what follows the line is not ours to read
pub async fn read_line(conn: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>> {
    let mut line = Vec::with_capacity(512);
    let mut b = [0u8; 1];
    while line.len() < MAX_LINE {
        if conn.read(&mut b).await? == 0 {
            bail!("the connection ended");
        }
        if b[0] == b'\n' {
            return Ok(line);
        }
        line.push(b[0]);
    }
    bail!("the line is too long")
}

pub async fn say(
    conn: &mut (impl AsyncWrite + Unpin),
    seal: &Seal<'_>,
    body: &impl Serialize,
) -> Result<()> {
    conn.write_all(&seal.line(body)?).await?;
    Ok(())
}

pub fn random() -> Key {
    let mut b = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut b);
    Key(b)
}

/// An Ed25519 key for one connection
pub struct OneKey {
    seed: [u8; 32],
    pub public: Key,
}

impl OneKey {
    pub fn new() -> Result<Self> {
        Self::from_seed(random().0)
    }

    fn from_seed(seed: [u8; 32]) -> Result<Self> {
        use ring::signature::{Ed25519KeyPair, KeyPair};
        let pair = Ed25519KeyPair::from_seed_unchecked(&seed)
            .map_err(|e| anyhow::anyhow!("making a key: {e}"))?;
        let public = pair.public_key().as_ref().try_into();
        Ok(OneKey {
            seed,
            public: Key(public.context("a key of another size")?),
        })
    }

    /// What the private key is made from
    #[cfg(any(windows, test))]
    pub fn seed(&self) -> Key {
        Key(self.seed)
    }

    /// The private key as OpenSSH writes it, with no passphrase
    pub fn private(&self) -> String {
        let mut keys = Vec::new();
        // Twice the same number, to tell a right passphrase
        keys.extend([7, 7, 7, 7, 7, 7, 7, 7]);
        keys.extend(blob(&self.public));
        string(&mut keys, &[self.seed, self.public.0].concat());
        string(&mut keys, b"retail");
        for pad in 1.. {
            if keys.len().is_multiple_of(8) {
                break;
            }
            keys.push(pad);
        }
        let mut out = b"openssh-key-v1\0".to_vec();
        string(&mut out, b"none");
        string(&mut out, b"none");
        string(&mut out, b"");
        out.extend(1u32.to_be_bytes());
        string(&mut out, &blob(&self.public));
        string(&mut out, &keys);
        let text = STANDARD.encode(out);
        let mut pem = String::from("-----BEGIN OPENSSH PRIVATE KEY-----\n");
        for line in text.as_bytes().chunks(70) {
            pem.push_str(&String::from_utf8_lossy(line));
            pem.push('\n');
        }
        pem + "-----END OPENSSH PRIVATE KEY-----\n"
    }
}

fn string(out: &mut Vec<u8>, s: &[u8]) {
    out.extend((s.len() as u32).to_be_bytes());
    out.extend(s);
}

fn blob(public: &Key) -> Vec<u8> {
    let mut out = Vec::new();
    string(&mut out, b"ssh-ed25519");
    string(&mut out, &public.0);
    out
}

/// The public key as OpenSSH writes it. Made from its 32 bytes, so nothing a
/// device sends gets into a file as it came.
pub fn public_line(key: &Key) -> String {
    format!("ssh-ed25519 {}", STANDARD.encode(blob(key)))
}

/// Whether the name of an account can go into a configuration file, a command
/// line and a login without being read as anything else
pub fn plain_account(name: &str) -> bool {
    let first = |c: char| c.is_ascii_alphanumeric() || c == '_';
    name.len() <= 32
        && name.starts_with(first)
        && (name.chars()).all(|c| first(c) || c == '.' || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_worth_nothing_changed_or_elsewhere() {
        let secret = [5; 32];
        let (a, b, c) = (Key([1; 32]), Key([2; 32]), Key([3; 32]));
        let ask = Seal {
            secret: &secret,
            from: a,
            to: b,
            nonce: None,
        };
        let body = Ask {
            nonce: random(),
            key: random(),
            commit: None,
        };
        let line = ask.line(&body).unwrap();
        assert_eq!(sender(&line).unwrap(), a);
        assert_eq!(ask.open::<Ask>(&line).unwrap(), body);
        let to_other = Seal { to: c, ..ask };
        assert!(to_other.open::<Ask>(&line).is_err());
        let as_answer = Seal {
            nonce: Some(body.nonce),
            ..ask
        };
        assert!(as_answer.open::<Ask>(&line).is_err());
        let other = [6; 32];
        let others = Seal {
            secret: &other,
            ..ask
        };
        assert!(others.open::<Ask>(&line).is_err());
        let text = String::from_utf8(line).unwrap();
        let another = text.replace(&body.key.to_base64(), &random().to_base64());
        assert!(another != text && ask.open::<Ask>(another.as_bytes()).is_err());

        // An answer to one request is none to another
        let yes = as_answer.line(&Reply::Wait).unwrap();
        assert_eq!(as_answer.open::<Reply>(&yes).unwrap(), Reply::Wait);
        let later = Seal {
            nonce: Some(random()),
            ..ask
        };
        assert!(later.open::<Reply>(&yes).is_err());
    }

    #[test]
    fn the_code_is_of_both_devices_and_their_parts() {
        let ask = Ask {
            nonce: random(),
            key: random(),
            commit: None,
        };
        let (from, to, a, b) = (random(), random(), random(), random());
        let of = |from, to| Both {
            from,
            to,
            ask: &ask,
        };
        let code = of(from, to).code(&a, &b);
        assert_eq!(code, of(from, to).code(&a, &b));
        assert!(code.len() == 7 && code.as_bytes()[3] == b' ');
        // One in between has a key of its own towards each. All six the same
        // by chance is as good as impossible.
        let others = [
            of(random(), to).code(&a, &b),
            of(from, random()).code(&a, &b),
            of(from, to).code(&random(), &b),
            of(from, to).code(&a, &random()),
            of(to, from).code(&a, &b),
            of(from, to).code(&b, &a),
        ];
        assert!(others.iter().any(|n| *n != code));
        let many: std::collections::HashSet<_> = (0..1000)
            .map(|_| of(from, to).code(&a, &random()))
            .collect();
        assert!(many.len() > 950, "{}", many.len());
        assert_ne!(commit(&from, &to, &a), commit(&to, &from, &a));
        assert_ne!(commit(&from, &to, &a), commit(&from, &to, &b));
    }

    /// 1.6 sends none and is still understood, and understands this one
    #[test]
    fn an_older_version_asks_without_a_code() {
        let old = format!(r#"{{"nonce":"{}","key":"{}"}}"#, random(), random());
        let ask: Ask = serde_json::from_str(&old).unwrap();
        assert_eq!(ask.commit, None);
        assert_eq!(serde_json::to_string(&ask).unwrap(), old);
    }

    #[test]
    fn only_a_plain_key_is_taken() {
        let evil = format!(
            r#"{{"nonce":"{}","key":"AAAA\nPermitRootLogin yes"}}"#,
            random()
        );
        assert!(serde_json::from_str::<Ask>(&evil).is_err());
        assert_eq!(public_line(&random()).lines().count(), 1);
    }

    #[test]
    fn accounts_are_plain_names() {
        for ok in ["server-c", "r2", "_www", "a.b"] {
            assert!(plain_account(ok), "{ok}");
        }
        let long = "a".repeat(33);
        for bad in [
            "",
            "-oProxyCommand=x",
            "a b",
            "a*",
            "!a",
            "a@b",
            "철수",
            "a\nb",
            &long,
        ] {
            assert!(!plain_account(bad), "{bad}");
        }
    }

    /// The system's own tool reads the key back
    #[cfg(unix)]
    #[test]
    fn openssh_reads_the_private_key() {
        use std::os::unix::fs::PermissionsExt;
        let file = std::env::temp_dir().join(format!("retail-key-{}", std::process::id()));
        let key = OneKey::new().unwrap();
        std::fs::write(&file, key.private()).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let out = std::process::Command::new("ssh-keygen")
            .args(["-y", "-f"])
            .arg(&file)
            .output();
        let _ = std::fs::remove_file(&file);
        let Ok(out) = out else {
            return; // Not installed here
        };
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.starts_with(&public_line(&key.public)), "{out:?}");
    }

    #[tokio::test]
    async fn a_line_ends_where_it_ends() {
        let mut from: &[u8] = b"abc\nSSH-2.0";
        assert_eq!(read_line(&mut from).await.unwrap(), b"abc");
        assert_eq!(from, b"SSH-2.0");
        assert!(read_line(&mut from).await.is_err(), "no end");
        let long = [b'a'; MAX_LINE + 1];
        assert!(read_line(&mut &long[..]).await.is_err());
    }
}
