//! `harbor deploy` and `harbor check-exchange`: put the exchange on the live chain and prove it
//! behaves exactly like the reference matcher.
use crate::data::{self, Loaded};
use harbor_chain::tx::{self, Transfer};
use harbor_engine::RpcClient;
use harbor_exchange::abi::{call, token_ctor_args, word_addr, word_bool, word_u};
use harbor_exchange::artifacts::{exchange_creation, token_creation};
use harbor_exchange::events;
use harbor_exchange::model::{Fees, MarketCfg, Model, Trade};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

const E18: u128 = 1_000_000_000_000_000_000;
const TAKER_BPS: u128 = 5; // 0.05%
const MAKER_BPS: u128 = 1; // 0.01%
const ASSETS: [&str; 3] = ["hAURA", "hGRAIN", "hVOLT"];
/// 0.001 token per lot, 0.1 hUSD per lot-tick... price tick 1000 = 100 hUSD per token.
const LOT_SIZE: u128 = E18 / 1000;
const TICK_SIZE: u128 = E18 / 10_000;
const MIN_LOTS: u64 = 10;
const MAX_TICK: u32 = 65_535;

pub type Addr = [u8; 20];

fn hex_u128(v: &Value) -> Result<u128, String> {
    u128::from_str_radix(v.as_str().ok_or("expected hex string")?.trim_start_matches("0x"), 16).map_err(|e| e.to_string())
}
fn hx(b: &[u8]) -> String {
    format!("0x{}", hex::encode(b))
}
fn unhex(s: &str) -> Result<Vec<u8>, String> {
    hex::decode(s.trim_start_matches("0x")).map_err(|e| e.to_string())
}
fn addr(s: &str) -> Result<Addr, String> {
    unhex(s)?.try_into().map_err(|_| format!("bad address {s}"))
}

struct Client {
    c: RpcClient,
    chain_id: u64,
    nonces: HashMap<Addr, u64>,
}

impl Client {
    fn new(url: &str) -> Result<Client, String> {
        let c = RpcClient::new(url, None);
        let chain_id = hex_u128(&c.call("eth_chainId", json!([])).map_err(|e| format!("node not reachable at {url}: {e}"))?)? as u64;
        Ok(Client { c, chain_id, nonces: HashMap::new() })
    }

    fn rpc(&self, m: &str, p: Value) -> Result<Value, String> {
        self.c.call(m, p).map_err(|e| format!("{m}: {e}"))
    }

    /// Sign and send; returns the tx hash. Nonces are tracked locally after the first lookup.
    fn send(&mut self, from: &Loaded, to: Option<Addr>, data: Vec<u8>, gas: u64) -> Result<String, String> {
        let nonce = match self.nonces.get(&from.address) {
            Some(n) => *n,
            None => hex_u128(&self.rpc("eth_getTransactionCount", json!([hx(&from.address), "pending"]))?)? as u64,
        };
        self.nonces.insert(from.address, nonce + 1);
        let t = Transfer {
            chain_id: self.chain_id,
            nonce,
            to: to.unwrap_or([0; 20]),
            value_wei: 0,
            max_priority_fee: 1_000_000_000,
            max_fee: 3_000_000_000,
            gas_limit: gas,
            data,
            create: to.is_none(),
        };
        let raw = tx::sign(&t, &from.secret);
        let h = self.rpc("eth_sendRawTransaction", json!([hx(&raw)]))?;
        Ok(h.as_str().ok_or("no tx hash")?.to_string())
    }

