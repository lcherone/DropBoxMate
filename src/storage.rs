//! Mounted storage provider discovery and path resolution.

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A provider with a locally mounted directory whose synchronisation is external.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    #[default]
    Dropbox,
}

impl Provider {
    /// Discover the mounted directory through public filesystem locations.
    pub fn discover(self) -> Option<PathBuf> {
        match self {
            Self::Dropbox => crate::discover_dropbox(),
        }
    }

    /// Validate an explicitly selected root without reaching a remote service.
    pub fn validate_root(self, path: &Path) -> Result<PathBuf> {
        let path = path.canonicalize()?;
        ensure!(
            path.is_dir() && path.parent().is_some(),
            "Choose an existing local Dropbox directory"
        );
        Ok(path)
    }
}
