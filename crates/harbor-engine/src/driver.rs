//! Single-leader block production over the Engine API (Cancun / V3 methods).
use crate::rpc::{RpcClient, RpcError};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const ZERO_HASH: &str = "0x0000000000000000000000000000000000000000000000000000000000000000";

/// Anything that can answer Engine API calls. Lets tests script a fake execution client.
pub trait Engine {
    fn call(&self, method: &str, params: Value) -> Result<Value, RpcError>;
}

impl Engine for RpcClient {
    fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        RpcClient::call(self, method, params)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head {
    pub number: u64,
    pub hash: String,
    pub timestamp: u64,
}

impl Head {
    /// Parse an `eth_getBlockByNumber` result (or an execution payload).
    pub fn from_block_json(v: &Value) -> Result<Head, DriverError> {
        let field = |k: &str| v[k].as_str().ok_or_else(|| DriverError::Malformed(format!("missing {k}")));
        let num = |k: &str| -> Result<u64, DriverError> {
            u64::from_str_radix(field(k)?.trim_start_matches("0x"), 16)
                .map_err(|e| DriverError::Malformed(format!("bad {k}: {e}")))
        };
        let hash = field("hash").or_else(|_| field("blockHash"))?.to_string();
        Ok(Head { number: num("number").or_else(|_| num("blockNumber"))?, hash, timestamp: num("timestamp")? })
    }
}

#[derive(Debug)]
pub enum DriverError {
    Rpc(RpcError),
    /// The execution client did not answer VALID. Carries what it said and which block.
    NotValid { status: String, hash: String },
    NoPayloadId,
    Malformed(String),
}

impl From<RpcError> for DriverError {
    fn from(e: RpcError) -> Self {
        DriverError::Rpc(e)
    }
}

impl std::fmt::Display for DriverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DriverError::Rpc(e) => write!(f, "{e}"),
            DriverError::NotValid { status, hash } => write!(f, "execution client answered {status} for block {hash}"),
            DriverError::NoPayloadId => write!(f, "forkchoiceUpdated returned no payloadId"),
            DriverError::Malformed(m) => write!(f, "malformed engine response: {m}"),
        }
    }
}
impl std::error::Error for DriverError {}

#[derive(Clone, Debug)]
pub struct DriverConfig {
    pub genesis_timestamp: u64,
    pub fee_recipient: [u8; 20],
    /// How long to let the payload builder collect pool transactions before `getPayload`.
    pub build_delay: Duration,
    pub tick: Duration,
}

pub struct BlockDriver<E: Engine> {
    engine: E,
    cfg: DriverConfig,
    head: Head,
}

fn require_valid(status: &Value, hash: &str) -> Result<(), DriverError> {
    let s = status["status"].as_str().unwrap_or("MISSING");
    if s == "VALID" {
        Ok(())
    } else {
        Err(DriverError::NotValid { status: s.to_string(), hash: hash.to_string() })
    }
}

impl<E: Engine> BlockDriver<E> {
    pub fn new(engine: E, cfg: DriverConfig, head: Head) -> Self {
        BlockDriver { engine, cfg, head }
    }

    pub fn head(&self) -> &Head {
        &self.head
    }

    /// Tell the execution client which block is the head (also finalized). Needed on restart.
    pub fn sync_head(&self) -> Result<(), DriverError> {
        let r = self.engine.call("engine_forkchoiceUpdatedV3", json!([self.state(&self.head.hash), null]))?;
        require_valid(&r["payloadStatus"], &self.head.hash)
    }

    fn state(&self, hash: &str) -> Value {
        json!({ "headBlockHash": hash, "safeBlockHash": hash, "finalizedBlockHash": hash })
    }

