use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

/// 32-byte shared secret between the driver and the execution client's auth RPC.
#[derive(Clone)]
pub struct JwtSecret([u8; 32]);

impl JwtSecret {
    /// Accepts optional `0x`, surrounding whitespace/newline; needs exactly 32 bytes.
    pub fn from_hex(s: &str) -> Result<JwtSecret, String> {
        let s = s.trim();
        let s = s.strip_prefix("0x").unwrap_or(s);
        let bytes = hex::decode(s).map_err(|e| format!("jwt secret is not hex: {e}"))?;
        let arr: [u8; 32] = bytes
            .try_into()
            .map_err(|b: Vec<u8>| format!("jwt secret must be 32 bytes, got {}", b.len()))?;
        Ok(JwtSecret(arr))
    }

    /// Deterministic secret from a made-up seed. Fine for an offline localhost chain.
    pub fn generate_from_seed(seed: &str) -> JwtSecret {
        JwtSecret(Sha256::digest(format!("harbor-jwt/{seed}").as_bytes()).into())
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    /// HS256 token with `iat` claim, as the Engine API requires.
    pub fn token(&self, iat: u64) -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let claims = URL_SAFE_NO_PAD.encode(format!(r#"{{"iat":{iat}}}"#));
        let signing_input = format!("{header}.{claims}");
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0).expect("any key length");
        mac.update(signing_input.as_bytes());
        let sig = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        format!("{signing_input}.{sig}")
    }
}

impl std::fmt::Debug for JwtSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JwtSecret(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "0101010101010101010101010101010101010101010101010101010101010101";

    #[test]
    fn from_hex_accepts_prefix_and_newline() {
        let a = JwtSecret::from_hex(HEX).unwrap();
        assert_eq!(a.to_hex(), HEX);
        assert_eq!(JwtSecret::from_hex(&format!("0x{HEX}\n")).unwrap().to_hex(), HEX);
    }

    #[test]
    fn from_hex_rejects_short_and_non_hex() {
        assert!(JwtSecret::from_hex("abcd").is_err());
        assert!(JwtSecret::from_hex(&"zz".repeat(32)).is_err());
    }

    #[test]
    fn token_has_three_parts_and_hs256_header() {
        let t = JwtSecret::from_hex(HEX).unwrap().token(1_700_000_000);
        let parts: Vec<&str> = t.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header = URL_SAFE_NO_PAD.decode(parts[0]).unwrap();
        assert_eq!(header, br#"{"alg":"HS256","typ":"JWT"}"#);
        let claims = URL_SAFE_NO_PAD.decode(parts[1]).unwrap();
        assert_eq!(claims, br#"{"iat":1700000000}"#);
    }

    #[test]
    fn token_signature_verifies_with_the_secret() {
        let t = JwtSecret::from_hex(HEX).unwrap().token(42);
        let (input, sig) = t.rsplit_once('.').unwrap();
        let mut mac = Hmac::<Sha256>::new_from_slice(&[1u8; 32]).unwrap();
        mac.update(input.as_bytes());
        mac.verify_slice(&URL_SAFE_NO_PAD.decode(sig).unwrap()).unwrap();
    }

    #[test]
    fn debug_never_prints_the_secret() {
        let s = JwtSecret::from_hex(HEX).unwrap();
        assert!(!format!("{s:?}").contains("0101"));
    }

    #[test]
    fn seed_secret_is_deterministic() {
        assert_eq!(JwtSecret::generate_from_seed("a").to_hex(), JwtSecret::generate_from_seed("a").to_hex());
        assert_ne!(JwtSecret::generate_from_seed("a").to_hex(), JwtSecret::generate_from_seed("b").to_hex());
    }
}
