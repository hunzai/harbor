//! The generated, gitignored `data/` directory: genesis, accounts, JWT secret.
use harbor_chain::{genesis, Accounts, Config};
use harbor_engine::JwtSecret;
use serde_json::json;
use std::{fs, io, path::Path};

pub fn write_all(dir: &Path, cfg: &Config, overwrite: bool) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let accounts = Accounts::from_config(cfg);
    let put = |name: &str, body: String| -> io::Result<()> {
        let p = dir.join(name);
        if overwrite || !p.exists() {
            fs::write(p, body)?;
        }
        Ok(())
    };
    put("genesis.json", genesis::build(cfg, &accounts))?;
    let list: Vec<_> = accounts
        .all()
        .iter()
        .map(|a| json!({ "name": a.name, "address": format!("0x{}", hex::encode(a.address)), "secret": hex::encode(a.secret) }))
        .collect();
    put("accounts.json", serde_json::to_string_pretty(&list).unwrap())?;
    put("jwt.hex", JwtSecret::generate_from_seed(&cfg.seed).to_hex())?;
    Ok(())
}

/// Refuse to continue a chain that was created with a different seed or bot count.
/// Otherwise the driver would silently run with the wrong fee recipient and keys.
pub fn verify_matches(dir: &Path, cfg: &Config) -> Result<(), String> {
    let on_disk = fs::read_to_string(dir.join("genesis.json")).map_err(|e| e.to_string())?;
    if on_disk != genesis::build(cfg, &Accounts::from_config(cfg)) {
        return Err(format!(
            "{d}/genesis.json was created with a different --seed/--bots; use the original values, or delete {d} to start a new chain",
            d = dir.display()
        ));
    }
    Ok(())
}

pub struct Loaded {
    pub name: String,
    pub address: [u8; 20],
    pub secret: [u8; 32],
}

pub fn load_accounts(dir: &Path) -> Result<Vec<Loaded>, String> {
    let text = fs::read_to_string(dir.join("accounts.json"))
        .map_err(|e| format!("cannot read {}/accounts.json (run `harbor genesis` first): {e}", dir.display()))?;
    let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    v.as_array()
        .ok_or("accounts.json is not an array")?
        .iter()
        .map(|a| {
            let dec = |k: &str| hex::decode(a[k].as_str().unwrap_or("").trim_start_matches("0x")).map_err(|e| e.to_string());
            Ok(Loaded {
                name: a["name"].as_str().unwrap_or("").to_string(),
                address: dec("address")?.try_into().map_err(|_| "bad address")?,
                secret: dec("secret")?.try_into().map_err(|_| "bad secret")?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn genesis_command_twice_gives_identical_files() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        write_all(a.path(), &Config::default(), true).unwrap();
        write_all(b.path(), &Config::default(), true).unwrap();
        for f in ["genesis.json", "accounts.json", "jwt.hex"] {
            assert_eq!(fs::read(a.path().join(f)).unwrap(), fs::read(b.path().join(f)).unwrap(), "{f}");
        }
    }

    #[test]
    fn existing_files_are_kept_unless_overwrite() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("genesis.json"), "keep").unwrap();
        write_all(d.path(), &Config::default(), false).unwrap();
        assert_eq!(fs::read_to_string(d.path().join("genesis.json")).unwrap(), "keep");
        write_all(d.path(), &Config::default(), true).unwrap();
        assert_ne!(fs::read_to_string(d.path().join("genesis.json")).unwrap(), "keep");
    }

    #[test]
    fn accounts_round_trip() {
        let d = tempfile::tempdir().unwrap();
        write_all(d.path(), &Config::default(), true).unwrap();
        let loaded = load_accounts(d.path()).unwrap();
        let orig = Accounts::from_config(&Config::default());
        assert_eq!(loaded.len(), orig.all().len());
        assert_eq!(loaded[3].secret, orig.by_name("bot0").unwrap().secret);
    }

    #[test]
    fn verify_matches_accepts_same_config_and_rejects_changed_seed_or_bots() {
        let d = tempfile::tempdir().unwrap();
        let cfg = Config::default();
        write_all(d.path(), &cfg, true).unwrap();
        assert!(verify_matches(d.path(), &cfg).is_ok());
        let other_seed = Config { seed: "other".into(), ..cfg.clone() };
        let e = verify_matches(d.path(), &other_seed).unwrap_err();
        assert!(e.contains("different --seed"));
        assert!(verify_matches(d.path(), &Config { bot_count: 3, ..cfg }).is_err());
    }

    #[test]
    fn missing_accounts_file_has_a_helpful_error() {
        let d = tempfile::tempdir().unwrap();
        assert!(load_accounts(d.path()).err().unwrap().contains("harbor genesis"));
    }
}
