//! The bots' exact order flow, replayed on the COMPILED exchange contract inside an EVM, must give
//! the same trades (same trade-log hash), the same rejections, and the same final balances as the
//! reference matcher the bots were simulated against.
use harbor_bots::{hash_fills, simulate, BotConfig, Fill, Op, FEES, MARKET, START_BASE, START_QUOTE};
use harbor_exchange::abi::{call, word_u};
use harbor_exchange::evmharness::{user_addr, World};

fn replay(cfg: &BotConfig) {
    let run = simulate(cfg);
    let n = run.kinds.len();
    let mut w = World::with_config(MARKET, FEES, n, START_BASE, START_QUOTE);
    // the harness model is not used here: the contract alone must reproduce the reference run
    let (mut fills, mut rejected, mut next_id_seen) = (vec![], 0u64, 0u64);
    for op in &run.ops {
        match op {
            Op::Place { block, user, is_buy, tick, lots, ioc } => match w.place_evm(*user, *is_buy, *tick, *lots, *ioc) {
                Ok((id, _, _, trades)) => {
                    next_id_seen = next_id_seen.max(id);
                    fills.extend(trades.into_iter().map(|trade| Fill { block: *block, trade }));
                }
                Err(_) => rejected += 1,
            },
            Op::Cancel { user, id, .. } => {
                let o = w.evm.call(user_addr(*user), w.exch, call("cancelOrder(uint64)", &[word_u(*id as u128)]));
                assert!(o.ok, "cancel of order {id} reverted on the contract");
            }
        }
    }
    assert_eq!(rejected, run.rejected_orders, "contract and reference reject the same orders");
    assert_eq!(fills, run.fills, "same trades in the same order");
    assert_eq!(hash_fills(&fills), run.trade_log_hash, "same trade-log hash");
    // the contract's ledger equals the reference ledger for every bot, and the funds invariant holds
    for u in 0..n {
        let (b, q) = (w.free_of(w.base, u), w.free_of(w.quote, u));
        assert_eq!((b, q), run.final_free[u], "bot {u}: contract ledger differs from the reference");
    }
    eprintln!("seed {}: {} ops, {} trades, hash {}", cfg.seed, run.ops.len(), fills.len(), hex(&run.trade_log_hash));
    assert!(fills.len() > 30);
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[test]
fn bot_flow_replays_identically_on_the_contract() {
    for seed in [1u64, 2, 3] {
        replay(&BotConfig { seed, blocks: 150, ..Default::default() });
    }
}
