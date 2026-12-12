use anyhow::{Context, Result, anyhow};
use fs2::FileExt;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use super::{Record, StoreFingerprint};

pub(super) fn parse_records_jsonl(content: &str) -> Result<Vec<Record>> {
    content
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(index, line)| {
            serde_json::from_str(line).map_err(|error| {
                anyhow!(
                    "review history contains malformed record at line {}: {error}",
                    index + 1
                )
            })
        })
        .collect()
}

#[derive(Debug, Clone)]
pub(super) struct JsonlStoreBackend {
    db_path: PathBuf,
}

impl JsonlStoreBackend {
    pub(super) fn new(db_path: PathBuf) -> Self {
        Self { db_path }
    }

    pub(super) fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub(super) fn review_database_fingerprint(&self) -> StoreFingerprint {
        let Ok(metadata) = fs::metadata(&self.db_path) else {
            return StoreFingerprint::Jsonl {
                size_bytes: 0,
                modified_unix_ms: 0,
            };
        };

        let modified_unix_ms = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .and_then(|duration| u64::try_from(duration.as_millis()).ok())
            .unwrap_or_default();

        StoreFingerprint::Jsonl {
            size_bytes: metadata.len(),
            modified_unix_ms,
        }
    }

    pub(super) fn read_history(&self) -> Result<Vec<Record>> {
        // A store that was never written needs no lock, and reading it must
        // not create lock files.
        if !self.db_path.try_exists()? {
            return Ok(Vec::new());
        }

        let _lock = self.lock(LockMode::Shared)?;
        self.read_records_locked()
    }

    fn read_records_locked(&self) -> Result<Vec<Record>> {
        match fs::read_to_string(&self.db_path) {
            Ok(content) => parse_records_jsonl(&content),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error.into()),
        }
    }

    /// `rewrite_with` replaces the data file by rename, so the data file's
    /// inode is no stable lock target: a waiter holding the old inode would
    /// append into an unlinked file. Every access locks this sidecar instead.
    /// The lock is released when the returned handle is dropped.
    fn lock(&self, mode: LockMode) -> Result<File> {
        let lock_path = jsonl_lock_path(&self.db_path);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("failed to open JSONL lock file {}", lock_path.display()))?;

        match mode {
            LockMode::Shared => file.lock_shared(),
            LockMode::Exclusive => file.lock_exclusive(),
        }
        .with_context(|| format!("failed to lock JSONL lock file {}", lock_path.display()))?;

        Ok(file)
    }

    pub(super) fn append(&self, record: &Record) -> Result<()> {
        self.append_batch(std::slice::from_ref(record))
    }

    pub(super) fn append_batch(&self, records: &[Record]) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }

        for record in records {
            record.validate()?;
        }

        if let Some(parent) = self.db_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let _lock = self.lock(LockMode::Exclusive)?;
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&self.db_path)?;

        let file_len = file.metadata()?.len();

        if file_len > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last_byte = [0];
            file.read_exact(&mut last_byte)?;

            if last_byte[0] != b'\n' {
                file.write_all(b"\n")?;
            }
        }

        let mut writer = BufWriter::new(file);

        for record in records {
            serde_json::to_writer(&mut writer, record)?;
            writer.write_all(b"\n")?;
        }

        writer.flush()?;
        writer.get_ref().sync_data()?;
        Ok(())
    }

    pub(super) fn rewrite_with<F, T>(&self, transform: F) -> Result<T>
    where
        F: FnOnce(Vec<Record>) -> Result<(Option<Vec<Record>>, T)>,
    {
        self.rewrite_with_hook(transform, |_| Ok(()))
    }

    pub(super) fn rewrite_with_hook<F, T>(
        &self,
        transform: F,
        before_rename: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<T>
    where
        F: FnOnce(Vec<Record>) -> Result<(Option<Vec<Record>>, T)>,
    {
        if let Some(parent) = self.db_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let _lock = self.lock(LockMode::Exclusive)?;
        let (replacement, out) = transform(self.read_records_locked()?)?;

        if let Some(records) = replacement {
            let mut serialized = Vec::new();

            for record in &records {
                record.validate()?;
                serde_json::to_writer(&mut serialized, record)?;
                serialized.push(b'\n');
            }

            crate::fs_atomic::replace(&self.db_path, &serialized, before_rename)?;
        }

        Ok(out)
    }
}

#[derive(Debug, Clone, Copy)]
enum LockMode {
    Shared,
    Exclusive,
}

fn jsonl_lock_path(db_path: &Path) -> PathBuf {
    let mut lock_name = db_path
        .file_name()
        .unwrap_or_else(|| OsStr::new(super::JSONL_DB_FILE))
        .to_os_string();
    lock_name.push(".lock");
    db_path.with_file_name(lock_name)
}
