use anyhow::Result;
use std::path::PathBuf;

use crate::cli::Cli;
use crate::store::{FileStore, StoreLocation, StoreOverrides};

pub struct TrueflowContext {
    pub invocation: Cli,
}

impl TrueflowContext {
    pub fn new(invocation: Cli) -> Self {
        Self { invocation }
    }

    pub fn trueflow_dir(&self) -> Result<PathBuf> {
        Ok(StoreLocation::discover_readonly()?.trueflow_dir())
    }

    pub fn store_overrides(&self) -> StoreOverrides {
        StoreOverrides {
            backend: self.invocation.store_backend,
            path: self.invocation.store_path.clone(),
        }
    }

    pub fn open_store(&self) -> Result<FileStore> {
        FileStore::open_with_overrides(&self.store_overrides())
    }

    pub fn open_store_readonly(&self) -> Result<FileStore> {
        FileStore::open_readonly_with_overrides(&self.store_overrides())
    }
}
