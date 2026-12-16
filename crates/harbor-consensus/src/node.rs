//! The consensus state machine (Tendermint-style). One `Node` per validator.
//!
//! It is driven only through [`Node::handle`]: feed it an [`Event`], get back [`Action`]s.
//! Actions come back in order and a `Wal` action must be made durable before any later
//! `Broadcast`/`Send` in the same batch is released. That ordering is what stops a restarted
//! validator from signing two different votes for the same (height, round, kind).
//!
//! Safety (never two decisions at one height) needs at most f faulty out of n = 3f+1.
//! Liveness needs the network to eventually deliver messages; `Tick` retransmits and helps
//! lagging peers so progress resumes after partitions heal and crashed nodes return.
use crate::types::*;
use std::collections::{BTreeMap, HashMap, HashSet};

/// What the consensus engine needs from the execution side (later: reth over the Engine API).
pub trait App {
    /// Build the payload for a new block on top of `parent` (leader only).
    fn propose(&mut self, height: u64, parent: Hash) -> Vec<u8>;
    /// Is this block's payload acceptable? Parent and height are already checked by consensus.
    fn validate(&mut self, block: &Block) -> bool;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TimeoutKind {
    Propose,
    Prevote,
    Precommit,
}

#[derive(Clone, Copy, Debug)]
pub struct Timeouts {
    pub propose_ms: u64,
    pub prevote_ms: u64,
    pub precommit_ms: u64,
    /// Added per round so timeouts grow until the network is fast enough.
    pub round_delta_ms: u64,
    pub tick_ms: u64,
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts { propose_ms: 400, prevote_ms: 250, precommit_ms: 250, round_delta_ms: 150, tick_ms: 300 }
    }
}

#[derive(Clone, Debug)]
pub enum Event {
    Message { from: usize, msg: Msg },
    Timeout { kind: TimeoutKind, height: u64, round: u32 },
    Tick,
}

#[derive(Clone, Debug)]
pub enum Action {
    Broadcast(Msg),
    Send { to: usize, msg: Msg },
    Schedule { kind: TimeoutKind, height: u64, round: u32, after_ms: u64 },
    /// Persist before releasing any later message in the same batch.
    Wal(WalEntry),
    Decided(Block),
}

