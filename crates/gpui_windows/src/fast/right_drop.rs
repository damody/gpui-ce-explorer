use gpui::ExternalDropMetadata;
use windows::Win32::System::{
    Ole::{DROPEFFECT, DROPEFFECT_NONE},
    SystemServices::{MK_RBUTTON, MODIFIERKEYS_FLAGS},
};

pub(crate) fn right_button(previous: ExternalDropMetadata, keys: MODIFIERKEYS_FLAGS) -> bool {
    previous.right_button || keys.0 & MK_RBUTTON.0 != 0
}

pub(crate) fn completed_effect(metadata: ExternalDropMetadata, effect: DROPEFFECT) -> DROPEFFECT {
    // The receiver presents a choice after OLE returns. The source must not
    // treat that pending choice as a completed move.
    if metadata.right_button {
        DROPEFFECT_NONE
    } else {
        effect
    }
}
