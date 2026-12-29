//! InputCapture session lifecycle and compositor input interception.

use std::collections::HashSet;

use smithay::backend::input::{
    AbsolutePositionEvent, Axis, ButtonState, InputEvent, KeyState, KeyboardKeyEvent,
    PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
};
use smithay::input::keyboard::{xkb, Keycode, Keysym};
use smithay::utils::{Logical, Point};

use crate::dbus::mutter_input_capture::{InputCaptureDBusToCalloop, Session as DbusSession};
use crate::input_capture::barriers::{
    barrier_hit, check_barrier, zones_from_ipc_outputs, BarrierSide, PointerBarrier, Zone,
};
use crate::input_capture::capabilities::requested_session_capabilities;
use crate::input_capture::{CaptureState, InputCaptureSession};
use crate::niri::State;
use crate::utils::InputCaptureSessionId;

impl State {
    fn input_capture_zones(&self) -> Vec<Zone> {
        let ipc_outputs = self.backend.ipc_outputs();
        let ipc_outputs = ipc_outputs.lock().unwrap();
        zones_from_ipc_outputs(&ipc_outputs)
    }

    pub fn on_ipc_outputs_changed_input_capture(&mut self) {
        let zones = self.input_capture_zones();
        let ids: Vec<InputCaptureSessionId> =
            self.niri.input_capture.sessions.keys().copied().collect();

        for id in ids {
            let signal_ctx = {
                let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) else {
                    continue;
                };
                if sess.zones == zones {
                    continue;
                }
                sess.zones = zones.clone();
                sess.zones_serial = sess.zones_serial.wrapping_add(1);
                sess.signal_ctx.clone()
            };

            self.disable_input_capture_session(id, true);
            self.niri.queue_redraw_all();
            async_io::block_on(async {
                if let Err(err) = DbusSession::zones_changed(&signal_ctx).await {
                    warn!("error emitting input capture ZonesChanged: {err:?}");
                }
            });
        }
    }

    pub fn on_input_capture_msg_from_dbus(&mut self, msg: InputCaptureDBusToCalloop) {
        use InputCaptureDBusToCalloop as M;
        match msg {
            M::CreateSession {
                id,
                peer,
                capabilities,
                signal_ctx,
                reply,
            } => {
                let keymap = self.compile_input_capture_keymap();
                let cancel_state = keymap.as_ref().map(|keymap| keymap.state());
                let sess = InputCaptureSession {
                    state: CaptureState::Init,
                    peer,
                    capabilities: requested_session_capabilities(capabilities),
                    signal_ctx,
                    zones_serial: 0,
                    zones: self.input_capture_zones(),
                    barriers: Vec::new(),
                    activation_id: 0,
                    cancel_requested: false,
                    want_eis_pointer: false,
                    want_eis_keyboard: false,
                    pointer_buttons_pressed: HashSet::new(),
                    keys_pressed: HashSet::new(),
                    cancel_state,
                    keymap,
                    eis: None,
                    eis_token: None,
                    eis_flush_retry: None,
                };
                self.niri.input_capture.sessions.insert(id, sess);
                let _ = reply.send_blocking(Ok(()));
            }
            M::PeerDisappeared { peer } => {
                let ids: Vec<InputCaptureSessionId> = self
                    .niri
                    .input_capture
                    .sessions
                    .iter()
                    .filter(|(_, sess)| sess.peer.as_deref() == Some(peer.as_str()))
                    .map(|(id, _)| *id)
                    .collect();
                for id in ids {
                    self.close_input_capture_session(id, false);
                }
            }
            M::RemoveSession { id } => {
                self.close_input_capture_session(id, false);
            }
            M::GetZones { id, reply } => {
                let res = match self.niri.input_capture.sessions.get(&id) {
                    Some(sess) => {
                        let zones = sess
                            .zones
                            .iter()
                            .map(|z| (z.width as u32, z.height as u32, z.x, z.y))
                            .collect();
                        Ok((sess.zones_serial, zones))
                    }
                    None => Err(zbus::fdo::Error::Failed("Unknown session".to_owned())),
                };
                let _ = reply.send_blocking(res);
            }
            M::AddBarrier {
                id,
                serial,
                position,
                reply,
            } => {
                let zones = match self.niri.input_capture.sessions.get(&id) {
                    Some(sess) => sess.zones.clone(),
                    None => Vec::new(),
                };
                let res = self.add_input_capture_barrier(id, serial, position, &zones);
                let _ = reply.send_blocking(res);
            }
            M::ClearBarriers { id, reply } => {
                let res = match self.niri.input_capture.sessions.get_mut(&id) {
                    Some(sess) => {
                        sess.barriers.clear();
                        Ok(())
                    }
                    None => Err(zbus::fdo::Error::Failed("Unknown session".to_owned())),
                };
                let _ = reply.send_blocking(res);
            }
            M::Enable { id, reply } => {
                let res = self.enable_input_capture_session(id);
                let _ = reply.send_blocking(res);
            }
            M::Disable { id, reply } => {
                let res = self.dbus_disable_input_capture_session(id);
                let _ = reply.send_blocking(res);
            }
            M::ConnectToEIS { id, ctx, reply } => {
                let res = self.create_input_capture_eis_source(id, ctx);
                let _ = reply.send_blocking(res);
            }
            M::Release {
                id,
                cursor_position,
                reply,
            } => {
                let res = self.release_input_capture_session(id, cursor_position);
                let _ = reply.send_blocking(res);
            }
            M::Close { id, reply } => {
                self.close_input_capture_session(id, true);
                let _ = reply.send_blocking(Ok(()));
            }
        }
    }

    fn add_input_capture_barrier(
        &mut self,
        id: InputCaptureSessionId,
        serial: u32,
        position: (i32, i32, i32, i32),
        zones: &[Zone],
    ) -> zbus::fdo::Result<u32> {
        let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) else {
            return Err(zbus::fdo::Error::Failed("Unknown session".to_owned()));
        };
        if sess.zones_serial != serial {
            return Err(zbus::fdo::Error::BadAddress("State out of date".to_owned()));
        }
        if sess.state != CaptureState::Init {
            return Err(zbus::fdo::Error::AccessDenied(
                "Session already enabled".to_owned(),
            ));
        }

        let (x1, y1, x2, y2) = position;
        let side = check_barrier(zones, x1, y1, x2, y2).map_err(zbus::fdo::Error::AccessDenied)?;

        let id_value = (1..=u32::MAX)
            .find(|candidate| !sess.barriers.iter().any(|b| b.id == *candidate))
            .unwrap();
        sess.barriers.push(PointerBarrier {
            id: id_value,
            side,
            x1,
            y1,
            x2,
            y2,
        });
        Ok(id_value)
    }

    fn enable_input_capture_session(&mut self, id: InputCaptureSessionId) -> zbus::fdo::Result<()> {
        if self.niri.is_locked() {
            return Err(zbus::fdo::Error::AccessDenied(
                "Session is locked".to_owned(),
            ));
        }
        let (state, capabilities, barriers, zones, wants_pointer, wants_keyboard, has_eis) =
            match self.niri.input_capture.sessions.get(&id) {
                Some(sess) => (
                    sess.state,
                    sess.capabilities,
                    sess.barriers.clone(),
                    sess.zones.clone(),
                    sess.want_eis_pointer,
                    sess.want_eis_keyboard,
                    sess.eis.is_some() || sess.eis_token.is_some(),
                ),
                None => {
                    return Err(zbus::fdo::Error::Failed("Unknown session".to_owned()));
                }
            };
        if state != CaptureState::Init {
            return Err(zbus::fdo::Error::Failed("Already enabled".to_owned()));
        }
        if capabilities == 0 {
            return Err(zbus::fdo::Error::Failed(
                "No supported input capabilities requested".to_owned(),
            ));
        }
        if !has_eis {
            return Err(zbus::fdo::Error::Failed(
                "Input capture session has no EIS receiver".to_owned(),
            ));
        }

        for barrier in &barriers {
            if let Err(msg) = check_barrier(&zones, barrier.x1, barrier.y1, barrier.x2, barrier.y2)
            {
                return Err(zbus::fdo::Error::Failed(format!(
                    "Failed to enable input capture: {msg}"
                )));
            }
        }

        // Refresh the keymap from the live seat in case the layout changed or the
        // user configured a custom XKB file since the session was created.
        if let Some(new_keymap) = self.compile_input_capture_keymap() {
            let new_string = new_keymap.keymap_string();
            let changed = self
                .niri
                .input_capture
                .sessions
                .get(&id)
                .and_then(|sess| sess.keymap.as_ref())
                .map(|keymap| keymap.keymap_string() != new_string)
                .unwrap_or(true);
            if changed {
                if let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) {
                    if let Some(device) = sess.eis.as_mut().and_then(|eis| eis.keyboard.take()) {
                        device.remove();
                    }
                    sess.keys_pressed.clear();
                    sess.keymap = Some(new_keymap);
                }
            }
        }

        if wants_pointer || wants_keyboard {
            if let Err(err) =
                self.ensure_input_capture_eis_devices(id, wants_pointer, wants_keyboard, false)
            {
                return Err(zbus::fdo::Error::Failed(format!(
                    "Failed to enable input capture: {err}"
                )));
            }
            if !self.flush_input_capture_eis_checked(id) {
                return Err(zbus::fdo::Error::Failed(
                    "Failed to enable input capture: EIS connection failed".to_owned(),
                ));
            }
        }

        let cancel_state = self
            .niri
            .input_capture
            .sessions
            .get(&id)
            .and_then(|sess| sess.keymap.as_ref().map(|keymap| keymap.state()));
        if let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) {
            sess.state = CaptureState::Enabled;
            sess.cancel_requested = false;
            sess.cancel_state = cancel_state;
        }
        Ok(())
    }

    fn dbus_disable_input_capture_session(
        &mut self,
        id: InputCaptureSessionId,
    ) -> zbus::fdo::Result<()> {
        let state = match self.niri.input_capture.sessions.get(&id) {
            Some(sess) => sess.state,
            None => return Err(zbus::fdo::Error::Failed("Unknown session".to_owned())),
        };
        if state != CaptureState::Enabled && state != CaptureState::Activated {
            return Err(zbus::fdo::Error::Failed("Session not enabled".to_owned()));
        }
        self.disable_input_capture_session(id, true);
        Ok(())
    }

    pub(super) fn disable_input_capture_session(&mut self, id: InputCaptureSessionId, emit: bool) {
        let state = match self.niri.input_capture.sessions.get(&id) {
            Some(sess) => sess.state,
            None => return,
        };
        if state == CaptureState::Init {
            return;
        }
        if state == CaptureState::Activated {
            self.deactivate_input_capture_session(id);
        }
        // Deactivation can disable the session if the EIS flush fails.
        if !self
            .niri
            .input_capture
            .sessions
            .get(&id)
            .is_some_and(|sess| sess.state != CaptureState::Init)
        {
            return;
        }

        let signal_ctx = {
            let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) else {
                return;
            };
            if let Some(eis) = sess.eis.as_mut() {
                if let Some(device) = eis.pointer.take() {
                    device.remove();
                }
                if let Some(device) = eis.keyboard.take() {
                    device.remove();
                }
            }
            // Deliberately keep `sess.barriers`: Mutter clears them when disabling, but
            // Deskflow's handleDisabled re-enables the session without re-adding its
            // barriers. They are only cleared by ClearBarriers or session destruction.
            sess.pointer_buttons_pressed.clear();
            sess.keys_pressed.clear();
            sess.cancel_requested = false;
            sess.state = CaptureState::Init;
            sess.signal_ctx.clone()
        };
        self.flush_input_capture_eis(id);
        if self.niri.input_capture.active_session == Some(id) {
            self.niri.input_capture.active_session = None;
        }
        self.niri.pointer_visibility = crate::niri::PointerVisibility::Visible;
        self.niri.queue_redraw_all();
        if emit {
            async_io::block_on(async {
                if let Err(err) = DbusSession::disabled(&signal_ctx).await {
                    warn!("error emitting input capture Disabled: {err:?}");
                }
            });
        }
    }

    fn deactivate_input_capture_session(&mut self, id: InputCaptureSessionId) {
        let live_mods = self.input_capture_live_mods();
        let (signal_ctx, activation_id) = {
            let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) else {
                return;
            };
            if sess.state != CaptureState::Activated {
                return;
            }
            sess.state = CaptureState::Enabled;
            let keys: Vec<Keycode> = sess.keys_pressed.drain().collect();
            let buttons: Vec<u32> = sess.pointer_buttons_pressed.drain().collect();
            if let Some(eis) = sess.eis.as_mut() {
                if let Some(device) = &eis.pointer {
                    if !buttons.is_empty() {
                        if let Some(button) = device.interface::<reis::eis::Button>() {
                            for code in buttons {
                                button.button(code, reis::eis::button::ButtonState::Released);
                            }
                        }
                        device.frame(eis.now_us());
                    }
                }
                if let Some(device) = &eis.keyboard {
                    if !keys.is_empty() {
                        if let Some(keyboard) = device.interface::<reis::eis::Keyboard>() {
                            for keycode in keys {
                                keyboard.key(
                                    keycode.raw().saturating_sub(8),
                                    reis::eis::keyboard::KeyState::Released,
                                );
                            }
                        }
                        device.frame(eis.now_us());
                    }
                }
            }
            if let Some(eis) = sess.eis.as_ref() {
                if let Some(device) = &eis.pointer {
                    device.stop_emulating();
                }
                if let Some(device) = &eis.keyboard {
                    device.stop_emulating();
                }
            }
            sess.cancel_state = sess
                .keymap
                .as_ref()
                .map(|keymap| keymap.state_with_mods(live_mods));
            (sess.signal_ctx.clone(), sess.activation_id)
        };
        let flushed = self.flush_input_capture_eis_checked(id);

        if self.niri.input_capture.active_session == Some(id) {
            self.niri.input_capture.active_session = None;
        }
        self.niri.input_capture.last_absolute_location = None;
        if flushed {
            self.niri.pointer_visibility = crate::niri::PointerVisibility::Visible;
            self.niri.queue_redraw_all();

            async_io::block_on(async {
                if let Err(err) = DbusSession::deactivated(&signal_ctx, activation_id).await {
                    warn!("error emitting input capture Deactivated: {err:?}");
                }
            });
        }
    }

    fn activate_input_capture_session(
        &mut self,
        id: InputCaptureSessionId,
        barrier_id: u32,
        pos: (f64, f64),
    ) -> bool {
        if !self.can_activate_input_capture() {
            return false;
        }
        let live_mods = self.input_capture_live_mods();
        let activated = {
            let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) else {
                return false;
            };
            if sess.state != CaptureState::Enabled {
                return false;
            }
            let has_devices = sess
                .eis
                .as_ref()
                .is_some_and(|eis| eis.pointer.is_some() || eis.keyboard.is_some());
            if !has_devices {
                return false;
            }
            sess.state = CaptureState::Activated;
            sess.activation_id = sess.activation_id.wrapping_add(1);
            let activation_id = sess.activation_id;
            sess.cancel_requested = false;
            sess.cancel_state = sess
                .keymap
                .as_ref()
                .map(|keymap| keymap.state_with_mods(live_mods));

            async_io::block_on(async {
                if let Err(err) =
                    DbusSession::activated(&sess.signal_ctx, barrier_id, activation_id, pos).await
                {
                    warn!("error emitting input capture Activated: {err:?}");
                }
            });

            if let Some(eis) = sess.eis.as_ref() {
                if let Some(device) = &eis.pointer {
                    device.start_emulating(activation_id);
                }
                if let Some(device) = &eis.keyboard {
                    device.start_emulating(activation_id);
                }
            }
            true
        };
        if !activated {
            return false;
        }
        if !self.flush_input_capture_eis_checked(id) {
            return false;
        }
        self.input_capture_send_modifiers(id);

        self.niri.input_capture.active_session = Some(id);
        self.niri.input_capture.last_absolute_location = None;
        self.niri.pointer_visibility = crate::niri::PointerVisibility::Hidden;
        self.niri.queue_redraw_all();
        true
    }

    fn can_activate_input_capture(&self) -> bool {
        let pointer_grabbed = self
            .niri
            .seat
            .get_pointer()
            .is_some_and(|pointer| pointer.is_grabbed());
        let keyboard_grabbed = self
            .niri
            .seat
            .get_keyboard()
            .is_some_and(|keyboard| keyboard.is_grabbed());
        can_activate_input_capture_state(
            self.niri.is_locked(),
            self.niri.input_capture.active_session.is_some(),
            !self.niri.input_capture.pressed_keys.is_empty(),
            !self.niri.input_capture.pressed_buttons.is_empty(),
            pointer_grabbed,
            keyboard_grabbed,
        )
    }

    fn release_input_capture_session(
        &mut self,
        id: InputCaptureSessionId,
        cursor_position: Option<(f64, f64)>,
    ) -> zbus::fdo::Result<()> {
        let state = match self.niri.input_capture.sessions.get(&id) {
            Some(sess) => sess.state,
            None => return Err(zbus::fdo::Error::Failed("Unknown session".to_owned())),
        };
        if state != CaptureState::Activated {
            return Err(zbus::fdo::Error::AccessDenied(
                "Capture not active".to_owned(),
            ));
        }

        self.deactivate_input_capture_session(id);
        if let Some((x, y)) = cursor_position {
            self.input_capture_warp_pointer(x, y);
        }
        Ok(())
    }

    fn close_input_capture_session(&mut self, id: InputCaptureSessionId, emit_closed: bool) {
        self.disable_input_capture_session(id, false);
        let Some(mut sess) = self.niri.input_capture.sessions.remove(&id) else {
            return;
        };
        if let Some(token) = sess.eis_token.take() {
            self.niri.event_loop.remove(token);
        }
        if let Some(token) = sess.eis_flush_retry.take() {
            self.niri.event_loop.remove(token);
        }
        sess.eis = None;
        if emit_closed {
            async_io::block_on(async {
                if let Err(err) = DbusSession::closed(&sess.signal_ctx).await {
                    warn!("error emitting input capture Closed: {err:?}");
                }
            });
        }
        self.unregister_input_capture_session_object(id);
        if self.niri.input_capture.active_session == Some(id) {
            self.niri.input_capture.active_session = None;
        }
    }

    fn unregister_input_capture_session_object(&mut self, id: InputCaptureSessionId) {
        let Some(server) = self
            .niri
            .dbus
            .as_ref()
            .and_then(|dbus| dbus.conn_input_capture.as_ref())
            .map(|conn| conn.object_server().inner().clone())
        else {
            return;
        };
        let path = format!("/org/gnome/Mutter/InputCapture/Session/u{}", id.get());
        async_io::block_on(async move {
            if let Err(err) = server.remove::<DbusSession, _>(path).await {
                warn!("error removing input capture session object: {err:?}");
            }
        });
    }

    fn input_capture_bounds(&self) -> Option<smithay::utils::Rectangle<i32, Logical>> {
        let ipc_outputs = self.backend.ipc_outputs();
        let ipc_outputs = ipc_outputs.lock().unwrap();
        crate::utils::global_bounding_rectangle_ipc(&ipc_outputs)
    }

    fn input_capture_warp_pointer(&mut self, x: f64, y: f64) {
        let Some(bounds) = self.input_capture_bounds() else {
            return;
        };
        if bounds.size.w <= 0 || bounds.size.h <= 0 {
            return;
        }
        let x = x.clamp(
            bounds.loc.x as f64,
            (bounds.loc.x + bounds.size.w - 1) as f64,
        );
        let y = y.clamp(
            bounds.loc.y as f64,
            (bounds.loc.y + bounds.size.h - 1) as f64,
        );
        if let Some(pointer) = self.niri.seat.get_pointer() {
            // Set the location directly: the release position must not run through
            // barrier hit-testing, focus-follows-mouse, or idle/activity logic.
            pointer.set_location(Point::from((x, y)));
        }
        self.niri.queue_redraw_all();
    }

    /// Returns true if the event was consumed by an active input capture session.
    pub fn try_process_input_capture_event<I: smithay::backend::input::InputBackend>(
        &mut self,
        event: &InputEvent<I>,
    ) -> bool {
        if let InputEvent::Keyboard { event } = event {
            let keycode = event.key_code();
            if event.state() == KeyState::Pressed {
                self.niri.input_capture.pressed_keys.insert(keycode);
            } else {
                self.niri.input_capture.pressed_keys.remove(&keycode);
            }
        }
        if let InputEvent::PointerButton { event } = event {
            let code = event.button_code();
            if event.state() == ButtonState::Pressed {
                self.niri.input_capture.pressed_buttons.insert(code);
            } else {
                self.niri.input_capture.pressed_buttons.remove(&code);
            }
        }

        let Some(id) = self.niri.input_capture.active_session else {
            return false;
        };

        match event {
            InputEvent::PointerMotion { event } => {
                let dx = event.delta_x();
                let dy = event.delta_y();
                self.input_capture_send_pointer_motion(id, dx, dy);
                true
            }
            InputEvent::PointerMotionAbsolute { event } => {
                // Input capture only advertises a relative pointer; translate absolute
                // motion into relative deltas instead of silently dropping it.
                let Some(bounds) = self.input_capture_bounds() else {
                    return true;
                };
                let pos = event.position_transformed(bounds.size) + bounds.loc.to_f64();
                if let Some(prev) = self.niri.input_capture.last_absolute_location.replace(pos) {
                    self.input_capture_send_pointer_motion(id, pos.x - prev.x, pos.y - prev.y);
                }
                true
            }
            InputEvent::PointerButton { event } => {
                let code = event.button_code();
                let pressed = event.state() == ButtonState::Pressed;
                if let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) {
                    if pressed {
                        sess.pointer_buttons_pressed.insert(code);
                    } else {
                        sess.pointer_buttons_pressed.remove(&code);
                    }
                }
                self.input_capture_send_button(id, code, pressed);
                self.maybe_disable_cancelled_input_capture(id);
                true
            }
            InputEvent::PointerAxis { event } => {
                let source = event.source();
                let dx = event.amount(Axis::Horizontal).unwrap_or(0.0);
                let dy = event.amount(Axis::Vertical).unwrap_or(0.0);
                let dx_v120 = event.amount_v120(Axis::Horizontal).unwrap_or(0.0);
                let dy_v120 = event.amount_v120(Axis::Vertical).unwrap_or(0.0);
                self.input_capture_send_axis(id, source, dx, dy, dx_v120, dy_v120);
                true
            }
            InputEvent::Keyboard { event } => {
                let keycode = event.key_code();
                let pressed = event.state() == KeyState::Pressed;

                let mut cancel_combo = false;
                let mut mods = None;
                if let Some(sess) = self.niri.input_capture.sessions.get_mut(&id) {
                    if let Some(state) = sess.cancel_state.as_mut() {
                        let direction = if pressed {
                            xkb::KeyDirection::Down
                        } else {
                            xkb::KeyDirection::Up
                        };
                        state.update_key(keycode, direction);
                        if pressed
                            && state.key_get_one_sym(keycode) == Keysym::Escape
                            && state
                                .mod_name_is_active(&xkb::MOD_NAME_LOGO, xkb::STATE_MODS_EFFECTIVE)
                            && state
                                .mod_name_is_active(&xkb::MOD_NAME_SHIFT, xkb::STATE_MODS_EFFECTIVE)
                        {
                            cancel_combo = true;
                        }
                    }
                    mods = sess.current_modifiers();

                    if pressed {
                        sess.keys_pressed.insert(keycode);
                    } else {
                        sess.keys_pressed.remove(&keycode);
                    }
                    if cancel_combo {
                        sess.cancel_requested = true;
                    }
                }
                self.input_capture_send_key(id, keycode, pressed, mods);
                self.maybe_disable_cancelled_input_capture(id);
                true
            }
            _ => false,
        }
    }

    fn maybe_disable_cancelled_input_capture(&mut self, id: InputCaptureSessionId) {
        let should_disable = self
            .niri
            .input_capture
            .sessions
            .get(&id)
            .map(|sess| {
                should_disable_cancelled_input_capture(
                    sess.cancel_requested,
                    sess.keys_pressed.is_empty(),
                    sess.pointer_buttons_pressed.is_empty(),
                )
            })
            .unwrap_or(false);
        if should_disable {
            self.disable_input_capture_session(id, true);
        }
    }

    pub fn try_input_capture_barrier_hit(
        &mut self,
        old: Point<f64, Logical>,
        new: Point<f64, Logical>,
    ) -> bool {
        if !self.can_activate_input_capture() {
            return false;
        }
        let hit = {
            let sessions = &self.niri.input_capture.sessions;
            sessions.iter().find_map(|(id, sess)| {
                if sess.state != CaptureState::Enabled {
                    return None;
                }
                sess.barriers
                    .iter()
                    .find(|barrier| barrier_hit(barrier, old, new))
                    .map(|barrier| (*id, *barrier))
            })
        };

        let Some((id, barrier)) = hit else {
            return false;
        };

        let mut pos = (old.x, old.y);
        match barrier.side {
            BarrierSide::Left | BarrierSide::Right => pos.0 = barrier.x1 as f64,
            BarrierSide::Top | BarrierSide::Bottom => pos.1 = barrier.y1 as f64,
        }
        self.activate_input_capture_session(id, barrier.id, pos)
    }
}

