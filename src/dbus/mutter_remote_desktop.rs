//! `org.gnome.Mutter.RemoteDesktop` implementation. `xdg-desktop-portal-gnome` implements the
//! Remote Desktop portal on top of this.

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
#[cfg(feature = "xdp-gnome-screencast")]
use std::sync::Arc;

use bitflags::bitflags;
use enumflags2::BitFlags;
#[cfg(feature = "xdp-gnome-screencast")]
use futures_util::lock::Mutex;
use serde::{Deserialize, Serialize};
use smithay::backend::input::{AxisSource, InputTime, KeyState, Keycode};
use smithay::utils::{Logical, Point};
use zbus::message::Header;
#[cfg(feature = "xdp-gnome-screencast")]
use zbus::object_server::InterfaceRef;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{self, DeserializeDict, OwnedObjectPath, SerializeDict, Type};
use zbus::{fdo, interface, ObjectServer};

use super::{request_name, spawn_peer_disappearance_monitor, Start};
use crate::input::dbus_remote_desktop_backend::{
    RdAbsolutePosition, RdEventAdapter, RdInputBackend, RdKeyboardKeyEvent, RdPointerAxisEvent,
    RdPointerButtonEvent, RdPointerMotionAbsoluteEvent, RdPointerMotionEvent, RdTouchEvent,
};
#[cfg(feature = "xdp-gnome-screencast")]
use crate::utils::global_bounding_rectangle_ipc;
use crate::utils::RemoteDesktopSessionId;

#[cfg(feature = "xdp-gnome-screencast")]
pub(super) mod shared {
    use std::collections::HashMap;
    use std::sync::Arc;

    use futures_util::lock::Mutex;
    use zbus::object_server::InterfaceRef;

    use crate::utils::RemoteDesktopSessionId;

    /// Data shared between `org.gnome.Mutter.ScreenCast` and `org.gnome.Mutter.RemoteDesktop`
    #[derive(Default)]
    pub struct RemoteDesktopShared {
        pub(in super::super) sessions:
            HashMap<RemoteDesktopSessionId, InterfaceRef<super::Session>>,
    }
    impl RemoteDesktopShared {
        pub fn new_arc_mutex() -> Arc<Mutex<Self>> {
            Arc::new(Mutex::new(Self::default()))
        }
    }
}

type InputEvent = smithay::backend::input::InputEvent<RdInputBackend>;

pub enum RemoteDesktopDBusToCalloop {
    NewSession {
        session_id: RemoteDesktopSessionId,
        peer: Option<String>,
    },
    RemoveSession {
        session_id: RemoteDesktopSessionId,
    },
    PeerDisappeared {
        peer: String,
    },
    RemoveEisHandler {
        session_id: RemoteDesktopSessionId,
    },
    NewEisContext {
        session_id: RemoteDesktopSessionId,
        ctx: reis::eis::Context,
        exposed_device_types: BitFlags<MutterXdpDeviceType>,
    },
    EmulateInput(InputEvent),
    EmulateKeysym {
        /// X11 keysym, like in the `xkeysym` crate
        keysym: u32,
        state: KeyState,
        session_id: RemoteDesktopSessionId,
        time: InputTime,
    },

    // FIXME: make this better
    /// Increments the number of remote desktop sessions that need touch capability on the
    /// seat.
    IncTouchSession,
    /// Decrements the number of remote desktop sessions that need touch capability on the
    /// seat.
    DecTouchSession,
}

// == MAIN INTERFACE ==

/// D-Bus object for the remote desktop portal's implementation
pub(super) struct RemoteDesktop {
    pub(super) to_calloop: calloop::channel::Sender<RemoteDesktopDBusToCalloop>,
    #[cfg(feature = "xdp-gnome-screencast")]
    pub(super) shared: Arc<Mutex<shared::RemoteDesktopShared>>,
}

impl Start for RemoteDesktop {
    fn start(self, monitor: bool) -> anyhow::Result<zbus::blocking::Connection> {
        let conn = zbus::blocking::Connection::session()?;
        let to_calloop = self.to_calloop.clone();

        conn.object_server()
            .at("/org/gnome/Mutter/RemoteDesktop", self)?;
        request_name(&conn, "org.gnome.Mutter.RemoteDesktop", monitor)?;
        if let Err(err) = spawn_peer_disappearance_monitor(conn.inner(), move |peer| {
            if let Err(err) = to_calloop.send(RemoteDesktopDBusToCalloop::PeerDisappeared { peer })
            {
                warn!("error sending PeerDisappeared to calloop: {err:?}");
            }
        }) {
            warn!("error monitoring remote desktop peers: {err:?}");
        }

        Ok(conn)
    }
}

