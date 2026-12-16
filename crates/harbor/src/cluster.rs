//! Four validators, each with its own official reth node, driven by harbor-consensus.
//! `harbor cluster` runs them; `harbor cluster-test` runs them through the milestone 2 checks.
use crate::{data, up};
use harbor_chain::tx::{self, Transfer};
use harbor_chain::{Accounts, Config};
use harbor_cluster::app::{AppConfig, Pacer, Reth};
use harbor_cluster::runtime::{self, Network, Report, Validator, ValidatorSpec};
use harbor_cluster::walstore::FileWalStore;
use harbor_consensus::{Keys, Timeouts};
use harbor_engine::driver::Head;
use harbor_engine::{JwtSecret, RpcClient};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const N: usize = 4;
const HTTP0: u16 = 8600;
const AUTH0: u16 = 8700;
const P2P0: u16 = 30400;

pub struct Opts {
    pub cfg: Config,
    pub data: PathBuf,
    pub reth_bin: Option<PathBuf>,
    pub reth_config: PathBuf,
    pub interval_ms: u64,
}

pub fn ports(i: usize) -> (u16, u16, u16) {
    (HTTP0 + i as u16, AUTH0 + i as u16, P2P0 + i as u16)
}

fn url(port: u16) -> String {
    format!("http://{}:{port}", std::net::Ipv4Addr::LOCALHOST)
}

fn validator_dir(data: &Path, i: usize) -> PathBuf {
    data.join("validators").join(format!("v{i}"))
}

/// reth args for validator i: the single-node args pointed at its own directory, plus no IPC socket
/// (all four would otherwise fight over the default one).
pub fn node_args(data: &Path, reth_config: &Path, i: usize) -> Vec<String> {
    let (h, a, p) = ports(i);
    let mut args = up::reth_args(&validator_dir(data, i), reth_config, h, a, p);
    args.push("--ipcdisable".into());
    args
}

pub struct Cluster {
    opts: Opts,
    bin: PathBuf,
    keys: Keys,
    jwt: JwtSecret,
    net: Arc<Network>,
    pacer: Pacer,
    tx: Sender<Report>,
    pub rx: Receiver<Report>,
    reth: Vec<Option<Child>>,
    vals: Vec<Option<Validator>>,
    fee: [u8; 20],
}

