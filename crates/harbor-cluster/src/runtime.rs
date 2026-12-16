//! One thread per validator: feeds events to the consensus `Node`, runs its actions.
//! Actions run in order, so a `Wal` entry is durable before any later message in the same batch.
use crate::app::{Finalizer, Pacer};
use crate::walstore::WalStore;
use harbor_consensus::{Action, App, Block, Event, Keys, Msg, Node, TimeoutKind, Timeouts, WalEntry};
use harbor_engine::driver::Head;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub enum Input {
    Net { from: usize, msg: Msg },
    Stop,
}

/// In-process message network between validators. A validator marked down neither sends nor receives.
pub struct Network {
    n: usize,
    inboxes: Mutex<Vec<Option<Sender<Input>>>>,
    down: Vec<AtomicBool>,
}

impl Network {
    pub fn new(n: usize) -> Arc<Network> {
        Arc::new(Network { n, inboxes: Mutex::new(vec![None; n]), down: (0..n).map(|_| AtomicBool::new(false)).collect() })
    }

    pub fn register(&self, i: usize) -> Receiver<Input> {
        let (tx, rx) = channel();
        self.inboxes.lock().unwrap()[i] = Some(tx);
        rx
    }

    pub fn set_down(&self, i: usize, down: bool) {
        self.down[i].store(down, Ordering::SeqCst);
    }

    pub fn is_down(&self, i: usize) -> bool {
        self.down[i].load(Ordering::SeqCst)
    }

    pub fn deliver(&self, from: usize, to: usize, msg: Msg) {
        if self.is_down(from) || self.is_down(to) {
            return;
        }
        if let Some(tx) = &self.inboxes.lock().unwrap()[to] {
            let _ = tx.send(Input::Net { from, msg });
        }
    }

    pub fn broadcast(&self, from: usize, msg: Msg) {
        for to in (0..self.n).filter(|t| *t != from) {
            self.deliver(from, to, msg.clone());
        }
    }

    fn stop(&self, i: usize) {
        if let Some(tx) = self.inboxes.lock().unwrap()[i].take() {
            let _ = tx.send(Input::Stop);
        }
    }
}

#[derive(Debug)]
pub enum Report {
    Decided { validator: usize, block: Block, head: Head },
    /// The validator stopped itself (reth or disk failure). Fail-stop: it never guesses.
    Fatal { validator: usize, error: String },
}

pub struct ValidatorSpec<A, F> {
    pub me: usize,
    pub keys: Keys,
    pub timeouts: Timeouts,
    pub app: A,
    pub fin: F,
    pub wal: Box<dyn WalStore>,
    pub net: Arc<Network>,
    pub pacer: Pacer,
    pub reports: Sender<Report>,
}

pub struct Validator {
    pub me: usize,
    net: Arc<Network>,
    join: Option<JoinHandle<()>>,
}

impl Validator {
    pub fn stop(&mut self) {
        if let Some(j) = self.join.take() {
            self.net.stop(self.me);
            let _ = j.join();
        }
    }
}

impl Drop for Validator {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn spawn<A, F>(spec: ValidatorSpec<A, F>) -> Validator
where
    A: App + Send + 'static,
    F: Finalizer + 'static,
{
    let (me, net) = (spec.me, spec.net.clone());
    let rx = net.register(me); // registered before the thread starts: nothing sent to us is lost
    let join = std::thread::Builder::new().name(format!("validator-{me}")).spawn(move || run(spec, rx)).expect("spawn");
    Validator { me, net, join: Some(join) }
}

#[derive(Default)]
struct Timers {
    heap: BinaryHeap<Reverse<(Instant, u64)>>,
    events: HashMap<u64, Event>,
    seq: u64,
}

impl Timers {
    fn add(&mut self, at: Instant, ev: Event) {
        self.seq += 1;
        self.heap.push(Reverse((at, self.seq)));
        self.events.insert(self.seq, ev);
    }
    fn pop_due(&mut self, now: Instant) -> Option<Event> {
        match self.heap.peek() {
            Some(Reverse((at, _))) if *at <= now => {
                let Reverse((_, s)) = self.heap.pop().unwrap();
                self.events.remove(&s)
            }
            _ => None,
        }
    }
    fn until_next(&self, now: Instant) -> Option<Duration> {
        self.heap.peek().map(|Reverse((at, _))| at.saturating_duration_since(now))
    }
}

struct Ctx<F> {
    me: usize,
    fin: F,
    wal: Box<dyn WalStore>,
    net: Arc<Network>,
    pacer: Pacer,
    reports: Sender<Report>,
    timers: Timers,
}

impl<F: Finalizer> Ctx<F> {
    fn fatal(&self, error: String) {
        eprintln!("[v{}] FATAL: {error}", self.me);
        let _ = self.reports.send(Report::Fatal { validator: self.me, error });
    }

