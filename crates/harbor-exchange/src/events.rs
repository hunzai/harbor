//! Decoding of `Exchange` event logs into the reference model's types.
use crate::abi::keccak;
use crate::model::Trade;

pub fn trade_topic() -> [u8; 32] {
    keccak(b"Trade(uint32,uint64,uint64,address,address,bool,uint32,uint64,uint256,uint256)")
}

pub fn placed_topic() -> [u8; 32] {
    keccak(b"OrderPlaced(uint64,uint32,address,bool,uint32,uint64,uint64,bool)")
}

fn u128_of(w: &[u8]) -> u128 {
    u128::from_be_bytes(w[16..32].try_into().unwrap())
}

fn addr_of(w: &[u8]) -> [u8; 20] {
    w[12..32].try_into().unwrap()
}

/// `Trade` log -> model `Trade`. `user_of` maps an address to the model's user index.
pub fn decode_trade(topics: &[[u8; 32]], data: &[u8], user_of: &dyn Fn(&[u8; 20]) -> usize) -> Option<Trade> {
    if topics.len() != 4 || topics[0] != trade_topic() || data.len() != 7 * 32 {
        return None;
    }
    Some(Trade {
        maker_order: u128_of(&topics[2]) as u64,
        taker_order: u128_of(&topics[3]) as u64,
        maker: user_of(&addr_of(&data[0..32])),
        taker: user_of(&addr_of(&data[32..64])),
        taker_is_buy: u128_of(&data[64..96]) == 1,
        tick: u128_of(&data[96..128]) as u32,
        lots: u128_of(&data[128..160]) as u64,
        taker_fee: u128_of(&data[160..192]),
        maker_fee: u128_of(&data[192..224]),
    })
}

/// `OrderPlaced` log -> (resting). The id and filled lots are also in the call's return data.
pub fn decode_placed_resting(topics: &[[u8; 32]], data: &[u8]) -> Option<bool> {
    if topics.len() != 4 || topics[0] != placed_topic() || data.len() != 5 * 32 {
        return None;
    }
    Some(u128_of(&data[128..160]) == 1)
}
