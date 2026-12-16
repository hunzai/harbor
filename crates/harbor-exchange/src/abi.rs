//! Hand-rolled ABI encoding for the few static-typed calls Harbor makes (no alloy needed).
use sha3::{Digest, Keccak256};

pub fn keccak(data: &[u8]) -> [u8; 32] {
    Keccak256::digest(data).into()
}

/// 4-byte function selector from a canonical signature, e.g. `placeOrder(uint32,bool,uint32,uint64,bool)`.
pub fn selector(sig: &str) -> [u8; 4] {
    let h = keccak(sig.as_bytes());
    [h[0], h[1], h[2], h[3]]
}

pub fn word_u(v: u128) -> [u8; 32] {
    let mut w = [0u8; 32];
    w[16..].copy_from_slice(&v.to_be_bytes());
    w
}

pub fn word_addr(a: &[u8; 20]) -> [u8; 32] {
    let mut w = [0u8; 32];
    w[12..].copy_from_slice(a);
    w
}

pub fn word_bool(b: bool) -> [u8; 32] {
    word_u(b as u128)
}

/// Call data: selector followed by 32-byte words.
pub fn call(sig: &str, words: &[[u8; 32]]) -> Vec<u8> {
    let mut d = selector(sig).to_vec();
    for w in words {
        d.extend_from_slice(w);
    }
    d
}

fn pad32(len: usize) -> usize {
    len.div_ceil(32) * 32
}

fn encode_string(s: &str) -> Vec<u8> {
    let mut out = word_u(s.len() as u128).to_vec();
    let mut b = s.as_bytes().to_vec();
    b.resize(pad32(s.len()), 0);
    out.extend(b);
    out
}

/// Constructor arguments of `HarborToken(string,string,uint256,address)`.
pub fn token_ctor_args(name: &str, symbol: &str, supply: u128, holder: &[u8; 20]) -> Vec<u8> {
    let n = encode_string(name);
    let s = encode_string(symbol);
    let head = 4 * 32;
    let mut out = Vec::new();
    out.extend(word_u(head as u128));
    out.extend(word_u((head + n.len()) as u128));
    out.extend(word_u(supply));
    out.extend(word_addr(holder));
    out.extend(n);
    out.extend(s);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_selectors() {
        assert_eq!(hex::encode(selector("transfer(address,uint256)")), "a9059cbb");
        assert_eq!(hex::encode(selector("approve(address,uint256)")), "095ea7b3");
        assert_eq!(hex::encode(selector("balanceOf(address)")), "70a08231");
    }

    #[test]
    fn string_ctor_layout() {
        let a = token_ctor_args("Harbor USD", "hUSD", 5, &[7u8; 20]);
        // head (4 words) + name (1 len word + 1 data word) + symbol (1 + 1)
        assert_eq!(a.len(), 4 * 32 + 2 * 32 + 2 * 32);
        assert_eq!(&a[0..32], &word_u(128));
        assert_eq!(&a[32..64], &word_u(128 + 64));
        assert_eq!(&a[64..96], &word_u(5));
    }
}
