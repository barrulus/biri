use anyhow::Context as _;
use futures_util::StreamExt as _;
use zbus::blocking::Connection;
use zbus::fdo::{self, RequestNameFlags, RequestNameReply};
use zbus::names::{UniqueName, WellKnownName};
use zbus::object_server::Interface;
use zbus::zvariant::NoneValue as _;

use crate::niri::State;

pub mod freedesktop_a11y;
pub mod freedesktop_locale1;
pub mod freedesktop_login1;
pub mod freedesktop_screensaver;
pub mod gnome_shell;
pub mod gnome_shell_introspect;
pub mod gnome_shell_screenshot;
pub mod mutter_display_config;
pub mod mutter_service_channel;

#[cfg(feature = "xdp-gnome-screencast")]
pub mod mutter_screen_cast;
#[cfg(feature = "xdp-gnome-screencast")]
use mutter_screen_cast::ScreenCast;

#[cfg(feature = "xdp-gnome-remote-desktop")]
pub mod mutter_input_capture;
#[cfg(feature = "xdp-gnome-remote-desktop")]
pub mod mutter_remote_desktop;
#[cfg(feature = "xdp-gnome-remote-desktop")]
use mutter_input_capture::InputCapture;
#[cfg(feature = "xdp-gnome-remote-desktop")]
use mutter_remote_desktop::RemoteDesktop;

use self::freedesktop_screensaver::ScreenSaver;
use self::gnome_shell_introspect::Introspect;
use self::mutter_display_config::DisplayConfig;
use self::mutter_service_channel::ServiceChannel;

/// Whether a D-Bus method caller is the owner of a session object.
#[cfg(any(feature = "xdp-gnome-screencast", feature = "xdp-gnome-remote-desktop"))]
pub(crate) fn peer_matches(expected: Option<&str>, actual: Option<&str>) -> bool {
    matches!((expected, actual), (Some(expected), Some(actual)) if expected == actual)
}

/// Rejects D-Bus method calls from any peer other than the session owner.
#[cfg(any(feature = "xdp-gnome-screencast", feature = "xdp-gnome-remote-desktop"))]
pub(crate) fn check_peer(
    expected_peer: Option<&str>,
    hdr: &zbus::message::Header<'_>,
) -> fdo::Result<()> {
    let sender = hdr.sender();
    let actual = sender.as_ref().map(|sender| sender.as_str());
    if actual.is_none() {
        return Err(fdo::Error::Failed("no sender".to_owned()));
    }
    if !peer_matches(expected_peer, actual) {
        return Err(fdo::Error::AccessDenied("Permission denied".to_owned()));
    }
    Ok(())
}

trait Start: Interface {
    fn start(self, monitor: bool) -> anyhow::Result<zbus::blocking::Connection>;
}

#[derive(Default)]
pub struct DBusServers {
    pub conn_service_channel: Option<Connection>,
    pub conn_display_config: Option<Connection>,
    pub conn_screen_saver: Option<Connection>,
    pub conn_screen_shot: Option<Connection>,
    pub conn_gnome_shell: Option<Connection>,
    pub conn_introspect: Option<Connection>,
    #[cfg(feature = "xdp-gnome-screencast")]
    pub conn_screen_cast: Option<Connection>,
    pub conn_login1: Option<Connection>,
    pub conn_locale1: Option<Connection>,
    pub conn_a11y_manager: Option<Connection>,
    #[cfg(feature = "xdp-gnome-remote-desktop")]
    pub conn_remote_desktop: Option<Connection>,
    #[cfg(feature = "xdp-gnome-remote-desktop")]
    pub conn_input_capture: Option<Connection>,
}

