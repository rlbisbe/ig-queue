//! Stateless login: a signed cookie holding only its expiry time.
//! The signing key derives from the password, so changing it logs everyone out.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use subtle::ConstantTimeEq;

pub const COOKIE: &str = "session";
pub const TTL_SECS: i64 = 30 * 24 * 3600;

fn mac(key: &[u8], msg: &[u8]) -> Vec<u8> {
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    m.update(msg);
    m.finalize().into_bytes().to_vec()
}

#[derive(Clone)]
pub struct Sessions {
    password_mac: Vec<u8>,
    key: Vec<u8>,
}

impl Sessions {
    pub fn new(password: &str) -> Self {
        Self {
            password_mac: mac(b"ig-queue-login", password.as_bytes()),
            key: mac(password.as_bytes(), b"ig-queue-session"),
        }
    }

    pub fn password_ok(&self, given: &str) -> bool {
        mac(b"ig-queue-login", given.as_bytes())
            .ct_eq(&self.password_mac)
            .into()
    }

    pub fn issue(&self, now: i64) -> String {
        let exp = (now + TTL_SECS).to_string();
        format!("{exp}.{}", hex::encode(mac(&self.key, exp.as_bytes())))
    }

    pub fn valid(&self, token: &str, now: i64) -> bool {
        let Some((exp, sig)) = token.split_once('.') else {
            return false;
        };
        let Ok(sig) = hex::decode(sig) else {
            return false;
        };
        bool::from(mac(&self.key, exp.as_bytes()).ct_eq(&sig))
            && exp.parse::<i64>().is_ok_and(|e| e > now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_own_tokens_until_expiry() {
        let s = Sessions::new("a long password here");
        let t = s.issue(1000);
        assert!(s.valid(&t, 1001));
        assert!(!s.valid(&t, 1000 + TTL_SECS));
    }

    #[test]
    fn rejects_tampering_and_other_passwords() {
        let s = Sessions::new("a long password here");
        let t = s.issue(1000);
        let sig = t.split_once('.').unwrap().1;
        assert!(!s.valid(&format!("99999999999.{sig}"), 1001));
        assert!(!Sessions::new("other").valid(&t, 1001));
        for bad in ["", ".", "x", "123.", "123.zz"] {
            assert!(!s.valid(bad, 1));
        }
        assert!(s.password_ok("a long password here"));
        assert!(!s.password_ok("nope"));
    }
}
