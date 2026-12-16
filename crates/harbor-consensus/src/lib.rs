//! Harbor consensus: a Tendermint-style core (prevote / precommit, 2f+1 quorums, round changes,
//! write-ahead log, proof-of-lock re-proposals) written as a pure, deterministic state machine,
//! plus a deterministic network simulator that attacks it with delays, drops, partitions,
//! crashes and an equivocating validator. No I/O and no clocks live in the state machine itself.
pub mod node;
pub mod sim;
pub mod types;

pub use node::{Action, App, Event, Node, TimeoutKind, Timeouts, WalEntry};
pub use types::{Block, Hash, Keys, Msg, Proposal, Vote, VoteKind};
