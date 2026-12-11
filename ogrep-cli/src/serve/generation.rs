//! Publication generations that a writer such as ofetch numbers and sends with
//! `refresh`. `applied` is the newest generation the in-memory index holds;
//! `saved` is the newest one the on-disk index holds, and survives a restart.
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

const FILE_NAME: &str = "generation.json";

#[derive(serde::Serialize, serde::Deserialize)]
struct Saved {
    saved_generation: u64,
}

pub(super) struct Generations {
    applied: AtomicU64,
    saved: AtomicU64,
}

impl Generations {
    /// A missing or unreadable record reads as 0, so the writer re-sends every
    /// generation it has.
    pub(super) fn load(index_dir: &Path) -> Self {
        let saved = match std::fs::read(index_dir.join(FILE_NAME)) {
            Ok(bytes) => serde_json::from_slice::<Saved>(&bytes)
                .map(|saved| saved.saved_generation)
                .unwrap_or_else(|error| {
                    eprintln!("[trace] warning: ignoring unreadable {FILE_NAME}: {error}");
                    0
                }),
            Err(_) => 0,
        };
        Self {
            applied: AtomicU64::new(saved),
            saved: AtomicU64::new(saved),
        }
    }

    pub(super) fn applied(&self) -> u64 {
        self.applied.load(Ordering::SeqCst)
    }

    pub(super) fn saved(&self) -> u64 {
        self.saved.load(Ordering::SeqCst)
    }

    /// Call after the generation's changes are in the index, never before: a
    /// save that reads `applied` must already hold what it names.
    pub(super) fn apply(&self, generation: u64) {
        self.applied.fetch_max(generation, Ordering::SeqCst);
    }

    /// Call only after the index that holds `generation` is published.
    pub(super) fn record_saved(&self, index_dir: &Path, generation: u64) -> std::io::Result<()> {
        if generation <= self.saved() {
            return Ok(());
        }
        let staged = index_dir.join(format!("{FILE_NAME}.tmp"));
        let mut file = std::fs::File::create(&staged)?;
        file.write_all(&serde_json::to_vec(&Saved {
            saved_generation: generation,
        })?)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&staged, index_dir.join(FILE_NAME))?;
        self.saved.fetch_max(generation, Ordering::SeqCst);
        Ok(())
    }
}
