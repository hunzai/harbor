use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use sha2::{Digest, Sha256};

pub type Hash = [u8; 32];

pub fn sha256(parts: &[&[u8]]) -> Hash {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

const DOMAIN: &[u8] = b"harbor-bft/v1";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub height: u64,
    pub parent: Hash,
    pub proposer: u8,
    /// Opaque to consensus (later: the execution payload / its hash from reth).
    pub payload: Vec<u8>,
}

impl Block {
    pub fn hash(&self) -> Hash {
        sha256(&[DOMAIN, b"block", &self.height.to_be_bytes(), &self.parent, &[self.proposer], &(self.payload.len() as u32).to_be_bytes(), &self.payload])
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VoteKind {
    Prevote = 2,
    Precommit = 3,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vote {
    pub kind: VoteKind,
    pub height: u64,
    pub round: u32,
    /// `None` is a vote for nil.
    pub hash: Option<Hash>,
    pub voter: u8,
    pub sig: [u8; 64],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proposal {
    pub height: u64,
    pub round: u32,
    pub block: Block,
    /// Round in which this value got a prevote quorum, or -1.
    pub valid_round: i64,
    pub proposer: u8,
    pub sig: [u8; 64],
    /// Proof of lock: the quorum of signed prevotes for `block` in round `valid_round`. Not covered
    /// by `sig` (each vote carries its own signature). Lets peers that missed those votes accept a
    /// re-proposal of a locked value; without it a lossy network can stall forever (found by the simulator).
    pub pol: Vec<Vote>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Msg {
    Proposal(Proposal),
    Vote(Vote),
    /// Commit certificate: a decided block with a quorum of matching precommits.
    Decision { height: u64, block: Block, precommits: Vec<Vote> },
    /// "I am at this height": lets lagging or recovering peers be helped.
    Status { height: u64 },
}

impl Msg {
    pub fn height(&self) -> u64 {
        match self {
            Msg::Proposal(p) => p.height,
            Msg::Vote(v) => v.height,
            Msg::Decision { height, .. } | Msg::Status { height } => *height,
        }
    }
}

fn vote_bytes(kind: VoteKind, height: u64, round: u32, hash: &Option<Hash>, voter: u8) -> Vec<u8> {
    let mut b = DOMAIN.to_vec();
    b.push(kind as u8);
    b.extend(height.to_be_bytes());
    b.extend(round.to_be_bytes());
    match hash {
        Some(h) => {
            b.push(1);
            b.extend(h);
        }
        None => {
            b.push(0);
            b.extend([0u8; 32]);
        }
    }
    b.push(voter);
    b
}

fn proposal_bytes(height: u64, round: u32, block_hash: &Hash, valid_round: i64, proposer: u8) -> Vec<u8> {
    let mut b = DOMAIN.to_vec();
    b.push(1);
    b.extend(height.to_be_bytes());
    b.extend(round.to_be_bytes());
    b.extend(block_hash);
    b.extend(valid_round.to_be_bytes());
    b.push(proposer);
    b
}

/// Validator keys. Secret keys here derive from a public made-up seed (valueless, like every
/// Harbor key); a real deployment would load them from disk.
#[derive(Clone)]
pub struct Keys {
    pub n: usize,
    secrets: Vec<SigningKey>,
    pub publics: Vec<VerifyingKey>,
}

impl Keys {
    pub fn from_seed(seed: &str, n: usize) -> Keys {
        let secrets: Vec<SigningKey> =
            (0..n).map(|i| SigningKey::from_bytes(&sha256(&[DOMAIN, b"validator-key", seed.as_bytes(), &[i as u8]]))).collect();
        let publics = secrets.iter().map(|s| s.verifying_key()).collect();
        Keys { n, secrets, publics }
    }

    pub fn f(&self) -> usize {
        (self.n - 1) / 3
    }

    /// Votes needed for a quorum: 2f+1 (3 of 4).
    pub fn quorum(&self) -> usize {
        2 * self.f() + 1
    }

    pub fn proposer(&self, height: u64, round: u32) -> usize {
        ((height + round as u64) % self.n as u64) as usize
    }

    pub fn sign_vote(&self, me: usize, kind: VoteKind, height: u64, round: u32, hash: Option<Hash>) -> Vote {
        let sig = self.secrets[me].sign(&vote_bytes(kind, height, round, &hash, me as u8)).to_bytes();
        Vote { kind, height, round, hash, voter: me as u8, sig }
    }

    pub fn sign_proposal(&self, me: usize, height: u64, round: u32, block: Block, valid_round: i64) -> Proposal {
        let sig = self.secrets[me].sign(&proposal_bytes(height, round, &block.hash(), valid_round, me as u8)).to_bytes();
        Proposal { height, round, block, valid_round, proposer: me as u8, sig, pol: vec![] }
    }

    pub fn verify_vote(&self, v: &Vote) -> bool {
        let Some(pk) = self.publics.get(v.voter as usize) else { return false };
        pk.verify(&vote_bytes(v.kind, v.height, v.round, &v.hash, v.voter), &Signature::from_bytes(&v.sig)).is_ok()
    }

    pub fn verify_proposal(&self, p: &Proposal) -> bool {
        let Some(pk) = self.publics.get(p.proposer as usize) else { return false };
        p.block.proposer == p.proposer
            && p.block.height == p.height
            && pk.verify(&proposal_bytes(p.height, p.round, &p.block.hash(), p.valid_round, p.proposer), &Signature::from_bytes(&p.sig)).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quorum_sizes() {
        let k = Keys::from_seed("t", 4);
        assert_eq!((k.f(), k.quorum()), (1, 3));
        assert_eq!(Keys::from_seed("t", 7).quorum(), 5);
    }

    #[test]
    fn votes_verify_and_tampering_is_caught() {
        let k = Keys::from_seed("t", 4);
        let v = k.sign_vote(2, VoteKind::Prevote, 5, 1, Some([9; 32]));
        assert!(k.verify_vote(&v));
        let mut t = v.clone();
        t.round = 2;
        assert!(!k.verify_vote(&t), "round is signed");
        let mut t = v.clone();
        t.hash = None;
        assert!(!k.verify_vote(&t), "hash is signed");
        let mut t = v.clone();
        t.voter = 1;
        assert!(!k.verify_vote(&t), "wrong voter");
        let mut t = v;
        t.kind = VoteKind::Precommit;
        assert!(!k.verify_vote(&t), "kind is signed");
    }

    #[test]
    fn proposals_verify_and_bind_the_block() {
        let k = Keys::from_seed("t", 4);
        let b = Block { height: 3, parent: [1; 32], proposer: 3, payload: b"x".to_vec() };
        let p = k.sign_proposal(3, 3, 0, b, -1);
        assert!(k.verify_proposal(&p));
        let mut t = p.clone();
        t.block.payload = b"y".to_vec();
        assert!(!k.verify_proposal(&t));
        let mut t = p;
        t.valid_round = 0;
        assert!(!k.verify_proposal(&t));
    }

    #[test]
    fn proposer_rotates_round_robin() {
        let k = Keys::from_seed("t", 4);
        assert_eq!((0..5).map(|r| k.proposer(1, r)).collect::<Vec<_>>(), vec![1, 2, 3, 0, 1]);
    }
}
