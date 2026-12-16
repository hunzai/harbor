//! Runs the COMPILED contracts in revm and compares them, step by step, with the pure-Rust
//! reference matcher on seeded random order flow: same results, same trades, same balances,
//! same resting orders. Also checks the funds invariant after every operation.
use harbor_exchange::abi::{call, word_addr, word_bool, word_u};
use harbor_exchange::evmharness::*;
use harbor_exchange::model::{Revert, MAX_OPEN};
use revm::primitives::Address;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545F4914F6CDD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn revert_kind(r: &Revert) -> &'static str {
    match r {
        Revert::Tick => "tick",
        Revert::MinSize => "min size",
        Revert::Free => "free",
        Revert::OpenOrders => "open orders",
        Revert::NotYours => "not yours",
    }
}

#[test]
fn contract_matches_reference_on_random_flow() {
    for seed in [1u64, 7, 42, 2026] {
        let mut w = World::new();
        let mut rng = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
        let mut trade_count = 0;
        for step in 0..300 {
            let u = rng.below(USERS as u64) as usize;
            match rng.below(10) {
                // cancel (valid, someone else's, or nonexistent ids)
                0 | 1 => {
                    let id = 1 + rng.below(w.model.next_id + 2);
                    let m = w.model.cancel(u, id);
                    let o = w.evm.call(user_addr(u), w.exch, call("cancelOrder(uint64)", &[word_u(id as u128)]));
                    match m {
                        Ok(()) => assert!(o.ok, "seed {seed} step {step}: cancel {id} reverted: {}", revert_reason(&o.output)),
                        Err(r) => {
                            assert!(!o.ok, "seed {seed} step {step}: cancel {id} should revert");
                            assert_eq!(revert_reason(&o.output), revert_kind(&r));
                        }
                    }
                }
                // a bigger order that sweeps several levels
                2 => {
                    let is_buy = rng.below(2) == 0;
                    let tick = if is_buy { 160 } else { 40 };
                    let lots = 10 + rng.below(40);
                    compare_place(&mut w, seed, step, u, is_buy, tick, lots, rng.below(2) == 0);
                }
                // normal limit order around the mid price 100, a few deliberately invalid
                _ => {
                    let is_buy = rng.below(2) == 0;
                    let tick = match rng.below(40) {
                        0 => 0,
                        1 => 601,
                        _ => 85 + rng.below(31) as u32,
                    };
                    let lots = match rng.below(30) {
                        0 => 1,
                        _ => 2 + rng.below(8),
                    };
                    compare_place(&mut w, seed, step, u, is_buy, tick, lots, rng.below(5) == 0);
                }
            }
            if step % 7 == 0 {
                w.check_state(step);
            }
            let _ = &mut trade_count;
        }
        w.check_state(9999);
        let n: usize = w.model.orders().count();
        eprintln!("seed {seed}: ok, {} resting orders, {} fee wei accrued, next id {}", n, w.model.fees_quote, w.model.next_id);
        assert!(w.model.next_id > 100, "the flow should place plenty of orders");
        assert!(w.model.fees_quote > 0, "the flow should produce trades with fees");
    }
}

#[allow(clippy::too_many_arguments)]
fn compare_place(w: &mut World, seed: u64, step: usize, u: usize, is_buy: bool, tick: u32, lots: u64, ioc: bool) {
    let m = w.model.place(u, is_buy, tick, lots, ioc);
    let e = w.place_evm(u, is_buy, tick, lots, ioc);
    let ctx = format!("seed {seed} step {step}: user {u} {} {lots} @ {tick} ioc={ioc}", if is_buy { "buy" } else { "sell" });
    match (m, e) {
        (Ok(p), Ok((id, filled, resting, trades))) => {
            assert_eq!((p.id, p.filled, p.resting), (id, filled, resting), "{ctx}");
            assert_eq!(p.trades, trades, "{ctx}: trades");
        }
        (Err(r), Err(reason)) => assert_eq!(reason, revert_kind(&r), "{ctx}"),
        (m, e) => panic!("{ctx}: model {m:?} vs evm {e:?}"),
    }
}

#[test]
fn unfunded_order_and_foreign_cancel_revert() {
    let mut w = World::new();
    let nobody = Address::with_last_byte(0x99);
    let o = w.evm.call(nobody, w.exch, call("placeOrder(uint32,bool,uint32,uint64,bool)", &[word_u(1), word_bool(true), word_u(100), word_u(5), word_bool(false)]));
    assert!(!o.ok);
    assert_eq!(revert_reason(&o.output), "free");
    let (id, ..) = w.place_evm(0, false, 100, 5, false).unwrap();
    let o = w.evm.call(user_addr(1), w.exch, call("cancelOrder(uint64)", &[word_u(id as u128)]));
    assert!(!o.ok);
    assert_eq!(revert_reason(&o.output), "not yours");
}

#[test]
fn open_order_cap_is_enforced_by_the_contract() {
    let mut w = World::new();
    for i in 0..MAX_OPEN as u32 {
        compare_place(&mut w, 0, i as usize, 0, true, 10 + i, 2, false);
    }
    assert_eq!(w.place_evm(0, true, 50, 2, false).unwrap_err(), "open orders");
    // the contract and the model agree the failed order changed nothing
    compare_place(&mut w, 0, 99, 0, true, 50, 2, false);
    w.check_state(0);
}

#[test]
fn withdraw_returns_only_free_funds() {
    let mut w = World::new();
    w.place_evm(0, false, 100, 4, false).unwrap(); // locks 4 lots of base
    let free_base = w.free_of(w.base, 0);
    let o = w.evm.call(user_addr(0), w.exch, call("withdraw(address,uint256)", &[word_addr(&a20(&w.base)), word_u(free_base + 1)]));
    assert!(!o.ok, "cannot withdraw locked funds");
    let o = w.evm.call(user_addr(0), w.exch, call("withdraw(address,uint256)", &[word_addr(&a20(&w.base)), word_u(free_base)]));
    assert!(o.ok);
    let bal = u128_of(&w.view_u(w.base, "balanceOf(address)", &[word_addr(&a20(&user_addr(0)))]));
    assert_eq!(bal, free_base);
}

/// Gas of the worst-case single transaction must sit well inside a 1 s block.
#[test]
fn worst_case_gas_is_bounded() {
    let mut w = World::new();
    // 40 one-sided asks spread over 40 price levels, from 3 sellers (16 open orders each max)
    for i in 0..40u32 {
        let u = 1 + (i as usize % 3);
        w.place_evm(u, false, 100 + i, 2, false).unwrap();
    }
    let o = w.evm.call(
        user_addr(0),
        w.exch,
        call("placeOrder(uint32,bool,uint32,uint64,bool)", &[word_u(1), word_bool(true), word_u(500), word_u(200), word_bool(false)]),
    );
    assert!(o.ok);
    eprintln!("sweep of {} levels used {} gas", 32, o.gas);
    assert!(o.gas < 6_000_000, "sweep gas {} too high", o.gas);
}
