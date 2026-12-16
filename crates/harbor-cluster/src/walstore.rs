//! Durable storage for consensus WAL entries.
use crate::codec;
use harbor_consensus::WalEntry;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub trait WalStore: Send {
    /// Returns only once the entry is durable.
    fn append(&mut self, e: &WalEntry) -> io::Result<()>;
    fn load(&self) -> io::Result<Vec<WalEntry>>;
}

/// Clones share storage, so a stopped validator can be restarted on the same "disk".
#[derive(Clone, Default)]
pub struct MemWalStore(Arc<Mutex<Vec<WalEntry>>>);

impl WalStore for MemWalStore {
    fn append(&mut self, e: &WalEntry) -> io::Result<()> {
        self.0.lock().unwrap().push(e.clone());
        Ok(())
    }
    fn load(&self) -> io::Result<Vec<WalEntry>> {
        Ok(self.0.lock().unwrap().clone())
    }
}

pub struct FileWalStore {
    file: File,
    path: PathBuf,
}

impl FileWalStore {
    pub fn open(path: &Path) -> io::Result<FileWalStore> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        Ok(FileWalStore { file: OpenOptions::new().create(true).append(true).open(path)?, path: path.to_path_buf() })
    }
}

impl WalStore for FileWalStore {
    fn append(&mut self, e: &WalEntry) -> io::Result<()> {
        let mut line = codec::encode(e);
        line.push('\n');
        self.file.write_all(line.as_bytes())?;
        self.file.sync_data()
    }

    /// A torn last line (crash mid-write) is dropped; a bad line anywhere else is an error.
    fn load(&self) -> io::Result<Vec<WalEntry>> {
        let lines: Vec<String> = BufReader::new(File::open(&self.path)?).lines().collect::<Result<_, _>>()?;
        let mut out = vec![];
        for (i, l) in lines.iter().enumerate() {
            if l.trim().is_empty() {
                continue;
            }
            match codec::decode(l) {
                Ok(e) => out.push(e),
                Err(_) if i + 1 == lines.len() => break,
                Err(e) => return Err(io::Error::new(io::ErrorKind::InvalidData, format!("corrupt WAL line {}: {e}", i + 1))),
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harbor_consensus::{Block, Keys, VoteKind};

    fn entries() -> Vec<WalEntry> {
        let k = Keys::from_seed("w", 4);
        let b = Block { height: 1, parent: [0; 32], proposer: 1, payload: b"x".to_vec() };
        vec![
            WalEntry::Vote(k.sign_vote(0, VoteKind::Prevote, 1, 0, Some(b.hash()))),
            WalEntry::Lock { height: 1, round: 0, block: b.clone() },
            WalEntry::Decided { block: b, precommits: vec![] },
        ]
    }

    fn dbg(v: &[WalEntry]) -> String {
        format!("{v:?}")
    }

    #[test]
    fn mem_store_clones_share_storage() {
        let mut a = MemWalStore::default();
        let b = a.clone();
        for e in entries() {
            a.append(&e).unwrap();
        }
        assert_eq!(dbg(&b.load().unwrap()), dbg(&entries()));
    }

    #[test]
    fn file_store_survives_reopen() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("v0/wal.log");
        let mut w = FileWalStore::open(&p).unwrap();
        for e in entries() {
            w.append(&e).unwrap();
        }
        drop(w);
        assert_eq!(dbg(&FileWalStore::open(&p).unwrap().load().unwrap()), dbg(&entries()));
    }

    #[test]
    fn torn_last_line_dropped_but_middle_corruption_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("wal.log");
        let mut w = FileWalStore::open(&p).unwrap();
        for e in entries() {
            w.append(&e).unwrap();
        }
        OpenOptions::new().append(true).open(&p).unwrap().write_all(b"V 2 1 0 ab").unwrap();
        assert_eq!(dbg(&w.load().unwrap()), dbg(&entries()));
        let text = std::fs::read_to_string(&p).unwrap();
        std::fs::write(&p, text.replacen("L 1 0", "Q 1 0", 1)).unwrap();
        assert!(w.load().is_err());
    }
}
