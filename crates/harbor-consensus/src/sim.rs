//! Deterministic network simulator for the consensus core. Simulated time in milliseconds,
//! one seeded RNG: the same `SimConfig` always replays the same run, bit for bit.
//!
//! Faults it can inject: random delays, random drops, timed partitions, crashes with restart
//! from the write-ahead log, and one Byzantine validator that equivocates (sends different
//! proposals and votes to different peers).
use crate::node::{Action, App, Event, Node, TimeoutKind, Timeouts, WalEntry};
use crate::types::*;
use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Debug)]
pub struct Partition {
    pub from_ms: u64,
    pub until_ms: u64,
    /// Nodes in different groups cannot talk during the window. Unlisted nodes are cut off from everyone.
    pub groups: Vec<Vec<usize>>,
}

#[derive(Clone, Debug)]
pub struct Crash {
    pub node: usize,
    pub down_at_ms: u64,
    pub up_at_ms: u64,
}

#[derive(Clone, Debug)]
pub struct SimConfig {
    pub seed: u64,
    pub n: usize,
    pub target_height: u64,
    pub max_time_ms: u64,
    pub delay_ms: (u64, u64),
    pub drop_permille: u64,
    pub partitions: Vec<Partition>,
    pub crashes: Vec<Crash>,
    /// This validator equivocates. It still counts towards n but is excluded from the checks.
    pub byzantine: Option<usize>,
    pub timeouts: Timeouts,
}

impl SimConfig {
    pub fn new(seed: u64) -> Self {
        SimConfig {
            seed,
            n: 4,
            target_height: 20,
            max_time_ms: 600_000,
            delay_ms: (5, 50),
            drop_permille: 0,
            partitions: vec![],
            crashes: vec![],
            byzantine: None,
            timeouts: Timeouts::default(),
        }
    }
}

#[derive(Debug)]
pub struct SimResult {
    pub chains: Vec<Vec<Block>>,
    pub violations: Vec<String>,
    /// Simulated time at which every honest node reached the target height.
    pub finished_at_ms: Option<u64>,
    pub messages_sent: u64,
    pub restarts: u32,
    /// Hash of every honest node's chain, for replay comparison.
    pub digest: Hash,
    /// (height, round) each live node ended in; for diagnosing stalls.
    pub positions: Vec<Option<(u64, u32)>>,
    pub debug: Vec<String>,
}

/// Deterministic application: payloads identify the proposer, so equal blocks mean equal proposers.
pub struct TestApp {
    id: usize,
}

impl App for TestApp {
    fn propose(&mut self, height: u64, _parent: Hash) -> Vec<u8> {
        format!("batch h={height} by={}", self.id).into_bytes()
    }
    fn validate(&mut self, block: &Block) -> bool {
        block.payload.starts_with(b"batch")
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545F4914F6CDD1D)
    }
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            lo
        } else {
            lo + self.next() % (hi - lo + 1)
        }
    }
}

enum Ev {
    Deliver { to: usize, from: usize, msg: Msg },
    Timeout { node: usize, epoch: u32, kind: TimeoutKind, height: u64, round: u32 },
    Tick { node: usize, epoch: u32 },
    Crash { node: usize },
    Restart { node: usize },
}

struct Sim {
    cfg: SimConfig,
    keys: Keys,
    rng: Rng,
    now: u64,
    seq: u64,
    queue: BTreeMap<(u64, u64), Ev>,
    nodes: Vec<Option<Node<TestApp>>>,
    epochs: Vec<u32>,
    wals: Vec<Vec<WalEntry>>,
    decided: HashMap<u64, Hash>,
    chains: Vec<Vec<Block>>,
    violations: Vec<String>,
    sent: u64,
    restarts: u32,
}

impl Sim {
    fn push(&mut self, at: u64, ev: Ev) {
        self.seq += 1;
        self.queue.insert((at, self.seq), ev);
    }