#[derive(Clone, Debug)]
pub enum WalEntry {
    Proposal(Proposal),
    Vote(Vote),
    Lock { height: u64, round: u32, block: Block },
    Decided { block: Block, precommits: Vec<Vote> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Propose,
    Prevote,
    Precommit,
}

struct HeightState {
    height: u64,
    round: u32,
    step: Step,
    locked: Option<(u32, Hash)>,
    valid: Option<(u32, Hash)>,
    blocks: HashMap<Hash, Block>,
    proposals: HashMap<u32, Proposal>,
    prevotes: HashMap<u32, VoteMap>,
    precommits: HashMap<u32, VoteMap>,
    round_seen: HashMap<u8, u32>,
    /// Own signed messages, keyed by (kind byte, round). Never re-signed differently.
    own: HashMap<(u8, u32), Msg>,
    once: HashSet<(u8, u32)>,
    validity: HashMap<Hash, bool>,
}

impl HeightState {
    fn new(height: u64) -> Self {
        HeightState {
            height,
            round: 0,
            step: Step::Propose,
            locked: None,
            valid: None,
            blocks: HashMap::new(),
            proposals: HashMap::new(),
            prevotes: HashMap::new(),
            precommits: HashMap::new(),
            round_seen: HashMap::new(),
            own: HashMap::new(),
            once: HashSet::new(),
            validity: HashMap::new(),
        }
    }
}

/// Votes of one round and kind, keyed by (voter, voted hash). An equivocating validator can have
/// several entries; each entry counts for its own hash (two quorums for different hashes still
/// share an honest voter when at most f are faulty, so counting this way is safe), but a voter
/// counts once in "any" totals. Needed for liveness: a quorum another node locked on may include
/// a faulty voter's vote that this node first saw as a conflicting one.
type VoteMap = HashMap<(u8, Option<Hash>), Vote>;
const MAX_VOTES_PER_VOTER_ROUND: usize = 4;

const K_PROPOSAL: u8 = 1;
const ONCE_PREVOTE_TIMEOUT: u8 = 1;
const ONCE_PRECOMMIT_TIMEOUT: u8 = 2;
const ONCE_LOCK: u8 = 3;
const MAX_STASH_PER_HEIGHT: usize = 256;
const RETRANSMIT_ROUNDS: u32 = 3;
const MAX_RETRANSMIT: usize = 200;

pub struct Node<A: App> {
    me: usize,
    keys: Keys,
    app: A,
    to: Timeouts,
    chain: Vec<Block>,
    certs: Vec<Vec<Vote>>,
    h: HeightState,
    future: BTreeMap<u64, Vec<(usize, Msg)>>,
}

fn tally(votes: Option<&VoteMap>) -> (usize, HashMap<Option<Hash>, usize>) {
    let mut by: HashMap<Option<Hash>, usize> = HashMap::new();
    let mut voters = HashSet::new();
    if let Some(m) = votes {
        for v in m.values() {
            *by.entry(v.hash).or_default() += 1;
            voters.insert(v.voter);
        }
    }
    (voters.len(), by)
}

impl<A: App> Node<A> {
    /// Start a node, or restart it after a crash by passing its WAL entries in order.
    pub fn new(me: usize, keys: Keys, app: A, to: Timeouts, wal: &[WalEntry]) -> (Node<A>, Vec<Action>) {
        let mut chain = vec![];
        let mut certs = vec![];
        for e in wal {
            if let WalEntry::Decided { block, precommits } = e {
                chain.push(block.clone());
                certs.push(precommits.clone());
            }
        }
        let height = chain.len() as u64 + 1;
        let mut h = HeightState::new(height);
        let mut start_round = 0;
        for e in wal {
            match e {
                WalEntry::Proposal(p) if p.height == height => {
                    h.own.insert((K_PROPOSAL, p.round), Msg::Proposal(p.clone()));
                    h.blocks.insert(p.block.hash(), p.block.clone());
                    start_round = start_round.max(p.round);
                }
                WalEntry::Vote(v) if v.height == height => {
                    h.own.insert((v.kind as u8, v.round), Msg::Vote(v.clone()));
                    start_round = start_round.max(v.round);
                }
                WalEntry::Lock { height: lh, round, block } if *lh == height => {
                    if h.locked.map_or(true, |(r, _)| *round >= r) {
                        h.locked = Some((*round, block.hash()));
                    }
                    h.blocks.insert(block.hash(), block.clone());
                }
                _ => {}
            }
        }
        let mut node = Node { me, keys, app, to, chain, certs, h, future: BTreeMap::new() };
        let mut out = vec![];
        // re-register own signed messages as received, so they count towards quorums again
        let own: Vec<Msg> = node.h.own.values().cloned().collect();
        for m in own {
            match m {
                Msg::Proposal(p) => node.add_proposal(p),
                Msg::Vote(v) => node.add_vote(v),
                _ => {}
            }
        }
        node.start_round(start_round, &mut out);
        node.progress(&mut out);
        (node, out)
    }

    pub fn id(&self) -> usize {
        self.me
    }
    pub fn height(&self) -> u64 {
        self.h.height
    }
    pub fn round(&self) -> u32 {
        self.h.round
    }
    pub fn chain(&self) -> &[Block] {
        &self.chain
    }

    /// One-line state summary for diagnosing stalls.
    pub fn debug(&self) -> String {
        let short = |h: &Hash| format!("{:02x}{:02x}", h[0], h[1]);
        let (pv, pvt) = tally(self.h.prevotes.get(&self.h.round));
        let _ = pv;
        let by = |m: &HashMap<Option<Hash>, usize>| m.iter().map(|(k, v)| format!("{}:{v}", k.as_ref().map_or("nil".into(), short))).collect::<Vec<_>>().join(",");
        let (_, pct) = tally(self.h.precommits.get(&self.h.round));
        format!(
            "h{} r{} {:?} locked={:?} valid={:?} proposal={} prevotes[{}] precommits[{}]",
            self.h.height,
            self.h.round,
            self.h.step,
            self.h.locked.map(|(r, h)| (r, short(&h))),
            self.h.valid.map(|(r, h)| (r, short(&h))),
            self.h.proposals.get(&self.h.round).map_or("none".into(), |p| format!("{}(vr{})", short(&p.block.hash()), p.valid_round)),
            by(&pvt),
            by(&pct)
        )
    }

    fn last_hash(&self) -> Hash {
        self.chain.last().map_or([0; 32], |b| b.hash())
    }

    pub fn handle(&mut self, ev: Event) -> Vec<Action> {
        let mut out = vec![];
        match ev {
            Event::Message { from, msg } => self.on_message(from, msg, &mut out),
            Event::Timeout { kind, height, round } => self.on_timeout(kind, height, round, &mut out),
            Event::Tick => self.on_tick(&mut out),
        }
        out
    }

    // ------------------------------------------------------------------ inputs

