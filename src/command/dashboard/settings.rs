//! Dashboard settings persistence using StateStore.

use crate::state::{GlobalSettings, StateStore};

/// The saved settings, or `None` when they cannot be read.
pub(super) fn load_settings() -> Option<GlobalSettings> {
    StateStore::new().ok()?.load_settings().ok()
}

/// Change the saved settings. Failures are ignored: the dashboard works
/// without them.
pub(super) fn update_settings(change: impl FnOnce(&mut GlobalSettings)) {
    if let Ok(store) = StateStore::new()
        && let Ok(mut settings) = store.load_settings()
    {
        change(&mut settings);
        let _ = store.save_settings(&settings);
    }
}

/// Load hide_stale filter state from StateStore.
pub fn load_hide_stale() -> bool {
    load_settings().is_some_and(|s| s.hide_stale)
}

/// Save hide_stale filter state to StateStore.
pub fn save_hide_stale(hide_stale: bool) {
    update_settings(|settings| settings.hide_stale = hide_stale);
}

/// Load preview size from StateStore.
/// Returns None if not set (so config default can be used).
pub fn load_preview_size() -> Option<u8> {
    load_settings().and_then(|s| s.preview_size)
}

/// Save preview size to StateStore.
pub fn save_preview_size(size: u8) {
    update_settings(|settings| settings.preview_size = Some(size));
}

/// Load last visited pane_id from StateStore.
pub fn load_last_pane_id() -> Option<String> {
    load_settings().and_then(|s| s.last_pane_id)
}

/// Save last visited pane_id to StateStore.
/// Only saves if value actually changed to minimize disk writes.
pub fn save_last_pane_id(pane_id: &str) {
    if let Ok(store) = StateStore::new()
        && let Ok(mut settings) = store.load_settings()
        && settings.last_pane_id.as_deref() != Some(pane_id)
    {
        settings.last_pane_id = Some(pane_id.to_string());
        let _ = store.save_settings(&settings);
    }
}