impl InputCaptureSession {
    pub(super) fn current_modifiers(&self) -> Option<(u32, u32, u32, u32)> {
        let state = self.cancel_state.as_ref()?;
        Some((
            state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            state.serialize_mods(xkb::STATE_MODS_LATCHED),
            state.serialize_mods(xkb::STATE_MODS_LOCKED),
            state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
        ))
    }
}

impl State {
    pub fn on_session_lock_input_capture(&mut self) {
        self.niri.input_capture.pressed_keys.clear();
        self.niri.input_capture.pressed_buttons.clear();
        self.niri.input_capture.last_absolute_location = None;
        let ids: Vec<InputCaptureSessionId> = self
            .niri
            .input_capture
            .sessions
            .iter()
            .filter(|(_, sess)| sess.state != CaptureState::Init)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.disable_input_capture_session(id, true);
        }
    }
}

/// Whether an input capture session may be activated right now.
///
/// Capture steals input from the compositor, so it must not start while the session is locked,
/// another session is active, a key or button is physically held, or a grab is in progress.
pub(crate) fn can_activate_input_capture_state(
    locked: bool,
    active_session: bool,
    pressed_key: bool,
    pressed_button: bool,
    pointer_grabbed: bool,
    keyboard_grabbed: bool,
) -> bool {
    !(locked
        || active_session
        || pressed_key
        || pressed_button
        || pointer_grabbed
        || keyboard_grabbed)
}

/// Whether the cancel chord was pressed and all keys/buttons have now been released.
pub(crate) fn should_disable_cancelled_input_capture(
    cancel_requested: bool,
    keys_released: bool,
    buttons_released: bool,
) -> bool {
    cancel_requested && keys_released && buttons_released
}