    fn on_message(&mut self, from: usize, msg: Msg, out: &mut Vec<Action>) {
        let height = msg.height();
        if height < self.h.height {
            // a peer is behind: hand it the commit certificate for the height it is stuck at
            if from != self.me && !matches!(msg, Msg::Decision { .. }) && height >= 1 {
                if let (Some(b), Some(c)) = (self.chain.get(height as usize - 1), self.certs.get(height as usize - 1)) {
                    out.push(Action::Send { to: from, msg: Msg::Decision { height, block: b.clone(), precommits: c.clone() } });
                }
            }
            return;
        }
        if height > self.h.height {
            if !matches!(msg, Msg::Status { .. } | Msg::Decision { .. }) {
                let q = self.future.entry(height).or_default();
                if q.len() < MAX_STASH_PER_HEIGHT {
                    q.push((from, msg));
                }
            }
            return;
        }
        match msg {
            Msg::Decision { block, precommits, .. } => {
                if self.adopt(&block, &precommits, out) {
                    return;
                }
            }
            Msg::Status { .. } => {}
            Msg::Proposal(p) => self.add_proposal(p),
            Msg::Vote(v) => self.add_vote(v),
        }
        self.progress(out);
    }

    fn on_timeout(&mut self, kind: TimeoutKind, height: u64, round: u32, out: &mut Vec<Action>) {
        if height != self.h.height || round != self.h.round {
            return;
        }
        match kind {
            TimeoutKind::Propose if self.h.step == Step::Propose => {
                self.vote(VoteKind::Prevote, round, None, out);
                self.h.step = Step::Prevote;
            }
            TimeoutKind::Prevote if self.h.step == Step::Prevote => {
                self.vote(VoteKind::Precommit, round, None, out);
                self.h.step = Step::Precommit;
            }
            TimeoutKind::Precommit => self.start_round(round + 1, out),
            _ => {}
        }
        self.progress(out);
    }

    fn on_tick(&mut self, out: &mut Vec<Action>) {
        out.push(Action::Broadcast(Msg::Status { height: self.h.height }));
        let r = self.h.round;
        // Retransmit own messages. Recent rounds always; and every round back to the oldest lock or
        // valid round, because a peer that missed the prevotes of that round can never accept a
        // re-proposal of the locked value without them (this was a real stall found by the simulator).
        let oldest = [self.h.locked.map(|(lr, _)| lr), self.h.valid.map(|(vr, _)| vr)]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(u32::MAX)
            .min(r.saturating_sub(RETRANSMIT_ROUNDS));
        let mut resend: Vec<((u8, u32), Msg)> =
            self.h.own.iter().filter(|((_, round), _)| *round >= oldest).map(|(k, m)| (*k, m.clone())).collect();
        resend.sort_by_key(|(k, _)| (std::cmp::Reverse(k.1), k.0));
        resend.truncate(MAX_RETRANSMIT);
        for (_, m) in resend {
            out.push(Action::Broadcast(m));
        }
    }

    // ------------------------------------------------------------------ logs

    fn note_round(&mut self, voter: u8, round: u32) {
        let e = self.h.round_seen.entry(voter).or_insert(0);
        *e = (*e).max(round);
    }

    fn add_proposal(&mut self, p: Proposal) {
        if p.height != self.h.height
            || p.proposer as usize != self.keys.proposer(p.height, p.round)
            || p.block.height != p.height
            || p.block.parent != self.last_hash()
            || self.h.proposals.contains_key(&p.round)
            || !self.keys.verify_proposal(&p)
        {
            return;
        }
        self.note_round(p.proposer, p.round);
        self.h.blocks.insert(p.block.hash(), p.block.clone());
        if p.valid_round >= 0 {
            let (hash, vr) = (p.block.hash(), p.valid_round as u32);
            for v in p.pol.clone() {
                if v.kind == VoteKind::Prevote && v.round == vr && v.hash == Some(hash) {
                    self.add_vote(v);
                }
            }
        }
        self.h.proposals.insert(p.round, p);
    }

    fn add_vote(&mut self, v: Vote) {
        if v.height != self.h.height || v.voter as usize >= self.keys.n || !self.keys.verify_vote(&v) {
            return;
        }
        let map = match v.kind {
            VoteKind::Prevote => self.h.prevotes.entry(v.round).or_default(),
            VoteKind::Precommit => self.h.precommits.entry(v.round).or_default(),
        };
        let key = (v.voter, v.hash);
        if map.contains_key(&key) || map.keys().filter(|(voter, _)| *voter == v.voter).count() >= MAX_VOTES_PER_VOTER_ROUND {
            return;
        }
        let (voter, round) = (v.voter, v.round);
        map.insert(key, v);
        self.note_round(voter, round);
    }

