//! `org.gnome.Mutter.InputCapture` implementation.
//!
//! This is the compositor-side API used by `xdg-desktop-portal-gnome` (and
//! through it by Deskflow) for the InputCapture portal.  It mirrors the
//! pointer-barrier / EIS design of Mutter's `MetaInputCaptureSession`.

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use zbus::message::Header;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{self, DeserializeDict, OwnedObjectPath, Type};
use zbus::{fdo, interface, ObjectServer};

use super::{request_name, spawn_peer_disappearance_monitor, Start};
use crate::input_capture::capabilities::SUPPORTED_CAPABILITIES;
use crate::utils::InputCaptureSessionId;

pub type GetZonesReply = (u32, Vec<(u32, u32, i32, i32)>);

/// Ways the session object can be driven from the compositor thread.
pub enum InputCaptureDBusToCalloop {
    CreateSession {
        id: InputCaptureSessionId,
        peer: Option<String>,
        capabilities: u32,
        signal_ctx: SignalEmitter<'static>,
        reply: async_channel::Sender<fdo::Result<()>>,
    },
    PeerDisappeared {
        peer: String,
    },
    RemoveSession {
        id: InputCaptureSessionId,
    },
    GetZones {
        id: InputCaptureSessionId,
        reply: async_channel::Sender<fdo::Result<GetZonesReply>>,
    },
    AddBarrier {
        id: InputCaptureSessionId,
        serial: u32,
        position: (i32, i32, i32, i32),
        reply: async_channel::Sender<fdo::Result<u32>>,
    },
    ClearBarriers {
        id: InputCaptureSessionId,
        reply: async_channel::Sender<fdo::Result<()>>,
    },
    Enable {
        id: InputCaptureSessionId,
        reply: async_channel::Sender<fdo::Result<()>>,
    },
    Disable {
        id: InputCaptureSessionId,
        reply: async_channel::Sender<fdo::Result<()>>,
    },
    ConnectToEIS {
        id: InputCaptureSessionId,
        ctx: reis::eis::Context,
        reply: async_channel::Sender<fdo::Result<()>>,
    },
    Release {
        id: InputCaptureSessionId,
        cursor_position: Option<(f64, f64)>,
        reply: async_channel::Sender<fdo::Result<()>>,
    },
    Close {
        id: InputCaptureSessionId,
        reply: async_channel::Sender<fdo::Result<()>>,
    },
}

// == MAIN INTERFACE ==

pub struct InputCapture {
    to_calloop: calloop::channel::Sender<InputCaptureDBusToCalloop>,
}

impl InputCapture {
    pub fn new(to_calloop: calloop::channel::Sender<InputCaptureDBusToCalloop>) -> Self {
        Self { to_calloop }
    }
}

impl Start for InputCapture {
    fn start(self, monitor: bool) -> anyhow::Result<zbus::blocking::Connection> {
        let conn = zbus::blocking::Connection::session()?;
        let to_calloop = self.to_calloop.clone();
        conn.object_server()
            .at("/org/gnome/Mutter/InputCapture", self)?;
        request_name(&conn, "org.gnome.Mutter.InputCapture", monitor)?;
        if let Err(err) = spawn_peer_disappearance_monitor(conn.inner(), move |peer| {
            if let Err(err) = to_calloop.send(InputCaptureDBusToCalloop::PeerDisappeared { peer }) {
                warn!("error sending PeerDisappeared to calloop: {err:?}");
            }
        }) {
            warn!("error monitoring input capture peers: {err:?}");
        }
        Ok(conn)
    }
}

#[interface(
    name = "org.gnome.Mutter.InputCapture",
    spawn = false,
    introspection_docs = false
)]
impl InputCapture {
    async fn create_session(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        #[zbus(object_server)] server: &ObjectServer,
        capabilities: u32,
    ) -> fdo::Result<OwnedObjectPath> {
        let session_id = InputCaptureSessionId::next();
        let path_str = format!(
            "/org/gnome/Mutter/InputCapture/Session/u{}",
            session_id.get()
        );
        let path = OwnedObjectPath::try_from(path_str.clone()).unwrap();
        let peer = hdr.sender().map(|sender| sender.to_string());

        let session = Session {
            id: session_id,
            peer: peer.clone(),
            to_calloop: self.to_calloop.clone(),
            closed: Arc::new(AtomicBool::new(false)),
        };

        match server.at(&path, session).await {
            Ok(true) => {}
            Ok(false) => return Err(fdo::Error::Failed("session path already exists".to_owned())),
            Err(err) => {
                return Err(fdo::Error::Failed(format!(
                    "error creating session object: {err:?}"
                )))
            }
        }

        let iface = server
            .interface::<_, Session>(&path)
            .await
            .map_err(|err| fdo::Error::Failed(format!("error looking up session: {err:?}")))?;
        let signal_ctx = iface.signal_emitter().to_owned();

        let (tx, rx) = async_channel::bounded(1);
        if let Err(err) = self
            .to_calloop
            .send(InputCaptureDBusToCalloop::CreateSession {
                id: session_id,
                peer,
                capabilities,
                signal_ctx,
                reply: tx,
            })
        {
            warn!("error sending CreateSession to calloop: {err:?}");
            return Err(fdo::Error::Failed("internal error".to_owned()));
        }

        match rx.recv().await {
            Ok(Ok(())) => Ok(path),
            Ok(Err(err)) => Err(err),
            Err(err) => {
                warn!("error receiving CreateSession reply: {err:?}");
                Err(fdo::Error::Failed("internal error".to_owned()))
            }
        }
    }