#[interface(
    name = "org.gnome.Mutter.RemoteDesktop",
    spawn = false,
    introspection_docs = false
)]
impl RemoteDesktop {
    async fn create_session(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> fdo::Result<OwnedObjectPath> {
        let peer = hdr.sender().map(|sender| sender.to_string());
        let session_id = RemoteDesktopSessionId::next();
        let path = format!(
            "/org/gnome/Mutter/RemoteDesktop/Session/u{}",
            session_id.get()
        );
        let path = OwnedObjectPath::try_from(path).unwrap();

        debug!("Created new RemoteDesktop.Session with ID {}", session_id);

        let session = Session {
            id: session_id,
            peer: peer.clone(),
            id_str: session_id.to_string(),
            to_calloop: self.to_calloop.clone(),
            #[cfg(feature = "xdp-gnome-screencast")]
            shared: self.shared.clone(),
            active: false,
            closed: false,
            using_eis: false,
            using_touch: false,
            scroll_accum: (0.0, 0.0),
            #[cfg(feature = "xdp-gnome-screencast")]
            screen_cast_session: None,
        };

        match server.at(&path, session).await {
            Ok(true) => {
                #[cfg(feature = "xdp-gnome-screencast")]
                {
                    let iface = server.interface(&path).await.unwrap();
                    self.shared.lock().await.sessions.insert(session_id, iface);
                }
                if let Err(err) = self
                    .to_calloop
                    .send(RemoteDesktopDBusToCalloop::NewSession { session_id, peer })
                {
                    warn!("error sending NewSession to calloop: {err:?}");
                }
            }
            Ok(false) => return Err(fdo::Error::Failed("session path already exists".to_owned())),
            Err(err) => {
                return Err(fdo::Error::Failed(format!(
                    "error creating session object: {err:?}"
                )))
            }
        }

        Ok(path)
    }

    /// Bitmask of supported device types
    #[zbus(property)]
    async fn supported_device_types(&self) -> u32 {
        BitFlags::<MutterXdpDeviceType>::all().bits()
    }

    #[zbus(property)]
    async fn version(&self) -> i32 {
        1
    }
}

// == SESSION ==

/// D-Bus object for a remote desktop session
pub(crate) struct Session {
    id: RemoteDesktopSessionId,
    peer: Option<String>,
    id_str: String,
    to_calloop: calloop::channel::Sender<RemoteDesktopDBusToCalloop>,
    #[cfg(feature = "xdp-gnome-screencast")]
    shared: Arc<Mutex<shared::RemoteDesktopShared>>,
    pub active: bool,
    closed: bool,
    using_eis: bool,
    /// Whether the main thread has been informed that this requires touch capability on the
    /// seat.
    using_touch: bool,
    /// Accumulated smooth scroll delta used to synthesize discrete wheel steps.
    scroll_accum: (f64, f64),
    #[cfg(feature = "xdp-gnome-screencast")]
    pub screen_cast_session: Option<(
        InterfaceRef<super::mutter_screen_cast::Session>,
        ObjectServer,
    )>,
}

impl Session {
    fn check_peer(&self, hdr: &Header<'_>) -> fdo::Result<()> {
        super::check_peer(self.peer.as_deref(), hdr)
    }

    #[cfg(feature = "xdp-gnome-screencast")]
    pub(crate) fn peer(&self) -> Option<&str> {
        self.peer.as_deref()
    }

