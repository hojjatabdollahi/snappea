// SPDX-License-Identifier: GPL-3.0-only
//! Where Save writes. Shared with snappea through its config

use cosmic::cosmic_config::{self, ConfigGet, ConfigSet};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const CONFIG_ID: &str = "io.github.hojjatabdollahi.snappea";
const CONFIG_VERSION: u64 = 1;
const LOCATION_KEY: &str = "video_save_location";
const CUSTOM_KEY: &str = "video_custom_save_path";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SaveLocation {
    #[default]
    Screencasts,
    Videos,
    Documents,
    Custom,
}

impl SaveLocation {
    /// The folder a named choice saves to, `None` for custom.
    pub fn dir(self) -> Option<PathBuf> {
        let videos = || {
            dirs::video_dir()
                .or_else(|| dirs::home_dir().map(|h| h.join("Videos")))
                .unwrap_or_else(|| PathBuf::from("."))
        };
        match self {
            Self::Screencasts => Some(
                std::env::var_os("XDG_SCREENCASTS_DIR")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .unwrap_or_else(|| videos().join("Screencasts")),
            ),
            Self::Videos => Some(videos()),
            Self::Documents => Some(
                dirs::document_dir()
                    .or_else(|| dirs::home_dir().map(|h| h.join("Documents")))
                    .unwrap_or_else(|| PathBuf::from(".")),
            ),
            Self::Custom => None,
        }
    }
}

/// snappea's choice and custom folder, defaults when unset or unreadable.
pub fn load() -> (SaveLocation, String) {
    let Ok(config) = cosmic_config::Config::new(CONFIG_ID, CONFIG_VERSION) else {
        return (SaveLocation::default(), String::new());
    };
    (
        config.get(LOCATION_KEY).unwrap_or_default(),
        config.get(CUSTOM_KEY).unwrap_or_default(),
    )
}

/// Writes both keys on a background thread, like snappea's `Config::store`.
pub fn store(location: SaveLocation, custom: String) {
    std::thread::spawn(move || {
        let result = cosmic_config::Config::new(CONFIG_ID, CONFIG_VERSION).and_then(|config| {
            config.set(LOCATION_KEY, location)?;
            config.set(CUSTOM_KEY, custom)
        });
        if let Err(e) = result {
            log::error!("cannot save the save location: {e:?}");
        }
    });
}

/// Where Save writes `source`
pub fn output_path(source: &Path, dir: &Path) -> PathBuf {
    let name = source.file_name().unwrap_or_default();
    let out = dir.join(name);
    if out == source || !out.exists() {
        return out;
    }
    let stem = source.file_stem().unwrap_or_default().to_string_lossy();
    let ext = source
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()));
    (1..u32::MAX)
        .map(|n| dir.join(format!("{stem}-{n}{}", ext.as_deref().unwrap_or(""))))
        .find(|p| !p.exists())
        .expect("some numbered name is free")
}
