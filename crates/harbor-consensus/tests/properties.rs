//! Properties of the consensus core under attack, over many seeds. Every scenario must give:
//!   safety:   no two honest nodes ever decide different blocks at one height (violations empty)
//!   liveness: every honest node reaches the target height within the time budget
//!   agreement: all honest chains identical at the target height
use harbor_consensus::sim::{run, Crash, Partition, SimConfig, SimResult};

fn assert_good(name: &str, seed: u64, cfg: &SimConfig, r: &SimResult) {
    assert!(r.violations.is_empty(), "{name} seed {seed}: SAFETY VIOLATION: {:?}", r.violations);
    assert!(
        r.finished_at_ms.is_some(),
        "{name} seed {seed}: no liveness: chain lengths {:?}, (height,round) {:?} after {} ms",
        r.chains.iter().map(|c| c.len()).collect::<Vec<_>>(),
        r.positions,
        cfg.max_time_ms
    );
    let gone = |i: usize| cfg.crashes.iter().any(|c| c.node == i && c.up_at_ms > cfg.max_time_ms);
    let honest: Vec<usize> = (0..cfg.n).filter(|i| cfg.byzantine != Some(*i) && !gone(*i)).collect();
    let first = &r.chains[honest[0]][..cfg.target_height as usize];
    for &i in &honest {
        assert_eq!(&r.chains[i][..cfg.target_height as usize], first, "{name} seed {seed}: node {i} differs");
    }
}

fn many(name: &str, seeds: std::ops::Range<u64>, make: impl Fn(u64) -> SimConfig) {
    // HARBOR_SEEDS=500 cargo test --release -p harbor-bft  runs that many seeds per scenario (soak)
    let seeds = match std::env::var("HARBOR_SEEDS").ok().and_then(|v| v.parse::<u64>().ok()) {
        Some(n) => 0..n,
        None => seeds,
    };
    let mut worst = 0;
    let mut total_msgs = 0;
    for seed in seeds.clone() {
        let cfg = make(seed);
        let r = run(cfg.clone());
        assert_good(name, seed, &cfg, &r);
        worst = worst.max(r.finished_at_ms.unwrap());
        total_msgs += r.messages_sent;
    }
    eprintln!("{name}: {} seeds ok, slowest finished at {worst} ms simulated, {total_msgs} messages", seeds.end - seeds.start);
}

#[test]
fn clean_network() {
    many("clean", 0..40, SimConfig::new);
}

#[test]
fn one_validator_down_for_the_whole_run() {
    many("one down", 0..40, |s| {
        let mut c = SimConfig::new(s);
        // node 3 crashes at once and never returns; 3 of 4 is still a quorum
        c.crashes = vec![Crash { node: 3, down_at_ms: 0, up_at_ms: u64::MAX / 2 }];
        c.byzantine = None;
        c
    });
}

#[test]
fn crash_and_restart_from_the_wal() {
    many("crash+restart", 0..60, |s| {
        let mut c = SimConfig::new(s);
        let node = (s % 4) as usize;
        let down = 500 + (s * 137) % 4_000;
        c.crashes = vec![Crash { node, down_at_ms: down, up_at_ms: down + 3_000 + (s * 31) % 5_000 }];
        c
    });
}

#[test]
fn everyone_crashes_and_recovers() {
    many("all crash", 0..30, |s| {
        let mut c = SimConfig::new(s);
        c.crashes = (0..4).map(|n| Crash { node: n, down_at_ms: 2_000 + n as u64 * 300 + s * 7 % 500, up_at_ms: 6_000 + n as u64 * 500 }).collect();
        c
    });
}

#[test]
fn partition_then_heal() {
    many("partition", 0..40, |s| {
        let mut c = SimConfig::new(s);
        // 2-2 split: neither side has a quorum, so nobody may decide; after healing progress resumes
        c.partitions = vec![Partition { from_ms: 1_000, until_ms: 12_000, groups: vec![vec![0, 1], vec![2, 3]] }];
        c
    });
}

#[test]
fn isolated_minority_catches_up() {
    many("isolated", 0..40, |s| {
        let mut c = SimConfig::new(s);
        c.partitions = vec![Partition { from_ms: 500, until_ms: 15_000, groups: vec![vec![0, 1, 2], vec![3]] }];
        c
    });
}

#[test]
fn lossy_network() {
    many("10% drops", 0..40, |s| {
        let mut c = SimConfig::new(s);
        c.drop_permille = 100;
        c.max_time_ms = 1_200_000;
        c
    });
}

#[test]
fn equivocating_validator() {
    many("byzantine", 0..80, |s| {
        let mut c = SimConfig::new(s);
        c.byzantine = Some((s % 4) as usize);
        c
    });
}

#[test]
fn equivocator_plus_drops_plus_crash() {
    many("byzantine+faults", 0..40, |s| {
        let mut c = SimConfig::new(s);
        c.byzantine = Some(0);
        c.drop_permille = 50;
        c.max_time_ms = 1_800_000;
        // one honest node also bounces; the other two honest nodes + ... only 2 honest alive for a while:
        // quorum is 3 of 4, so progress pauses until it is back, and safety must hold throughout
        c.crashes = vec![Crash { node: 2, down_at_ms: 3_000, up_at_ms: 9_000 }];
        c
    });
}

#[test]
fn same_seed_replays_identically() {
    let mk = || {
        let mut c = SimConfig::new(99);
        c.byzantine = Some(1);
        c.drop_permille = 50;
        c.crashes = vec![Crash { node: 2, down_at_ms: 3_000, up_at_ms: 8_000 }];
        c.max_time_ms = 1_200_000;
        c
    };
    let (a, b) = (run(mk()), run(mk()));
    assert_eq!(a.digest, b.digest);
    assert_eq!(a.finished_at_ms, b.finished_at_ms);
    assert_eq!(a.messages_sent, b.messages_sent);
    assert!(a.violations.is_empty());
}

/// No quorum, no decisions: with two of four validators down nothing may be decided (and nothing breaks).
#[test]
fn no_progress_without_a_quorum() {
    let mut c = SimConfig::new(5);
    c.crashes = vec![Crash { node: 2, down_at_ms: 0, up_at_ms: u64::MAX / 2 }, Crash { node: 3, down_at_ms: 0, up_at_ms: u64::MAX / 2 }];
    c.max_time_ms = 60_000;
    c.target_height = 3;
    let r = run(c);
    assert!(r.violations.is_empty());
    assert!(r.finished_at_ms.is_none());
    assert!(r.chains.iter().all(|ch| ch.is_empty()), "decided without a quorum: {:?}", r.chains.iter().map(|c| c.len()).collect::<Vec<_>>());
}