    fn emulate_input(&mut self, event: InputEvent) {
        if matches!(
            event,
            InputEvent::TouchDown { .. }
                | InputEvent::TouchMotion { .. }
                | InputEvent::TouchUp { .. }
                | InputEvent::TouchCancel { .. }
                | InputEvent::TouchFrame { .. }
        ) && !self.using_touch
        {
            if let Err(err) = self
                .to_calloop
                .send(RemoteDesktopDBusToCalloop::IncTouchSession)
            {
                warn!("error sending IncTouchSession to calloop: {err:?}");
            } else {
                self.using_touch = true;
            }
        }

        if let Err(err) = self
            .to_calloop
            .send(RemoteDesktopDBusToCalloop::EmulateInput(event))
        {
            warn!("error sending EmulateInput to calloop: {err:?}");
        }
    }
    fn wrap_event<Ev>(&self, inner: Ev) -> RdEventAdapter<Ev> {
        RdEventAdapter {
            session_id: self.id,
            time: InputTime::now(),
            inner,
        }
    }

    /// Converts a logical pixel point in the stream corodinate space into a unit interval point in
    /// the global bounding rectangle.
    ///
    /// - `stream_path`: D-Bus object path like `/org/gnome/Mutter/ScreenCast/Stream/u7`
    #[cfg(feature = "xdp-gnome-screencast")]
    async fn convert_stream_coordinate_space(
        &self,
        stream_path: &str,
        x: f64,
        y: f64,
    ) -> fdo::Result<Point<f64, Logical>> {
        let point_rel = Point::<f64, Logical>::new(x, y);

        let Some((screen_cast_iface, screen_cast_object_server)) = &self.screen_cast_session else {
            return Err(fdo::Error::Failed(
                "Must have screencast session for absolute coordinates".to_owned(),
            ));
        };

        let linked_session_id = screen_cast_iface.get().await.id();
        let Ok(stream) = screen_cast_object_server
            .interface::<_, super::mutter_screen_cast::Stream>(stream_path)
            .await
        else {
            return Err(fdo::Error::Failed("Unknown stream".to_owned()));
        };

        // position of the stream in the global bounding rectangle
        let stream_position = {
            let stream_state = stream.get().await;
            if stream_state.session_id() != linked_session_id {
                return Err(fdo::Error::Failed(
                    "Stream does not belong to the linked screencast session".to_owned(),
                ));
            }
            let params = stream_state.parameters_value();
            Point::new(params.position.0, params.position.1)
        };

        // absolute position in the global bounding rectangle, in logical pixels
        let point_abs = stream_position.to_f64() + point_rel;

        let Some(output_geo) = ({
            let screen_cast_state = screen_cast_iface.get().await;
            let ipc_outputs = screen_cast_state.ipc_outputs.lock().unwrap();
            global_bounding_rectangle_ipc(&ipc_outputs)
        }) else {
            return Err(fdo::Error::Failed(
                "Missing outputs for getting global bounding rectangle".to_owned(),
            ));
        };

        let bounds = output_geo;
        if !point_abs.x.is_finite()
            || !point_abs.y.is_finite()
            || point_abs.x < bounds.loc.x as f64
            || point_abs.x >= (bounds.loc.x + bounds.size.w) as f64
            || point_abs.y < bounds.loc.y as f64
            || point_abs.y >= (bounds.loc.y + bounds.size.h) as f64
        {
            return Err(fdo::Error::InvalidArgs(
                "Coordinates are outside the screencast".to_owned(),
            ));
        }

        Ok(point_abs)
    }

    /// Absolute coordinates can only be mapped through a screencast session, which is
    /// unavailable if screencast support is disabled at compile time.
    #[cfg(not(feature = "xdp-gnome-screencast"))]
    async fn convert_stream_coordinate_space(
        &self,
        _stream_path: &str,
        _x: f64,
        _y: f64,
    ) -> fdo::Result<Point<f64, Logical>> {
        Err(fdo::Error::Failed(
            "Screencast support is disabled at compile time in Niri".to_owned(),
        ))
    }

    /// Stops the session without stopping a linked screencast session (used when the
    /// screencast side is already being stopped).
    #[cfg(feature = "xdp-gnome-screencast")]
    pub async fn stop_without_screencast(
        &mut self,
        server: &ObjectServer,
        ctxt: &SignalEmitter<'_>,
    ) {
        self.screen_cast_session = None;
        self.stop(server, ctxt).await;
    }

