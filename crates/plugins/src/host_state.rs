//! What the plugin host remembers between runs besides which plugins are on.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Starts with a dot, which no plugin id can: it never collides with a
/// plugin's own `<id>.json` in the same folder.
const STATE_FILE_NAME: &str = ".plugin-host.json";

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostState {
    /// Bundled examples already copied to the plugins folder once. One that is
    /// gone since was deleted by the user and stays deleted.
    pub(crate) seeded_examples: BTreeSet<String>,
    /// Plugins stopped for hanging the app, with the reason. They keep their
    /// approved permissions and stay off until turned on again.
    pub suspended: BTreeMap<String, String>,
}

impl HostState {
    /// `None` when this version hasn't saved anything yet.
    pub(crate) fn read(data_dir: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(data_dir.join(STATE_FILE_NAME)).ok()?;
        Some(serde_json::from_str(&raw).unwrap_or_default())
    }

    pub fn load(data_dir: &Path) -> Self {
        Self::read(data_dir).unwrap_or_default()
    }

    pub fn save(&self, data_dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(data_dir)?;
        let tmp = data_dir.join(format!("{STATE_FILE_NAME}.tmp"));
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, data_dir.join(STATE_FILE_NAME))
    }
}
