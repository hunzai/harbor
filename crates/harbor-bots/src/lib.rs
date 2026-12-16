//! Rule-based trading bots and a deterministic market simulation.
//!
//! Each asset has a hidden fair value that follows a seeded random walk. Bots trade around it:
//! informed bots see it, market makers quote around the visible mid, momentum bots follow the
//! last trades, noise bots trade at random. Orders are executed by the exchange rules
//! (`harbor_exchange::model`, which the compiled contract is tested against trade for trade),
//! in a seeded per-block order, so the same seed gives the same trade log hash.
use harbor_exchange::abi::keccak;
use harbor_exchange::model::{Fees, MarketCfg, Model, Trade};

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1)
    }
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545F4914F6CDD1D)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    /// Uniform in lo..=hi.
    pub fn range(&mut self, lo: i64, hi: i64) -> i64 {
        lo + self.below((hi - lo + 1) as u64) as i64
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    MarketMaker,
    Informed,
    Momentum,
    Noise,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::MarketMaker => "market-maker",
            Kind::Informed => "informed",
            Kind::Momentum => "momentum",
            Kind::Noise => "noise",
        }
    }
}

#[derive(Clone, Debug)]
pub struct BotConfig {
    pub seed: u64,
    pub blocks: u64,
    pub market_makers: usize,
    pub informed: usize,
    pub momentum: usize,
    pub noise: usize,
    pub start_tick: u32,
}

impl Default for BotConfig {
    fn default() -> Self {
        BotConfig { seed: 1, blocks: 600, market_makers: 3, informed: 2, momentum: 2, noise: 6, start_tick: 1000 }
    }
}

pub const MARKET: MarketCfg = MarketCfg { lot_size: 1_000_000_000_000_000, tick_size: 100_000_000_000_000, min_lots: 10, max_tick: 65_535 };
pub const FEES: Fees = Fees { taker_bps: 5, maker_bps: 1 };
pub const START_BASE: u128 = 10_000 * 1_000_000_000_000_000_000;
pub const START_QUOTE: u128 = 1_000_000 * 1_000_000_000_000_000_000;

#[derive(Clone, Debug)]
pub struct BotStats {
    pub kind: Kind,
    pub trades: u64,
    /// Mark-to-market profit in quote wei at the final fair value (negative = loss).
    pub pnl: i128,
}