    // ------------------------------------------------------------------ own messages

    /// Sign (once!) and broadcast a vote. If this (kind, round) was already signed, possibly
    /// before a crash, the stored vote is re-sent instead of ever signing a different one.
    fn vote(&mut self, kind: VoteKind, round: u32, hash: Option<Hash>, out: &mut Vec<Action>) {
        let key = (kind as u8, round);
        let v = match self.h.own.get(&key) {
            Some(Msg::Vote(v)) => v.clone(),
            _ => {
                let v = self.keys.sign_vote(self.me, kind, self.h.height, round, hash);
                out.push(Action::Wal(WalEntry::Vote(v.clone())));
                self.h.own.insert(key, Msg::Vote(v.clone()));
                v
            }
        };
        self.add_vote(v.clone());
        out.push(Action::Broadcast(Msg::Vote(v)));
    }

    fn start_round(&mut self, round: u32, out: &mut Vec<Action>) {
        self.h.round = round;
        self.h.step = Step::Propose;
        let after = self.to.propose_ms + round as u64 * self.to.round_delta_ms;
        out.push(Action::Schedule { kind: TimeoutKind::Propose, height: self.h.height, round, after_ms: after });
        if self.keys.proposer(self.h.height, round) != self.me {
            return;
        }
        let p = match self.h.own.get(&(K_PROPOSAL, round)) {
            Some(Msg::Proposal(p)) => p.clone(),
            _ => {
                let (block, valid_round) = match self.h.valid {
                    Some((vr, hash)) if self.h.blocks.contains_key(&hash) => (self.h.blocks[&hash].clone(), vr as i64),
                    _ => {
                        let parent = self.last_hash();
                        let payload = self.app.propose(self.h.height, parent);
                        (Block { height: self.h.height, parent, proposer: self.me as u8, payload }, -1)
                    }
                };
                let mut p = self.keys.sign_proposal(self.me, self.h.height, round, block, valid_round);
                if valid_round >= 0 {
                    let hash = p.block.hash();
                    p.pol = self
                        .h
                        .prevotes
                        .get(&(valid_round as u32))
                        .map(|m| m.values().filter(|v| v.hash == Some(hash)).cloned().collect())
                        .unwrap_or_default();
                }
                out.push(Action::Wal(WalEntry::Proposal(p.clone())));
                self.h.own.insert((K_PROPOSAL, round), Msg::Proposal(p.clone()));
                p
            }
        };
        self.add_proposal(p.clone());
        out.push(Action::Broadcast(Msg::Proposal(p)));
    }

    // ------------------------------------------------------------------ the rules

    fn is_valid(&mut self, block: &Block) -> bool {
        let hash = block.hash();
        if let Some(v) = self.h.validity.get(&hash) {
            return *v;
        }
        let ok = block.height == self.h.height && block.parent == self.last_hash() && self.app.validate(block);
        self.h.validity.insert(hash, ok);
        ok
    }

    fn progress(&mut self, out: &mut Vec<Action>) {
        while self.apply_one_rule(out) {}
    }

