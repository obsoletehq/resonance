use super::{Notify, field, stored_map};
use crate::storage;

const STORAGE_KEY: &str = "resonance_motion_prefs_v1";

pub struct MotionPrefs {
    popup_morph: bool,
}

global_store!(MotionPrefs);

impl MotionPrefs {
    pub(super) fn load() -> Self {
        Self {
            popup_morph: field(&stored_map(STORAGE_KEY), "popupMorph").unwrap_or(true),
        }
    }

    pub fn popup_morph(&self) -> bool {
        self.popup_morph
    }

    pub fn set_popup_morph(&mut self, enabled: bool, cx: &mut impl Notify) {
        self.popup_morph = enabled;
        storage::save(STORAGE_KEY, &serde_json::json!({ "popupMorph": enabled }));
        cx.changed();
    }
}
