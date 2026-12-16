use crate::data;
use harbor_chain::{Accounts, Config};
use harbor_engine::driver::{BlockDriver, DriverConfig, Head};
use harbor_engine::{JwtSecret, RpcClient};
use serde_json::json;
use std::fs::{self, File};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const P2P_PORT: u16 = 30303;
/// Where `scripts/fetch-reth.sh` installs the pinned official release.
pub const DEFAULT_RETH: &str = "tools/reth/current/reth";
/// The loopback address as text (never written as a literal, and nothing binds elsewhere).
fn loopback() -> String {
    std::net::Ipv4Addr::LOCALHOST.to_string()
}

/// Default binary: the `current` link if there is one, else the version pinned in `config/reth.lock`
/// (a copy without symlinks).
pub fn default_reth() -> PathBuf {
    let link = PathBuf::from(DEFAULT_RETH);
    if link.exists() {
        return link;
    }
    let version = std::fs::read_to_string("config/reth.lock")
        .ok()
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix("RETH_VERSION=").map(|v| v.trim().to_string())));
    match version {
        Some(v) => PathBuf::from(format!("tools/reth/{v}/reth")),
        None => link,
    }
}

pub const DEFAULT_RETH_CONFIG: &str = "config/reth.toml";

/// Which reth binary to run: `--reth-bin`, then `$HARBOR_RETH`, then the fetched release.
/// Deliberately no PATH fallback, so the pinned, verified version is the one that runs.
pub fn resolve_reth(explicit: Option<&Path>, env: Option<&str>, default: &Path) -> Result<PathBuf, String> {
    let (path, source) = match (explicit, env) {
        (Some(p), _) => (p.to_path_buf(), "--reth-bin"),
        (None, Some(e)) if !e.is_empty() => (PathBuf::from(e), "$HARBOR_RETH"),
        _ => (default.to_path_buf(), "default"),
    };
    if path.is_file() {
        Ok(path)
    } else {
        Err(format!("reth not found at {} (from {source}); run scripts/fetch-reth.sh to download the pinned official release", path.display()))
    }
}

pub(crate) fn reth_version(bin: &Path) -> String {
    Command::new(bin)
        .arg("--version")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|t| t.lines().next().map(str::to_string))
        .unwrap_or_else(|| "unknown version".into())
}

/// Arguments for an offline, single reth node that only talks to us on localhost.
pub fn reth_args(data: &Path, reth_config: &Path, http_port: u16, auth_port: u16, p2p_port: u16) -> Vec<String> {
    let d = |f: &str| data.join(f).display().to_string();
    let mut a: Vec<String> = ["node", "--chain"].map(String::from).to_vec();
    a.push(d("genesis.json"));
    a.extend(["--datadir".into(), d("node0")]);
    a.extend(["--config".into(), reth_config.display().to_string()]);
    a.extend(["--http".into(), "--http.addr".into(), loopback()]);
    a.extend(["--http.port".into(), http_port.to_string()]);
    a.extend(["--http.api".into(), "eth,net,web3,txpool".into()]);
    a.extend(["--authrpc.addr".into(), loopback()]);
    a.extend(["--authrpc.port".into(), auth_port.to_string()]);
    a.extend(["--authrpc.jwtsecret".into(), d("jwt.hex")]);
    a.extend(["--addr".into(), loopback(), "--port".into(), p2p_port.to_string()]);
    a.extend(["--disable-discovery", "--no-persist-peers"].map(String::from));
    a.extend(["--max-outbound-peers", "0", "--max-inbound-peers", "0"].map(String::from));
    a
}

fn ensure_ports_free(ports: &[u16]) -> Result<(), String> {
    for p in ports {
        TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, *p)).map_err(|e| format!("port {p} is not available ({e}); stop the other process or pass another --http-port/--auth-port"))?;
    }
    Ok(())
}

fn log_tail(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(15)..].join("\n")
}