/// One action a bot took, in execution order (so the exact flow can be replayed on the real contract).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    Place { block: u64, user: usize, is_buy: bool, tick: u32, lots: u64, ioc: bool },
    Cancel { block: u64, user: usize, id: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fill {
    pub block: u64,
    pub trade: Trade,
}

#[derive(Debug)]
pub struct Run {
    pub kinds: Vec<Kind>,
    pub ops: Vec<Op>,
    pub fills: Vec<Fill>,
    /// (block, hidden fair value in ticks, last trade tick or 0, best bid, best ask)
    pub series: Vec<(u64, u32, u32, u32, u32)>,
    pub stats: Vec<BotStats>,
    pub trade_log_hash: [u8; 32],
    pub final_book: (Vec<(u32, u64)>, Vec<(u32, u64)>),
    pub fees_quote: u128,
    pub rejected_orders: u64,
    /// Final free (base, quote) balance of every bot in the exchange ledger.
    pub final_free: Vec<(u128, u128)>,
}

fn clamp_tick(t: i64) -> u32 {
    t.clamp(1, MARKET.max_tick as i64) as u32
}

/// Hash of the trade log (every field of every fill, in order).
pub fn hash_fills(fills: &[Fill]) -> [u8; 32] {
    let mut buf = Vec::new();
    for f in fills {
        let t = &f.trade;
        buf.extend(f.block.to_be_bytes());
        buf.extend(t.maker_order.to_be_bytes());
        buf.extend(t.taker_order.to_be_bytes());
        buf.extend((t.maker as u64).to_be_bytes());
        buf.extend((t.taker as u64).to_be_bytes());
        buf.push(t.taker_is_buy as u8);
        buf.extend(t.tick.to_be_bytes());
        buf.extend(t.lots.to_be_bytes());
        buf.extend(t.taker_fee.to_be_bytes());
        buf.extend(t.maker_fee.to_be_bytes());
    }
    keccak(&buf)
}

pub fn simulate(cfg: &BotConfig) -> Run {
    let mut kinds = vec![];
    kinds.extend(std::iter::repeat(Kind::MarketMaker).take(cfg.market_makers));
    kinds.extend(std::iter::repeat(Kind::Informed).take(cfg.informed));
    kinds.extend(std::iter::repeat(Kind::Momentum).take(cfg.momentum));
    kinds.extend(std::iter::repeat(Kind::Noise).take(cfg.noise));
    let n = kinds.len();

    let mut model = Model::new(MARKET, FEES, n);
    for u in 0..n {
        model.deposit_base(u, START_BASE);
        model.deposit_quote(u, START_QUOTE);
    }
    let mut rng = Rng::new(cfg.seed);
    // fair value in milli-ticks so small steps are possible
    let mut fair_milli: i64 = cfg.start_tick as i64 * 1000;
    let mut last_trade: u32 = 0;
    let mut history: Vec<u32> = vec![cfg.start_tick];
    let (mut fills, mut series, mut ops) = (vec![], vec![], vec![]);
    let mut counts = vec![0u64; n];
    let mut rejected = 0u64;

    for block in 1..=cfg.blocks {
        // fair value: bounded random walk with occasional jumps
        let step = if rng.below(40) == 0 { rng.range(-6000, 6000) } else { rng.range(-700, 700) };
        fair_milli = (fair_milli + step).clamp(300_000, 3_000_000);
        let fair = (fair_milli / 1000) as u32;

        // seeded, per-block action order
        let mut order: Vec<usize> = (0..n).collect();
        for i in (1..n).rev() {
            order.swap(i, rng.below(i as u64 + 1) as usize);
        }

        for &u in &order {
            let (bb, ba) = (model.best_bid(), model.best_ask());
            let mid = match (bb, ba) {
                (0, 0) => if last_trade != 0 { last_trade } else { cfg.start_tick },
                (b, 0) => b,
                (0, a) => a,
                (b, a) => (b + a) / 2,
            };
            if kinds[u] == Kind::MarketMaker {
                let mine: Vec<u64> = model.orders().filter(|o| o.owner == u).map(|o| o.id).collect();
                for id in mine {
                    if model.cancel(u, id).is_ok() {
                        ops.push(Op::Cancel { block, user: u, id });
                    }
                }
            }
            let mut place = |model: &mut Model, is_buy: bool, tick: i64, lots: u64, ioc: bool, counts: &mut Vec<u64>| {
                let tick = clamp_tick(tick);
                ops.push(Op::Place { block, user: u, is_buy, tick, lots, ioc });
                match model.place(u, is_buy, tick, lots, ioc) {
                    Ok(p) => {
                        for t in p.trades {
                            counts[u] += 1;
                            counts[t.maker] += 1;
                            fills.push(Fill { block, trade: t });
                        }
                    }
                    Err(_) => rejected += 1,
                }
            };
            match kinds[u] {
                Kind::MarketMaker => {
                    // quotes were refreshed (old ones cancelled) before this point; post a bid and an ask
                    let spread = 3 + rng.below(4) as i64;
                    let lots = 20 + rng.below(30);
                    place(&mut model, true, mid as i64 - spread, lots, false, &mut counts);
                    place(&mut model, false, mid as i64 + spread, lots, false, &mut counts);
                }
                Kind::Informed => {
                    let seen = fair as i64 + rng.range(-1, 1);
                    let lots = 10 + rng.below(25);
                    if ba != 0 && seen > ba as i64 + 1 {
                        place(&mut model, true, seen, lots, true, &mut counts);
                    } else if bb != 0 && seen < bb as i64 - 1 {
                        place(&mut model, false, seen, lots, true, &mut counts);
                    }
                }
                Kind::Momentum => {
                    let look = history.len().saturating_sub(12);
                    let past = history[look] as i64;
                    let now = *history.last().unwrap() as i64;
                    let lots = 10 + rng.below(20);
                    if now > past + 4 {
                        place(&mut model, true, now + 6, lots, true, &mut counts);
                    } else if now < past - 4 {
                        place(&mut model, false, now - 6, lots, true, &mut counts);
                    }
                }
                Kind::Noise => {
                    if rng.below(2) == 0 {
                        let is_buy = rng.below(2) == 0;
                        let off = rng.range(-8, 8);
                        let lots = 10 + rng.below(30);
                        place(&mut model, is_buy, mid as i64 + off, lots, rng.below(2) == 0, &mut counts);
                    }
                }
            }
        }
        if let Some(f) = fills.iter().rev().find(|f| f.block == block) {
            last_trade = f.trade.tick;
        }
        history.push(if last_trade != 0 { last_trade } else { cfg.start_tick });
        series.push((block, fair, last_trade, model.best_bid(), model.best_ask()));
    }

    let fair_final = (fair_milli / 1000) as u128;
    let tick_value = MARKET.tick_size; // quote wei per lot per tick
    let lot = MARKET.lot_size;
    // value one base wei at the final fair value: fair * tick_size / lot_size quote wei
    let value = |base: u128, quote: u128| -> i128 {
        // floor(base * fair * tick_value / lot) without overflowing u128: base * fair * tick_value can
        // reach ~1e41 (u128 max is ~3.4e38), so split base into whole lots and a remainder below one lot.
        let per_lot = fair_final * tick_value;
        let base_val = (base / lot)
            .checked_mul(per_lot)
            .and_then(|whole| whole.checked_add((base % lot) * per_lot / lot))
            .expect("portfolio value exceeds u128");
        i128::try_from(base_val + quote).expect("portfolio value exceeds i128")
    };
    let (locked_base, locked_quote) = {
        let mut per = vec![(0u128, 0u128); n];
        for o in model.orders() {
            if o.is_buy {
                per[o.owner].1 += o.locked;
            } else {
                per[o.owner].0 += o.locked;
            }
        }
        per
    }
    .into_iter()
    .fold((vec![], vec![]), |(mut b, mut q), (x, y)| {
        b.push(x);
        q.push(y);
        (b, q)
    });
    let stats = (0..n)
        .map(|u| BotStats {
            kind: kinds[u],
            trades: counts[u],
            pnl: value(model.free_base[u] + locked_base[u], model.free_quote[u] + locked_quote[u]) - value(START_BASE, START_QUOTE),
        })
        .collect();

    let agg = |side: &std::collections::BTreeMap<u32, std::collections::VecDeque<harbor_exchange::model::Order>>| -> Vec<(u32, u64)> {
        side.iter().map(|(t, q)| (*t, q.iter().map(|o| o.lots).sum())).collect()
    };
    Run {
        trade_log_hash: hash_fills(&fills),
        final_book: (agg(&model.bids), agg(&model.asks)),
        fees_quote: model.fees_quote,
        rejected_orders: rejected,
        final_free: (0..n).map(|u| (model.free_base[u], model.free_quote[u])).collect(),
        kinds,
        ops,
        fills,
        series,
        stats,
    }
}

/// Total profit per bot kind.
pub fn pnl_by_kind(run: &Run) -> Vec<(Kind, i128, u64)> {
    [Kind::MarketMaker, Kind::Informed, Kind::Momentum, Kind::Noise]
        .into_iter()
        .map(|k| {
            let (pnl, trades) = run.stats.iter().filter(|s| s.kind == k).fold((0i128, 0u64), |(p, t), s| (p + s.pnl, t + s.trades));
            (k, pnl, trades)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_seed_same_trade_log_hash_and_different_seed_differs() {
        let a = simulate(&BotConfig { seed: 7, blocks: 200, ..Default::default() });
        let b = simulate(&BotConfig { seed: 7, blocks: 200, ..Default::default() });
        let c = simulate(&BotConfig { seed: 8, blocks: 200, ..Default::default() });
        assert_eq!(a.trade_log_hash, b.trade_log_hash);
        assert_eq!(a.fills, b.fills);
        assert_ne!(a.trade_log_hash, c.trade_log_hash);
        assert!(a.fills.len() > 50, "bots should trade: {}", a.fills.len());
    }

    #[test]
    fn value_is_conserved_except_for_fees() {
        // trades only move value between bots, so at any fixed mark price the bots' profits and
        // losses sum to exactly minus the fees paid to the exchange
        let r = simulate(&BotConfig { seed: 3, blocks: 300, ..Default::default() });
        let total: i128 = r.stats.iter().map(|s| s.pnl).sum();
        assert!(r.fees_quote > 0);
        assert_eq!(total, -(r.fees_quote as i128));
    }

    #[test]
    fn informed_bots_beat_noise_bots_across_seeds() {
        let (mut informed, mut noise) = (0i128, 0i128);
        for seed in 1..=6 {
            let r = simulate(&BotConfig { seed, blocks: 800, ..Default::default() });
            let by = pnl_by_kind(&r);
            informed += by.iter().find(|(k, ..)| *k == Kind::Informed).unwrap().1;
            noise += by.iter().find(|(k, ..)| *k == Kind::Noise).unwrap().1;
        }
        assert!(informed > noise, "informed {informed} should out-earn noise {noise}");
    }

    #[test]
    fn book_never_stays_crossed() {
        let r = simulate(&BotConfig { seed: 11, blocks: 400, ..Default::default() });
        for (_, _, _, bb, ba) in &r.series {
            assert!(*bb == 0 || *ba == 0 || bb < ba, "crossed book {bb} >= {ba}");
        }
    }
}
