use harbor_consensus::sim::{run, Crash, SimConfig};
fn main() {
    let seed: u64 = std::env::args().nth(1).map_or(15, |s| s.parse().unwrap());
    let secs: u64 = std::env::args().nth(2).map_or(120, |s| s.parse().unwrap());
    let mut c = SimConfig::new(seed);
    c.byzantine = Some(0);
    c.drop_permille = 50;
    c.max_time_ms = secs * 1000;
    c.crashes = vec![Crash { node: 2, down_at_ms: 3_000, up_at_ms: 9_000 }];
    let r = run(c);
    for (i, d) in r.debug.iter().enumerate() {
        println!("node {i}: chain {} | {d}", r.chains[i].len());
    }
    println!("violations: {:?}", r.violations);
}