    /// One full cycle: build on the current head, validate, make it the (final) head.
    pub fn produce_block(&mut self) -> Result<Head, DriverError> {
        let timestamp = self.cfg.genesis_timestamp + self.head.number + 1;
        let attrs = json!({
            "timestamp": format!("{timestamp:#x}"),
            "prevRandao": ZERO_HASH,
            "suggestedFeeRecipient": format!("0x{}", hex::encode(self.cfg.fee_recipient)),
            "withdrawals": [],
            "parentBeaconBlockRoot": ZERO_HASH,
        });
        let fcu = self.engine.call("engine_forkchoiceUpdatedV3", json!([self.state(&self.head.hash), attrs]))?;
        require_valid(&fcu["payloadStatus"], &self.head.hash)?;
        let id = fcu["payloadId"].as_str().ok_or(DriverError::NoPayloadId)?.to_string();

        if !self.cfg.build_delay.is_zero() {
            std::thread::sleep(self.cfg.build_delay);
        }

        let built = self.engine.call("engine_getPayloadV3", json!([id]))?;
        let payload = built["executionPayload"].clone();
        let new_head = Head::from_block_json(&payload)?;

        let status = self.engine.call("engine_newPayloadV3", json!([payload, [], ZERO_HASH]))?;
        require_valid(&status, &new_head.hash)?;

        let fin = self.engine.call("engine_forkchoiceUpdatedV3", json!([self.state(&new_head.hash), null]))?;
        require_valid(&fin["payloadStatus"], &new_head.hash)?;

        self.head = new_head.clone();
        Ok(new_head)
    }

