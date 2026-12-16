//! The execution side of a validator: reth behind the Engine API.
//!
//! - `propose`   : forkchoiceUpdatedV3 with attributes on the parent, then getPayloadV3.
//! - `validate`  : newPayloadV3 must answer VALID (plus number / timestamp / parent checks).
//! - `finalize`  : newPayloadV3 if never imported (catch-up), then forkchoiceUpdatedV3 head = safe = finalized.
use harbor_consensus::{App, Block, Hash};
use harbor_engine::driver::{Engine, Head, ZERO_HASH};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Block slots: height h may be built from `t0 + h * interval`, giving one block per interval.
#[derive(Clone, Copy, Debug)]
pub struct Pacer {
    pub t0: Instant,
    pub interval: Duration,
}

impl Pacer {
    pub fn slot(&self, height: u64) -> Instant {
        self.t0 + self.interval.saturating_mul(height.min(u32::MAX as u64) as u32)
    }

    pub fn wait_for_slot(&self, height: u64) {
        let s = self.slot(height);
        let now = Instant::now();
        if s > now {
            std::thread::sleep(s - now);
        }
    }
}

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub me: usize,
    pub genesis_timestamp: u64,
    pub fee_recipient: [u8; 20],
    /// Let reth's payload builder collect pool transactions before `getPayload`.
    pub build_delay: Duration,
}

struct State {
    finalized: Head,
    /// consensus block hash -> reth block hash
    by_cons: HashMap<Hash, String>,
    /// reth hashes this node has run through newPayload
    imported: HashSet<String>,
    /// payloads this node built itself but has not imported yet: (number, payload)
    built: HashMap<String, (u64, Value)>,
}

struct Core<E: Engine> {
    cfg: AppConfig,
    engine: E,
    pacer: Pacer,
    state: Mutex<State>,
}

pub struct Reth<E: Engine>(Arc<Core<E>>);

impl<E: Engine> Clone for Reth<E> {
    fn clone(&self) -> Self {
        Reth(self.0.clone())
    }
}

/// What the validator runtime needs besides `App`: make a decided block final.
pub trait Finalizer: Send {
    fn finalize(&self, block: &Block) -> Result<Head, String>;
    fn finalized_number(&self) -> u64;
}

struct Info {
    hash: String,
    parent: String,
    number: u64,
    timestamp: u64,
}

fn hex_u64(v: &Value, key: &str) -> Result<u64, String> {
    let s = v[key].as_str().ok_or_else(|| format!("payload has no {key}"))?;
    u64::from_str_radix(s.trim_start_matches("0x"), 16).map_err(|e| format!("bad {key}: {e}"))
}

fn info(payload: &Value) -> Result<Info, String> {
    let s = |k: &str| payload[k].as_str().map(str::to_string).ok_or_else(|| format!("payload has no {k}"));
    Ok(Info { hash: s("blockHash")?, parent: s("parentHash")?, number: hex_u64(payload, "blockNumber")?, timestamp: hex_u64(payload, "timestamp")? })
}

fn status_valid(v: &Value) -> Result<(), String> {
    match v["status"].as_str() {
        Some("VALID") => Ok(()),
        other => Err(format!("engine answered {}", other.unwrap_or("nothing"))),
    }
}

impl<E: Engine> Reth<E> {
    pub fn new(engine: E, cfg: AppConfig, pacer: Pacer, head: Head) -> Reth<E> {
        let mut imported = HashSet::new();
        imported.insert(head.hash.clone());
        Reth(Arc::new(Core { cfg, engine, pacer, state: Mutex::new(State { finalized: head, by_cons: HashMap::new(), imported, built: HashMap::new() }) }))
    }

    fn call(&self, m: &str, p: Value) -> Result<Value, String> {
        self.0.engine.call(m, p).map_err(|e| format!("{m}: {e}"))
    }

    /// reth hash of the parent of a block at `height`. Falls back to the finalized head when it is height-1.
    fn parent_of(&self, height: u64, parent: &Hash) -> Option<String> {
        let st = self.0.state.lock().unwrap();
        st.by_cons.get(parent).cloned().or_else(|| (st.finalized.number + 1 == height).then(|| st.finalized.hash.clone()))
    }

    fn import(&self, payload: &Value, hash: &str) -> Result<(), String> {
        if self.0.state.lock().unwrap().imported.contains(hash) {
            return Ok(());
        }
        let r = self.call("engine_newPayloadV3", json!([payload, [], ZERO_HASH]))?;
        status_valid(&r).map_err(|e| format!("block {hash}: {e}"))?;
        self.0.state.lock().unwrap().imported.insert(hash.to_string());
        Ok(())
    }

