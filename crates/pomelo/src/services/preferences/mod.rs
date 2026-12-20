//! Versioned preferences, recent history and document view persistence.
mod json_file;
mod language;
mod panels;
mod recent;
mod theme;
mod view_state;

pub use language::LanguageStore;
pub use panels::{LEFT_PANEL_WIDTH, PanelPreferences, PanelStore, RIGHT_PANEL_WIDTH};
pub use recent::{RECENT_LIMIT, RecentEntry, RecentPresentation, RecentStore, remember_relocated};
pub use theme::{ThemePreference, ThemeStore};
pub use view_state::{ViewEntry, ViewStore};

use std::path::PathBuf;
/// An explicit profile must never fall back to another profile's writable files.
pub(crate) fn configuration_directory() -> Option<PathBuf> {
    configuration_root(
        std::env::var_os("POMELO_CONFIG_DIR").map(PathBuf::from),
        dirs::config_dir(),
    )
}

/// Content-hashed triangulation disk cache root. Setting `POMELO_CACHE_DIR=""` disables it.
pub(crate) fn triangulation_cache_directory() -> Option<PathBuf> {
    match std::env::var_os("POMELO_CACHE_DIR") {
        Some(value) if value.is_empty() => None,
        Some(value) => Some(PathBuf::from(value)).filter(|root| root.is_absolute()),
        None => dirs::cache_dir()
            .map(|root| root.join("Pomelo").join("triangulation"))
            .filter(|root| root.is_absolute()),
    }
}

fn configuration_root(
    override_directory: Option<PathBuf>,
    platform_directory: Option<PathBuf>,
) -> Option<PathBuf> {
    override_directory
        .or_else(|| platform_directory.map(|root| root.join("Pomelo")))
        .filter(|root| root.is_absolute())
}

#[cfg(test)]
mod tests;