    /// Stops or closes the session.
    pub async fn stop(&mut self, server: &ObjectServer, ctxt: &SignalEmitter<'_>) {
        if self.closed {
            return;
        }
        self.closed = true;
        self.active = false;

        #[cfg(feature = "xdp-gnome-screencast")]
        {
            // Remove reference to this interface so it can be dropped
            self.shared.lock().await.sessions.remove(&self.id);

            if let Some((iface, server)) = self.screen_cast_session.take() {
                iface
                    .get_mut()
                    .await
                    .stop_no_remote_desktop(&server, iface.signal_emitter())
                    .await;
            }
        }

        Self::closed(ctxt).await.unwrap();

        let obj_was_destroyed = server.remove::<Session, _>(ctxt.path()).await.unwrap();
        trace!(
            obj_was_destroyed,
            "removed RemoteDesktop.Session id={} from server",
            self.id
        );
    }
}

#[derive(Debug, DeserializeDict, Type)]
#[zvariant(signature = "dict")]
struct ClipboardOptions {
    #[zvariant(rename = "mime-types")]
    _mime_types: Option<Vec<String>>,
}

#[derive(Debug, SerializeDict, Type)]
#[zvariant(signature = "dict")]
struct SelectionOwnerChangedOptions {
    #[zvariant(rename = "mime-types")]
    mime_types: Option<Vec<String>>,
    #[zvariant(rename = "session-is-owner")]
    session_is_owner: Option<bool>,
}

#[derive(Debug, DeserializeDict, Type)]
#[zvariant(signature = "dict")]
struct ConnectToEisOptions {
    /// Bitflags of device types to expose and filter in EIS.
    ///
    /// Must be in `SupportedDeviceTypes` and is based on user's choice via portal
    #[zvariant(rename = "device-types")]
    device_types: Option<BitFlags<MutterXdpDeviceType>>,
}
#[derive(Serialize, Deserialize, Debug, Type, PartialEq, Eq, Clone, Copy)]
pub struct MutterXdpPointerAxisFlags(u32);

bitflags! {
    impl MutterXdpPointerAxisFlags: u32 {
        /// Note: only this is currently provided by xdp-gnome
        const FINISH = 1;
        const SOURCE_WHEEL = 1 << 1;
        const SOURCE_FINGER = 1 << 2;
        const SOURCE_CONTINUOUS = 1 << 3;
    }
}

#[derive(Serialize, Deserialize, Debug, Type, PartialEq, Eq, Clone, Copy)]
#[enumflags2::bitflags]
#[repr(u32)]
pub enum MutterXdpDeviceType {
    Keyboard = 1,
    Pointer = 1 << 1,
    Touchscreen = 1 << 2,
}

#[interface(
    name = "org.gnome.Mutter.RemoteDesktop.Session",
    spawn = false,
    introspection_docs = false
)]
impl Session {
    #[zbus(property)]
    async fn session_id(&self, #[zbus(header)] hdr: Option<Header<'_>>) -> fdo::Result<&str> {
        if let Some(hdr) = &hdr {
            self.check_peer(hdr)?;
        }
        Ok(&self.id_str)
    }

    async fn start(&mut self, #[zbus(header)] hdr: Header<'_>) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        debug!("RemoteDesktop.Start id={}", self.id);

        if self.active {
            return Err(fdo::Error::Failed(
                "Unable to start the session: Already started".to_owned(),
            ));
        }
        self.active = true;

        #[cfg(feature = "xdp-gnome-screencast")]
        if let Some((iface, _server)) = &self.screen_cast_session {
            iface.get().await.start().await;
            debug!("RemoteDesktop.Start started screencast");
        }

        Ok(())
    }

    #[zbus(name = "Stop")]
    pub async fn stop_dbus(
        &mut self,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(object_server)] server: &ObjectServer,
        #[zbus(signal_context)] ctxt: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        debug!("RemoteDesktop.Stop id={}", self.id);

        self.stop(server, &ctxt).await;

