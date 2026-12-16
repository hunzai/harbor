//! Harbor exchange: compiled contract artifacts, minimal ABI helpers, and a pure-Rust
//! reference matcher that implements exactly the rules of `contracts/src/Exchange.sol`.
pub mod abi;
pub mod artifacts;
pub mod events;
#[cfg(feature = "evm")]
pub mod evmharness;
pub mod model;
