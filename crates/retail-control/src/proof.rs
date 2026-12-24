//! Proof that a device holds the private key of a registration.
//!
//! A registered device signs in with its token. A server restored from a
//! backup knows only the token of that time, and may meet a device that has
//! joined again since. The device's WireGuard key is still the same one, so
//! it can show that it has the private half: both sides derive a secret from
//! their own private and the other's public key (X25519), and the device
//! sends a MAC under it. The server's key is made anew at each start, and the
//! MAC covers the invite, so a proof is of no use elsewhere or later.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use retail_proto::Key;
use ring::hmac;
use x25519_dalek::{PublicKey, StaticSecret};

const CONTEXT: &[u8] = b"retail register proof 1";

pub(crate) struct Challenge(StaticSecret);

impl Challenge {
    pub fn new() -> Self {
        let mut bytes = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        Challenge(StaticSecret::from(bytes))
    }

    pub fn public(&self) -> Key {
        Key(PublicKey::from(&self.0).to_bytes())
    }

    /// Whether `proof` comes from the holder of `node`'s private key
    pub fn verify(&self, node: &Key, auth_key: &str, proof: &str) -> bool {
        let Ok(proof) = URL_SAFE_NO_PAD.decode(proof) else {
            return false;
        };
        let message = message(&self.public(), node, auth_key);
        secret(&self.0, node).is_some_and(|k| hmac::verify(&k, &message, &proof).is_ok())
    }
}

/// The device's side: `challenge` is what the server answered
pub fn prove(private_key: [u8; 32], challenge: &Key, auth_key: &str) -> Option<String> {
    let private_key = StaticSecret::from(private_key);
    let node = Key(PublicKey::from(&private_key).to_bytes());
    let key = secret(&private_key, challenge)?;
    let tag = hmac::sign(&key, &message(challenge, &node, auth_key));
    Some(URL_SAFE_NO_PAD.encode(tag))
}

/// `None` for the few public keys that give everyone the same secret
fn secret(mine: &StaticSecret, theirs: &Key) -> Option<hmac::Key> {
    let shared = mine.diffie_hellman(&PublicKey::from(theirs.0));
    (shared.was_contributory()).then(|| hmac::Key::new(hmac::HMAC_SHA256, shared.as_bytes()))
}

/// All but the last part have a fixed length
fn message(challenge: &Key, node: &Key, auth_key: &str) -> Vec<u8> {
    [CONTEXT, &challenge.0, &node.0, auth_key.trim().as_bytes()].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_private_key_proves_it() {
        let server = Challenge::new();
        let node = Key(PublicKey::from(&StaticSecret::from([5; 32])).to_bytes());
        let good = prove([5; 32], &server.public(), "invite").unwrap();
        assert!(server.verify(&node, "invite", &good));
        assert!(!server.verify(&node, "another invite", &good));
        assert!(!Challenge::new().verify(&node, "invite", &good));
        let other = prove([6; 32], &server.public(), "invite").unwrap();
        for bad in [other.as_str(), "", "not base64!"] {
            assert!(!server.verify(&node, "invite", bad));
        }
        // Everyone knows the secret shared with this key
        assert!(!server.verify(&Key([0; 32]), "invite", &good));
        assert!(prove([5; 32], &Key([0; 32]), "invite").is_none());
    }
}
