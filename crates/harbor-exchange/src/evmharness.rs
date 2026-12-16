//! Test harness: run the COMPILED contracts inside revm (an in-process EVM) next to the
//! pure-Rust reference matcher. Used by the differential tests here and by the bot replay test.
use crate::abi::{call, keccak, token_ctor_args, word_addr, word_bool, word_u};
use crate::artifacts::{exchange_creation, token_creation};
use crate::events;
use crate::model::{Fees, MarketCfg, Model, Trade};
use revm::{
    context::TxEnv,
    context_interface::result::ExecutionResult,
    database::InMemoryDB,
    primitives::{Address, Bytes, TxKind},
    Context, ExecuteCommitEvm, MainBuilder, MainContext,
};
use std::collections::HashMap;

pub const USERS: usize = 5;
const GAS: u64 = 12_000_000;

pub struct Evm {
    pub evm: revm::handler::MainnetEvm<revm::handler::MainnetContext<InMemoryDB>>,
    pub nonces: HashMap<Address, u64>,
}

pub struct Outcome {
    pub ok: bool,
    pub output: Vec<u8>,
    pub logs: Vec<(Vec<[u8; 32]>, Vec<u8>)>,
    pub gas: u64,
}

impl Evm {
    pub fn new() -> Self {
        let ctx = Context::mainnet().with_db(InMemoryDB::default());
        Evm { evm: ctx.build_mainnet(), nonces: HashMap::new() }
    }

    pub fn tx(&mut self, from: Address, kind: TxKind, data: Vec<u8>) -> Outcome {
        let nonce = self.nonces.entry(from).or_insert(0);
        let tx = TxEnv::builder()
            .caller(from)
            .kind(kind)
            .data(Bytes::from(data))
            .nonce(*nonce)
            .gas_limit(GAS)
            .gas_price(0)
            .build()
            .unwrap();
        *nonce += 1;
        match self.evm.transact_commit(tx).expect("evm infrastructure error") {
            ExecutionResult::Success { output, logs, gas, .. } => Outcome {
                ok: true,
                output: output.data().to_vec(),
                logs: logs
                    .iter()
                    .map(|l| (l.data.topics().iter().map(|t| t.0).collect(), l.data.data.to_vec()))
                    .collect(),
                gas: gas.tx_gas_used(),
            },
            ExecutionResult::Revert { output, gas, .. } => {
                Outcome { ok: false, output: output.to_vec(), logs: vec![], gas: gas.tx_gas_used() }
            }
            ExecutionResult::Halt { reason, .. } => panic!("EVM halt: {reason:?}"),
        }
    }

    pub fn deploy(&mut self, from: Address, mut code: Vec<u8>, args: &[u8]) -> Address {
        code.extend_from_slice(args);
        let o = self.tx(from, TxKind::Create, code);
        assert!(o.ok, "deploy reverted: {}", revert_reason(&o.output));
        // CREATE address = keccak(rlp([sender, nonce]))[12..]; nonce was already incremented
        let nonce = self.nonces[&from] - 1;
        create_address(&from, nonce)
    }

    pub fn call(&mut self, from: Address, to: Address, data: Vec<u8>) -> Outcome {
        self.tx(from, TxKind::Call(to), data)
    }
}

pub fn create_address(from: &Address, nonce: u64) -> Address {
    // rlp([address(20 bytes), nonce]) for small nonces
    let mut payload = vec![0x80 + 20];
    payload.extend_from_slice(from.as_slice());
    if nonce == 0 {
        payload.push(0x80);
    } else if nonce < 0x80 {
        payload.push(nonce as u8);
    } else {
        let b = nonce.to_be_bytes();
        let b: Vec<u8> = b.iter().copied().skip_while(|x| *x == 0).collect();
        payload.push(0x80 + b.len() as u8);
        payload.extend(b);
    }
    let mut rlp = vec![0xc0 + payload.len() as u8];
    rlp.extend(payload);
    Address::from_slice(&keccak(&rlp)[12..])
}

/// Decode Error(string) revert data.
pub fn revert_reason(out: &[u8]) -> String {
    if out.len() >= 4 + 64 && out[..4] == [0x08, 0xc3, 0x79, 0xa0] {
        let len = u64::from_be_bytes(out[4 + 32 + 24..4 + 32 + 32].try_into().unwrap()) as usize;
        String::from_utf8_lossy(&out[4 + 64..4 + 64 + len]).to_string()
    } else {
        format!("0x{}", hex::encode(out))
    }
}

