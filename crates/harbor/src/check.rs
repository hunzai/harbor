//! The milestone 1 check: block cadence and signed transfers against a running node.
use crate::data;
use harbor_chain::tx::{self, Transfer};
use harbor_engine::RpcClient;
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};

const WEI_PER_HBR: u128 = 1_000_000_000_000_000_000;
const TRANSFERS: u64 = 5;
const SAMPLE_BLOCKS: usize = 11; // 10 intervals

#[derive(Debug, PartialEq)]
pub struct Stats {
    pub mean: f64,
    pub max: f64,
}

pub fn cadence_stats(intervals: &[f64]) -> Stats {
    let mean = intervals.iter().sum::<f64>() / intervals.len().max(1) as f64;
    Stats { mean, max: intervals.iter().cloned().fold(0.0, f64::max) }
}

/// Mean within 0.9-1.1 s and no gap of 1.5 s or more.
pub fn cadence_ok(s: &Stats) -> bool {
    (0.9..=1.1).contains(&s.mean) && s.max < 1.5
}

fn hex_u128(v: &Value) -> Result<u128, String> {
    u128::from_str_radix(v.as_str().ok_or("expected hex string")?.trim_start_matches("0x"), 16).map_err(|e| e.to_string())
}

fn rpc(c: &RpcClient, m: &str, p: Value) -> Result<Value, String> {
    c.call(m, p).map_err(|e| format!("{m}: {e}"))
}

fn check_cadence(c: &RpcClient) -> Result<Stats, String> {
    let mut last = hex_u128(&rpc(c, "eth_blockNumber", json!([]))?)?;
    let mut seen: Vec<Instant> = vec![];
    let deadline = Instant::now() + Duration::from_secs(30);
    while seen.len() < SAMPLE_BLOCKS {
        if Instant::now() > deadline {
            return Err(format!("only saw {} new blocks in 30 s; is `harbor up` running?", seen.len()));
        }
        let n = hex_u128(&rpc(c, "eth_blockNumber", json!([]))?)?;
        if n > last {
            seen.push(Instant::now());
            last = n;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let intervals: Vec<f64> = seen.windows(2).map(|w| (w[1] - w[0]).as_secs_f64()).collect();
    Ok(cadence_stats(&intervals))
}

fn check_transfers(c: &RpcClient, dir: &Path) -> Result<String, String> {
    let accounts = data::load_accounts(dir)?;
    let find = |n: &str| accounts.iter().find(|a| a.name == n).ok_or(format!("account {n} missing"));
    let (from, to) = (find("bot0")?, find("bot1")?);
    let (from_addr, to_addr) = (format!("0x{}", hex::encode(from.address)), format!("0x{}", hex::encode(to.address)));

    let chain_id = hex_u128(&rpc(c, "eth_chainId", json!([]))?)? as u64;
    let nonce0 = hex_u128(&rpc(c, "eth_getTransactionCount", json!([from_addr, "pending"]))?)? as u64;
    let bal = |addr: &str, at: &str| -> Result<u128, String> { hex_u128(&rpc(c, "eth_getBalance", json!([addr, at]))?) };
    let (from_before, to_before) = (bal(&from_addr, "latest")?, bal(&to_addr, "latest")?);

    let mut hashes = vec![];
    for i in 0..TRANSFERS {
        let t = Transfer {
            chain_id,
            nonce: nonce0 + i,
            to: to.address,
            value_wei: WEI_PER_HBR,
            max_priority_fee: 1_000_000_000,
            max_fee: 3_000_000_000,
            gas_limit: 21_000,
            data: vec![],
            create: false,
        };
        let raw = tx::sign(&t, &from.secret);
        let h = rpc(c, "eth_sendRawTransaction", json!([format!("0x{}", hex::encode(&raw))]))?;
        let expect = format!("0x{}", hex::encode(tx::tx_hash(&raw)));
        if h.as_str() != Some(&expect) {
            return Err(format!("node returned tx hash {h}, expected {expect}"));
        }
        hashes.push(expect);
    }

    let (mut last_block, mut gas_paid) = (0u128, 0u128);
    let deadline = Instant::now() + Duration::from_secs(30);
    for h in &hashes {
        let receipt = loop {
            let r = rpc(c, "eth_getTransactionReceipt", json!([h]))?;
            if !r.is_null() {
                break r;
            }
            if Instant::now() > deadline {
                return Err(format!("transaction {h} not mined within 30 s"));
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        if receipt["status"] != "0x1" {
            return Err(format!("transaction {h} failed: {}", receipt["status"]));
        }
        last_block = last_block.max(hex_u128(&receipt["blockNumber"])?);
        gas_paid += hex_u128(&receipt["gasUsed"])? * hex_u128(&receipt["effectiveGasPrice"])?;
    }

    let at = format!("{last_block:#x}");
    let (from_after, to_after) = (bal(&from_addr, &at)?, bal(&to_addr, &at)?);
    let moved = TRANSFERS as u128 * WEI_PER_HBR;
    if to_after != to_before + moved {
        return Err(format!("receiver balance changed by {} wei, expected {moved}", to_after as i128 - to_before as i128));
    }
    if from_after != from_before - moved - gas_paid {
        return Err("sender balance does not equal before - transfers - gas".into());
    }
    Ok(format!("{TRANSFERS} transfers of 1 HBR mined (last in block {last_block}), balances exact, gas paid {gas_paid} wei"))
}

pub fn run(http_url: &str, dir: &Path) -> Result<(), String> {
    let c = RpcClient::new(http_url, None);
    let mut failed = false;

    match check_cadence(&c) {
        Ok(s) if cadence_ok(&s) => println!("PASS cadence    mean {:.3} s, max {:.3} s over {} blocks", s.mean, s.max, SAMPLE_BLOCKS - 1),
        Ok(s) => {
            failed = true;
            println!("FAIL cadence    mean {:.3} s, max {:.3} s (need mean 0.9-1.1, max < 1.5)", s.mean, s.max);
        }
        Err(e) => {
            failed = true;
            println!("FAIL cadence    {e}");
        }
    }
    match check_transfers(&c, dir) {
        Ok(m) => println!("PASS transfers  {m}"),
        Err(e) => {
            failed = true;
            println!("FAIL transfers  {e}");
        }
    }
    if failed { Err("milestone 1 check failed".into()) } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cadence_stats_mean_and_max() {
        let s = cadence_stats(&[1.0, 1.2, 0.8]);
        assert!((s.mean - 1.0).abs() < 1e-9);
        assert_eq!(s.max, 1.2);
    }

    #[test]
    fn cadence_bounds() {
        assert!(cadence_ok(&Stats { mean: 1.0, max: 1.2 }));
        assert!(!cadence_ok(&Stats { mean: 1.2, max: 1.3 }), "mean too slow");
        assert!(!cadence_ok(&Stats { mean: 0.95, max: 1.6 }), "one stall");
        assert!(!cadence_ok(&Stats { mean: 0.5, max: 0.6 }), "too fast");
    }
}