    /// Returns false if the validator must stop.
    fn exec(&mut self, actions: Vec<Action>) -> bool {
        for a in actions {
            match a {
                Action::Wal(e) => {
                    if let Err(err) = self.wal.append(&e) {
                        self.fatal(format!("cannot write WAL: {err}"));
                        return false;
                    }
                }
                Action::Broadcast(m) => self.net.broadcast(self.me, m),
                Action::Send { to, msg } => self.net.deliver(self.me, to, msg),
                Action::Schedule { kind, height, round, after_ms } => {
                    let mut at = Instant::now();
                    if kind == TimeoutKind::Propose && round == 0 {
                        at = at.max(self.pacer.slot(height)); // count the wait from the block slot
                    }
                    self.timers.add(at + Duration::from_millis(after_ms), Event::Timeout { kind, height, round });
                }
                Action::Decided(block) => match self.fin.finalize(&block) {
                    Ok(head) => {
                        let _ = self.reports.send(Report::Decided { validator: self.me, block, head });
                    }
                    Err(e) => {
                        self.fatal(format!("cannot finalize height {}: {e}", block.height));
                        return false;
                    }
                },
            }
        }
        true
    }
}

fn run<A: App, F: Finalizer>(spec: ValidatorSpec<A, F>, rx: Receiver<Input>) {
    let ValidatorSpec { me, keys, timeouts, app, fin, wal, net, pacer, reports } = spec;
    let mut ctx = Ctx { me, fin, wal, net, pacer, reports, timers: Timers::default() };

    let entries = match ctx.wal.load() {
        Ok(e) => e,
        Err(e) => return ctx.fatal(format!("cannot read WAL: {e}")),
    };
    // reth may be behind the WAL (decided, but not yet finalized there): catch it up before consensus starts
    for e in &entries {
        if let WalEntry::Decided { block, .. } = e {
            if block.height > ctx.fin.finalized_number() {
                if let Err(err) = ctx.fin.finalize(block) {
                    return ctx.fatal(format!("cannot replay decided height {}: {err}", block.height));
                }
            }
        }
    }

    let tick = Duration::from_millis(timeouts.tick_ms);
    let (mut node, first) = Node::new(me, keys, app, timeouts, &entries);
    ctx.timers.add(Instant::now() + tick, Event::Tick);
    if !ctx.exec(first) {
        return;
    }
    loop {
        while let Some(ev) = ctx.timers.pop_due(Instant::now()) {
            if matches!(ev, Event::Tick) {
                ctx.timers.add(Instant::now() + tick, Event::Tick);
            }
            let acts = node.handle(ev);
            if !ctx.exec(acts) {
                return;
            }
        }
        let input = match ctx.timers.until_next(Instant::now()) {
            Some(d) => rx.recv_timeout(d),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match input {
            Ok(Input::Net { from, msg }) => {
                let acts = node.handle(Event::Message { from, msg });
                if !ctx.exec(acts) {
                    return;
                }
            }
            Ok(Input::Stop) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{AppConfig, Reth};
    use crate::fake::FakeReth;
    use crate::walstore::MemWalStore;
    use std::collections::{BTreeMap, HashSet};

    struct Cluster {
        keys: Keys,
        net: Arc<Network>,
        pacer: Pacer,
        tx: Sender<Report>,
        rx: Receiver<Report>,
        fakes: Vec<FakeReth>,
        wals: Vec<MemWalStore>,
        vals: Vec<Option<Validator>>,
        decided: Vec<BTreeMap<u64, String>>,
        fatal: Vec<String>,
    }

    fn timeouts() -> Timeouts {
        Timeouts { propose_ms: 300, prevote_ms: 150, precommit_ms: 150, round_delta_ms: 100, tick_ms: 150 }
    }

    impl Cluster {
        fn new() -> Cluster {
            let (tx, rx) = channel();
            Cluster {
                keys: Keys::from_seed("cluster-test", 4),
                net: Network::new(4),
                pacer: Pacer { t0: Instant::now(), interval: Duration::from_millis(20) },
                tx,
                rx,
                fakes: (0..4).map(|_| FakeReth::new()).collect(),
                wals: (0..4).map(|_| MemWalStore::default()).collect(),
                vals: (0..4).map(|_| None).collect(),
                decided: vec![BTreeMap::new(); 4],
                fatal: vec![],
            }
        }

        fn start(&mut self, i: usize) {
            let cfg = AppConfig { me: i, genesis_timestamp: 1000, fee_recipient: [0xaa; 20], build_delay: Duration::ZERO };
            let reth = Reth::new(self.fakes[i].clone(), cfg, self.pacer, self.fakes[i].head());
            self.vals[i] = Some(spawn(ValidatorSpec {
                me: i,
                keys: self.keys.clone(),
                timeouts: timeouts(),
                app: reth.clone(),
                fin: reth,
                wal: Box::new(self.wals[i].clone()),
                net: self.net.clone(),
                pacer: self.pacer,
                reports: self.tx.clone(),
            }));
        }

        fn stop(&mut self, i: usize) {
            if let Some(mut v) = self.vals[i].take() {
                v.stop();
            }
        }

        /// Collect reports until `done` or timeout. Returns whether `done` held.
        fn wait(&mut self, secs: u64, done: impl Fn(&Cluster) -> bool) -> bool {
            let end = Instant::now() + Duration::from_secs(secs);
            while Instant::now() < end {
                while let Ok(r) = self.rx.try_recv() {
                    match r {
                        Report::Decided { validator, head, .. } => {
                            self.decided[validator].insert(head.number, head.hash);
                        }
                        Report::Fatal { validator, error } => self.fatal.push(format!("v{validator}: {error}")),
                    }
                }
                if done(self) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        }

        fn top(&self, i: usize) -> u64 {
            self.decided[i].keys().next_back().copied().unwrap_or(0)
        }

        fn assert_agreement(&self, who: &[usize]) {
            let max = who.iter().map(|&i| self.top(i)).max().unwrap();
            for h in 1..=max {
                let hashes: HashSet<_> = who.iter().filter_map(|&i| self.decided[i].get(&h)).collect();
                assert!(hashes.len() <= 1, "validators disagree at height {h}: {hashes:?}");
            }
        }
    }

    #[test]
    fn four_validators_agree_on_every_height() {
        let mut c = Cluster::new();
        (0..4).for_each(|i| c.start(i));
        assert!(c.wait(20, |c| (0..4).all(|i| c.top(i) >= 12)), "stalled: {:?} {:?}", (0..4).map(|i| c.top(i)).collect::<Vec<_>>(), c.fatal);
        c.assert_agreement(&[0, 1, 2, 3]);
        assert!(c.fatal.is_empty(), "{:?}", c.fatal);
        for h in 1..=12 {
            let canon: HashSet<_> = (0..4).map(|i| c.fakes[i].canonical(h)).collect();
            assert_eq!(canon.len(), 1, "reth chains differ at {h}");
        }
    }

    #[test]
    fn one_validator_down_the_other_three_keep_finalizing() {
        let mut c = Cluster::new();
        (0..4).for_each(|i| c.start(i));
        assert!(c.wait(20, |c| (0..4).all(|i| c.top(i) >= 3)));
        c.stop(3);
        c.net.set_down(3, true);
        let base = c.top(0);
        assert!(c.wait(40, |c| (0..3).all(|i| c.top(i) >= base + 10)), "no progress with 3 of 4: {:?}", (0..3).map(|i| c.top(i)).collect::<Vec<_>>());
        c.assert_agreement(&[0, 1, 2]);
    }

    #[test]
    fn two_validators_down_no_block_is_finalized_but_nothing_breaks() {
        let mut c = Cluster::new();
        (0..4).for_each(|i| c.start(i));
        assert!(c.wait(20, |c| (0..4).all(|i| c.top(i) >= 3)));
        c.stop(2);
        c.stop(3);
        c.net.set_down(2, true);
        c.net.set_down(3, true);
        c.wait(1, |_| false); // drain what was in flight
        let (a, b) = (c.top(0), c.top(1));
        c.wait(3, |_| false);
        assert!(c.top(0) <= a + 1 && c.top(1) <= b + 1, "progress without a quorum: {a}->{}, {b}->{}", c.top(0), c.top(1));
        c.assert_agreement(&[0, 1]);
    }

    #[test]
    fn restarted_validator_resumes_from_its_wal_catches_up_and_never_double_votes() {
        let mut c = Cluster::new();
        (0..4).for_each(|i| c.start(i));
        assert!(c.wait(20, |c| (0..4).all(|i| c.top(i) >= 4)));
        c.stop(3);
        c.net.set_down(3, true);
        let base = c.top(0);
        assert!(c.wait(40, |c| (0..3).all(|i| c.top(i) >= base + 8)));
        c.net.set_down(3, false);
        c.start(3); // same WAL, same reth
        let target = c.top(0) + 3;
        assert!(c.wait(40, |c| c.top(3) >= target), "v3 did not catch up: at {} want {target}; fatal {:?}", c.top(3), c.fatal);
        c.assert_agreement(&[0, 1, 2, 3]);
        assert_eq!(c.fakes[3].canonical(target), c.fakes[0].canonical(target));
        assert!(c.fatal.is_empty(), "{:?}", c.fatal);

        // the WAL must never contain two different votes for the same (kind, height, round)
        let mut seen: HashMap<(u8, u64, u32), Option<[u8; 32]>> = HashMap::new();
        for e in c.wals[3].load().unwrap() {
            if let WalEntry::Vote(v) = e {
                let prev = seen.insert((v.kind as u8, v.height, v.round), v.hash);
                assert!(prev.is_none() || prev == Some(v.hash), "double vote at {:?}", (v.kind as u8, v.height, v.round));
            }
        }
        assert!(!seen.is_empty());
    }

    #[test]
    fn timers_fire_in_order_and_idle_has_no_wait() {
        let mut t = Timers::default();
        let now = Instant::now();
        t.add(now + Duration::from_millis(30), Event::Tick);
        t.add(now + Duration::from_millis(10), Event::Timeout { kind: TimeoutKind::Propose, height: 1, round: 0 });
        assert!(t.pop_due(now).is_none());
        assert!(matches!(t.pop_due(now + Duration::from_millis(15)), Some(Event::Timeout { .. })));
        assert!(matches!(t.pop_due(now + Duration::from_millis(40)), Some(Event::Tick)));
        assert!(t.until_next(now).is_none());
    }
}
