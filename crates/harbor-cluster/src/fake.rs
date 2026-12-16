//! A tiny stand-in for reth's Engine API, enough to test validators without a real node.
//! Block hashes commit to (parent, number, timestamp, fee recipient); tampering gives INVALID.
use harbor_engine::driver::{Engine, Head};
use harbor_engine::RpcError;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;

fn h(parts: &[&str]) -> String {
    let mut s = Sha256::new();
    for p in parts {
        s.update(p.as_bytes());
        s.update([0]);
    }
    format!("0x{}", hex::encode(s.finalize()))
}

struct B {
    parent: String,
    number: u64,
}

struct St {
    blocks: HashMap<String, B>,
    head: String,
    finalized: Option<String>,
    pending: HashMap<String, Value>,
    next_id: u64,
}

struct Shared {
    st: Mutex<St>,
    genesis: String,
    log: Mutex<Vec<String>>,
}

/// Cloneable handle; clones are the same fake node.
#[derive(Clone)]
pub struct FakeReth(std::sync::Arc<Shared>);

impl Default for FakeReth {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeReth {
    pub fn new() -> FakeReth {
        let genesis = h(&["genesis"]);
        let mut blocks = HashMap::new();
        blocks.insert(genesis.clone(), B { parent: String::new(), number: 0 });
        FakeReth(std::sync::Arc::new(Shared { st: Mutex::new(St { blocks, head: genesis.clone(), finalized: None, pending: HashMap::new(), next_id: 0 }), genesis, log: Mutex::new(vec![]) }))
    }

    pub fn genesis_head(&self) -> Head {
        Head { number: 0, hash: self.0.genesis.clone(), timestamp: 1000 }
    }

    /// Hash of the block with this number on the current head's chain.
    pub fn canonical(&self, number: u64) -> Option<String> {
        let st = self.0.st.lock().unwrap();
        let mut cur = st.head.clone();
        loop {
            let b = st.blocks.get(&cur)?;
            if b.number == number {
                return Some(cur);
            }
            if b.number < number {
                return None;
            }
            cur = b.parent.clone();
        }
    }


    /// Current head as the app would read it at startup.
    pub fn head(&self) -> Head {
        let st = self.0.st.lock().unwrap();
        Head { number: st.blocks[&st.head].number, hash: st.head.clone(), timestamp: 0 }
    }

    pub fn finalized_hash(&self) -> Option<String> {
        self.0.st.lock().unwrap().finalized.clone()
    }
}

fn state_root(hash: &str) -> String {
    h(&["state", hash])
}

impl Engine for FakeReth {
    fn call(&self, method: &str, p: Value) -> Result<Value, RpcError> {
        self.0.log.lock().unwrap().push(method.to_string());
        let mut st = self.0.st.lock().unwrap();
        let status = |s: &str| json!({ "status": s });
        Ok(match method {
            "engine_forkchoiceUpdatedV3" => {
                let head = p[0]["headBlockHash"].as_str().unwrap().to_string();
                if !st.blocks.contains_key(&head) {
                    return Ok(json!({ "payloadStatus": status("SYNCING"), "payloadId": null }));
                }
                st.head = head.clone();
                if p[0]["finalizedBlockHash"].as_str() == Some(&head) {
                    st.finalized = Some(head.clone());
                }
                if p[1].is_null() {
                    return Ok(json!({ "payloadStatus": status("VALID"), "payloadId": null }));
                }
                let number = st.blocks[&head].number + 1;
                let ts = p[1]["timestamp"].as_str().unwrap().to_string();
                let fee = p[1]["suggestedFeeRecipient"].as_str().unwrap().to_string();
                let hash = h(&[&head, &number.to_string(), &ts, &fee]);
                let payload = json!({
                    "blockHash": hash, "parentHash": head, "blockNumber": format!("{number:#x}"),
                    "timestamp": ts, "feeRecipient": fee, "stateRoot": state_root(&hash),
                });
                st.next_id += 1;
                let id = format!("0x{:016x}", st.next_id);
                st.pending.insert(id.clone(), payload);
                json!({ "payloadStatus": status("VALID"), "payloadId": id })
            }
            "engine_getPayloadV3" => {
                let id = p[0].as_str().unwrap();
                json!({ "executionPayload": st.pending.get(id).cloned().unwrap_or(Value::Null) })
            }
            "engine_newPayloadV3" => {
                let pl = &p[0];
                let (hash, parent) = (pl["blockHash"].as_str().unwrap_or("").to_string(), pl["parentHash"].as_str().unwrap_or("").to_string());
                let number = u64::from_str_radix(pl["blockNumber"].as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(0);
                let expect = h(&[&parent, &number.to_string(), pl["timestamp"].as_str().unwrap_or(""), pl["feeRecipient"].as_str().unwrap_or("")]);
                if hash != expect || pl["stateRoot"].as_str() != Some(&state_root(&hash)) {
                    return Ok(status("INVALID"));
                }
                if !st.blocks.contains_key(&parent) {
                    return Ok(status("SYNCING"));
                }
                st.blocks.insert(hash, B { parent, number });
                status("VALID")
            }
            other => panic!("FakeReth: unexpected method {other}"),
        })
    }
}