pub fn user_addr(i: usize) -> Address {
    assert!(i < 200, "harness supports up to 200 users");
    Address::with_last_byte(0x10 + i as u8)
}

pub fn a20(a: &Address) -> [u8; 20] {
    a.0 .0
}

pub fn u128_of(w: &[u8]) -> u128 {
    u128::from_be_bytes(w[16..32].try_into().unwrap())
}

pub fn u64_of(w: &[u8]) -> u64 {
    u128_of(w) as u64
}

pub struct World {
    pub evm: Evm,
    pub owner: Address,
    pub exch: Address,
    pub base: Address,
    pub quote: Address,
    pub model: Model,
    pub cfg: MarketCfg,
    pub users: usize,
}

impl World {
    /// The configuration used by the unit tests: small numbers, fee rounding that matters.
    pub fn new() -> Self {
        let cfg = MarketCfg { lot_size: 1_000_000, tick_size: 1_003, min_lots: 2, max_tick: 600 };
        World::with_config(cfg, Fees { taker_bps: 5, maker_bps: 1 }, USERS, 50_000_000_000, 5_000_000_000_000)
    }

    /// One market, `users` accounts each funded with `base_amt` and `quote_amt` deposited into the exchange.
    pub fn with_config(cfg: MarketCfg, fees: Fees, users: usize, base_amt: u128, quote_amt: u128) -> Self {
        let mut evm = Evm::new();
        let owner = Address::with_last_byte(0x01);
        let supply: u128 = (users as u128 + 1) * (base_amt.max(quote_amt)) * 2;
        let base = evm.deploy(owner, token_creation(), &token_ctor_args("Harbor Base", "hBASE", supply, &a20(&owner)));
        let quote = evm.deploy(owner, token_creation(), &token_ctor_args("Harbor USD", "hUSD", supply, &a20(&owner)));
        let mut args = word_u(fees.taker_bps).to_vec();
        args.extend(word_u(fees.maker_bps));
        let exch = evm.deploy(owner, exchange_creation(), &args);
        let o = evm.call(
            owner,
            exch,
            call(
                "createMarket(address,address,uint128,uint128,uint32,uint32)",
                &[
                    word_addr(&a20(&base)),
                    word_addr(&a20(&quote)),
                    word_u(cfg.lot_size),
                    word_u(cfg.tick_size),
                    word_u(cfg.min_lots as u128),
                    word_u(cfg.max_tick as u128),
                ],
            ),
        );
        assert!(o.ok, "createMarket: {}", revert_reason(&o.output));

        let mut w = World { evm, owner, exch, base, quote, model: Model::new(cfg, fees, users), cfg, users };
        for u in 0..users {
            w.fund(u, base_amt, quote_amt);
        }
        w
    }

    /// Give user `u` tokens, approve and deposit into the exchange (and into the model).
    pub fn fund(&mut self, u: usize, base_amt: u128, quote_amt: u128) {
        let user = user_addr(u);
        for (tok, amt) in [(self.base, base_amt), (self.quote, quote_amt)] {
            let o = self.evm.call(self.owner, tok, call("transfer(address,uint256)", &[word_addr(&a20(&user)), word_u(amt)]));
            assert!(o.ok);
            let o = self.evm.call(user, tok, call("approve(address,uint256)", &[word_addr(&a20(&self.exch)), word_u(amt)]));
            assert!(o.ok);
            let o = self.evm.call(user, self.exch, call("deposit(address,uint256)", &[word_addr(&a20(&tok)), word_u(amt)]));
            assert!(o.ok, "deposit: {}", revert_reason(&o.output));
        }
        self.model.deposit_base(u, base_amt);
        self.model.deposit_quote(u, quote_amt);
    }

