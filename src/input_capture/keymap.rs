//! Keymap compilation shared by InputCapture sessions.

use smithay::input::keyboard::{xkb, KeymapFile, SerializedMods};

use crate::niri::State;

/// A keymap compiled from the compositor's live XKB keymap.
pub(super) struct CompiledKeymap {
    keymap: xkb::Keymap,
    mods: SerializedMods,
}

impl CompiledKeymap {
    pub(super) fn state(&self) -> xkb::State {
        self.state_with_mods(self.mods)
    }

    pub(super) fn state_with_mods(&self, mods: SerializedMods) -> xkb::State {
        let mut state = xkb::State::new(&self.keymap);
        state.update_mask(
            mods.depressed,
            mods.latched,
            mods.locked,
            0,
            0,
            mods.layout_effective,
        );
        state
    }

    pub(super) fn file(&self) -> KeymapFile {
        KeymapFile::new(&self.keymap)
    }

    pub(super) fn keymap_string(&self) -> String {
        self.keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)
    }
}

impl State {
    pub(super) fn input_capture_live_mods(&self) -> SerializedMods {
        self.niri
            .seat
            .get_keyboard()
            .map(|keyboard| keyboard.modifier_state().serialized)
            .unwrap_or_default()
    }

    pub(super) fn compile_input_capture_keymap(&mut self) -> Option<CompiledKeymap> {
        let keyboard = self.niri.seat.get_keyboard()?;
        let keymap_string = keyboard.with_xkb_state(self, |ctx| {
            let xkb = ctx.xkb().lock().unwrap();
            xkb.keymap_as_string()
        });
        let mods = keyboard.modifier_state().serialized;

        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_string(
            &context,
            keymap_string,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        );
        if keymap.is_none() {
            warn!("error compiling keymap for input capture");
        }
        keymap.map(|keymap| CompiledKeymap { keymap, mods })
    }
}