    fn partitioned(&self, a: usize, b: usize) -> bool {
        self.cfg.partitions.iter().any(|p| {
            self.now >= p.from_ms && self.now < p.until_ms && {
                let ga = p.groups.iter().position(|g| g.contains(&a));
                let gb = p.groups.iter().position(|g| g.contains(&b));
                ga.is_none() || gb.is_none() || ga != gb
            }
        })
    }

    fn send(&mut self, from: usize, to: usize, msg: Msg) {
        self.sent += 1;
        if self.partitioned(from, to) || self.rng.range(0, 999) < self.cfg.drop_permille {
            return;
        }
        let d = self.rng.range(self.cfg.delay_ms.0, self.cfg.delay_ms.1);
        self.push(self.now + d, Ev::Deliver { to, from, msg });
    }

    /// An equivocating copy of a message: same signer, different content.
    fn evil_twin(&self, me: usize, msg: &Msg) -> Option<Msg> {
        match msg {
            Msg::Vote(v) => {
                let hash = match v.hash {
                    Some(h) => Some(sha256(&[&h, b"evil"])),
                    None => Some(sha256(&[b"evil-nil", &v.height.to_be_bytes(), &v.round.to_be_bytes()])),
                };
                Some(Msg::Vote(self.keys.sign_vote(me, v.kind, v.height, v.round, hash)))
            }
            Msg::Proposal(p) => {
                let mut b = p.block.clone();
                b.payload = b"batch evil twin".to_vec();
                // proof of lock left empty on purpose
                Some(Msg::Proposal(self.keys.sign_proposal(me, p.height, p.round, b, p.valid_round)))
            }
            _ => None,
        }
    }

    fn apply(&mut self, i: usize, actions: Vec<Action>) {
        let epoch = self.epochs[i];
        for a in actions {
            match a {
                Action::Wal(e) => self.wals[i].push(e),
                Action::Broadcast(msg) => {
                    for j in 0..self.cfg.n {
                        if j == i {
                            continue;
                        }
                        let m = if self.cfg.byzantine == Some(i) && j % 2 == 1 { self.evil_twin(i, &msg).unwrap_or_else(|| msg.clone()) } else { msg.clone() };
                        self.send(i, j, m);
                    }
                }
                Action::Send { to, msg } => self.send(i, to, msg),
                Action::Schedule { kind, height, round, after_ms } => {
                    self.push(self.now + after_ms, Ev::Timeout { node: i, epoch, kind, height, round })
                }
                Action::Decided(block) => {
                    let h = block.hash();
                    if self.cfg.byzantine != Some(i) {
                        if let Some(prev) = self.decided.insert(block.height, h) {
                            if prev != h {
                                self.violations.push(format!("t={}ms: node {i} decided a different block at height {}", self.now, block.height));
                            }
                        }
                        let expect_parent = self.chains[i].last().map_or([0; 32], |b| b.hash());
                        if block.parent != expect_parent || block.height != self.chains[i].len() as u64 + 1 {
                            self.violations.push(format!("t={}ms: node {i} decided a block that does not extend its chain at height {}", self.now, block.height));
                        }
                    }
                    self.chains[i].push(block);
                }
            }
        }
    }

    fn start_node(&mut self, i: usize) {
        let (node, actions) = Node::new(i, self.keys.clone(), TestApp { id: i }, self.cfg.timeouts, &self.wals[i]);
        // a restarted node already knows the blocks in its WAL; keep the sim's view in step
        self.chains[i] = node.chain().to_vec();
        self.nodes[i] = Some(node);
        self.apply(i, actions);
        let epoch = self.epochs[i];
        self.push(self.now + self.cfg.timeouts.tick_ms, Ev::Tick { node: i, epoch });
    }

    /// A node that crashes and does not come back within the run is not expected to progress.
    fn gone_for_good(&self, i: usize) -> bool {
        self.cfg.crashes.iter().any(|c| c.node == i && c.up_at_ms > self.cfg.max_time_ms)
    }

