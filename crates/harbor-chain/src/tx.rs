//! Minimal EIP-1559 (type 2) value-transfer signing. No calldata, no access list.
use crate::accounts::keccak;
use k256::ecdsa::{RecoveryId, Signature, SigningKey};

mod rlp {
    fn header(base: u8, len: usize) -> Vec<u8> {
        if len < 56 {
            vec![base + len as u8]
        } else {
            let be: Vec<u8> = len.to_be_bytes().iter().copied().skip_while(|b| *b == 0).collect();
            let mut out = vec![base + 55 + be.len() as u8];
            out.extend(be);
            out
        }
    }

    pub fn encode_bytes(b: &[u8]) -> Vec<u8> {
        if b.len() == 1 && b[0] < 0x80 {
            return b.to_vec();
        }
        let mut out = header(0x80, b.len());
        out.extend_from_slice(b);
        out
    }

    pub fn encode_uint(v: u128) -> Vec<u8> {
        let be: Vec<u8> = v.to_be_bytes().iter().copied().skip_while(|b| *b == 0).collect();
        encode_bytes(&be)
    }

    pub fn encode_list(items: &[Vec<u8>]) -> Vec<u8> {
        let payload: Vec<u8> = items.concat();
        let mut out = header(0xc0, payload.len());
        out.extend(payload);
        out
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn rlp_vectors() {
            assert_eq!(hex::encode(encode_bytes(b"dog")), "83646f67");
            assert_eq!(hex::encode(encode_uint(0)), "80");
            assert_eq!(hex::encode(encode_uint(1024)), "820400");
            assert_eq!(hex::encode(encode_list(&[])), "c0");
            let l = encode_list(&[encode_bytes(b"cat"), encode_bytes(b"dog")]);
            assert_eq!(hex::encode(l), "c88363617483646f67");
        }

        #[test]
        fn rlp_long_string_uses_length_of_length() {
            let s = vec![0xaau8; 56];
            let e = encode_bytes(&s);
            assert_eq!(&e[..2], &[0xb8, 56]);
            assert_eq!(e.len(), 58);
        }
    }
}

#[derive(Clone, Debug)]
pub struct Transfer {
    pub chain_id: u64,
    pub nonce: u64,
    pub to: [u8; 20],
    pub value_wei: u128,
    pub max_priority_fee: u128,
    pub max_fee: u128,
    pub gas_limit: u64,
    /// Call data or contract creation code (empty for a plain transfer).
    pub data: Vec<u8>,
    /// Contract creation: `to` is ignored and encoded as empty.
    pub create: bool,
}

impl Transfer {
    fn unsigned_fields(&self) -> Vec<Vec<u8>> {
        vec![
            rlp::encode_uint(self.chain_id as u128),
            rlp::encode_uint(self.nonce as u128),
            rlp::encode_uint(self.max_priority_fee),
            rlp::encode_uint(self.max_fee),
            rlp::encode_uint(self.gas_limit as u128),
            rlp::encode_bytes(if self.create { &[] } else { &self.to }),
            rlp::encode_uint(self.value_wei),
            rlp::encode_bytes(&self.data),
            rlp::encode_list(&[]),    // access list
        ]
    }

    fn signing_hash(&self) -> [u8; 32] {
        let mut m = vec![0x02];
        m.extend(rlp::encode_list(&self.unsigned_fields()));
        keccak(&m)
    }
}

fn strip_zeros(b: &[u8]) -> Vec<u8> {
    b.iter().copied().skip_while(|x| *x == 0).collect()
}

fn sign_parts(t: &Transfer, secret: &[u8; 32]) -> (Vec<u8>, Signature, RecoveryId) {
    let key = SigningKey::from_bytes(secret.into()).expect("valid secret");
    let (sig, rec) = key.sign_prehash_recoverable(&t.signing_hash()).expect("sign");
    let mut f = t.unsigned_fields();
    f.push(rlp::encode_uint(rec.to_byte() as u128));
    f.push(rlp::encode_bytes(&strip_zeros(&sig.r().to_bytes())));
    f.push(rlp::encode_bytes(&strip_zeros(&sig.s().to_bytes())));
    let mut raw = vec![0x02];
    raw.extend(rlp::encode_list(&f));
    (raw, sig, rec)
}

/// EIP-2718 raw transaction bytes, ready for `eth_sendRawTransaction`.
pub fn sign(t: &Transfer, secret: &[u8; 32]) -> Vec<u8> {
    sign_parts(t, secret).0
}

pub fn tx_hash(raw: &[u8]) -> [u8; 32] {
    keccak(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{accounts::address_of, Accounts, Config};
    use k256::ecdsa::VerifyingKey;

    fn sample(to: [u8; 20]) -> Transfer {
        Transfer {
            chain_id: 77001,
            nonce: 3,
            to,
            value_wei: 10u128.pow(18),
            max_priority_fee: 1_000_000_000,
            max_fee: 3_000_000_000,
            gas_limit: 21_000,
            data: vec![],
            create: false,
        }
    }

    #[test]
    fn signed_tx_starts_with_type_byte_02() {
        let a = Accounts::from_config(&Config::default());
        let raw = sign(&sample([7; 20]), &a.by_name("bot0").unwrap().secret);
        assert_eq!(raw[0], 0x02);
    }

    #[test]
    fn signature_recovers_to_sender() {
        let a = Accounts::from_config(&Config::default());
        let bot = a.by_name("bot0").unwrap();
        let t = sample([7; 20]);
        let (_, sig, rec) = sign_parts(&t, &bot.secret);
        let vk = VerifyingKey::recover_from_prehash(&t.signing_hash(), &sig, rec).unwrap();
        let point = vk.to_encoded_point(false);
        let addr: [u8; 20] = keccak(&point.as_bytes()[1..])[12..].try_into().unwrap();
        assert_eq!(addr, bot.address);
        assert_eq!(addr, address_of(&bot.secret));
    }

    #[test]
    fn signature_s_is_low() {
        let a = Accounts::from_config(&Config::default());
        for i in 0..20 {
            let mut t = sample([7; 20]);
            t.nonce = i;
            let (_, sig, _) = sign_parts(&t, &a.by_name("bot1").unwrap().secret);
            assert!(sig.normalize_s().is_none(), "high-s signature at nonce {i}");
        }
    }

    #[test]
    fn signing_is_deterministic() {
        let a = Accounts::from_config(&Config::default());
        let s = a.by_name("bot0").unwrap().secret;
        assert_eq!(sign(&sample([7; 20]), &s), sign(&sample([7; 20]), &s));
    }
}