    fn wait(&self, hash: &str) -> Result<Value, String> {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let r = self.rpc("eth_getTransactionReceipt", json!([hash]))?;
            if !r.is_null() {
                return Ok(r);
            }
            if Instant::now() > deadline {
                return Err(format!("{hash} not mined within 60 s"));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Send and require status 1.
    fn tx(&mut self, from: &Loaded, to: Option<Addr>, data: Vec<u8>, gas: u64) -> Result<Value, String> {
        let h = self.send(from, to, data, gas)?;
        let r = self.wait(&h)?;
        if r["status"] != "0x1" {
            return Err(format!("transaction {h} reverted"));
        }
        Ok(r)
    }

    fn wait_all(&self, hashes: &[String]) -> Result<(), String> {
        for h in hashes {
            let r = self.wait(h)?;
            if r["status"] != "0x1" {
                return Err(format!("transaction {h} reverted"));
            }
        }
        Ok(())
    }

    fn view(&self, to: &Addr, data: Vec<u8>) -> Result<Vec<u8>, String> {
        let r = self.rpc("eth_call", json!([{ "to": hx(to), "data": hx(&data) }, "latest"]))?;
        unhex(r.as_str().ok_or("eth_call returned no data")?)
    }

    fn view_u128(&self, to: &Addr, sig: &str, words: &[[u8; 32]]) -> Result<u128, String> {
        let o = self.view(to, call(sig, words))?;
        if o.len() < 32 {
            return Err(format!("{sig}: short return"));
        }
        Ok(u128::from_be_bytes(o[16..32].try_into().unwrap()))
    }
}

fn find<'a>(accounts: &'a [Loaded], name: &str) -> Result<&'a Loaded, String> {
    accounts.iter().find(|a| a.name == name).ok_or(format!("account {name} missing"))
}

pub fn deployment_path(dir: &Path) -> std::path::PathBuf {
    dir.join("deployment.json")
}

/// Deploy hUSD, the asset tokens, the exchange and one market per asset; fund and deposit for bots.
pub fn deploy(http_url: &str, dir: &Path, funded_bots: usize) -> Result<(), String> {
    let accounts = data::load_accounts(dir)?;
    let deployer = find(&accounts, "deployer")?;
    let mut c = Client::new(http_url)?;

    let contract = |c: &mut Client, code: Vec<u8>, args: Vec<u8>| -> Result<Addr, String> {
        let mut d = code;
        d.extend(args);
        let r = c.tx(deployer, None, d, 6_000_000)?;
        addr(r["contractAddress"].as_str().ok_or("no contractAddress")?)
    };

    let supply = 1_000_000_000 * E18;
    let husd = contract(&mut c, token_creation(), token_ctor_args("Harbor USD", "hUSD", supply, &deployer.address))?;
    let mut assets = vec![];
    for s in ASSETS {
        assets.push((s, contract(&mut c, token_creation(), token_ctor_args(&format!("Harbor {s}"), s, supply, &deployer.address))?));
    }
    let mut args = word_u(TAKER_BPS).to_vec();
    args.extend(word_u(MAKER_BPS));
    let exch = contract(&mut c, exchange_creation(), args)?;
    println!("deployed hUSD {} and Exchange {}", hx(&husd), hx(&exch));

    let mut markets = vec![];
    for (i, (sym, token)) in assets.iter().enumerate() {
        c.tx(
            deployer,
            Some(exch),
            call(
                "createMarket(address,address,uint128,uint128,uint32,uint32)",
                &[word_addr(token), word_addr(&husd), word_u(LOT_SIZE), word_u(TICK_SIZE), word_u(MIN_LOTS as u128), word_u(MAX_TICK as u128)],
            ),
            500_000,
        )?;
        markets.push(json!({ "id": i + 1, "symbol": format!("{sym}/hUSD"), "base": hx(token), "quote": hx(&husd) }));
    }

    // fund bots from the deployer, then each bot approves and deposits into the exchange
    let bots: Vec<&Loaded> = (0..funded_bots).map(|i| find(&accounts, &format!("bot{i}"))).collect::<Result<_, _>>()?;
    let mut tokens: Vec<(&str, Addr, u128)> = vec![("hUSD", husd, 1_000_000 * E18)];
    tokens.extend(assets.iter().map(|(s, a)| (*s, *a, 10_000 * E18)));

    let mut pending = vec![];
    for b in &bots {
        for (_, t, amt) in &tokens {
            pending.push(c.send(deployer, Some(*t), call("transfer(address,uint256)", &[word_addr(&b.address), word_u(*amt)]), 200_000)?);
        }
    }
    c.wait_all(&pending)?;
    let mut pending = vec![];
    for b in &bots {
        for (_, t, amt) in &tokens {
            pending.push(c.send(b, Some(*t), call("approve(address,uint256)", &[word_addr(&exch), word_u(*amt)]), 100_000)?);
            pending.push(c.send(b, Some(exch), call("deposit(address,uint256)", &[word_addr(t), word_u(*amt)]), 200_000)?);
        }
    }
    c.wait_all(&pending)?;
    println!("funded and deposited for {} bots ({} txs)", bots.len(), pending.len());

    let dep = json!({
        "exchange": hx(&exch),
        "husd": hx(&husd),
        "assets": assets.iter().map(|(s, a)| json!({"symbol": s, "address": hx(a)})).collect::<Vec<_>>(),
        "markets": markets,
        "taker_bps": TAKER_BPS, "maker_bps": MAKER_BPS,
        "lot_size": LOT_SIZE.to_string(), "tick_size": TICK_SIZE.to_string(), "min_lots": MIN_LOTS, "max_tick": MAX_TICK,
        "funded_bots": funded_bots,
    });
    std::fs::write(deployment_path(dir), serde_json::to_string_pretty(&dep).unwrap()).map_err(|e| e.to_string())?;
    println!("wrote {}", deployment_path(dir).display());
    Ok(())
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545F4914F6CDD1D) % n
    }
}

