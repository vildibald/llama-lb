//! Keys derived from `security.secret`, and encryption of credentials at rest.

use anyhow::{Context, Result, anyhow};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chacha20poly1305::{
    ChaCha20Poly1305, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use hkdf::Hkdf;
use sha2::Sha256;

use crate::config::Secret;

const NONCE_LEN: usize = 12;

/// Each purpose has its own key, so a weakness in one use does not affect the other.
pub struct Keys {
    cipher: ChaCha20Poly1305,
    pub jwt: [u8; 32],
}

impl Keys {
    pub fn derive(secret: &Secret) -> Result<Self> {
        let secret = STANDARD
            .decode(secret.expose())
            .context("security.secret is not valid base64")?;
        let hkdf = Hkdf::<Sha256>::new(None, &secret);
        let derive = |label: &str| {
            let mut key = [0; 32];
            hkdf.expand(label.as_bytes(), &mut key)
                .map_err(|_| anyhow!("deriving the {label} key"))?;
            anyhow::Ok(key)
        };
        Ok(Self {
            cipher: ChaCha20Poly1305::new(&derive("llama-lb encryption v1")?.into()),
            jwt: derive("llama-lb jwt v1")?,
        })
    }

    /// `owner` names what the secret belongs to. Decrypting needs the same name, so a value copied
    /// to another row is rejected.
    pub fn encrypt(&self, owner: &str, secret: &Secret) -> Result<Vec<u8>> {
        let nonce: [u8; NONCE_LEN] = rand::random();
        let payload = Payload {
            msg: secret.expose().as_bytes(),
            aad: owner.as_bytes(),
        };
        let sealed = self
            .cipher
            .encrypt(&Nonce::from(nonce), payload)
            .map_err(|_| anyhow!("encrypting the key of {owner}"))?;
        Ok([&nonce[..], &sealed].concat())
    }

    pub fn decrypt(&self, owner: &str, data: &[u8]) -> Result<Secret> {
        let failed = || {
            anyhow!(
                "cannot decrypt the key of {owner}; was security.secret changed? Enter it again"
            )
        };
        let (nonce, sealed) = data.split_first_chunk::<NONCE_LEN>().ok_or_else(failed)?;
        let payload = Payload {
            msg: sealed,
            aad: owner.as_bytes(),
        };
        let plain = self
            .cipher
            .decrypt(&Nonce::from(*nonce), payload)
            .map_err(|_| failed())?;
        Ok(Secret::new(String::from_utf8(plain).map_err(|_| failed())?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(byte: u8) -> Keys {
        Keys::derive(&Secret::new(STANDARD.encode([byte; 32]))).unwrap()
    }

    #[test]
    fn decrypts_what_it_encrypted() {
        let secret = Secret::new("sk-or-v1-0123456789");
        let data = keys(1).encrypt("backend/a1", &secret).unwrap();
        // A second instance: the keys depend only on the configured secret.
        assert_eq!(keys(1).decrypt("backend/a1", &data).unwrap(), secret);
        assert!(!data.windows(8).any(|w| w == b"sk-or-v1"));
    }

    #[test]
    fn encrypting_twice_gives_different_data() {
        let secret = Secret::new("x");
        let keys = keys(1);
        assert_ne!(
            keys.encrypt("a", &secret).unwrap(),
            keys.encrypt("a", &secret).unwrap()
        );
    }

    #[test]
    fn rejects_tampering_a_wrong_secret_and_a_wrong_owner() {
        let data = keys(1).encrypt("a", &Secret::new("x")).unwrap();
        for i in 0..data.len() {
            let mut bad = data.clone();
            bad[i] ^= 1;
            assert!(keys(1).decrypt("a", &bad).is_err(), "byte {i}");
        }
        assert!(keys(1).decrypt("a", &data[..5]).is_err());
        assert!(keys(2).decrypt("a", &data).is_err());
        assert!(keys(1).decrypt("b", &data).is_err());
    }

    #[test]
    fn jwt_key_depends_on_the_secret() {
        assert_eq!(keys(1).jwt, keys(1).jwt);
        assert_ne!(keys(1).jwt, keys(2).jwt);
    }
}