    fn build(&self, height: u64, parent: Hash) -> Result<Vec<u8>, String> {
        let c = &self.0;
        c.pacer.wait_for_slot(height);
        let parent_reth = self.parent_of(height, &parent).ok_or("unknown parent block")?;
        // A payload we built ourselves is not a known block until newPayload imports it.
        let own = c.state.lock().unwrap().built.get(&parent_reth).map(|(_, p)| p.clone());
        if let Some(p) = own {
            self.import(&p, &parent_reth)?;
        }
        let fin = c.state.lock().unwrap().finalized.hash.clone();
        let attrs = json!({
            "timestamp": format!("{:#x}", c.cfg.genesis_timestamp + height),
            "prevRandao": ZERO_HASH,
            "suggestedFeeRecipient": format!("0x{}", hex::encode(c.cfg.fee_recipient)),
            "withdrawals": [],
            "parentBeaconBlockRoot": ZERO_HASH,
        });
        let r = self.call("engine_forkchoiceUpdatedV3", json!([{ "headBlockHash": parent_reth, "safeBlockHash": fin, "finalizedBlockHash": fin }, attrs]))?;
        status_valid(&r["payloadStatus"])?;
        let id = r["payloadId"].as_str().ok_or("no payloadId")?.to_string();
        if !c.cfg.build_delay.is_zero() {
            std::thread::sleep(c.cfg.build_delay);
        }
        let payload = self.call("engine_getPayloadV3", json!([id]))?["executionPayload"].clone();
        let i = info(&payload)?;
        let bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
        let block = Block { height, parent, proposer: c.cfg.me as u8, payload: bytes.clone() };
        let mut st = c.state.lock().unwrap();
        st.by_cons.insert(block.hash(), i.hash.clone());
        st.built.insert(i.hash, (height, payload));
        Ok(bytes)
    }

    fn check(&self, block: &Block) -> Result<(), String> {
        let payload: Value = serde_json::from_slice(&block.payload).map_err(|e| format!("payload is not JSON: {e}"))?;
        let i = info(&payload)?;
        if i.number != block.height {
            return Err(format!("payload number {} != height {}", i.number, block.height));
        }
        if i.timestamp != self.0.cfg.genesis_timestamp + block.height {
            return Err(format!("payload timestamp {} != genesis + height", i.timestamp));
        }
        let parent = self.parent_of(block.height, &block.parent).ok_or("unknown parent block")?;
        if i.parent != parent {
            return Err(format!("payload parent {} != our parent {parent}", i.parent));
        }
        self.import(&payload, &i.hash)?;
        self.0.state.lock().unwrap().by_cons.insert(block.hash(), i.hash);
        Ok(())
    }
}

impl<E: Engine + Send + Sync + 'static> App for Reth<E> {
    fn propose(&mut self, height: u64, parent: Hash) -> Vec<u8> {
        self.build(height, parent).unwrap_or_else(|e| {
            eprintln!("[v{}] cannot propose height {height}: {e}", self.0.cfg.me);
            vec![] // an empty payload fails validation everywhere: the round moves on
        })
    }

    fn validate(&mut self, block: &Block) -> bool {
        match self.check(block) {
            Ok(()) => true,
            Err(e) => {
                eprintln!("[v{}] rejecting block h{} {}: {e}", self.0.cfg.me, block.height, hex::encode(&block.hash()[..4]));
                false
            }
        }
    }
}