    /// Produce blocks at a fixed rate until `stop` is set. First block is immediate.
    pub fn run(&mut self, stop: &AtomicBool, mut on_block: impl FnMut(&Head)) -> Result<(), DriverError> {
        let mut next = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            let head = self.produce_block()?;
            on_block(&head);
            next += self.cfg.tick;
            let now = Instant::now();
            if now > next + self.cfg.tick {
                next = now; // fell far behind: do not burst to catch up
            }
            while Instant::now() < next && !stop.load(Ordering::Relaxed) {
                std::thread::sleep((next - Instant::now()).min(Duration::from_millis(20)));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Fake execution client. Records calls; answers with a chain of blocks 0xb1, 0xb2, ...
    struct Fake {
        calls: RefCell<Vec<(String, Value)>>,
        new_payload_status: &'static str,
        payload_id: Option<&'static str>,
    }

    impl Fake {
        fn ok() -> Fake {
            Fake { calls: RefCell::new(vec![]), new_payload_status: "VALID", payload_id: Some("0x01") }
        }
    }

    impl Engine for &Fake {
        fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
            self.calls.borrow_mut().push((method.to_string(), params.clone()));
            let n = self.calls.borrow().iter().filter(|(m, _)| m == "engine_getPayloadV3").count().max(1);
            Ok(match method {
                "engine_forkchoiceUpdatedV3" => {
                    let id = if params[1].is_null() { Value::Null } else { json!(self.payload_id) };
                    json!({ "payloadStatus": { "status": "VALID" }, "payloadId": id })
                }
                "engine_getPayloadV3" => json!({ "executionPayload": {
                    "blockHash": format!("0xb{n}"), "blockNumber": format!("{n:#x}"),
                    "timestamp": format!("{:#x}", 1000 + n) } }),
                "engine_newPayloadV3" => json!({ "status": self.new_payload_status }),
                other => panic!("unexpected method {other}"),
            })
        }
    }

    fn cfg(tick_ms: u64) -> DriverConfig {
        DriverConfig {
            genesis_timestamp: 1000,
            fee_recipient: [0xaa; 20],
            build_delay: Duration::ZERO,
            tick: Duration::from_millis(tick_ms),
        }
    }

    fn genesis_head() -> Head {
        Head { number: 0, hash: "0xb0".into(), timestamp: 1000 }
    }

    #[test]
    fn produce_block_calls_in_order() {
        let f = Fake::ok();
        let mut d = BlockDriver::new(&f, cfg(1000), genesis_head());
        let h = d.produce_block().unwrap();
        assert_eq!(h, Head { number: 1, hash: "0xb1".into(), timestamp: 1001 });
        let names: Vec<String> = f.calls.borrow().iter().map(|c| c.0.clone()).collect();
        assert_eq!(names, [
            "engine_forkchoiceUpdatedV3", "engine_getPayloadV3",
            "engine_newPayloadV3", "engine_forkchoiceUpdatedV3",
        ]);
    }

    #[test]
    fn timestamp_is_genesis_plus_height_and_attrs_are_complete() {
        let f = Fake::ok();
        let mut d = BlockDriver::new(&f, cfg(1000), genesis_head());
        d.produce_block().unwrap();
        d.produce_block().unwrap();
        let calls = f.calls.borrow();
        let attrs2 = &calls[4].1[1]; // 2nd block's first fcu
        assert_eq!(attrs2["timestamp"], "0x3ea"); // 1000 + 2
        assert_eq!(attrs2["withdrawals"], json!([]));
        assert_eq!(attrs2["parentBeaconBlockRoot"], ZERO_HASH);
        assert_eq!(attrs2["suggestedFeeRecipient"], format!("0x{}", "aa".repeat(20)));
        assert_eq!(calls[4].1[0]["headBlockHash"], "0xb1"); // builds on previous block
    }

    #[test]
    fn new_payload_request_has_empty_blob_hashes_and_beacon_root() {
        let f = Fake::ok();
        BlockDriver::new(&f, cfg(1000), genesis_head()).produce_block().unwrap();
        let p = &f.calls.borrow()[2].1;
        assert_eq!(p[1], json!([]));
        assert_eq!(p[2], ZERO_HASH);
        assert_eq!(p[0]["blockHash"], "0xb1");
    }

    #[test]
    fn final_fcu_finalizes_new_head() {
        let f = Fake::ok();
        BlockDriver::new(&f, cfg(1000), genesis_head()).produce_block().unwrap();
        let last = &f.calls.borrow()[3].1[0];
        assert_eq!(last["headBlockHash"], "0xb1");
        assert_eq!(last["safeBlockHash"], "0xb1");
        assert_eq!(last["finalizedBlockHash"], "0xb1");
    }

    #[test]
    fn invalid_payload_stops_with_status_and_hash_and_keeps_head() {
        let f = Fake { new_payload_status: "INVALID", ..Fake::ok() };
        let mut d = BlockDriver::new(&f, cfg(1000), genesis_head());
        match d.produce_block() {
            Err(DriverError::NotValid { status, hash }) => assert_eq!((status.as_str(), hash.as_str()), ("INVALID", "0xb1")),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(d.head().number, 0);
    }

    #[test]
    fn syncing_status_is_also_an_error() {
        let f = Fake { new_payload_status: "SYNCING", ..Fake::ok() };
        assert!(matches!(
            BlockDriver::new(&f, cfg(1000), genesis_head()).produce_block(),
            Err(DriverError::NotValid { .. })
        ));
    }

    #[test]
    fn missing_payload_id_errors() {
        let f = Fake { payload_id: None, ..Fake::ok() };
        assert!(matches!(
            BlockDriver::new(&f, cfg(1000), genesis_head()).produce_block(),
            Err(DriverError::NoPayloadId)
        ));
    }

    #[test]
    fn sync_head_sends_fcu_without_attributes() {
        let f = Fake::ok();
        BlockDriver::new(&f, cfg(1000), genesis_head()).sync_head().unwrap();
        let c = f.calls.borrow();
        assert_eq!(c.len(), 1);
        assert!(c[0].1[1].is_null());
        assert_eq!(c[0].1[0]["finalizedBlockHash"], "0xb0");
    }

    #[test]
    fn run_ticks_at_fixed_rate_until_stopped() {
        let f = Fake::ok();
        let mut d = BlockDriver::new(&f, cfg(50), genesis_head());
        let stop = AtomicBool::new(false);
        let start = Instant::now();
        let mut seen = vec![];
        d.run(&stop, |h| {
            seen.push((h.number, start.elapsed()));
            if h.number == 5 {
                stop.store(true, Ordering::Relaxed);
            }
        })
        .unwrap();
        assert_eq!(seen.len(), 5);
        let t5 = seen[4].1.as_millis() as i64;
        assert!((t5 - 200).abs() < 100, "5th block at {t5} ms, expected ~200");
    }

    #[test]
    fn head_parses_block_and_payload_shapes() {
        let b = json!({ "number": "0x5", "hash": "0xab", "timestamp": "0x10" });
        assert_eq!(Head::from_block_json(&b).unwrap(), Head { number: 5, hash: "0xab".into(), timestamp: 16 });
        assert!(Head::from_block_json(&json!({})).is_err());
    }
}