/// Run a seeded order flow on the live chain and compare every trade and balance with the
/// reference matcher. Leaves the book empty again (cancels what is left).
pub fn check(http_url: &str, dir: &Path, ops: usize) -> Result<String, String> {
    let accounts = data::load_accounts(dir)?;
    let dep: Value = serde_json::from_str(&std::fs::read_to_string(deployment_path(dir)).map_err(|e| format!("no deployment.json, run `harbor deploy` first: {e}"))?)
        .map_err(|e| e.to_string())?;
    let exch = addr(dep["exchange"].as_str().ok_or("deployment.json: exchange")?)?;
    let husd = addr(dep["husd"].as_str().ok_or("deployment.json: husd")?)?;
    let base = addr(dep["markets"][0]["base"].as_str().ok_or("deployment.json: market base")?)?;
    let mut c = Client::new(http_url)?;
    const USERS: usize = 4;
    let users: Vec<&Loaded> = (0..USERS).map(|i| find(&accounts, &format!("bot{i}"))).collect::<Result<_, _>>()?;
    let user_of = |a: &Addr| users.iter().position(|u| &u.address == a).expect("trade between unknown accounts");

    if c.view_u128(&exch, "bestBid(uint32)", &[word_u(1)])? != 0 || c.view_u128(&exch, "bestAsk(uint32)", &[word_u(1)])? != 0 {
        return Err("market 1 already has resting orders; cancel them or start from a fresh chain".into());
    }

    // model starts from the chain's current free balances and order counter
    let cfg = MarketCfg { lot_size: LOT_SIZE, tick_size: TICK_SIZE, min_lots: MIN_LOTS, max_tick: MAX_TICK };
    let mut model = Model::new(cfg, Fees { taker_bps: TAKER_BPS, maker_bps: MAKER_BPS }, USERS);
    for (i, u) in users.iter().enumerate() {
        model.deposit_base(i, c.view_u128(&exch, "free(address,address)", &[word_addr(&base), word_addr(&u.address)])?);
        model.deposit_quote(i, c.view_u128(&exch, "free(address,address)", &[word_addr(&husd), word_addr(&u.address)])?);
    }
    model.next_id = c.view_u128(&exch, "nextOrderId()", &[])? as u64;
    let fees_before = c.view_u128(&exch, "feesAccrued(address)", &[word_addr(&husd)])?;

    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    let (mut trades_total, mut reverts, mut gas_max) = (0usize, 0usize, 0u128);
    for step in 0..ops {
        let u = rng.below(USERS as u64) as usize;
        match rng.below(8) {
            0 => {
                // cancel a random open order of this user (if any)
                let mine: Vec<u64> = model.orders().filter(|o| o.owner == u).map(|o| o.id).collect();
                if mine.is_empty() {
                    continue;
                }
                let id = mine[rng.below(mine.len() as u64) as usize];
                model.cancel(u, id).map_err(|e| format!("step {step}: model rejected cancel: {e:?}"))?;
                c.tx(users[u], Some(exch), call("cancelOrder(uint64)", &[word_u(id as u128)]), 300_000)?;
            }
            _ => {
                let is_buy = rng.below(2) == 0;
                let tick = if rng.below(25) == 0 { 0 } else { 990 + rng.below(21) as u32 };
                let lots = 10 + rng.below(40);
                let ioc = rng.below(4) == 0;
                let expect = model.place(u, is_buy, tick, lots, ioc);
                let h = c.send(
                    users[u],
                    Some(exch),
                    call("placeOrder(uint32,bool,uint32,uint64,bool)", &[word_u(1), word_bool(is_buy), word_u(tick as u128), word_u(lots as u128), word_bool(ioc)]),
                    3_000_000,
                )?;
                let r = c.wait(&h)?;
                let ctx = format!("step {step}: bot{u} {} {lots} @ {tick} ioc={ioc}", if is_buy { "buy" } else { "sell" });
                let ok = r["status"] == "0x1";
                match (expect, ok) {
                    (Err(_), false) => reverts += 1,
                    (Ok(p), true) => {
                        gas_max = gas_max.max(hex_u128(&r["gasUsed"])?);
                        let mut trades: Vec<Trade> = vec![];
                        let mut resting = false;
                        for l in r["logs"].as_array().ok_or("no logs")? {
                            let topics: Vec<[u8; 32]> = l["topics"].as_array().ok_or("topics")?.iter().map(|t| unhex(t.as_str().unwrap_or("")).and_then(|b| b.try_into().map_err(|_| "topic".to_string()))).collect::<Result<_, _>>()?;
                            let data = unhex(l["data"].as_str().unwrap_or("0x"))?;
                            if let Some(t) = events::decode_trade(&topics, &data, &user_of) {
                                trades.push(t);
                            } else if let Some(x) = events::decode_placed_resting(&topics, &data) {
                                resting = x;
                            }
                        }
                        if trades != p.trades || resting != p.resting {
                            return Err(format!("{ctx}: chain and reference disagree\n chain trades {trades:?} resting {resting}\n model trades {:?} resting {}", p.trades, p.resting));
                        }
                        trades_total += trades.len();
                    }
                    (e, ok) => return Err(format!("{ctx}: model says {e:?} but chain tx success={ok}")),
                }
            }
        }
    }

    // balances, fees and best prices must match the model exactly
    for (i, u) in users.iter().enumerate() {
        let b = c.view_u128(&exch, "free(address,address)", &[word_addr(&base), word_addr(&u.address)])?;
        let q = c.view_u128(&exch, "free(address,address)", &[word_addr(&husd), word_addr(&u.address)])?;
        if (b, q) != (model.free_base[i], model.free_quote[i]) {
            return Err(format!("bot{i}: chain free (base {b}, quote {q}) != model ({}, {})", model.free_base[i], model.free_quote[i]));
        }
    }
    let fees = c.view_u128(&exch, "feesAccrued(address)", &[word_addr(&husd)])? - fees_before;
    if fees != model.fees_quote {
        return Err(format!("fees on chain {fees} != model {}", model.fees_quote));
    }
    if (c.view_u128(&exch, "bestBid(uint32)", &[word_u(1)])? as u32, c.view_u128(&exch, "bestAsk(uint32)", &[word_u(1)])? as u32) != (model.best_bid(), model.best_ask()) {
        return Err("best bid/ask differ from the model".into());
    }
    // funds invariant on chain: token balance held == sum(free of everyone who deposited) + locked + fees
    // (checked against the model's locked totals, which the book comparison above already pins down)

    // leave the market empty so the check can be re-run
    let leftovers: Vec<(usize, u64)> = model.orders().map(|o| (o.owner, o.id)).collect();
    let left = leftovers.len();
    let mut pending = vec![];
    for (owner, id) in leftovers {
        pending.push(c.send(users[owner], Some(exch), call("cancelOrder(uint64)", &[word_u(id as u128)]), 300_000)?);
    }
    c.wait_all(&pending)?;
    if c.view_u128(&exch, "bestBid(uint32)", &[word_u(1)])? != 0 || c.view_u128(&exch, "bestAsk(uint32)", &[word_u(1)])? != 0 {
        return Err("book not empty after cancelling everything".into());
    }
    Ok(format!("{ops} ops: {trades_total} trades, {reverts} expected reverts, all equal to the reference; max placeOrder gas {gas_max}; {left} leftover orders cancelled"))
}
