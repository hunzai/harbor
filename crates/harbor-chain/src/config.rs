/// Everything that determines the chain's starting state. Same config, same genesis.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// Public, made-up seed that all keys derive from. Not a secret.
    pub seed: String,
    pub chain_id: u64,
    /// Unix seconds of block 0. Block N has timestamp `genesis_timestamp + N`.
    pub genesis_timestamp: u64,
    pub bot_count: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            seed: "harbor-dev".into(),
            chain_id: 77001,
            genesis_timestamp: 1_800_000_000,
            bot_count: 16,
        }
    }
}

impl Config {
    pub fn validate(&self) -> Result<(), String> {
        if self.seed.trim().is_empty() {
            return Err("seed must not be empty".into());
        }
        if self.bot_count == 0 {
            return Err("bot_count must be at least 1".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rejects_empty_seed_and_zero_bots() {
        let mut c = Config::default();
        assert!(c.validate().is_ok());
        c.seed = "  ".into();
        assert!(c.validate().is_err());
        let c = Config { bot_count: 0, ..Config::default() };
        assert!(c.validate().is_err());
    }
}