impl DBusServers {
    pub fn start(state: &mut State, is_session_instance: bool) {
        let _span = tracy_client::span!("DBusServers::start");

        let backend = &state.backend;
        let niri = &mut state.niri;
        let config = niri.config.borrow();

        let mut dbus = Self::default();

        if is_session_instance {
            let (to_niri, from_service_channel) = calloop::channel::channel();
            let service_channel = ServiceChannel::new(to_niri);
            niri.event_loop
                .insert_source(from_service_channel, move |event, _, state| match event {
                    calloop::channel::Event::Msg(new_client) => {
                        state.niri.insert_client(new_client);
                    }
                    calloop::channel::Event::Closed => (),
                })
                .unwrap();
            dbus.conn_service_channel = try_start(service_channel, false);
        }

        if is_session_instance || config.debug.dbus_interfaces_in_non_session_instances {
            let (to_niri, from_display_config) = calloop::channel::channel();
            let display_config = DisplayConfig::new(to_niri, backend.ipc_outputs());
            niri.event_loop
                .insert_source(from_display_config, move |event, _, state| match event {
                    calloop::channel::Event::Msg(new_conf) => {
                        for (name, conf) in new_conf {
                            state.modify_output_config(&name, move |output| {
                                if let Some(new_output) = conf {
                                    *output = new_output;
                                } else {
                                    output.off = true;
                                }
                            });
                        }
                        state.reload_output_config();
                    }
                    calloop::channel::Event::Closed => (),
                })
                .unwrap();
            dbus.conn_display_config = try_start(display_config, is_session_instance);

            let screen_saver = ScreenSaver::new(niri.is_fdo_idle_inhibited.clone());
            dbus.conn_screen_saver = try_start(screen_saver, is_session_instance);

            let (to_niri, from_screenshot) = calloop::channel::channel();
            let (to_screenshot, from_niri) = async_channel::unbounded();
            niri.event_loop
                .insert_source(from_screenshot, move |event, _, state| match event {
                    calloop::channel::Event::Msg(msg) => {
                        state.on_screen_shot_msg(&to_screenshot, msg)
                    }
                    calloop::channel::Event::Closed => (),
                })
                .unwrap();
            let screenshot = gnome_shell_screenshot::Screenshot::new(to_niri, from_niri);
            dbus.conn_screen_shot = try_start(screenshot, is_session_instance);

            let (to_niri, from_gnome_shell) = calloop::channel::channel();
            niri.event_loop
                .insert_source(from_gnome_shell, move |event, _, state| match event {
                    calloop::channel::Event::Msg(msg) => state.on_gnome_shell_msg(msg),
                    calloop::channel::Event::Closed => (),
                })
                .unwrap();
            let shell = gnome_shell::Shell::new(to_niri);
            if let Some(x) = try_start(shell.clone(), is_session_instance) {
                dbus.conn_gnome_shell = Some(x);
                niri.gnome_shell = Some(shell);
            }

            let (to_niri, from_introspect) = calloop::channel::channel();
            let (to_introspect, from_niri) = async_channel::unbounded();
            niri.event_loop
                .insert_source(from_introspect, move |event, _, state| match event {
                    calloop::channel::Event::Msg(msg) => {
                        state.on_introspect_msg(&to_introspect, msg)
                    }
                    calloop::channel::Event::Closed => (),
                })
                .unwrap();
            let introspect = Introspect::new(to_niri, from_niri);
            dbus.conn_introspect = try_start(introspect, is_session_instance);

            #[cfg(all(feature = "xdp-gnome-screencast", feature = "xdp-gnome-remote-desktop"))]
            let remote_desktop_shared =
                mutter_remote_desktop::shared::RemoteDesktopShared::new_arc_mutex();

            #[cfg(feature = "xdp-gnome-remote-desktop")]
            {
                let (to_niri, from_remote_desktop) = calloop::channel::channel();
                niri.event_loop
                    .insert_source(from_remote_desktop, {
                        move |event, _, state| match event {
                            calloop::channel::Event::Msg(msg) => {
                                state.on_remote_desktop_msg_from_dbus(msg)
                            }
                            calloop::channel::Event::Closed => (),
                        }
                    })
                    .unwrap();
                let remote_desktop = RemoteDesktop {
                    to_calloop: to_niri,
                    #[cfg(feature = "xdp-gnome-screencast")]
                    shared: remote_desktop_shared.clone(),
                };
                dbus.conn_remote_desktop = try_start(remote_desktop, is_session_instance);
            }

            #[cfg(feature = "xdp-gnome-remote-desktop")]
            {
                let (to_niri, from_input_capture) = calloop::channel::channel();
                niri.event_loop
                    .insert_source(from_input_capture, {
                        move |event, _, state| match event {
                            calloop::channel::Event::Msg(msg) => {
                                state.on_input_capture_msg_from_dbus(msg)
                            }
                            calloop::channel::Event::Closed => (),
                        }
                    })
                    .unwrap();
                let input_capture = InputCapture::new(to_niri);
                dbus.conn_input_capture = try_start(input_capture, is_session_instance);
            }

            #[cfg(feature = "xdp-gnome-screencast")]
            {
                let (to_niri, from_screen_cast) = calloop::channel::channel();
                niri.event_loop
                    .insert_source(from_screen_cast, {
                        move |event, _, state| match event {
                            calloop::channel::Event::Msg(msg) => state.on_screen_cast_msg(msg),
                            calloop::channel::Event::Closed => (),
                        }
                    })
                    .unwrap();

                let screen_cast = ScreenCast::new(
                    backend.ipc_outputs(),
                    to_niri,
                    #[cfg(feature = "xdp-gnome-remote-desktop")]
                    remote_desktop_shared,
                    #[cfg(feature = "xdp-gnome-remote-desktop")]
                    dbus.conn_remote_desktop
                        .as_ref()
                        .map(|conn| conn.object_server().inner().clone()),
                );
                dbus.conn_screen_cast = try_start(screen_cast, is_session_instance);
            }

            let (to_niri, from_a11y) = calloop::channel::channel();
            let (to_a11y, from_niri) = async_channel::unbounded();
            niri.event_loop
                .insert_source(from_a11y, move |event, _, state| match event {
                    calloop::channel::Event::Msg(msg) => state.on_a11y_manager_msg(&to_a11y, msg),
                    calloop::channel::Event::Closed => (),
                })
                .unwrap();
            let a11y_manager = freedesktop_a11y::Manager::new(to_niri, from_niri);
            match a11y_manager.start(is_session_instance) {
                Ok(conn) => {
                    dbus.conn_a11y_manager = Some(conn);
                    niri.a11y_manager = Some(a11y_manager);
                }
                Err(err) => {
                    warn!("error starting a11y manager: {err:?}");
                }
            }
        }

        let (to_niri, from_login1) = calloop::channel::channel();
        niri.event_loop
            .insert_source(from_login1, move |event, _, state| match event {
                calloop::channel::Event::Msg(msg) => state.on_login1_msg(msg),
                calloop::channel::Event::Closed => (),
            })
            .unwrap();
        match freedesktop_login1::start(to_niri) {
            Ok(conn) => {
                dbus.conn_login1 = Some(conn);
            }
            Err(err) => {
                warn!("error starting login1 watcher: {err:?}");
            }
        }

        let (to_niri, from_locale1) = calloop::channel::channel();
        niri.event_loop
            .insert_source(from_locale1, move |event, _, state| match event {
                calloop::channel::Event::Msg(msg) => state.on_locale1_msg(msg),
                calloop::channel::Event::Closed => (),
            })
            .unwrap();
        match freedesktop_locale1::start(to_niri) {
            Ok(conn) => {
                dbus.conn_locale1 = Some(conn);
            }
            Err(err) => {
                warn!("error starting locale1 watcher: {err:?}");
            }
        }

        niri.dbus = Some(dbus);
    }
}