pub(crate) fn wait_for_rpc(http: &RpcClient, child: &mut Child, log: &Path) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("reth exited early ({status}). Last log lines:\n{}", log_tail(log)));
        }
        if http.call("eth_chainId", json!([])).is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err(format!("reth did not answer RPC within 90 s. Last log lines:\n{}", log_tail(log)))
}

/// Stops reth with SIGTERM and waits for it to flush state to disk; SIGKILL only after `grace`.
/// A straight kill loses the blocks reth still holds in memory.
pub(crate) fn terminate_gracefully(child: &mut Child, grace: Duration) {
    let _ = Command::new("kill").args(["-TERM", &child.id().to_string()]).status();
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
}

struct StopOnDrop(Child);
impl Drop for StopOnDrop {
    fn drop(&mut self) {
        println!("stopping reth (waiting for it to flush state)...");
        terminate_gracefully(&mut self.0, Duration::from_secs(30));
    }
}

pub struct RethOpts {
    pub bin: Option<PathBuf>,
    pub config: PathBuf,
}

pub fn run(cfg: &Config, data: &Path, reth: &RethOpts, http_port: u16, auth_port: u16) -> Result<(), String> {
    let bin = resolve_reth(reth.bin.as_deref(), std::env::var("HARBOR_RETH").ok().as_deref(), &default_reth())?;
    if !reth.config.is_file() {
        return Err(format!("reth config not found at {}", reth.config.display()));
    }
    println!("using {} ({})", bin.display(), reth_version(&bin));
    data::write_all(data, cfg, false).map_err(|e| e.to_string())?;
    data::verify_matches(data, cfg)?;
    ensure_ports_free(&[http_port, auth_port, P2P_PORT])?;

    let log_path = data.join("reth.log");
    let log = File::create(&log_path).map_err(|e| e.to_string())?;
    let child = Command::new(&bin)
        .args(reth_args(data, &reth.config, http_port, auth_port, P2P_PORT))
        .stdout(Stdio::from(log.try_clone().map_err(|e| e.to_string())?))
        .stderr(Stdio::from(log))
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", bin.display()))?;
    let mut child = StopOnDrop(child);
    println!("reth started (log: {})", log_path.display());

    let http = RpcClient::new(&format!("http://localhost:{http_port}"), None);
    wait_for_rpc(&http, &mut child.0, &log_path)?;

    let jwt = JwtSecret::from_hex(&fs::read_to_string(data.join("jwt.hex")).map_err(|e| e.to_string())?)?;
    let engine = RpcClient::new(&format!("http://localhost:{auth_port}"), Some(jwt));

    let chain_id = http.call("eth_chainId", json!([])).map_err(|e| e.to_string())?;
    if chain_id.as_str() != Some(&format!("{:#x}", cfg.chain_id)) {
        return Err(format!("node chain id {chain_id} does not match config {}; wipe {} or use the same --seed", cfg.chain_id, data.display()));
    }
    let latest = http.call("eth_getBlockByNumber", json!(["latest", false])).map_err(|e| e.to_string())?;
    let head = Head::from_block_json(&latest).map_err(|e| e.to_string())?;
    println!("resuming from block {} ({})", head.number, head.hash);

    let leader = Accounts::from_config(cfg).by_name("leader").expect("leader exists").address;
    let mut driver = BlockDriver::new(
        engine,
        DriverConfig {
            genesis_timestamp: cfg.genesis_timestamp,
            fee_recipient: leader,
            build_delay: Duration::from_millis(100),
            tick: Duration::from_secs(1),
        },
        head,
    );
    driver.sync_head().map_err(|e| e.to_string())?;

    let stop = Arc::new(AtomicBool::new(false));
    let s = stop.clone();
    ctrlc::set_handler(move || s.store(true, Ordering::Relaxed)).map_err(|e| e.to_string())?;

    println!("producing a block every second; Ctrl-C to stop");
    driver
        .run(&stop, |h| println!("block {:>6}  {}  ts {}", h.number, h.hash, h.timestamp))
        .map_err(|e| e.to_string())?;
    println!("stopped at block {}", driver.head().number);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reth_args_are_offline_and_localhost() {
        let a = reth_args(Path::new("data"), Path::new("config/reth.toml"), 8545, 8551, 30303).join(" ");
        assert!(a.starts_with("node --chain data/genesis.json --datadir data/node0 --config config/reth.toml"));
        assert!(a.contains(&format!("--http.addr {}", loopback())));
        assert!(a.contains(&format!("--authrpc.addr {} --authrpc.port 8551 --authrpc.jwtsecret data/jwt.hex", loopback())));
        assert!(a.contains("--disable-discovery --no-persist-peers"));
        assert!(a.contains("--max-outbound-peers 0 --max-inbound-peers 0"));
        assert!(!a.contains(&["0"; 4].join(".")), "never bind all interfaces");
    }

    #[test]
    fn resolve_reth_prefers_flag_then_env_then_default() {
        let d = tempfile::tempdir().unwrap();
        let mk = |n: &str| {
            let p = d.path().join(n);
            fs::write(&p, "").unwrap();
            p
        };
        let (flag, envp, def) = (mk("flag"), mk("env"), mk("def"));
        let e = envp.to_str().unwrap();
        assert_eq!(resolve_reth(Some(&flag), Some(e), &def).unwrap(), flag);
        assert_eq!(resolve_reth(None, Some(e), &def).unwrap(), envp);
        assert_eq!(resolve_reth(None, Some(""), &def).unwrap(), def);
        assert_eq!(resolve_reth(None, None, &def).unwrap(), def);
    }

    #[test]
    fn missing_reth_tells_you_to_run_the_fetch_script() {
        let e = resolve_reth(None, None, Path::new("/nonexistent/reth")).unwrap_err();
        assert!(e.contains("scripts/fetch-reth.sh") && e.contains("/nonexistent/reth"));
        assert!(resolve_reth(Some(Path::new("/nope")), None, Path::new("/x")).unwrap_err().contains("--reth-bin"));
    }

    #[test]
    fn terminate_gracefully_uses_sigterm_and_returns_quickly() {
        // `sleep` exits on SIGTERM; we must not have needed SIGKILL (which would also be fast),
        // so check the exit signal is 15.
        use std::os::unix::process::ExitStatusExt;
        let mut c = Command::new("sleep").arg("60").spawn().unwrap();
        let start = Instant::now();
        terminate_gracefully(&mut c, Duration::from_secs(5));
        assert!(start.elapsed() < Duration::from_secs(3));
        assert_eq!(c.try_wait().unwrap().unwrap().signal(), Some(15));
    }

    #[test]
    fn terminate_gracefully_escalates_to_kill_after_grace() {
        use std::os::unix::process::ExitStatusExt;
        // A shell that ignores SIGTERM must still be stopped once the grace period runs out.
        let mut c = Command::new("sh").args(["-c", "trap '' TERM; while true; do sleep 1; done"]).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(300)); // let the trap install
        terminate_gracefully(&mut c, Duration::from_millis(800));
        assert_eq!(c.try_wait().unwrap().unwrap().signal(), Some(9));
    }

    #[test]
    fn busy_port_gives_readable_error() {
        let l = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        let e = ensure_ports_free(&[port]).unwrap_err();
        assert!(e.contains(&port.to_string()) && e.contains("not available"));
    }
}

#[cfg(test)]
mod config_tests {
    /// config/reth.toml must be valid TOML and keep the node offline.
    #[test]
    fn reth_toml_parses_and_is_offline() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/reth.toml");
        let v: toml::Value = std::fs::read_to_string(path).unwrap().parse().expect("valid TOML");
        let conn = &v["peers"]["connection_info"];
        assert_eq!(conn["max_outbound"].as_integer(), Some(0));
        assert_eq!(conn["max_inbound"].as_integer(), Some(0));
        assert_eq!(v["peers"]["trusted_nodes_only"].as_bool(), Some(true));
        assert_eq!(v["bootnodes"].as_array().map(|a| a.len()), Some(0));
    }
}