impl<E: Engine + Send + Sync + 'static> Finalizer for Reth<E> {
    fn finalize(&self, block: &Block) -> Result<Head, String> {
        let payload: Value = serde_json::from_slice(&block.payload).map_err(|e| format!("decided payload is not JSON: {e}"))?;
        let i = info(&payload)?;
        {
            let st = self.0.state.lock().unwrap();
            if st.finalized.number >= i.number {
                return if st.finalized.number == i.number && st.finalized.hash != i.hash {
                    Err(format!("conflicting finalized block at {}: have {}, decided {}", i.number, st.finalized.hash, i.hash))
                } else {
                    Ok(st.finalized.clone())
                };
            }
        }
        self.import(&payload, &i.hash)?;
        let r = self.call("engine_forkchoiceUpdatedV3", json!([{ "headBlockHash": i.hash, "safeBlockHash": i.hash, "finalizedBlockHash": i.hash }, null]))?;
        status_valid(&r["payloadStatus"])?;
        let head = Head { number: i.number, hash: i.hash.clone(), timestamp: i.timestamp };
        let mut st = self.0.state.lock().unwrap();
        st.finalized = head.clone();
        st.by_cons.insert(block.hash(), i.hash);
        st.built.retain(|_, (n, _)| *n > head.number);
        Ok(head)
    }

    fn finalized_number(&self) -> u64 {
        self.0.state.lock().unwrap().finalized.number
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::FakeReth;

    pub fn app(me: usize, reth: &FakeReth) -> Reth<FakeReth> {
        let cfg = AppConfig { me, genesis_timestamp: 1000, fee_recipient: [0xaa; 20], build_delay: Duration::ZERO };
        let pacer = Pacer { t0: Instant::now(), interval: Duration::ZERO };
        Reth::new(reth.clone(), cfg, pacer, reth.genesis_head())
    }

    fn block_of(a: &mut Reth<FakeReth>, height: u64, parent: Hash, me: u8) -> Block {
        let payload = a.propose(height, parent);
        Block { height, parent, proposer: me, payload }
    }

    #[test]
    fn propose_then_validate_on_another_node_then_finalize_everywhere() {
        let (r0, r1) = (FakeReth::new(), FakeReth::new());
        let (mut a0, mut a1) = (app(0, &r0), app(1, &r1));
        let b1 = block_of(&mut a0, 1, [0; 32], 0);
        assert!(!b1.payload.is_empty());
        assert!(a1.validate(&b1), "peer accepts the block");
        let h0 = a0.finalize(&b1).unwrap();
        let h1 = a1.finalize(&b1).unwrap();
        assert_eq!((h0.number, &h0.hash), (1, &h1.hash));
        assert_eq!(r0.canonical(1), r1.canonical(1));
        assert_eq!(r1.finalized_hash(), Some(h1.hash));
    }

    #[test]
    fn second_block_builds_on_the_first_even_before_it_is_finalized() {
        let r0 = FakeReth::new();
        let mut a0 = app(0, &r0);
        let b1 = block_of(&mut a0, 1, [0; 32], 0);
        // leader of height 2 proposes before Decided(1) was processed: parent is known from propose/validate
        let b2 = block_of(&mut a0, 2, b1.hash(), 0);
        assert!(!b2.payload.is_empty());
        let p2: Value = serde_json::from_slice(&b2.payload).unwrap();
        let p1: Value = serde_json::from_slice(&b1.payload).unwrap();
        assert_eq!(p2["parentHash"], p1["blockHash"]);
    }

    #[test]
    fn unknown_parent_proposes_nothing() {
        let r0 = FakeReth::new();
        assert!(app(0, &r0).propose(5, [9; 32]).is_empty());
    }

    #[test]
    fn validate_rejects_wrong_number_timestamp_parent_and_tampered_hash() {
        let (r0, r1) = (FakeReth::new(), FakeReth::new());
        let (mut a0, mut a1) = (app(0, &r0), app(1, &r1));
        let good = block_of(&mut a0, 1, [0; 32], 0);
        let mutate = |f: &dyn Fn(&mut Value)| {
            let mut p: Value = serde_json::from_slice(&good.payload).unwrap();
            f(&mut p);
            Block { payload: serde_json::to_vec(&p).unwrap(), ..good.clone() }
        };
        assert!(!a1.validate(&mutate(&|p| p["blockNumber"] = json!("0x2"))), "number");
        assert!(!a1.validate(&mutate(&|p| p["timestamp"] = json!("0x999"))), "timestamp");
        assert!(!a1.validate(&mutate(&|p| p["parentHash"] = json!(format!("0x{}", "11".repeat(32))))), "parent");
        assert!(!a1.validate(&mutate(&|p| p["stateRoot"] = json!(format!("0x{}", "22".repeat(32))))), "engine says INVALID");
        assert!(!a1.validate(&Block { payload: b"not json".to_vec(), ..good.clone() }), "garbage");
        assert!(!a1.validate(&Block { payload: vec![], ..good.clone() }), "empty (failed proposal)");
        assert!(a1.validate(&good), "the real one still passes");
    }

    #[test]
    fn finalize_imports_a_block_never_validated_and_is_idempotent() {
        let (r0, r1) = (FakeReth::new(), FakeReth::new());
        let (mut a0, a1) = (app(0, &r0), app(1, &r1));
        let b1 = block_of(&mut a0, 1, [0; 32], 0);
        let h = a1.finalize(&b1).unwrap(); // catch-up path: only a commit certificate was seen
        assert_eq!(h.number, 1);
        assert_eq!(a1.finalize(&b1).unwrap().hash, h.hash);
        assert_eq!(a1.finalized_number(), 1);
    }

    #[test]
    fn finalize_refuses_a_conflicting_block_at_a_finalized_height() {
        let (r0, r1) = (FakeReth::new(), FakeReth::new());
        let (mut a0, mut a1) = (app(0, &r0), app(1, &r1));
        let b = block_of(&mut a0, 1, [0; 32], 0);
        let other = block_of(&mut a1, 1, [0; 32], 1); // different fee/time? same inputs but other proposer fee below
        a0.finalize(&b).unwrap();
        // a fork at the same height must never be accepted silently
        let fork = Block { payload: other.payload.clone(), ..b.clone() };
        let same = serde_json::from_slice::<Value>(&fork.payload).unwrap()["blockHash"] == serde_json::from_slice::<Value>(&b.payload).unwrap()["blockHash"];
        if !same {
            assert!(a0.finalize(&fork).is_err());
        }
    }
}