fn request_name(conn: &Connection, name: &'static str, monitor: bool) -> zbus::Result<()> {
    if monitor {
        if let Err(err) = start_name_monitor(conn, name) {
            warn!("error monitoring D-Bus name {name}: {err:?}");
        }
    }

    let flags = RequestNameFlags::AllowReplacement
        | RequestNameFlags::ReplaceExisting
        | RequestNameFlags::DoNotQueue;

    conn.request_name_with_flags(name, flags)?;
    Ok(())
}

fn start_name_monitor(conn: &Connection, name: &'static str) -> anyhow::Result<()> {
    let conn = conn.inner().clone();
    let monitor = async_io::block_on(async {
        let proxy = fdo::DBusProxy::new(&conn)
            .await
            .context("error creating a DBusProxy")?;
        let stream = proxy
            .receive_name_owner_changed_with_args(&[(0, name), (2, UniqueName::null_value())])
            .await
            .context("error creating a NameOwnerChanged stream")?;

        let monitor = async move {
            if let Err(err) = monitor_name(proxy, stream, name).await {
                warn!("error monitoring D-Bus name {name}: {err:?}");
            }
        };
        anyhow::Ok(monitor)
    })?;

    let task = conn.executor().spawn(monitor, "monitor D-Bus name");
    task.detach();

    Ok(())
}

