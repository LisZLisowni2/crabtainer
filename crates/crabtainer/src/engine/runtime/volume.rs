//! Persisted configuration for named volumes.
//!
//! A named volume lives in `<base>/volumes/<name>/`, with its data in
//! `_data/` and this metadata in `config.json`.

use serde::{Deserialize, Serialize};

/// Metadata stored as `config.json` inside a named volume directory.
#[derive(Serialize, Deserialize)]
pub struct VolumeConfig {
    /// Volume name (also its directory name under `<base>/volumes`).
    pub name: String,
    /// When the volume was first created (seeded on first use).
    pub creation_date: chrono::DateTime<chrono::Utc>,
}
