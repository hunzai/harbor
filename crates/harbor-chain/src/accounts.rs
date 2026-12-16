use crate::config::Config;
use k256::ecdsa::SigningKey;
use sha3::{Digest, Keccak256};

pub fn keccak(data: &[u8]) -> [u8; 32] {
    let mut h = Keccak256::new();
    h.update(data);
    h.finalize().into()
}

/// Ethereum address of a secp256k1 secret key.
pub fn address_of(secret: &[u8; 32]) -> [u8; 20] {
    let key = SigningKey::from_bytes(secret.into()).expect("valid secret");
    let point = key.verifying_key().to_encoded_point(false);
    let hash = keccak(&point.as_bytes()[1..]);
    hash[12..].try_into().unwrap()
}

#[derive(Clone, Debug)]
pub struct Account {
    pub name: String,
    pub secret: [u8; 32],
    pub address: [u8; 20],
}

#[derive(Clone, Debug)]
pub struct Accounts(Vec<Account>);

fn derive(seed: &str, name: &str) -> Account {
    let mut h = keccak(format!("{seed}/{name}").as_bytes());
    // Re-hash until the bytes are a valid scalar (all but ~2^-128 of inputs on the first try).
    while SigningKey::from_bytes((&h).into()).is_err() {
        h = keccak(&h);
    }
    Account { name: name.to_string(), secret: h, address: address_of(&h) }
}

impl Accounts {
    /// Roles `deployer`, `faucet`, `leader`, then `bot0..botN`. Pure function of the config.
    pub fn from_config(cfg: &Config) -> Accounts {
        let mut names: Vec<String> = ["deployer", "faucet", "leader"].map(String::from).to_vec();
        names.extend((0..cfg.bot_count).map(|i| format!("bot{i}")));
        Accounts(names.iter().map(|n| derive(&cfg.seed, n)).collect())
    }

    pub fn all(&self) -> &[Account] {
        &self.0
    }

    pub fn by_name(&self, name: &str) -> Option<&Account> {
        self.0.iter().find(|a| a.name == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_one_gives_known_address() {
        let mut s = [0u8; 32];
        s[31] = 1;
        assert_eq!(hex::encode(address_of(&s)), "7e5f4552091a69125d5dfcb7b8c2659029395bdf");
    }

    #[test]
    fn same_seed_same_accounts() {
        let a = Accounts::from_config(&Config::default());
        let b = Accounts::from_config(&Config::default());
        for (x, y) in a.all().iter().zip(b.all()) {
            assert_eq!((x.secret, x.address), (y.secret, y.address));
        }
    }

    #[test]
    fn different_seed_different_accounts() {
        let a = Accounts::from_config(&Config::default());
        let b = Accounts::from_config(&Config { seed: "other".into(), ..Config::default() });
        assert_ne!(a.by_name("bot0").unwrap().address, b.by_name("bot0").unwrap().address);
    }

    #[test]
    fn account_count_is_three_plus_bots() {
        let c = Config { bot_count: 5, ..Config::default() };
        assert_eq!(Accounts::from_config(&c).all().len(), 8);
    }

    #[test]
    fn addresses_are_unique() {
        let a = Accounts::from_config(&Config::default());
        let set: std::collections::HashSet<_> = a.all().iter().map(|x| x.address).collect();
        assert_eq!(set.len(), a.all().len());
    }
}
