//! Reference matcher: a plain-Rust model of `contracts/src/Exchange.sol` for ONE market.
//! It follows the same rules and the same integer arithmetic, so the randomized test can
//! demand trade-for-trade and balance-for-balance equality with the compiled contract.
//!
//! Users are small integers (index into the balance tables).
use std::collections::{BTreeMap, VecDeque};

pub const MAX_STEPS: usize = 32;
pub const MAX_OPEN: usize = 16;
const BPS: u128 = 10_000;

#[derive(Clone, Copy, Debug)]
pub struct MarketCfg {
    pub lot_size: u128,
    pub tick_size: u128,
    pub min_lots: u64,
    pub max_tick: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Fees {
    pub taker_bps: u128,
    pub maker_bps: u128,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trade {
    pub maker_order: u64,
    pub taker_order: u64,
    pub maker: usize,
    pub taker: usize,
    pub taker_is_buy: bool,
    pub tick: u32,
    pub lots: u64,
    pub taker_fee: u128,
    pub maker_fee: u128,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Order {
    pub id: u64,
    pub owner: usize,
    pub is_buy: bool,
    pub tick: u32,
    pub lots: u64,
    pub locked: u128,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    pub id: u64,
    pub filled: u64,
    pub resting: bool,
    pub trades: Vec<Trade>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Revert {
    Tick,
    MinSize,
    Free,
    OpenOrders,
    NotYours,
}

#[derive(Clone, Debug)]
pub struct Model {
    pub cfg: MarketCfg,
    pub fees: Fees,
    pub free_base: Vec<u128>,
    pub free_quote: Vec<u128>,
    pub fees_quote: u128,
    pub next_id: u64,
    pub open: Vec<usize>,
    pub bids: BTreeMap<u32, VecDeque<Order>>,
    pub asks: BTreeMap<u32, VecDeque<Order>>,
}

impl Model {
    pub fn new(cfg: MarketCfg, fees: Fees, users: usize) -> Self {
        Model {
            cfg,
            fees,
            free_base: vec![0; users],
            free_quote: vec![0; users],
            fees_quote: 0,
            next_id: 1,
            open: vec![0; users],
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
        }
    }

    pub fn deposit_base(&mut self, u: usize, a: u128) {
        self.free_base[u] += a;
    }
    pub fn deposit_quote(&mut self, u: usize, a: u128) {
        self.free_quote[u] += a;
    }

    pub fn best_bid(&self) -> u32 {
        self.bids.keys().next_back().copied().unwrap_or(0)
    }
    pub fn best_ask(&self) -> u32 {
        self.asks.keys().next().copied().unwrap_or(0)
    }

    /// All open orders (any order), for invariant checks.
    pub fn orders(&self) -> impl Iterator<Item = &Order> {
        self.bids.values().chain(self.asks.values()).flat_map(|q| q.iter())
    }

    pub fn find(&self, id: u64) -> Option<&Order> {
        self.orders().find(|o| o.id == id)
    }

    /// Place an order. On a revert the model is left unchanged.
    pub fn place(&mut self, u: usize, is_buy: bool, tick: u32, lots: u64, ioc: bool) -> Result<Placed, Revert> {
        let mut next = self.clone();
        let r = next.place_inner(u, is_buy, tick, lots, ioc)?;
        *self = next;
        Ok(r)
    }

    fn place_inner(&mut self, u: usize, is_buy: bool, tick: u32, lots: u64, ioc: bool) -> Result<Placed, Revert> {
        let c = self.cfg;
        if tick < 1 || tick > c.max_tick {
            return Err(Revert::Tick);
        }
        if lots < c.min_lots {
            return Err(Revert::MinSize);
        }
        let mut locked: u128 = if is_buy {
            let l = (lots as u128 * tick as u128 * c.tick_size * (BPS + self.fees.taker_bps)).div_ceil(BPS);
            if self.free_quote[u] < l {
                return Err(Revert::Free);
            }
            self.free_quote[u] -= l;
            l
        } else {
            let l = lots as u128 * c.lot_size;
            if self.free_base[u] < l {
                return Err(Revert::Free);
            }
            self.free_base[u] -= l;
            l
        };

        let id = self.next_id;
        self.next_id += 1;
        let mut rem = lots;
        let mut steps = 0;
        let mut trades = Vec::new();
        while rem > 0 && steps < MAX_STEPS {
            let bt = if is_buy { self.best_ask() } else { self.best_bid() };
            if bt == 0 || (if is_buy { bt > tick } else { bt < tick }) {
                break;
            }
            steps += 1;
            let side = if is_buy { &self.asks } else { &self.bids };
            let maker = side[&bt].front().unwrap().clone();
            if maker.owner == u {
                self.remove(maker.id);
                continue;
            }
            let q = rem.min(maker.lots);
            let notional = q as u128 * bt as u128 * c.tick_size;
            let base_amt = q as u128 * c.lot_size;
            let tf = notional * self.fees.taker_bps / BPS;
            let mf = notional * self.fees.maker_bps / BPS;
            if is_buy {
                locked -= notional + tf;
                self.free_quote[maker.owner] += notional - mf;
                self.free_base[u] += base_amt;
            } else {
                locked -= base_amt;
                self.free_base[maker.owner] += base_amt;
                self.free_quote[u] += notional - tf;
            }
            // maker bookkeeping
            {
                let side = if is_buy { &mut self.asks } else { &mut self.bids };
                let m = side.get_mut(&bt).unwrap().front_mut().unwrap();
                m.locked -= if is_buy { base_amt } else { notional + mf };
                m.lots -= q;
            }
            self.fees_quote += tf + mf;
            trades.push(Trade {
                maker_order: maker.id,
                taker_order: id,
                maker: maker.owner,
                taker: u,
                taker_is_buy: is_buy,
                tick: bt,
                lots: q,
                taker_fee: tf,
                maker_fee: mf,
            });
            rem -= q;
            if self.find(maker.id).unwrap().lots == 0 {
                self.remove(maker.id);
            }
        }
        let filled = lots - rem;

        let mut resting = false;
        if rem > 0 {
            let bt2 = if is_buy { self.best_ask() } else { self.best_bid() };
            let crossing = bt2 != 0 && (if is_buy { bt2 <= tick } else { bt2 >= tick });
            if ioc || crossing {
                self.credit(is_buy, u, locked);
            } else {
                if self.open[u] >= MAX_OPEN {
                    return Err(Revert::OpenOrders);
                }
                let o = Order { id, owner: u, is_buy, tick, lots: rem, locked };
                let side = if is_buy { &mut self.bids } else { &mut self.asks };
                side.entry(tick).or_default().push_back(o);
                self.open[u] += 1;
                resting = true;
            }
        } else if locked > 0 {
            self.credit(is_buy, u, locked);
        }
        Ok(Placed { id, filled, resting, trades })
    }

    pub fn cancel(&mut self, u: usize, id: u64) -> Result<(), Revert> {
        match self.find(id) {
            Some(o) if o.owner == u => {
                self.remove(id);
                Ok(())
            }
            _ => Err(Revert::NotYours),
        }
    }

    fn credit(&mut self, is_buy: bool, u: usize, amount: u128) {
        if is_buy {
            self.free_quote[u] += amount;
        } else {
            self.free_base[u] += amount;
        }
    }

    /// Unlink an order, refund its locked funds, drop empty levels.
    fn remove(&mut self, id: u64) {
        let o = self.find(id).unwrap().clone();
        let side = if o.is_buy { &mut self.bids } else { &mut self.asks };
        let level = side.get_mut(&o.tick).unwrap();
        level.retain(|x| x.id != id);
        if level.is_empty() {
            side.remove(&o.tick);
        }
        self.credit(o.is_buy, o.owner, o.locked);
        self.open[o.owner] -= 1;
    }

    /// Total base and quote held by open orders.
    pub fn locked_totals(&self) -> (u128, u128) {
        let mut base = 0;
        let mut quote = 0;
        for o in self.orders() {
            if o.is_buy {
                quote += o.locked;
            } else {
                base += o.locked;
            }
        }
        (base, quote)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> Model {
        let mut m = Model::new(
            MarketCfg { lot_size: 1_000, tick_size: 10, min_lots: 1, max_tick: 1000 },
            Fees { taker_bps: 5, maker_bps: 1 },
            4,
        );
        for u in 0..4 {
            m.deposit_base(u, 1_000_000);
            m.deposit_quote(u, 100_000_000);
        }
        m
    }

    #[test]
    fn resting_then_cross_fills_at_maker_price_with_fees() {
        let mut m = model();
        let a = m.place(0, false, 100, 10, false).unwrap();
        assert!(a.resting && a.filled == 0);
        // buyer limit 105 crosses ask at 100: trade at the maker price 100
        let b = m.place(1, true, 105, 4, false).unwrap();
        assert_eq!(b.filled, 4);
        assert!(!b.resting);
        let t = &b.trades[0];
        assert_eq!((t.tick, t.lots), (100, 4));
        let notional = 4 * 100 * 10; // 4000
        assert_eq!(t.taker_fee, notional * 5 / 10_000); // 2
        assert_eq!(t.maker_fee, notional / 10_000); // 0 (floor)
        // buyer paid notional + taker fee, got 4 lots of base; seller got notional - maker fee
        assert_eq!(m.free_base[1], 1_000_000 + 4_000);
        assert_eq!(m.free_quote[1], 100_000_000 - 4_000 - 2);
        assert_eq!(m.free_quote[0], 100_000_000 + 4_000);
        // 6 lots still resting for seller
        assert_eq!(m.find(a.id).unwrap().lots, 6);
    }

    #[test]
    fn price_time_priority_at_one_level() {
        let mut m = model();
        let first = m.place(0, false, 100, 3, false).unwrap().id;
        let second = m.place(2, false, 100, 3, false).unwrap().id;
        let t = m.place(1, true, 100, 4, true).unwrap();
        assert_eq!(t.trades.len(), 2);
        assert_eq!((t.trades[0].maker_order, t.trades[0].lots), (first, 3));
        assert_eq!((t.trades[1].maker_order, t.trades[1].lots), (second, 1));
    }

    #[test]
    fn better_price_first() {
        let mut m = model();
        m.place(0, false, 102, 2, false).unwrap();
        m.place(2, false, 100, 2, false).unwrap();
        let t = m.place(1, true, 110, 3, true).unwrap();
        assert_eq!(t.trades[0].tick, 100);
        assert_eq!(t.trades[1].tick, 102);
    }

    #[test]
    fn ioc_remainder_is_refunded() {
        let mut m = model();
        let q0 = m.free_quote[1];
        m.place(0, false, 100, 2, false).unwrap();
        let t = m.place(1, true, 100, 5, true).unwrap();
        assert_eq!((t.filled, t.resting), (2, false));
        assert_eq!(m.open[1], 0);
        // only paid for 2 lots (+ fee), the rest of the lock came back
        assert_eq!(q0 - m.free_quote[1], 2 * 100 * 10 + 1);
    }

    #[test]
    fn self_trade_cancels_the_resting_order() {
        let mut m = model();
        let a = m.place(0, false, 100, 2, false).unwrap().id;
        let t = m.place(0, true, 100, 2, false).unwrap();
        assert!(t.trades.is_empty());
        assert!(t.resting, "buy rests after the self ask was cancelled");
        assert!(m.find(a).is_none());
        assert_eq!(m.free_base[0], 1_000_000);
    }

    #[test]
    fn validation_reverts_leave_state_alone() {
        let mut m = model();
        assert_eq!(m.place(0, true, 0, 1, false).unwrap_err(), Revert::Tick);
        assert_eq!(m.place(0, true, 1001, 1, false).unwrap_err(), Revert::Tick);
        assert_eq!(m.place(0, true, 10, 0, false).unwrap_err(), Revert::MinSize);
        assert_eq!(m.place(0, false, 10, 10_000_000, false).unwrap_err(), Revert::Free);
        assert_eq!(m.next_id, 1);
        assert_eq!(m.cancel(1, 99).unwrap_err(), Revert::NotYours);
    }

    #[test]
    fn open_order_limit_reverts_the_whole_order() {
        let mut m = model();
        for i in 0..MAX_OPEN {
            m.place(0, true, 10 + i as u32, 1, false).unwrap();
        }
        let before = m.free_quote[0];
        assert_eq!(m.place(0, true, 50, 1, false).unwrap_err(), Revert::OpenOrders);
        assert_eq!(m.free_quote[0], before);
    }

    #[test]
    fn step_cap_cancels_the_remainder_instead_of_resting_crossed() {
        let mut m = model();
        // 40 one-lot asks from 4 users at 100..139: more than MAX_STEPS
        for i in 0..40u32 {
            let u = 1 + (i as usize % 3);
            if m.open[u] < MAX_OPEN {
                m.place(u, false, 100 + i, 1, false).unwrap();
            }
        }
        let asks_before: usize = m.orders().filter(|o| !o.is_buy).count();
        let t = m.place(0, true, 500, 40, false).unwrap();
        assert!(!t.resting);
        assert_eq!(t.filled as usize, asks_before.min(MAX_STEPS));
        assert!(m.best_bid() == 0 || m.best_ask() == 0 || m.best_bid() < m.best_ask());
    }

    #[test]
    fn value_is_conserved() {
        let mut m = model();
        let total0: u128 = m.free_quote.iter().sum::<u128>();
        m.place(0, false, 100, 10, false).unwrap();
        m.place(1, true, 100, 6, false).unwrap();
        m.place(2, true, 99, 5, false).unwrap();
        let (_, q_locked) = m.locked_totals();
        assert_eq!(m.free_quote.iter().sum::<u128>() + q_locked + m.fees_quote, total0);
    }
}
