//! One worker per configured display. Neither filesystem operations nor
//! Little CMS transforms execute on the compositor thread during a reload.
use std::cell::RefCell;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{ensure, Result};
use niri_config::output::IccIntent;
use niri_config::OutputName;
use smithay::output::Output;
use smithay::reexports::calloop::{channel, LoopHandle};

use super::{expand_home, output_lut};
use crate::niri::State;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Request {
    pub path: String,
    pub hdr: bool,
    pub wide: bool,
    pub intent: IccIntent,
}

impl Request {
    pub fn load(&self, path: &Path) -> Result<Vec<u8>> {
        let expanded = expand_home(path)?;
        let file = expanded.as_deref().unwrap_or(path);
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && metadata.len() <= 64 * 1024 * 1024,
            "invalid display profile size or file type"
        );
        output_lut(&std::fs::read(file)?, self.wide, self.hdr, self.intent)
    }
}

type Update = Option<(String, Vec<u8>)>;

#[derive(Debug)]
pub(super) struct Monitor {
    pending: Rc<RefCell<Option<Update>>>,
    // Disconnecting wakes the worker on mode changes or unplug.
    _stop: mpsc::Sender<()>,
}

impl Monitor {
    pub fn take(&self) -> Option<Update> {
        self.pending.borrow_mut().take()
    }

