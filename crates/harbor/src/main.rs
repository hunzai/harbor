mod check;
mod cluster;
mod dashboard;
mod data;
mod exchange;
mod report;
mod up;

use clap::{Parser, Subcommand};
use harbor_chain::Config;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "harbor", about = "Offline EVM trading network: milestone 1 (local chain)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Args, Clone)]
struct ChainArgs {
    /// Public made-up seed all keys derive from (not a secret)
    #[arg(long, default_value = "harbor-dev")]
    seed: String,
    /// Number of bot accounts funded at genesis
    #[arg(long, default_value_t = 16)]
    bots: usize,
    /// Directory for generated files (genesis, keys, jwt, node data); gitignored
    #[arg(long, default_value = "data")]
    data: PathBuf,
}

impl ChainArgs {
    fn config(&self) -> Result<Config, String> {
        let cfg = Config { seed: self.seed.clone(), bot_count: self.bots, ..Config::default() };
        cfg.validate()?;
        Ok(cfg)
    }
}

#[derive(clap::Args, Clone)]
struct ClusterArgs {
    #[command(flatten)]
    chain: ChainArgs,
    #[arg(long)]
    reth_bin: Option<PathBuf>,
    #[arg(long, default_value = up::DEFAULT_RETH_CONFIG)]
    reth_config: PathBuf,
    /// Block interval in milliseconds
    #[arg(long, default_value_t = 1000)]
    interval_ms: u64,
}

impl ClusterArgs {
    fn opts(&self) -> Result<cluster::Opts, String> {
        Ok(cluster::Opts { cfg: self.chain.config()?, data: self.chain.data.clone(), reth_bin: self.reth_bin.clone(), reth_config: self.reth_config.clone(), interval_ms: self.interval_ms })
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Write genesis.json, accounts.json and jwt.hex into the data directory
    Genesis(ChainArgs),
    /// Start one reth node and produce a block every second until Ctrl-C
    Up {
        #[command(flatten)]
        chain: ChainArgs,
        #[arg(long, default_value_t = 8545)]
        http_port: u16,
        #[arg(long, default_value_t = 8551)]
        auth_port: u16,
        /// reth binary (default: $HARBOR_RETH, then tools/reth/current/reth from scripts/fetch-reth.sh)
        #[arg(long)]
        reth_bin: Option<PathBuf>,
        /// reth config file
        #[arg(long, default_value = up::DEFAULT_RETH_CONFIG)]
        reth_config: PathBuf,
    },
    /// Deploy hUSD, asset tokens, the exchange and markets; fund and deposit for bots
    Deploy {
        #[arg(long, default_value = "data")]
        data: PathBuf,
        #[arg(long, default_value = "http://localhost:8545")]
        http_url: String,
        /// How many bots (bot0..) get tokens and deposit them into the exchange
        #[arg(long, default_value_t = 8)]
        funded_bots: usize,
    },
    /// Run seeded order flow on the live exchange and compare with the reference matcher
    CheckExchange {
        #[arg(long, default_value = "data")]
        data: PathBuf,
        #[arg(long, default_value = "http://localhost:8545")]
        http_url: String,
        #[arg(long, default_value_t = 30)]
        ops: usize,
    },
    /// Simulate the bot market (seeded, deterministic) and write data/report.json
    Bots {
        #[arg(long, default_value = "data")]
        data: PathBuf,
        #[arg(long, default_value_t = 1)]
        seed: u64,
        #[arg(long, default_value_t = 600)]
        blocks: u64,
    },
    /// Serve the dashboard (block explorer + bot market report) on localhost
    Dashboard {
        #[arg(long, default_value = "data")]
        data: PathBuf,
        #[arg(long, default_value = "http://localhost:8545")]
        http_url: String,
        #[arg(long, default_value_t = 8080)]
        port: u16,
    },
    /// Run 4 validators (harbor-consensus), each with its own reth node, until Ctrl-C
    Cluster(ClusterArgs),
    /// Milestone 2 check on 4 real reth nodes: agreement, transfers, cadence, one down, restart
    ClusterTest(ClusterArgs),
    /// Check a running node: block cadence and signed transfers
    Check {
        #[arg(long, default_value = "data")]
        data: PathBuf,
        #[arg(long, default_value = "http://localhost:8545")]
        http_url: String,
    },
}

fn run(cli: Cli) -> Result<(), String> {
    match cli.cmd {
        Cmd::Genesis(c) => {
            let cfg = c.config()?;
            data::write_all(&c.data, &cfg, true).map_err(|e| e.to_string())?;
            println!("wrote genesis.json, accounts.json, jwt.hex to {}", c.data.display());
            println!("keys are derived from the public seed {:?}: made-up and valueless", cfg.seed);
            Ok(())
        }
        Cmd::Up { chain, http_port, auth_port, reth_bin, reth_config } => {
            up::run(&chain.config()?, &chain.data, &up::RethOpts { bin: reth_bin, config: reth_config }, http_port, auth_port)
        }
        Cmd::Cluster(a) => cluster::run(a.opts()?),
        Cmd::ClusterTest(a) => cluster::test(a.opts()?),
        Cmd::Check { data, http_url } => check::run(&http_url, &data),
        Cmd::Bots { data, seed, blocks } => {
            let m = report::run(&data, &harbor_bots::BotConfig { seed, blocks, ..Default::default() })?;
            println!("{m}");
            Ok(())
        }
        Cmd::Dashboard { data, http_url, port } => dashboard::serve(&data, &http_url, port),
        Cmd::Deploy { data, http_url, funded_bots } => exchange::deploy(&http_url, &data, funded_bots),
        Cmd::CheckExchange { data, http_url, ops } => {
            let m = exchange::check(&http_url, &data, ops)?;
            println!("PASS exchange   {m}");
            Ok(())
        }
    }
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
