//! Sessions of the web UI, as signed tokens.

use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
};

use anyhow::{Context, Result};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use rand::{RngExt, distr::Alphanumeric};
use serde::{Deserialize, Serialize};

use crate::db::{User, now_ms};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    /// The user's id.
    pub sub: String,
    /// The user's `token_version` at login.
    pub ver: i64,
    /// Identifies this session, so that a logout can end it.
    pub jti: String,
    pub iat: i64,
    pub exp: i64,
}

pub struct Sessions {
    encoding: EncodingKey,
    decoding: DecodingKey,
    /// Sessions that were logged out, until they would have expired anyway.
    revoked: Mutex<HashMap<String, i64>>,
}

impl Sessions {
    pub fn new(key: &[u8; 32]) -> Result<Self> {
        Ok(Self {
            encoding: EncodingKey::from_secret(key)?,
            decoding: DecodingKey::from_secret(key)?,
            revoked: Mutex::default(),
        })
    }

    pub fn issue(&self, user: &User, ttl_secs: i64) -> Result<String> {
        let now = now_ms() / 1000;
        let claims = Claims {
            sub: user.id.to_string(),
            ver: user.token_version,
            jti: rand::rng()
                .sample_iter(Alphanumeric)
                .take(22)
                .map(char::from)
                .collect(),
            iat: now,
            exp: now + ttl_secs,
        };
        encode(&Header::new(Algorithm::HS256), &claims, &self.encoding)
            .context("signing the session")
    }

    /// The claims of a token that is genuine, current and not logged out. Whether the user still
    /// exists has to be checked separately.
    pub fn verify(&self, token: &str) -> Option<Claims> {
        let mut validation = Validation::new(Algorithm::HS256);
        validation.leeway = 0;
        let claims = decode::<Claims>(token, &self.decoding, &validation)
            .ok()?
            .claims;
        self.is_current(&claims).then_some(claims)
    }

    /// Whether a session that was valid before has neither expired nor been logged out.
    pub fn is_current(&self, claims: &Claims) -> bool {
        let revoked = self.revoked.lock().unwrap_or_else(PoisonError::into_inner);
        claims.exp > now_ms() / 1000 && !revoked.contains_key(&claims.jti)
    }

    pub fn revoke(&self, claims: &Claims) {
        let now = now_ms() / 1000;
        let mut revoked = self.revoked.lock().unwrap_or_else(PoisonError::into_inner);
        revoked.retain(|_, exp| *exp > now);
        revoked.insert(claims.jti.clone(), claims.exp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Role;

    fn user() -> User {
        User {
            id: 7,
            username: "viliam".into(),
            password_hash: String::new(),
            role: Role::Admin,
            token_version: 3,
            disabled: false,
            created_at: 0,
            last_login_at: None,
            oidc_issuer: None,
            oidc_sub: None,
        }
    }

    #[test]
    fn accepts_its_own_tokens_until_they_are_revoked() {
        let sessions = Sessions::new(&[1; 32]).unwrap();
        let first = sessions.issue(&user(), 60).unwrap();
        let second = sessions.issue(&user(), 60).unwrap();
        let claims = sessions.verify(&first).unwrap();
        assert_eq!((claims.sub.as_str(), claims.ver), ("7", 3));
        sessions.revoke(&claims);
        assert_eq!(sessions.verify(&first), None);
        assert!(sessions.verify(&second).is_some());
    }

    #[test]
    fn rejects_expired_foreign_and_changed_tokens() {
        let sessions = Sessions::new(&[1; 32]).unwrap();
        let expired = sessions.issue(&user(), -1).unwrap();
        let foreign = Sessions::new(&[2; 32]).unwrap().issue(&user(), 60).unwrap();
        let good = sessions.issue(&user(), 60).unwrap();
        let (head, signature) = good.rsplit_once('.').unwrap();
        let (header, _) = head.split_once('.').unwrap();
        // {"sub":"1","ver":0,"jti":"x","iat":0,"exp":9999999999}
        let changed = format!(
            "{header}.eyJzdWIiOiIxIiwidmVyIjowLCJqdGkiOiJ4IiwiaWF0IjowLCJleHAiOjk5OTk5OTk5OTl9.{signature}"
        );
        // {"alg":"none"}
        let unsigned = format!("eyJhbGciOiJub25lIn0.{}.", head.split_once('.').unwrap().1);
        for token in [&expired, &foreign, &changed, &unsigned, "", "junk"] {
            assert_eq!(sessions.verify(token), None, "{token}");
        }
    }
}
