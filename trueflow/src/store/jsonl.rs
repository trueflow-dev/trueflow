use anyhow::{Result, anyhow};
use fs2::FileExt;
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;

use super::Record;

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

    pub(super) fn read_history(&self) -> Result<Vec<Record>> {
        let mut file = match fs::File::open(&self.db_path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        file.lock_shared()?;

        let mut content = String::new();
        file.read_to_string(&mut content)?;

        parse_records_jsonl(&content)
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
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&self.db_path)?;
        file.lock_exclusive()?;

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
        Ok(())
    }

    pub(super) fn rewrite_with<F, T>(&self, transform: F) -> Result<T>
    where
        F: FnOnce(Vec<Record>) -> Result<(Option<Vec<Record>>, T)>,
    {
        let mut file = match OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.db_path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let (replacement, out) = transform(Vec::new())?;
                if let Some(records) = replacement
                    && !records.is_empty()
                {
                    if let Some(parent) = self.db_path.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    self.append_batch(&records)?;
                }
                return Ok(out);
            }
            Err(error) => return Err(error.into()),
        };
        file.lock_exclusive()?;

        let mut content = String::new();
        file.read_to_string(&mut content)?;
        let current_records = parse_records_jsonl(&content)?;
        let (replacement, out) = transform(current_records)?;
        if let Some(records) = replacement {
            let mut serialized = Vec::new();
            for record in &records {
                record.validate()?;
                serde_json::to_writer(&mut serialized, record)?;
                serialized.push(b'\n');
            }
            file.seek(SeekFrom::Start(0))?;
            file.set_len(0)?;
            file.write_all(&serialized)?;
            file.flush()?;
        }
        Ok(out)
    }
}