    /// Apply the first rule that fires; return whether anything changed.
    fn apply_one_rule(&mut self, out: &mut Vec<Action>) -> bool {
        let q = self.keys.quorum();
        let f = self.keys.f();
        let r = self.h.round;

        // decide: a quorum of precommits for a known block, in any round
        let mut rounds: Vec<u32> = self.h.precommits.keys().copied().collect();
        rounds.sort_unstable();
        for rr in rounds {
            let (_, by) = tally(self.h.precommits.get(&rr));
            for (hash, n) in by {
                let Some(hash) = hash else { continue };
                if n >= q {
                    if let Some(block) = self.h.blocks.get(&hash).cloned() {
                        if self.is_valid(&block) {
                            let votes: Vec<Vote> = self.h.precommits[&rr].values().filter(|v| v.hash == Some(hash)).cloned().collect();
                            self.decide(block, votes, out);
                            return true;
                        }
                    }
                }
            }
        }

        // skip ahead: f+1 validators already talk about a later round
        let mut seen: Vec<u32> = self.h.round_seen.values().copied().collect();
        seen.sort_unstable_by(|a, b| b.cmp(a));
        if seen.len() > f && seen[f] > r {
            self.start_round(seen[f], out);
            return true;
        }

        // proposal for the current round while in the propose step
        if self.h.step == Step::Propose {
            if let Some(p) = self.h.proposals.get(&r).cloned() {
                let hash = p.block.hash();
                let valid = self.is_valid(&p.block);
                let locked = self.h.locked;
                let decision = if p.valid_round == -1 {
                    Some(valid && locked.map_or(true, |(_, lh)| lh == hash))
                } else if (p.valid_round as u64) < r as u64 {
                    let vr = p.valid_round as u32;
                    let (_, by) = tally(self.h.prevotes.get(&vr));
                    if by.get(&Some(hash)).copied().unwrap_or(0) >= q {
                        Some(valid && locked.map_or(true, |(lr, lh)| lr <= vr || lh == hash))
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(ok) = decision {
                    self.vote(VoteKind::Prevote, r, ok.then_some(hash), out);
                    self.h.step = Step::Prevote;
                    return true;
                }
            }
        }

        let (pv_total, pv) = tally(self.h.prevotes.get(&r));

        // first time a quorum of prevotes (any) is seen in this round: bound the wait
        if self.h.step == Step::Prevote && pv_total >= q && self.h.once.insert((ONCE_PREVOTE_TIMEOUT, r)) {
            let after = self.to.prevote_ms + r as u64 * self.to.round_delta_ms;
            out.push(Action::Schedule { kind: TimeoutKind::Prevote, height: self.h.height, round: r, after_ms: after });
            return true;
        }

        // proposal + prevote quorum for it: lock and precommit it
        if self.h.step != Step::Propose {
            if let Some(p) = self.h.proposals.get(&r).cloned() {
                let hash = p.block.hash();
                if pv.get(&Some(hash)).copied().unwrap_or(0) >= q && self.is_valid(&p.block) && self.h.once.insert((ONCE_LOCK, r)) {
                    if self.h.step == Step::Prevote {
                        self.h.locked = Some((r, hash));
                        out.push(Action::Wal(WalEntry::Lock { height: self.h.height, round: r, block: p.block.clone() }));
                        self.vote(VoteKind::Precommit, r, Some(hash), out);
                        self.h.step = Step::Precommit;
                    }
                    self.h.valid = Some((r, hash));
                    return true;
                }
            }
        }

        // a quorum of nil prevotes: precommit nil
        if self.h.step == Step::Prevote && pv.get(&None).copied().unwrap_or(0) >= q {
            self.vote(VoteKind::Precommit, r, None, out);
            self.h.step = Step::Precommit;
            return true;
        }

        // first time a quorum of precommits (any) is seen in this round: bound the wait
        let (pc_total, _) = tally(self.h.precommits.get(&r));
        if pc_total >= q && self.h.once.insert((ONCE_PRECOMMIT_TIMEOUT, r)) {
            let after = self.to.precommit_ms + r as u64 * self.to.round_delta_ms;
            out.push(Action::Schedule { kind: TimeoutKind::Precommit, height: self.h.height, round: r, after_ms: after });
            return true;
        }
        false
    }

    // ------------------------------------------------------------------ decide / catch up

    fn decide(&mut self, block: Block, precommits: Vec<Vote>, out: &mut Vec<Action>) {
        out.push(Action::Wal(WalEntry::Decided { block: block.clone(), precommits: precommits.clone() }));
        out.push(Action::Decided(block.clone()));
        self.chain.push(block);
        self.certs.push(precommits);
        let next = self.h.height + 1;
        self.h = HeightState::new(next);
        self.future.retain(|h, _| *h >= next);
        // messages that arrived early for the new height
        if let Some(stash) = self.future.remove(&next) {
            for (_, m) in stash {
                match m {
                    Msg::Proposal(p) => self.add_proposal(p),
                    Msg::Vote(v) => self.add_vote(v),
                    _ => {}
                }
            }
        }
        self.start_round(0, out);
        self.progress(out);
    }

    /// Accept a commit certificate for the current height. Returns true if it was adopted.
    fn adopt(&mut self, block: &Block, precommits: &[Vote], out: &mut Vec<Action>) -> bool {
        if block.height != self.h.height || block.parent != self.last_hash() {
            return false;
        }
        let hash = block.hash();
        let Some(first) = precommits.first() else { return false };
        let mut voters = HashSet::new();
        for v in precommits {
            let good = v.kind == VoteKind::Precommit
                && v.height == block.height
                && v.round == first.round
                && v.hash == Some(hash)
                && (v.voter as usize) < self.keys.n
                && self.keys.verify_vote(v);
            if !good || !voters.insert(v.voter) {
                return false;
            }
        }
        if voters.len() < self.keys.quorum() || !self.is_valid(block) {
            return false;
        }
        self.decide(block.clone(), precommits.to_vec(), out);
        true
    }
}