impl Cluster {
    pub fn launch(opts: Opts) -> Result<Cluster, String> {
        opts.cfg.validate()?;
        let bin = up::resolve_reth(opts.reth_bin.as_deref(), std::env::var("HARBOR_RETH").ok().as_deref(), &up::default_reth())?;
        println!("using {} ({})", bin.display(), up::reth_version(&bin));
        data::write_all(&opts.data, &opts.cfg, false).map_err(|e| e.to_string())?;
        data::verify_matches(&opts.data, &opts.cfg)?;
        if !opts.reth_config.is_file() {
            return Err(format!("reth config not found at {}", opts.reth_config.display()));
        }
        for i in 0..N {
            let (h, a, p) = ports(i);
            for port in [h, a, p] {
                std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).map_err(|e| format!("port {port} is not available ({e})"))?;
            }
        }
        let jwt = JwtSecret::from_hex(&fs::read_to_string(opts.data.join("jwt.hex")).map_err(|e| e.to_string())?)?;
        let leader = Accounts::from_config(&opts.cfg).by_name("leader").expect("leader").address;
        let (tx, rx) = channel();
        let mut c = Cluster {
            keys: Keys::from_seed(&opts.cfg.seed, N),
            jwt,
            net: Network::new(N),
            // slot 1 starts a few seconds from now, after the nodes are up
            pacer: Pacer { t0: Instant::now() + Duration::from_secs(8), interval: Duration::from_millis(opts.interval_ms) },
            tx,
            rx,
            reth: (0..N).map(|_| None).collect(),
            vals: (0..N).map(|_| None).collect(),
            fee: leader,
            bin,
            opts,
        };
        for i in 0..N {
            c.start_reth(i)?;
        }
        for i in 0..N {
            c.start_validator(i)?;
        }
        Ok(c)
    }

    fn start_reth(&mut self, i: usize) -> Result<(), String> {
        let dir = validator_dir(&self.opts.data, i);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        for f in ["genesis.json", "jwt.hex"] {
            if !dir.join(f).exists() {
                fs::copy(self.opts.data.join(f), dir.join(f)).map_err(|e| e.to_string())?;
            }
        }
        let log_path = dir.join("reth.log");
        let log = OpenOptions::new().create(true).append(true).open(&log_path).map_err(|e| e.to_string())?;
        let mut child = Command::new(&self.bin)
            .args(node_args(&self.opts.data, &self.opts.reth_config, i))
            .stdout(Stdio::from(log.try_clone().map_err(|e| e.to_string())?))
            .stderr(Stdio::from(log))
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", self.bin.display()))?;
        up::wait_for_rpc(&RpcClient::new(&url(ports(i).0), None), &mut child, &log_path)?;
        self.reth[i] = Some(child);
        Ok(())
    }

    pub fn http(&self, i: usize) -> RpcClient {
        RpcClient::new(&url(ports(i).0), None)
    }

    fn start_validator(&mut self, i: usize) -> Result<(), String> {
        let latest = self.http(i).call("eth_getBlockByNumber", json!(["latest", false])).map_err(|e| e.to_string())?;
        let head = Head::from_block_json(&latest).map_err(|e| e.to_string())?;
        let engine = RpcClient::new(&url(ports(i).1), Some(self.jwt.clone()));
        let cfg = AppConfig { me: i, genesis_timestamp: self.opts.cfg.genesis_timestamp, fee_recipient: self.fee, build_delay: Duration::from_millis(50) };
        let reth = Reth::new(engine, cfg, self.pacer, head);
        let wal = FileWalStore::open(&validator_dir(&self.opts.data, i).join("wal.log")).map_err(|e| e.to_string())?;
        self.net.set_down(i, false);
        self.vals[i] = Some(runtime::spawn(ValidatorSpec {
            me: i,
            keys: self.keys.clone(),
            timeouts: Timeouts { propose_ms: 700, prevote_ms: 350, precommit_ms: 350, round_delta_ms: 200, tick_ms: 300 },
            app: reth.clone(),
            fin: reth,
            wal: Box::new(wal),
            net: self.net.clone(),
            pacer: self.pacer,
            reports: self.tx.clone(),
        }));
        Ok(())
    }

    /// Stop validator i and its reth (reth gets SIGTERM and time to flush).
    pub fn kill(&mut self, i: usize) {
        self.vals[i].take(); // dropping stops the thread
        self.net.set_down(i, true);
        if let Some(mut c) = self.reth[i].take() {
            up::terminate_gracefully(&mut c, Duration::from_secs(30));
        }
    }

    pub fn restart(&mut self, i: usize) -> Result<(), String> {
        self.start_reth(i)?;
        self.start_validator(i)
    }

    pub fn shutdown(&mut self) {
        for v in self.vals.iter_mut() {
            v.take();
        }
        for c in self.reth.iter().flatten() {
            let _ = Command::new("kill").args(["-TERM", &c.id().to_string()]).status();
        }
        for c in self.reth.iter_mut().filter_map(|c| c.take()) {
            let mut c = c;
            up::terminate_gracefully(&mut c, Duration::from_secs(30));
        }
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------- reading the chain

fn hex_u64(v: &Value) -> u64 {
    u64::from_str_radix(v.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).unwrap_or(0)
}

fn height(c: &RpcClient) -> Option<u64> {
    c.call("eth_blockNumber", json!([])).ok().map(|v| hex_u64(&v))
}

/// (hash, stateRoot, parentHash) of block `n`, if the node has it.
fn block_id(c: &RpcClient, n: u64) -> Option<(String, String, String)> {
    let b = c.call("eth_getBlockByNumber", json!([format!("{n:#x}"), false])).ok()?;
    let s = |k: &str| b[k].as_str().map(str::to_string);
    Some((s("hash")?, s("stateRoot")?, s("parentHash")?))
}

/// Every node in `who` that has height h must report identical hash, state root and parent.
fn agree(cl: &Cluster, who: &[usize], from: u64, to: u64) -> Result<u64, String> {
    let mut compared = 0;
    for h in from..=to {
        let ids: Vec<_> = who.iter().filter_map(|&i| block_id(&cl.http(i), h).map(|b| (i, b))).collect();
        if let Some((_, first)) = ids.first() {
            for (i, b) in &ids {
                if b != first {
                    return Err(format!("height {h}: validator {i} has {b:?}, others have {first:?}"));
                }
            }
            if ids.len() == who.len() {
                compared += 1;
            }
        }
    }
    Ok(compared)
}

fn wait_until(secs: u64, what: &str, mut ok: impl FnMut() -> bool) -> Result<(), String> {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(format!("timed out after {secs} s waiting for {what}"))
}

fn drain_fatal(cl: &Cluster) -> Result<(), String> {
    while let Ok(r) = cl.rx.try_recv() {
        if let Report::Fatal { validator, error } = r {
            return Err(format!("validator {validator} stopped itself: {error}"));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- commands

/// `harbor cluster`: run until Ctrl-C.
pub fn run(opts: Opts) -> Result<(), String> {
    let mut cl = Cluster::launch(opts)?;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s = stop.clone();
    ctrlc::set_handler(move || s.store(true, std::sync::atomic::Ordering::Relaxed)).map_err(|e| e.to_string())?;
    println!("4 validators running (RPC ports {}-{}); Ctrl-C to stop", HTTP0, HTTP0 + 3);
    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
        match cl.rx.recv_timeout(Duration::from_millis(200)) {
            Ok(Report::Decided { validator: 0, block, head }) => println!("block {:>6}  {}  proposer v{}", head.number, head.hash, block.proposer),
            Ok(Report::Fatal { validator, error }) => return Err(format!("validator {validator} stopped itself: {error}")),
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    println!("stopping validators and reth nodes...");
    cl.shutdown();
    Ok(())
}

fn pass(name: &str, msg: String) {
    println!("PASS {name:<11} {msg}");
}

/// `harbor cluster-test`: the milestone 2 checks against four real reth nodes.
pub fn test(opts: Opts) -> Result<(), String> {
    let wipe = opts.data.join("validators");
    if wipe.exists() {
        println!("removing old {} for a clean run", wipe.display());
        fs::remove_dir_all(&wipe).map_err(|e| e.to_string())?;
    }
    let mut cl = Cluster::launch(opts)?;
    let all: Vec<usize> = (0..N).collect();

    // 1. all four nodes produce blocks and agree
    wait_until(90, "all four nodes to reach height 8", || all.iter().all(|&i| height(&cl.http(i)).unwrap_or(0) >= 8))?;
    drain_fatal(&cl)?;
    let top = all.iter().filter_map(|&i| height(&cl.http(i))).min().unwrap_or(0);
    let n = agree(&cl, &all, 1, top)?;
    pass("agreement", format!("{n} heights: identical block hash, state root and parent on all 4 reth nodes"));

    // 2. signed transfers sent to every node are mined identically everywhere
    pass("transfers", transfers(&cl)?);

    // 3. cadence on one node
    let mut stamps = vec![];
    let mut last = height(&cl.http(0)).unwrap_or(0);
    wait_until(60, "11 new blocks", || {
        let h = height(&cl.http(0)).unwrap_or(0);
        if h > last {
            stamps.push(Instant::now());
            last = h;
        }
        stamps.len() >= 11
    })?;
    let gaps: Vec<f64> = stamps.windows(2).map(|w| (w[1] - w[0]).as_secs_f64()).collect();
    let mean = gaps.iter().sum::<f64>() / gaps.len() as f64;
    let max = gaps.iter().cloned().fold(0.0, f64::max);
    if !(0.85..=1.2).contains(&mean) || max > 2.0 {
        return Err(format!("FAIL cadence: mean {mean:.3} s, max {max:.3} s"));
    }
    pass("cadence", format!("mean {mean:.3} s, max {max:.3} s over {} blocks", gaps.len()));

    // 4. one validator down: the other three keep finalizing
    let before = height(&cl.http(0)).unwrap_or(0);
    println!("stopping validator 3 and its reth ...");
    cl.kill(3);
    let t = Instant::now();
    wait_until(90, "10 more blocks with validator 3 down", || height(&cl.http(0)).unwrap_or(0) >= before + 10)?;
    let took = t.elapsed().as_secs_f64();
    drain_fatal(&cl)?;
    let n = agree(&cl, &[0, 1, 2], before, before + 10)?;
    pass("one-down", format!("10 blocks in {took:.1} s with 3 of 4 validators; {n} heights identical on the 3 nodes"));

    // 5. the stopped validator comes back from its WAL and its reth, and catches up
    println!("restarting validator 3 ...");
    cl.restart(3)?;
    wait_until(120, "validator 3 to catch up", || {
        let (a, b) = (height(&cl.http(3)).unwrap_or(0), height(&cl.http(0)).unwrap_or(0));
        a + 1 >= b && a > before + 10
    })?;
    drain_fatal(&cl)?;
    let top = all.iter().filter_map(|&i| height(&cl.http(i))).min().unwrap_or(0);
    let n = agree(&cl, &all, 1, top)?;
    pass("catch-up", format!("validator 3 back at height {}; all {n} heights identical on all 4 nodes", height(&cl.http(3)).unwrap_or(0)));

    println!("shutting down ...");
    cl.shutdown();
    println!("milestone 2 check passed");
    Ok(())
}

const WEI_PER_HBR: u128 = 1_000_000_000_000_000_000;

fn transfers(cl: &Cluster) -> Result<String, String> {
    let accounts = data::load_accounts(&cl.opts.data)?;
    let find = |n: &str| accounts.iter().find(|a| a.name == n).ok_or(format!("account {n} missing"));
    let (from, to) = (find("bot0")?, find("bot1")?);
    let (from_a, to_a) = (format!("0x{}", hex::encode(from.address)), format!("0x{}", hex::encode(to.address)));
    let c0 = cl.http(0);
    let chain_id = hex_u64(&c0.call("eth_chainId", json!([])).map_err(|e| e.to_string())?);
    let nonce0 = hex_u64(&c0.call("eth_getTransactionCount", json!([from_a, "pending"])).map_err(|e| e.to_string())?);
    let bal = |i: usize, a: &str, at: &str| -> Result<u128, String> {
        let v = cl.http(i).call("eth_getBalance", json!([a, at])).map_err(|e| e.to_string())?;
        u128::from_str_radix(v.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16).map_err(|e| e.to_string())
    };
    let to_before = bal(0, &to_a, "latest")?;

    let mut hashes = vec![];
    for k in 0..5u64 {
        let t = Transfer { chain_id, nonce: nonce0 + k, to: to.address, value_wei: WEI_PER_HBR, max_priority_fee: 1_000_000_000, max_fee: 3_000_000_000, gas_limit: 21_000, data: vec![], create: false };
        let raw = format!("0x{}", hex::encode(tx::sign(&t, &from.secret)));
        for i in 0..N {
            // no tx gossip between the four nodes yet: every node gets every transaction
            cl.http(i).call("eth_sendRawTransaction", json!([raw])).map_err(|e| format!("node {i}: {e}"))?;
        }
        hashes.push(format!("0x{}", hex::encode(tx::tx_hash(&hex::decode(&raw[2..]).unwrap()))));
    }
    let mut last_block = 0;
    for h in &hashes {
        let mut seen: Vec<(String, u64)> = vec![];
        wait_until(60, &format!("receipt for {h} on all nodes"), || {
            seen.clear();
            for i in 0..N {
                match cl.http(i).call("eth_getTransactionReceipt", json!([h])) {
                    Ok(r) if !r.is_null() && r["status"] == "0x1" => seen.push((r["blockHash"].as_str().unwrap_or("").to_string(), hex_u64(&r["blockNumber"]))),
                    _ => return false,
                }
            }
            true
        })?;
        if seen.iter().any(|s| s != &seen[0]) {
            return Err(format!("FAIL transfers: nodes disagree where {h} was mined: {seen:?}"));
        }
        last_block = last_block.max(seen[0].1);
    }
    let at = format!("{last_block:#x}");
    for i in 0..N {
        let got = bal(i, &to_a, &at)?;
        if got != to_before + 5 * WEI_PER_HBR {
            return Err(format!("FAIL transfers: node {i} receiver balance {got}, expected {}", to_before + 5 * WEI_PER_HBR));
        }
    }
    let _ = from_a;
    Ok(format!("5 transfers of 1 HBR sent to all 4 nodes, mined in the same blocks (last: {last_block}), receiver balance exact on every node"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports_are_distinct_per_validator_and_per_kind() {
        let mut all = vec![];
        for i in 0..N {
            let (h, a, p) = ports(i);
            all.extend([h, a, p]);
        }
        let set: std::collections::HashSet<_> = all.iter().collect();
        assert_eq!(set.len(), all.len());
    }

    #[test]
    fn node_args_use_the_validators_own_directory_and_no_ipc() {
        let a = node_args(Path::new("data"), Path::new("config/reth.toml"), 2).join(" ");
        assert!(a.contains("--datadir data/validators/v2/node0"), "{a}");
        assert!(a.contains("--chain data/validators/v2/genesis.json"));
        assert!(a.contains("--http.port 8602") && a.contains("--authrpc.port 8702") && a.contains("--port 30402"));
        assert!(a.ends_with("--ipcdisable"));
        assert!(a.contains("--max-outbound-peers 0"), "stays offline");
    }
}