    fn honest_done(&self) -> bool {
        (0..self.cfg.n)
            .filter(|i| self.cfg.byzantine != Some(*i) && !self.gone_for_good(*i))
            .all(|i| self.chains[i].len() as u64 >= self.cfg.target_height)
    }
}

pub fn run(cfg: SimConfig) -> SimResult {
    let keys = Keys::from_seed("harbor-sim", cfg.n);
    let n = cfg.n;
    let mut sim = Sim {
        keys,
        rng: Rng(cfg.seed.wrapping_mul(0x9E3779B97F4A7C15) | 1),
        now: 0,
        seq: 0,
        queue: BTreeMap::new(),
        nodes: (0..n).map(|_| None).collect(),
        epochs: vec![0; n],
        wals: vec![vec![]; n],
        decided: HashMap::new(),
        chains: vec![vec![]; n],
        violations: vec![],
        sent: 0,
        restarts: 0,
        cfg,
    };
    for c in sim.cfg.crashes.clone() {
        sim.push(c.down_at_ms, Ev::Crash { node: c.node });
        sim.push(c.up_at_ms, Ev::Restart { node: c.node });
    }
    for i in 0..n {
        sim.start_node(i);
    }

    let mut finished = None;
    while let Some((&(t, s), _)) = sim.queue.iter().next() {
        if t > sim.cfg.max_time_ms {
            break;
        }
        let ev = sim.queue.remove(&(t, s)).unwrap();
        sim.now = t;
        match ev {
            Ev::Deliver { to, from, msg } => {
                if let Some(node) = sim.nodes[to].as_mut() {
                    let actions = node.handle(Event::Message { from, msg });
                    sim.apply(to, actions);
                }
            }
            Ev::Timeout { node, epoch, kind, height, round } => {
                if sim.epochs[node] == epoch {
                    if let Some(nd) = sim.nodes[node].as_mut() {
                        let actions = nd.handle(Event::Timeout { kind, height, round });
                        sim.apply(node, actions);
                    }
                }
            }
            Ev::Tick { node, epoch } => {
                if sim.epochs[node] == epoch {
                    if let Some(nd) = sim.nodes[node].as_mut() {
                        let actions = nd.handle(Event::Tick);
                        sim.apply(node, actions);
                        let tick = sim.cfg.timeouts.tick_ms;
                        sim.push(sim.now + tick, Ev::Tick { node, epoch });
                    }
                }
            }
            Ev::Crash { node } => {
                sim.nodes[node] = None;
                sim.epochs[node] += 1;
            }
            Ev::Restart { node } => {
                sim.restarts += 1;
                sim.start_node(node);
            }
        }
        if finished.is_none() && sim.honest_done() {
            finished = Some(sim.now);
            break;
        }
    }

    // final cross-check: honest chains are prefixes of one another
    let honest: Vec<usize> = (0..n).filter(|i| sim.cfg.byzantine != Some(*i)).collect();
    for &a in &honest {
        for &b in &honest {
            let k = sim.chains[a].len().min(sim.chains[b].len());
            if sim.chains[a][..k] != sim.chains[b][..k] {
                sim.violations.push(format!("nodes {a} and {b} have diverging chains"));
            }
        }
    }
    let mut digest_in: Vec<u8> = vec![];
    for &i in &honest {
        for b in &sim.chains[i] {
            digest_in.extend(b.hash());
        }
    }
    let debug = sim.nodes.iter().map(|n| n.as_ref().map_or("down".to_string(), |n| n.debug())).collect();
    let positions = sim.nodes.iter().map(|n| n.as_ref().map(|n| (n.height(), n.round()))).collect();
    SimResult {
        digest: sha256(&[&digest_in]),
        positions,
        debug,
        chains: sim.chains,
        violations: sim.violations,
        finished_at_ms: finished,
        messages_sent: sim.sent,
        restarts: sim.restarts,
    }
}
