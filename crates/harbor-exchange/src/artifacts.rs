//! Compiled contracts, committed under `contracts/artifacts/` (rebuild with `npm run build`
//! in `contracts/`). Embedded at compile time so no file lookup is needed at run time.

const EXCHANGE: &str = include_str!("../../../contracts/artifacts/Exchange.json");
const TOKEN: &str = include_str!("../../../contracts/artifacts/HarborToken.json");

fn creation_code(json: &str) -> Vec<u8> {
    let v: serde_json::Value = serde_json::from_str(json).expect("artifact is valid JSON");
    let lines = v["bytecode"].as_array().expect("artifact bytecode is an array of hex lines");
    let joined: String = lines.iter().map(|l| l.as_str().expect("hex line")).collect();
    hex::decode(joined).expect("bytecode is hex")
}

/// Creation code of `Exchange`; append `abi::word_u(takerBps) ++ abi::word_u(makerBps)`.
pub fn exchange_creation() -> Vec<u8> {
    creation_code(EXCHANGE)
}

/// Creation code of `HarborToken`; append the ABI-encoded constructor arguments
/// `(string name, string symbol, uint256 supply, address holder)`, see [`crate::abi::token_ctor_args`].
pub fn token_creation() -> Vec<u8> {
    creation_code(TOKEN)
}