        Ok(())
    }

    /// "A session doesn't have to have been started before it may be closed. After it being
    /// closed, it can no longer be used."
    #[zbus(signal)]
    async fn closed(ctxt: &SignalEmitter<'_>) -> zbus::Result<()>;

    //// Keyboard handlers

    async fn notify_keyboard_keycode(
        &mut self,
        #[zbus(header)] hdr: Header<'_>,
        keycode: u32,
        state_is_pressed: bool,
    ) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        if !self.active {
            return Err(fdo::Error::Failed("Session not started".to_owned()));
        }
        let keycode = keycode
            .checked_add(8)
            .ok_or_else(|| fdo::Error::InvalidArgs("Invalid keycode".to_owned()))?;
        self.emulate_input(InputEvent::Keyboard {
            event: self.wrap_event(RdKeyboardKeyEvent {
                // Offset from evdev keycodes (where KEY_ESCAPE is 1) to X11 keycodes
                keycode: Keycode::new(keycode),
                state: if state_is_pressed {
                    KeyState::Pressed
                } else {
                    KeyState::Released
                },
            }),
        });
        Ok(())
    }

    async fn notify_keyboard_keysym(
        &mut self,
        #[zbus(header)] hdr: Header<'_>,
        keysym: u32,
        state_is_pressed: bool,
    ) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        if !self.active {
            return Err(fdo::Error::Failed("Session not started".to_owned()));
        }
        if let Err(err) = self
            .to_calloop
            .send(RemoteDesktopDBusToCalloop::EmulateKeysym {
                keysym,
                state: if state_is_pressed {
                    KeyState::Pressed
                } else {
                    KeyState::Released
                },
                session_id: self.id,
                time: InputTime::now(),
            })
        {
            warn!("error sending EmulateKeysym to calloop: {err:?}");
        }
        Ok(())
    }

    //// Pointer handlers

    async fn notify_pointer_button(
        &mut self,
        #[zbus(header)] hdr: Header<'_>,
        button: i32,
        state: bool,
    ) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        if !self.active {
            return Err(fdo::Error::Failed("Session not started".to_owned()));
        }
        self.emulate_input(InputEvent::PointerButton {
            event: self.wrap_event(RdPointerButtonEvent { button, state }),
        });
        Ok(())
    }

    async fn notify_pointer_axis(
        &mut self,
        #[zbus(header)] hdr: Header<'_>,
        mut dx: f64,
        mut dy: f64,
        flags: MutterXdpPointerAxisFlags,
    ) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        if !self.active {
            return Err(fdo::Error::Failed("Session not started".to_owned()));
        }
        if !dx.is_finite() || !dy.is_finite() {
            return Err(fdo::Error::InvalidArgs("Invalid axis delta".to_owned()));
        }
        let finish = flags.contains(MutterXdpPointerAxisFlags::FINISH);

        let source = if flags.contains(MutterXdpPointerAxisFlags::SOURCE_WHEEL) {
            AxisSource::Wheel
        } else if flags.contains(MutterXdpPointerAxisFlags::SOURCE_FINGER) {
            AxisSource::Finger
        } else if flags.contains(MutterXdpPointerAxisFlags::SOURCE_CONTINUOUS) {
            AxisSource::Continuous
        } else {
            AxisSource::Wheel
        };

        if finish && source == AxisSource::Finger {
            // Niri detects axis stop based on this
            dx = 0.0;
            dy = 0.0;
        }

        let mut discrete = None;
        if source != AxisSource::Finger && (dx != 0.0 || dy != 0.0) {
            // Smooth deltas are pixel movement of a standardized mouse; synthesize
            // discrete wheel steps with a base step of 10.0 pixels (120 per click).
            self.scroll_accum.0 += dx;
            self.scroll_accum.1 += dy;
            let sx = (self.scroll_accum.0 / 10.0).trunc();
            let sy = (self.scroll_accum.1 / 10.0).trunc();
            self.scroll_accum.0 -= sx * 10.0;
            self.scroll_accum.1 -= sy * 10.0;
            if sx != 0.0 || sy != 0.0 {
                discrete = Some((sx as i32 * 120, sy as i32 * 120));
            }
        }
        if finish {
            self.scroll_accum = (0.0, 0.0);
        }

        self.emulate_input(InputEvent::PointerAxis {
            event: self.wrap_event(RdPointerAxisEvent {
                source,
                discrete,
                delta: Some((dx, dy)),
            }),
        });

        Ok(())
    }

    async fn notify_pointer_axis_discrete(
        &mut self,
        #[zbus(header)] hdr: Header<'_>,
        axis: u32,
        steps: i32,
    ) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        if !self.active {
            return Err(fdo::Error::Failed("Session not started".to_owned()));
        }
        debug!(axis, steps);
        let steps = steps.saturating_mul(120);
        self.emulate_input(InputEvent::PointerAxis {
            event: self.wrap_event(RdPointerAxisEvent {
                source: AxisSource::Wheel,
                delta: None,
                discrete: Some(match axis {
                    0 => (0, steps),
                    _ => (steps, 0),
                }),
            }),
        });

        Ok(())
    }

    async fn notify_pointer_motion_relative(
        &mut self,
        #[zbus(header)] hdr: Header<'_>,
        dx: f64,
        dy: f64,
    ) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        if !self.active {
            return Err(fdo::Error::Failed("Session not started".to_owned()));
        }
        if !dx.is_finite() || !dy.is_finite() {
            return Err(fdo::Error::InvalidArgs("Invalid motion delta".to_owned()));
        }
        self.emulate_input(InputEvent::PointerMotion {
            event: self.wrap_event(RdPointerMotionEvent { dx, dy }),
        });
        Ok(())
    }

    async fn notify_pointer_motion_absolute(
        &mut self,
        #[zbus(header)] hdr: Header<'_>,
        stream: &str,
        x: f64,
        y: f64,
    ) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        if !self.active {
            return Err(fdo::Error::Failed("Session not started".to_owned()));
        }
        let pos = self.convert_stream_coordinate_space(stream, x, y).await?;

        self.emulate_input(InputEvent::PointerMotionAbsolute {
            event: self.wrap_event(RdPointerMotionAbsoluteEvent(RdAbsolutePosition { pos })),
        });
        Ok(())
    }

    //// Touch handlers

    async fn notify_touch_down(
        &mut self,
        #[zbus(header)] hdr: Header<'_>,
        stream: &str,
        slot: u32,
        x: f64,
        y: f64,
    ) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        if !self.active {
            return Err(fdo::Error::Failed("Session not started".to_owned()));
        }
        let pos = self.convert_stream_coordinate_space(stream, x, y).await?;

        self.emulate_input(InputEvent::TouchDown {
            event: self.wrap_event(RdTouchEvent {
                slot,
                extra: RdAbsolutePosition { pos },
            }),
        });
        self.emulate_input(InputEvent::TouchFrame {
            event: self.wrap_event(RdTouchEvent { slot: 0, extra: () }),
        });
        Ok(())
    }

    async fn notify_touch_motion(
        &mut self,
        #[zbus(header)] hdr: Header<'_>,
        stream: &str,
        slot: u32,
        x: f64,
        y: f64,
    ) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        if !self.active {
            return Err(fdo::Error::Failed("Session not started".to_owned()));
        }
        let pos = self.convert_stream_coordinate_space(stream, x, y).await?;

        self.emulate_input(InputEvent::TouchMotion {
            event: self.wrap_event(RdTouchEvent {
                slot,
                extra: RdAbsolutePosition { pos },
            }),
        });
        self.emulate_input(InputEvent::TouchFrame {
            event: self.wrap_event(RdTouchEvent { slot: 0, extra: () }),
        });
        Ok(())
    }

    async fn notify_touch_up(
        &mut self,
        #[zbus(header)] hdr: Header<'_>,
        slot: u32,
    ) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        if !self.active {
            return Err(fdo::Error::Failed("Session not started".to_owned()));
        }
        self.emulate_input(InputEvent::TouchUp {
            event: self.wrap_event(RdTouchEvent { slot, extra: () }),
        });
        self.emulate_input(InputEvent::TouchFrame {
            event: self.wrap_event(RdTouchEvent { slot: 0, extra: () }),
        });
        Ok(())
    }

    //// Clipboard

    /// Enables calling *Selection* and DisableClipboard
    async fn enable_clipboard(
        &mut self,
        #[zbus(header)] hdr: Header<'_>,
        _options: ClipboardOptions,
    ) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        Err(fdo::Error::NotSupported(
            "Clipboard is not implemented by Niri".to_owned(),
        ))
    }

    async fn disable_clipboard(&mut self, #[zbus(header)] hdr: Header<'_>) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        Err(fdo::Error::NotSupported(
            "Clipboard is not implemented by Niri".to_owned(),
        ))
    }

    async fn set_selection(
        &mut self,
        #[zbus(header)] hdr: Header<'_>,
        _options: ClipboardOptions,
    ) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        Err(fdo::Error::NotSupported(
            "Clipboard is not implemented by Niri".to_owned(),
        ))
    }

    /// Answer to the [`selection_transfer`] signal
    async fn selection_write(
        &mut self,
        #[zbus(header)] hdr: Header<'_>,
        _serial: u32,
    ) -> fdo::Result<zvariant::OwnedFd> {
        self.check_peer(&hdr)?;
        Err(fdo::Error::NotSupported(
            "Clipboard is not implemented by Niri".to_owned(),
        ))
    }

    /// Notifies that the transfer of clipboard data through the file descriptor returned in
    /// [`selection_write`] has either completed successfully, or failed
    async fn selection_write_done(
        &mut self,
        #[zbus(header)] hdr: Header<'_>,
        _serial: u32,
        _success: bool,
    ) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        Err(fdo::Error::NotSupported(
            "Clipboard is not implemented by Niri".to_owned(),
        ))
    }

    async fn selection_read(
        &mut self,
        #[zbus(header)] hdr: Header<'_>,
        _mime_type: &str,
    ) -> fdo::Result<zvariant::OwnedFd> {
        self.check_peer(&hdr)?;
        Err(fdo::Error::NotSupported(
            "Clipboard is not implemented by Niri".to_owned(),
        ))
    }

    #[zbus(signal)]
    async fn selection_owner_changed(
        ctxt: &SignalEmitter<'_>,
        options: SelectionOwnerChangedOptions,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn selection_transfer(
        ctxt: &SignalEmitter<'_>,
        mime_type: &str,
        serial: u32,
    ) -> zbus::Result<()>;

    //// Properties

    #[zbus(property)]
    async fn caps_lock_state(&self, #[zbus(header)] hdr: Option<Header<'_>>) -> fdo::Result<bool> {
        if let Some(hdr) = &hdr {
            self.check_peer(hdr)?;
        }
        Err(fdo::Error::Failed("CapsLockState is deprecated and not used by xdg-desktop-portal-gnome. Because of that it's not implemented by Niri.".to_owned()))
    }
    #[zbus(property)]
    async fn num_lock_state(&self, #[zbus(header)] hdr: Option<Header<'_>>) -> fdo::Result<bool> {
        if let Some(hdr) = &hdr {
            self.check_peer(hdr)?;
        }
        Err(fdo::Error::Failed("NumLockState is deprecated and not used by xdg-desktop-portal-gnome. Because of that it's not implemented by Niri.".to_owned()))
    }

    //// EIS

    #[zbus(name = "ConnectToEIS")]
    async fn connect_to_eis(
        &mut self,
        #[zbus(header)] hdr: Header<'_>,
        options: ConnectToEisOptions,
    ) -> fdo::Result<zvariant::OwnedFd> {
        self.check_peer(&hdr)?;
        if self.using_eis {
            // Mutter supports calling meta_eis_add_client_get_fd multiple times and also
            // checks for EIS existence in the Start handler.

            // xdp spec: "This method may only be called once per session, where the EIS
            // implementation disconnects the session should be closed."
            return Err(fdo::Error::Failed(
                "Unable to ConnectToEIS: Already gave EIS socket".to_owned(),
            ));
        }
        self.using_eis = true;

        let (a, b) = UnixStream::pair().map_err(zbus::Error::from)?;
        let ctx = reis::eis::Context::new(a).map_err(zbus::Error::from)?;

        debug!("RemoteDesktop.ConnectToEIS");

        if let Err(err) = self
            .to_calloop
            .send(RemoteDesktopDBusToCalloop::NewEisContext {
                session_id: self.id,
                ctx,
                exposed_device_types: options.device_types.unwrap_or_else(BitFlags::all),
            })
        {
            warn!("error sending NewEisContext to calloop: {err:?}");
        }

        Ok(OwnedFd::from(b).into())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        debug!("RemoteDesktop.Session id={} is being dropped", self.id);
        let _ = self
            .to_calloop
            .send(RemoteDesktopDBusToCalloop::RemoveSession {
                session_id: self.id,
            });
        if self.using_eis {
            let _ = self
                .to_calloop
                .send(RemoteDesktopDBusToCalloop::RemoveEisHandler {
                    session_id: self.id,
                });
        }

        if self.using_touch {
            let _ = self
                .to_calloop
                .send(RemoteDesktopDBusToCalloop::DecTouchSession);
        }
    }
}