async fn monitor_name(
    proxy: fdo::DBusProxy<'static>,
    mut stream: fdo::NameOwnerChangedStream,
    name: &'static str,
) -> anyhow::Result<()> {
    let name = WellKnownName::try_from(name).unwrap();
    let flags = RequestNameFlags::AllowReplacement | RequestNameFlags::DoNotQueue;

    while let Some(signal) = stream.next().await {
        let args = signal
            .args()
            .context("error retrieving NameOwnerChanged args")?;

        if args.new_owner().is_some() {
            error!("non-null new_owner should've been filtered out");
            continue;
        }

        match proxy.request_name(name.clone(), flags).await? {
            RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner => {
                debug!("reacquired D-Bus name {name}");
            }
            RequestNameReply::Exists => {
                trace!("another process acquired D-Bus name {name}");
            }
            RequestNameReply::InQueue => {
                error!("D-Bus name request should not have been queued");
            }
        }
    }

    Ok(())
}

/// Whether a `NameOwnerChanged` signal represents the disappearance of a D-Bus
/// connection's unique name (rather than a connection releasing a well-known name).
#[cfg(any(feature = "xdp-gnome-screencast", feature = "xdp-gnome-remote-desktop"))]
pub(crate) fn is_unique_name_disappearance(
    name: &str,
    old_owner: &str,
    new_owner_present: bool,
) -> bool {
    !new_owner_present && name == old_owner && old_owner.starts_with(':')
}

#[cfg(any(feature = "xdp-gnome-screencast", feature = "xdp-gnome-remote-desktop"))]
pub(crate) fn spawn_peer_disappearance_monitor<F>(
    conn: &zbus::Connection,
    mut on_disappeared: F,
) -> anyhow::Result<()>
where
    F: FnMut(String) + Send + 'static,
{
    let conn = conn.clone();
    let monitor_conn = conn.clone();
    let monitor = async move {
        let proxy = match fdo::DBusProxy::new(&monitor_conn).await {
            Ok(proxy) => proxy,
            Err(err) => {
                warn!("error creating DBusProxy to monitor peer disappearance: {err:?}");
                return;
            }
        };
        let mut stream = match proxy
            .receive_name_owner_changed_with_args(&[(2, UniqueName::null_value())])
            .await
        {
            Ok(stream) => stream,
            Err(err) => {
                warn!("error creating NameOwnerChanged stream: {err:?}");
                return;
            }
        };
        while let Some(signal) = stream.next().await {
            let Ok(args) = signal.args() else {
                continue;
            };
            let Some(old_owner) = &**args.old_owner() else {
                continue;
            };
            let new_owner_present = args.new_owner().is_some();
            let name = args.name().to_string();
            if is_unique_name_disappearance(&name, old_owner.as_str(), new_owner_present) {
                on_disappeared(old_owner.to_string());
            }
        }
    };
    let task = conn
        .executor()
        .spawn(monitor, "monitor D-Bus peer disappearance");
    task.detach();
    Ok(())
}

fn try_start<I: Start>(iface: I, monitor: bool) -> Option<Connection> {
    match iface.start(monitor) {
        Ok(conn) => Some(conn),
        Err(err) => {
            warn!("error starting {}: {err:?}", I::name());
            None
        }
    }
}
