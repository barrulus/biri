//! `org.gnome.Mutter.InputCapture` state and EIS integration.
//!
//! Mirrors Mutter's `MetaInputCaptureSession`: a session owns a set of pointer
//! barriers placed on the outer edges of the logical-monitor layout. When the
//! pointer hits a barrier while the session is enabled, the session activates:
//! the compositor hides the cursor, starts emulating its pointer and keyboard
//! over the session's EIS connection, and forwards subsequent pointer and
//! keyboard input to the EI client (Deskflow) instead of handling it locally.
//! Releasing the session (with an optional cursor position) stops emulating and
//! returns control to the compositor.
//!
//! Deliberate differences from Mutter:
//!
//! - `SupportedCapabilities` is `KEYBOARD | POINTER` (`3`). Mutter advertises touch (`7`) as well;
//!   niri does not implement touch input capture. A keyboard-and-pointer-only compositor should not
//!   claim touch support.
//! - The capability mask passed to `CreateSession` is honored: it is intersected with
//!   `SUPPORTED_CAPABILITIES` and filters both the EIS seat capabilities and the devices created
//!   when the client binds. Mutter ignores the requested mask and advertises everything it
//!   supports.
//! - Barriers are kept across `Disable` and only cleared by `ClearBarriers` (or session
//!   destruction). Mutter clears barriers when disabling. Deskflow's `handleDisabled` re-enables
//!   the session about a second later without re-adding its barriers, so clearing them here would
//!   silently break capture after the first disable.
//!
//! The session can be cancelled with `Super+Shift+Escape` while active.
//!
//! Threat model: this is a compositor-side implementation of the Mutter
//! protocol, not a portal. Consent and the "remember this selection" policy are
//! enforced by `xdg-desktop-portal-gnome` in front of `CreateSession`. Like
//! Mutter and KWin, niri does not restrict `CreateSession` to the portal's
//! D-Bus peer; any process with access to the user's session bus can create a
//! session, connect EIS and drive input. Session objects do check that methods
//! come from the peer that created them, and EIS connections only accept
//! receiver contexts. Capture is disabled whenever the session locks, and an
//! EIS receiver must be connected before the session can be enabled.

use std::collections::{HashMap, HashSet};

use barriers::{PointerBarrier, Zone};
use calloop::RegistrationToken;
use eis::CaptureEis;
use keymap::CompiledKeymap;
use smithay::backend::input::Keycode;
use smithay::input::keyboard::xkb;
use smithay::utils::{Logical, Point};
use zbus::object_server::SignalEmitter;

use crate::utils::InputCaptureSessionId;

pub(crate) mod barriers;
pub(crate) mod capabilities;
mod eis;
mod keymap;
mod session;

#[cfg(test)]
pub(crate) use eis::{BackpressureTracker, EIS_BACKPRESSURE_TIMEOUT};
#[cfg(test)]
pub(crate) use session::{
    can_activate_input_capture_state, should_disable_cancelled_input_capture,
};

#[derive(Default)]
pub struct InputCaptureState {
    pub sessions: HashMap<InputCaptureSessionId, InputCaptureSession>,
    pub active_session: Option<InputCaptureSessionId>,
    pub pressed_keys: HashSet<Keycode>,
    pub pressed_buttons: HashSet<u32>,
    pub last_absolute_location: Option<Point<f64, Logical>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CaptureState {
    Init,
    Enabled,
    Activated,
}

pub struct InputCaptureSession {
    state: CaptureState,
    peer: Option<String>,
    capabilities: u32,
    signal_ctx: SignalEmitter<'static>,
    zones_serial: u32,
    zones: Vec<Zone>,
    barriers: Vec<PointerBarrier>,
    activation_id: u32,
    cancel_requested: bool,
    want_eis_pointer: bool,
    want_eis_keyboard: bool,
    pointer_buttons_pressed: HashSet<u32>,
    keys_pressed: HashSet<Keycode>,
    cancel_state: Option<xkb::State>,
    keymap: Option<CompiledKeymap>,
    eis: Option<CaptureEis>,
    eis_token: Option<RegistrationToken>,
    eis_flush_retry: Option<RegistrationToken>,
}
