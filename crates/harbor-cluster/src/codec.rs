//! Text codec for WAL entries: one line per entry, space-separated tokens, bytes as hex.
//! Hand written because harbor-consensus has no serde; kept simple so a torn write is detectable.
use harbor_consensus::{Block, Hash, Proposal, Vote, VoteKind, WalEntry};

fn hex_or_dash(b: &[u8]) -> String {
    if b.is_empty() { "-".into() } else { hex::encode(b) }
}

fn put_block(t: &mut Vec<String>, b: &Block) {
    t.extend([b.height.to_string(), hex::encode(b.parent), b.proposer.to_string(), hex_or_dash(&b.payload)]);
}

fn put_vote(t: &mut Vec<String>, v: &Vote) {
    t.extend([
        (v.kind as u8).to_string(),
        v.height.to_string(),
        v.round.to_string(),
        v.hash.map_or("-".into(), hex::encode),
        v.voter.to_string(),
        hex::encode(v.sig),
    ]);
}

fn put_votes(t: &mut Vec<String>, vs: &[Vote]) {
    t.push(vs.len().to_string());
    for v in vs {
        put_vote(t, v);
    }
}

pub fn encode(e: &WalEntry) -> String {
    let mut t: Vec<String> = vec![];
    match e {
        WalEntry::Proposal(p) => {
            t.extend(["P".into(), p.height.to_string(), p.round.to_string(), p.valid_round.to_string(), p.proposer.to_string(), hex::encode(p.sig)]);
            put_block(&mut t, &p.block);
            put_votes(&mut t, &p.pol);
        }
        WalEntry::Vote(v) => {
            t.push("V".into());
            put_vote(&mut t, v);
        }
        WalEntry::Lock { height, round, block } => {
            t.extend(["L".into(), height.to_string(), round.to_string()]);
            put_block(&mut t, block);
        }
        WalEntry::Decided { block, precommits } => {
            t.push("D".into());
            put_block(&mut t, block);
            put_votes(&mut t, precommits);
        }
    }
    t.join(" ")
}

struct Tokens<'a>(std::str::SplitWhitespace<'a>);

impl<'a> Tokens<'a> {
    fn next(&mut self) -> Result<&'a str, String> {
        self.0.next().ok_or_else(|| "line ended early".to_string())
    }
    fn num<T: std::str::FromStr>(&mut self) -> Result<T, String> {
        self.next()?.parse().map_err(|_| "bad number".to_string())
    }
    fn bytes(&mut self) -> Result<Vec<u8>, String> {
        let t = self.next()?;
        if t == "-" { Ok(vec![]) } else { hex::decode(t).map_err(|e| e.to_string()) }
    }
    fn fixed<const N: usize>(&mut self) -> Result<[u8; N], String> {
        self.bytes()?.try_into().map_err(|_| format!("expected {N} bytes"))
    }
    fn block(&mut self) -> Result<Block, String> {
        Ok(Block { height: self.num()?, parent: self.fixed::<32>()?, proposer: self.num()?, payload: self.bytes()? })
    }
    fn vote(&mut self) -> Result<Vote, String> {
        let kind = match self.num::<u8>()? {
            2 => VoteKind::Prevote,
            3 => VoteKind::Precommit,
            _ => return Err("bad vote kind".into()),
        };
        let height = self.num()?;
        let round = self.num()?;
        let h = self.next()?;
        let hash: Option<Hash> = if h == "-" { None } else { Some(hex::decode(h).map_err(|e| e.to_string())?.try_into().map_err(|_| "bad hash")?) };
        Ok(Vote { kind, height, round, hash, voter: self.num()?, sig: self.fixed::<64>()? })
    }
    fn votes(&mut self) -> Result<Vec<Vote>, String> {
        let n: usize = self.num()?;
        if n > 1024 {
            return Err("too many votes".into());
        }
        (0..n).map(|_| self.vote()).collect()
    }
}

pub fn decode(line: &str) -> Result<WalEntry, String> {
    let mut t = Tokens(line.split_whitespace());
    let e = match t.next()? {
        "P" => {
            let (height, round, valid_round, proposer, sig) = (t.num()?, t.num()?, t.num()?, t.num()?, t.fixed::<64>()?);
            let block = t.block()?;
            WalEntry::Proposal(Proposal { height, round, block, valid_round, proposer, sig, pol: t.votes()? })
        }
        "V" => WalEntry::Vote(t.vote()?),
        "L" => WalEntry::Lock { height: t.num()?, round: t.num()?, block: t.block()? },
        "D" => WalEntry::Decided { block: t.block()?, precommits: t.votes()? },
        other => return Err(format!("unknown entry tag {other:?}")),
    };
    if t.0.next().is_some() {
        return Err("trailing tokens".into());
    }
    Ok(e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harbor_consensus::Keys;

    fn block(h: u64, payload: &[u8]) -> Block {
        Block { height: h, parent: [4; 32], proposer: 3, payload: payload.to_vec() }
    }

    pub fn samples() -> Vec<WalEntry> {
        let k = Keys::from_seed("codec", 4);
        let b = block(3, b"{\"blockHash\":\"0xab\"}");
        let pv = k.sign_vote(1, VoteKind::Prevote, 3, 0, Some(b.hash()));
        let nil = k.sign_vote(2, VoteKind::Precommit, 3, 1, None);
        let mut p = k.sign_proposal(3, 3, 1, b.clone(), 0);
        p.pol = vec![pv.clone(), k.sign_vote(2, VoteKind::Prevote, 3, 0, Some(b.hash()))];
        vec![
            WalEntry::Proposal(p),
            WalEntry::Vote(pv.clone()),
            WalEntry::Vote(nil),
            WalEntry::Lock { height: 3, round: 0, block: b.clone() },
            WalEntry::Decided { block: b, precommits: vec![pv] },
            WalEntry::Decided { block: block(4, b""), precommits: vec![] },
        ]
    }

    #[test]
    fn every_entry_type_round_trips() {
        for e in samples() {
            let line = encode(&e);
            assert!(!line.contains('\n'));
            assert_eq!(format!("{:?}", decode(&line).unwrap()), format!("{e:?}"), "{line}");
        }
    }

    #[test]
    fn decoded_signatures_still_verify() {
        let k = Keys::from_seed("codec", 4);
        if let WalEntry::Vote(v) = decode(&encode(&samples()[1])).unwrap() {
            assert!(k.verify_vote(&v));
        } else {
            panic!()
        }
        if let WalEntry::Proposal(p) = decode(&encode(&samples()[0])).unwrap() {
            assert!(k.verify_proposal(&p));
        } else {
            panic!()
        }
    }

    #[test]
    fn truncated_or_garbage_lines_are_errors_not_panics() {
        let line = encode(&samples()[0]);
        for cut in [0, 1, 5, line.len() / 2, line.len() - 1] {
            assert!(decode(&line[..cut]).is_err(), "cut at {cut}");
        }
        assert!(decode("X 1 2").is_err());
        assert!(decode(&format!("{line} extra")).is_err());
        assert!(decode("V 9 1 0 - 0 00").is_err());
    }
}