    pub fn start(
        handle: &LoopHandle<'static, State>,
        output: Output,
        request: Request,
        name: OutputName,
        edid: Option<String>,
    ) -> Result<Self> {
        let pending = Rc::new(RefCell::new(None));
        let weak = Rc::downgrade(&pending);
        let (send, recv) = channel::channel();
        handle
            .insert_source(recv, move |event, _, state| {
                // Ignore stale results from a previous profile or HDR mode.
                if let (Some(slot), channel::Event::Msg(update)) = (weak.upgrade(), event) {
                    slot.replace(Some(update));
                    if state.niri.output_state.contains_key(&output) {
                        state.niri.queue_redraw(&output);
                    }
                }
            })
            .map_err(|e| anyhow::anyhow!("ICC event source: {}", e.error))?;
        let (stop, exit) = mpsc::channel();
        std::thread::Builder::new()
            .name("ICC profile".into())
            .spawn(move || {
                let mut resolver = Resolver::default();

                loop {
                    let file = resolver.resolve(&request, &name, edid.as_deref());
                    let initial = resolver.last.is_none();
                    if let Some(update) = resolver.poll(&request, file.as_deref()) {
                        if initial && matches!(update, Ok(None)) {
                            warn!("no ICC profile {:?} for {}", request.path, name.connector);
                        }
                        // Keep the previous transform during a partial write. A
                        // completed write changes the stamp and triggers a retry.
                        match update {
                            Ok(value) => {
                                if send.send(value).is_err() {
                                    break;
                                }
                            }
                            Err(err) => warn!("cannot apply ICC profile {file:?}: {err:#}"),
                        }
                    }
                    if !matches!(
                        exit.recv_timeout(Duration::from_secs(1)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        break;
                    }
                }
            })?;
        Ok(Self {
            pending,
            _stop: stop,
        })
    }
}

// Follow symlinks and detect atomic replacements as well as in-place edits.
type Stamp = (PathBuf, u64, u64, i64, i64);
fn stamp(path: &Path) -> Option<Stamp> {
    let m = path.metadata().ok()?;
    Some((path.to_owned(), m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
}

#[derive(Default)]
struct Resolver {
    last: Option<Option<Stamp>>,
    assigned: Option<Assignment>,
    checked: Option<Instant>,
}

impl Resolver {
    fn poll(&mut self, request: &Request, file: Option<&Path>) -> Option<Result<Update>> {
        let current = file.and_then(stamp);
        if self.last.as_ref() == Some(&current) {
            return None;
        }
        self.last = Some(current);
        Some(match self.last.as_ref()?.as_ref() {
            Some((path, ..)) => request
                .load(path)
                .map(|lut| Some((path.display().to_string(), lut))),
            None => Ok(None),
        })
    }

    fn resolve(
        &mut self,
        request: &Request,
        name: &OutputName,
        edid: Option<&str>,
    ) -> Option<PathBuf> {
        if request.path != "auto" {
            let path = Path::new(&request.path);
            return Some(
                expand_home(path)
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| path.to_owned()),
            );
        }
        if request.hdr {
            return None;
        }
        let directory = super::profile_directory();
        let key = name.format_make_model_serial_or_connector();
        if let Some(path) = directory
            .as_ref()
            .and_then(|dir| super::match_profile(dir, &key, &name.connector, None))
        {
            return Some(path);
        }
        let edid = edid?;
        if self
            .checked
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(15))
        {
            self.checked = Some(Instant::now());
            self.assigned = colord_profile(edid.strip_prefix("edid-")?);
        }
        match &self.assigned {
            #[cfg(feature = "dbus")]
            Some(Assignment::Inhibited) => None,
            #[cfg(feature = "dbus")]
            Some(Assignment::File(path)) if path.is_file() => Some(path.clone()),
            _ => super::find_stem(&directory?, edid),
        }
    }
}

enum Assignment {
    #[cfg(feature = "dbus")]
    File(PathBuf),
    #[cfg(feature = "dbus")]
    Inhibited,
}

#[cfg(feature = "dbus")]
fn colord_profile(digest: &str) -> Option<Assignment> {
    use zbus::blocking::connection::Builder;
    use zbus::blocking::Proxy;
    use zbus::zvariant::OwnedObjectPath;
    const SERVICE: &str = "org.freedesktop.ColorManager";
    let bus = Builder::system()
        .ok()?
        .method_timeout(Duration::from_secs(2))
        .build()
        .ok()?;
    let manager = Proxy::new(&bus, SERVICE, "/org/freedesktop/ColorManager", SERVICE).ok()?;
    let device: OwnedObjectPath = manager
        .call("FindDeviceByProperty", &("OutputEdidMd5", digest))
        .ok()?;
    let device = Proxy::new(&bus, SERVICE, device, "org.freedesktop.ColorManager.Device").ok()?;
    if !device.get_property::<bool>("Enabled").ok()?
        || device
            .get_property::<Vec<String>>("ProfilingInhibitors")
            .is_ok_and(|names| !names.is_empty())
    {
        // Do not immediately re-enable calibration through the EDID fallback.
        return Some(Assignment::Inhibited);
    }
    // Profiles can include disabled assignments. Ask for the active default.
    let assigned: OwnedObjectPath = device.call("GetProfileForQualifiers", &(vec!["*"],)).ok()?;
    let profile = Proxy::new(
        &bus,
        SERVICE,
        assigned,
        "org.freedesktop.ColorManager.Profile",
    )
    .ok()?;
    let path = PathBuf::from(profile.get_property::<String>("Filename").ok()?);
    path.is_absolute().then_some(Assignment::File(path))
}

#[cfg(not(feature = "dbus"))]
fn colord_profile(_: &str) -> Option<Assignment> {
    None
}

#[test]
fn live_replacement() {
    let dir = xshell::Shell::new().unwrap().create_temp_dir().unwrap();
    let file = dir.path().join("panel.icc");
    let request = Request {
        path: file.display().to_string(),
        hdr: false,
        wide: true,
        intent: IccIntent::Perceptual,
    };
    let mut resolver = Resolver::default();
    let mut poll = || resolver.poll(&request, Some(&file));
    assert!(matches!(poll(), Some(Ok(None))));
    let data = lcms2::Profile::new_srgb().icc().unwrap();
    std::fs::write(&file, &data).unwrap();
    assert!(matches!(poll(), Some(Ok(Some(_)))));
    assert!(poll().is_none());
    std::fs::write(&file, b"partial").unwrap();
    assert!(matches!(poll(), Some(Err(_))));
    let tmp = dir.path().join("new");
    std::fs::write(&tmp, data).unwrap();
    std::fs::rename(tmp, &file).unwrap();
    assert!(matches!(poll(), Some(Ok(Some(_)))));
    std::fs::remove_file(&file).unwrap();
    assert!(matches!(poll(), Some(Ok(None))));
}
