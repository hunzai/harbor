use crate::{accounts::Accounts, config::Config};
use serde_json::{json, Map, Value};

/// 1,000,000 HBR in wei, given to every account at genesis.
pub const FUNDING_WEI: u128 = 1_000_000 * 1_000_000_000_000_000_000;
pub const GAS_LIMIT: u64 = 30_000_000;
pub const INITIAL_BASE_FEE: u64 = 1_000_000_000;

/// geth-style genesis that reth reads with `--chain`. Post-merge with Cancun from block 0,
/// so the Engine API works without any beacon client. Output is byte-stable for a config.
pub fn build(cfg: &Config, accounts: &Accounts) -> String {
    let mut alloc = Map::new();
    for a in accounts.all() {
        alloc.insert(
            format!("0x{}", hex::encode(a.address)),
            json!({ "balance": format!("{:#x}", FUNDING_WEI) }),
        );
    }
    let genesis = json!({
        "config": {
            "chainId": cfg.chain_id,
            "homesteadBlock": 0, "eip150Block": 0, "eip155Block": 0, "eip158Block": 0,
            "byzantiumBlock": 0, "constantinopleBlock": 0, "petersburgBlock": 0,
            "istanbulBlock": 0, "berlinBlock": 0, "londonBlock": 0,
            "terminalTotalDifficulty": 0,
            "terminalTotalDifficultyPassed": true,
            "shanghaiTime": 0,
            "cancunTime": 0,
            "blobSchedule": { "cancun": { "target": 3, "max": 6, "baseFeeUpdateFraction": 3338477 } }
        },
        "nonce": "0x0",
        "timestamp": format!("{:#x}", cfg.genesis_timestamp),
        "extraData": format!("0x{}", hex::encode("harbor")),
        "gasLimit": format!("{:#x}", GAS_LIMIT),
        "difficulty": "0x0",
        "mixHash": format!("0x{}", "00".repeat(32)),
        "coinbase": format!("0x{}", "00".repeat(20)),
        "baseFeePerGas": format!("{:#x}", INITIAL_BASE_FEE),
        "excessBlobGas": "0x0",
        "blobGasUsed": "0x0",
        "alloc": Value::Object(alloc),
    });
    serde_json::to_string_pretty(&genesis).expect("serializable")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gen(cfg: &Config) -> String {
        build(cfg, &Accounts::from_config(cfg))
    }

    #[test]
    fn genesis_is_byte_identical_for_same_seed() {
        assert_eq!(gen(&Config::default()), gen(&Config::default()));
    }

    #[test]
    fn genesis_differs_for_different_seed() {
        let other = Config { seed: "x".into(), ..Config::default() };
        assert_ne!(gen(&Config::default()), gen(&other));
    }

    #[test]
    fn genesis_funds_every_account_with_1m_hbr() {
        let v: Value = serde_json::from_str(&gen(&Config::default())).unwrap();
        let alloc = v["alloc"].as_object().unwrap();
        assert_eq!(alloc.len(), 19);
        for (_, acct) in alloc {
            assert_eq!(acct["balance"], "0xd3c21bcecceda1000000");
        }
    }

    #[test]
    fn genesis_has_cancun_at_zero_and_chain_id() {
        let v: Value = serde_json::from_str(&gen(&Config::default())).unwrap();
        assert_eq!(v["config"]["chainId"], 77001);
        assert_eq!(v["config"]["cancunTime"], 0);
        assert_eq!(v["config"]["terminalTotalDifficulty"], 0);
        assert!(v["config"].get("pragueTime").is_none());
        assert_eq!(v["gasLimit"], "0x1c9c380");
    }
}