    /// Bitmask of supported input capabilities.
    ///
    /// Portal/XML layout: 1 KEYBOARD, 2 POINTER, 4 TOUCH. Touch is not
    /// implemented, so only keyboard and pointer are advertised.
    #[zbus(property)]
    async fn supported_capabilities(&self) -> u32 {
        SUPPORTED_CAPABILITIES
    }
}

// == SESSION ==

#[derive(Debug, Default, DeserializeDict, Type)]
#[zvariant(signature = "dict")]
struct ReleaseOptions {
    #[zvariant(rename = "cursor_position")]
    cursor_position: Option<(f64, f64)>,
}

pub struct Session {
    id: InputCaptureSessionId,
    peer: Option<String>,
    to_calloop: calloop::channel::Sender<InputCaptureDBusToCalloop>,
    closed: Arc<AtomicBool>,
}

impl Session {
    fn check_peer(&self, hdr: &Header<'_>) -> fdo::Result<()> {
        super::check_peer(self.peer.as_deref(), hdr)?;
        if self.closed.load(Ordering::SeqCst) {
            return Err(fdo::Error::Failed("Session is closed".to_owned()));
        }
        Ok(())
    }

    async fn call<F, T>(&self, make: F) -> fdo::Result<T>
    where
        F: FnOnce(async_channel::Sender<fdo::Result<T>>) -> InputCaptureDBusToCalloop,
    {
        let (tx, rx) = async_channel::bounded(1);
        if let Err(err) = self.to_calloop.send(make(tx)) {
            warn!("error sending input capture message to calloop: {err:?}");
            return Err(fdo::Error::Failed("internal error".to_owned()));
        }

        match rx.recv().await {
            Ok(res) => res,
            Err(err) => {
                warn!("error receiving input capture reply: {err:?}");
                Err(fdo::Error::Failed("internal error".to_owned()))
            }
        }
    }
}

#[interface(
    name = "org.gnome.Mutter.InputCapture.Session",
    spawn = false,
    introspection_docs = false
)]
impl Session {
    async fn get_zones(&self, #[zbus(header)] hdr: Header<'_>) -> fdo::Result<GetZonesReply> {
        self.check_peer(&hdr)?;
        let id = self.id;
        self.call(|reply| InputCaptureDBusToCalloop::GetZones { id, reply })
            .await
    }

    async fn add_barrier(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        serial: u32,
        position: (i32, i32, i32, i32),
    ) -> fdo::Result<u32> {
        self.check_peer(&hdr)?;
        let id = self.id;
        self.call(|reply| InputCaptureDBusToCalloop::AddBarrier {
            id,
            serial,
            position,
            reply,
        })
        .await
    }

    async fn clear_barriers(&self, #[zbus(header)] hdr: Header<'_>) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        let id = self.id;
        self.call(|reply| InputCaptureDBusToCalloop::ClearBarriers { id, reply })
            .await
    }

    async fn enable(&self, #[zbus(header)] hdr: Header<'_>) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        let id = self.id;
        self.call(|reply| InputCaptureDBusToCalloop::Enable { id, reply })
            .await
    }

    async fn disable(&self, #[zbus(header)] hdr: Header<'_>) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        let id = self.id;
        self.call(|reply| InputCaptureDBusToCalloop::Disable { id, reply })
            .await
    }

    #[zbus(name = "ConnectToEIS")]
    async fn connect_to_eis(
        &self,
        #[zbus(header)] hdr: Header<'_>,
    ) -> fdo::Result<zvariant::OwnedFd> {
        self.check_peer(&hdr)?;
        let (a, b) = UnixStream::pair().map_err(zbus::Error::from)?;
        let ctx = reis::eis::Context::new(a).map_err(zbus::Error::from)?;

        let id = self.id;
        let res = self
            .call(|reply| InputCaptureDBusToCalloop::ConnectToEIS { id, ctx, reply })
            .await;
        res?;

        Ok(OwnedFd::from(b).into())
    }

    async fn release(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        options: ReleaseOptions,
    ) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        let id = self.id;
        self.call(|reply| InputCaptureDBusToCalloop::Release {
            id,
            cursor_position: options.cursor_position,
            reply,
        })
        .await
    }

    async fn close(&self, #[zbus(header)] hdr: Header<'_>) -> fdo::Result<()> {
        self.check_peer(&hdr)?;
        let id = self.id;
        self.call(|reply| InputCaptureDBusToCalloop::Close { id, reply })
            .await?;
        self.closed.store(true, Ordering::SeqCst);
        Ok(())
    }

    #[zbus(signal)]
    pub async fn activated(
        ctxt: &SignalEmitter<'_>,
        barrier_id: u32,
        activation_id: u32,
        cursor_position: (f64, f64),
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn deactivated(ctxt: &SignalEmitter<'_>, activation_id: u32) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn zones_changed(ctxt: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn disabled(ctxt: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn closed(ctxt: &SignalEmitter<'_>) -> zbus::Result<()>;
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            if let Err(err) = self
                .to_calloop
                .send(InputCaptureDBusToCalloop::RemoveSession { id: self.id })
            {
                warn!("error sending RemoveSession to calloop: {err:?}");
            }
        }
    }
}