    pub fn place_evm(&mut self, u: usize, is_buy: bool, tick: u32, lots: u64, ioc: bool) -> Result<(u64, u64, bool, Vec<Trade>), String> {
        let o = self.evm.call(
            user_addr(u),
            self.exch,
            call(
                "placeOrder(uint32,bool,uint32,uint64,bool)",
                &[word_u(1), word_bool(is_buy), word_u(tick as u128), word_u(lots as u128), word_bool(ioc)],
            ),
        );
        if !o.ok {
            return Err(revert_reason(&o.output));
        }
        let (id, filled) = (u64_of(&o.output[0..32]), u64_of(&o.output[32..64]));
        let mut resting = false;
        let mut trades = Vec::new();
        let user_of = |a: &[u8; 20]| (a[19] - 0x10) as usize;
        for (topics, data) in &o.logs {
            if let Some(t) = events::decode_trade(topics, data, &user_of) {
                trades.push(t);
            } else if let Some(r) = events::decode_placed_resting(topics, data) {
                resting = r;
            }
        }
        Ok((id, filled, resting, trades))
    }

    pub fn view_u(&mut self, to: Address, sig: &str, words: &[[u8; 32]]) -> Vec<u8> {
        let o = self.evm.call(self.owner, to, call(sig, words));
        assert!(o.ok, "view {sig}: {}", revert_reason(&o.output));
        o.output
    }

    pub fn free_of(&mut self, token: Address, u: usize) -> u128 {
        let out = self.view_u(self.exch, "free(address,address)", &[word_addr(&a20(&token)), word_addr(&a20(&user_addr(u)))]);
        u128_of(&out)
    }

    /// (owner idx, tick, is_buy, lots, locked) of an open order, None if absent.
    pub fn order_evm(&mut self, id: u64) -> Option<(usize, u32, bool, u64, u128)> {
        let out = self.view_u(self.exch, "getOrder(uint64)", &[word_u(id as u128)]);
        let owner = &out[0..32];
        if owner.iter().all(|b| *b == 0) {
            return None;
        }
        Some(((owner[31] - 0x10) as usize, u64_of(&out[64..96]) as u32, out[96..128][31] == 1, u64_of(&out[128..160]), u128_of(&out[160..192])))
    }

    /// Compare every observable piece of state between the contract and the model, and check
    /// that the funds invariant holds on the contract side.
    pub fn check_state(&mut self, step: usize) {
        // balances
        for u in 0..self.users {
            let (b, q) = (self.free_of(self.base, u), self.free_of(self.quote, u));
            assert_eq!(b, self.model.free_base[u], "step {step}: free base of user {u}");
            assert_eq!(q, self.model.free_quote[u], "step {step}: free quote of user {u}");
        }
        let fees = u128_of(&self.view_u(self.exch, "feesAccrued(address)", &[word_addr(&a20(&self.quote))]));
        assert_eq!(fees, self.model.fees_quote, "step {step}: fees");
        // best prices
        let bb = u64_of(&self.view_u(self.exch, "bestBid(uint32)", &[word_u(1)])) as u32;
        let ba = u64_of(&self.view_u(self.exch, "bestAsk(uint32)", &[word_u(1)])) as u32;
        assert_eq!((bb, ba), (self.model.best_bid(), self.model.best_ask()), "step {step}: best bid/ask");
        // orders: every id ever issued
        let next = u64_of(&self.view_u(self.exch, "nextOrderId()", &[]));
        let (mut locked_base, mut locked_quote) = (0u128, 0u128);
        for id in 1..next {
            let e = self.order_evm(id);
            let m = self.model.find(id).map(|o| (o.owner, o.tick, o.is_buy, o.lots, o.locked));
            assert_eq!(e, m, "step {step}: order {id}");
            if let Some((_, _, is_buy, _, locked)) = e {
                if is_buy {
                    locked_quote += locked;
                } else {
                    locked_base += locked;
                }
            }
        }
        // invariant: the exchange's token balance == free + locked in orders + fees, per token
        let sum_free = |w: &mut World, t: Address| (0..w.users).map(|u| w.free_of(t, u)).sum::<u128>();
        let held_base = u128_of(&self.view_u(self.base, "balanceOf(address)", &[word_addr(&a20(&self.exch))]));
        let held_quote = u128_of(&self.view_u(self.quote, "balanceOf(address)", &[word_addr(&a20(&self.exch))]));
        let (fb, fq) = (sum_free(self, self.base), sum_free(self, self.quote));
        assert_eq!(held_base, fb + locked_base, "step {step}: base funds invariant");
        assert_eq!(held_quote, fq + locked_quote + fees, "step {step}: quote funds invariant");
    }
}

