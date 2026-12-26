use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use smithay::reexports::wayland_protocols::ext::session_lock::v1::client::ext_session_lock_v1::ExtSessionLockV1;
use smithay::reexports::wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer;
use smithay::utils::{Rectangle, Size};
use wayland_client::protocol::wl_surface::WlSurface;

use super::client::{ClientId, SyncData};
use super::*;
use crate::niri::{PanelHit, RedrawState};
use crate::render_helpers::panel_quad::ProjectedQuad;

#[test]
fn virtual_output_custom_mode_does_not_accumulate_modes() {
    let mut f = Fixture::new();

    let name = {
        let state = f.niri_state();
        state
            .backend
            .create_virtual_output(&mut state.niri, 1920, 1080, 60, Some("sunshine".to_owned()))
            .unwrap()
    };

    let output = f
        .niri()
        .global_space
        .outputs()
        .find(|o| o.name() == name)
        .unwrap()
        .clone();

    // Sanity: single initial mode.
    {
        let modes = output.modes();
        assert_eq!(modes.len(), 1);
        assert_eq!(modes[0].size.w, 1920);
        assert_eq!(modes[0].size.h, 1080);
    }

    // 1080p -> 3200x1800
    {
        let state = f.niri_state();
        state.apply_transient_output_config(
            &name,
            niri_ipc::OutputAction::CustomMode {
                mode: niri_ipc::ConfiguredMode {
                    width: 3200,
                    height: 1800,
                    refresh: Some(60.0),
                },
            },
        );
    }

    {
        let modes = output.modes();
        assert_eq!(modes.len(), 1);
        assert_eq!(modes[0].size.w, 3200);
        assert_eq!(modes[0].size.h, 1800);
    }

    // 3200x1800 -> 1080p
    {
        let state = f.niri_state();
        state.apply_transient_output_config(
            &name,
            niri_ipc::OutputAction::CustomMode {
                mode: niri_ipc::ConfiguredMode {
                    width: 1920,
                    height: 1080,
                    refresh: Some(60.0),
                },
            },
        );
    }

    {
        let modes = output.modes();
        assert_eq!(modes.len(), 1);
        assert_eq!(modes[0].size.w, 1920);
        assert_eq!(modes[0].size.h, 1080);
    }
}

#[test]
fn removing_off_virtual_output_does_not_panic() {
    let mut f = Fixture::new();

    let name = {
        let state = f.niri_state();
        state
            .backend
            .create_virtual_output(&mut state.niri, 1920, 1080, 60, Some("virt".to_owned()))
            .unwrap()
    };

    {
        let state = f.niri_state();
        state.modify_output_config(&name, |config| {
            config.off = true;
        });
    }

    {
        let state = f.niri_state();
        state
            .backend
            .remove_virtual_output(&mut state.niri, &name)
            .unwrap();
    }
}

#[test]
fn config_remove_virtual_output_fails_while_configured() {
    let mut f = Fixture::new();
    let name = "virt";

    {
        let state = f.niri_state();
        state.modify_output_config(name, |config| {
            config.create_virtual = true;
        });
    }

    let result = {
        let state = f.niri_state();
        state.backend.remove_virtual_output(&mut state.niri, name)
    };

    assert!(result.is_err());
    assert!(result.unwrap_err().contains("is configured"));
}

#[test]
fn unnamed_virtual_outputs_do_not_advance_counter_for_named_outputs() {
    let mut f = Fixture::new();

    {
        let state = f.niri_state();
        state.modify_output_config("virt", |_| {});
    }

    let headless_1 = {
        let state = f.niri_state();
        state
            .backend
            .create_virtual_output(&mut state.niri, 1920, 1080, 60, None)
            .unwrap()
    };

    assert_eq!(headless_1, "HEADLESS-1");

    let headless_2 = {
        let state = f.niri_state();
        state
            .backend
            .create_virtual_output(&mut state.niri, 1920, 1080, 60, None)
            .unwrap()
    };

    assert_eq!(headless_2, "HEADLESS-2");
}

#[test]
fn touch_input_targets_virtual_output_when_focused() {
    let mut f = Fixture::new();
    f.add_output(1, (1920, 1080));

    let name = {
        let state = f.niri_state();
        state
            .backend
            .create_virtual_output(&mut state.niri, 1920, 1080, 60, Some("virt".to_owned()))
            .unwrap()
    };

    let virt = f
        .niri()
        .global_space
        .outputs()
        .find(|o| o.name() == name)
        .unwrap()
        .clone();

    f.niri().layout.focus_output(&virt);

    // With no explicit `input.touch.map-to-output` configured,
    // touch should follow the active output (which may be virtual).
    let touch_output = f.niri().output_for_touch().unwrap().clone();
    assert_eq!(touch_output, virt);
}

#[test]
fn virtual_output_coalesces_damage_and_rearms_on_mode_change() {
    let mut f = Fixture::new();
    let state = f.niri_state();
    let name = state
        .backend
        .create_virtual_output(&mut state.niri, 2560, 1440, 144, None)
        .unwrap();
    let output = f.niri_output(1);
    assert_eq!(output.current_mode().unwrap().refresh, 144_000);
    let state = f.niri_state();
    for _ in 0..10 {
        state.niri.queue_redraw(&output);
        state.niri.redraw_queued_outputs(&mut state.backend);
    }
    assert_eq!(state.niri.output_state[&output].virtual_sequence, 1);
    // The remaining redraws are held until the software vblank.
    assert!(matches!(
        state.niri.output_state[&output].redraw_state,
        RedrawState::WaitingForEstimatedVBlankAndQueued(_)
    ));
    state.apply_transient_output_config(
        &name,
        niri_ipc::OutputAction::CustomMode {
            mode: niri_ipc::ConfiguredMode {
                width: 2560,
                height: 1440,
                refresh: Some(119.88),
            },
        },
    );
    state.niri.redraw_queued_outputs(&mut state.backend);
    let clock = &state.niri.output_state[&output];
    assert_eq!(clock.virtual_sequence, 2);
    assert_eq!(output.current_mode().unwrap().refresh, 119_880);
    assert_eq!(
        clock.frame_clock.refresh_interval(),
        Some(Duration::from_nanos(8_341_675))
    );
}

fn dispatch_for(f: &mut Fixture, duration: Duration) {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        dispatch_once(f);
    }
}

fn dispatch_once(f: &mut Fixture) {
    // The fixture nests the server loop by fd, so its timers need explicit dispatching when no
    // clients are sending requests.
    f.state.server.dispatch();
    f.event_loop
        .dispatch(Duration::from_millis(2), &mut f.state)
        .unwrap();
}

/// Maps a window on a new 144 Hz virtual output.
fn setup_client_window(f: &mut Fixture) -> (ClientId, WlSurface) {
    let state = f.niri_state();
    state
        .backend
        .create_virtual_output(&mut state.niri, 2560, 1440, 144, None)
        .unwrap();
    let id = f.add_client();
    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.double_roundtrip(id);
    let window = f.client(id).window(&surface);
    window.set_size(400, 400);
    window.ack_last();
    (id, surface)
}

/// Commits a frame, requesting a frame callback and presentation feedback.
fn commit_frame(f: &mut Fixture, id: ClientId, surface: &WlSurface) -> Arc<SyncData> {
    let client = f.client(id);
    let callback = Arc::new(SyncData::default());
    surface.frame(&client.qh, callback.clone());
    let presentation = client.state.presentation.as_ref().unwrap();
    presentation.feedback(surface, &client.qh, ());
    let window = client.window(surface);
    window.attach_color_buffer([u32::MAX, 0, 0, u32::MAX]);
    window.commit();
    client.connection.flush().unwrap();
    callback
}

/// Commits a frame and waits for its frame callback and presentation feedback.
#[track_caller]
fn present_frame(f: &mut Fixture, id: ClientId, surface: &WlSurface) {
    let count = f.client(id).state.presented.len() + 1;
    let callback = commit_frame(f, id, surface);
    let deadline = Instant::now() + Duration::from_secs(2);
    while f.client(id).state.presented.len() < count || !callback.done.load(Ordering::Relaxed) {
        assert!(
            Instant::now() < deadline,
            "missing feedback or callback for frame {count}"
        );
        dispatch_once(f);
    }
}

/// Commits a frame and checks that it isn't reported as presented.
#[track_caller]
fn assert_not_presented(f: &mut Fixture, id: ClientId, surface: &WlSurface) {
    let count = f.client(id).state.presented.len();
    commit_frame(f, id, surface);
    dispatch_for(f, Duration::from_millis(100));
    assert_eq!(f.client(id).state.presented.len(), count);
}

/// Waits for feedback of an already committed frame.
#[track_caller]
fn wait_presented(f: &mut Fixture, id: ClientId, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while f.client(id).state.presented.len() < count {
        assert!(Instant::now() < deadline, "missing presentation feedback");
        dispatch_once(f);
    }
}

#[test]
fn virtual_output_presents_client_frames() {
    let mut f = Fixture::new();
    let (id, surface) = setup_client_window(&mut f);
    for _ in 0..3 {
        present_frame(&mut f, id, &surface);
    }

    let frames = &f.client(id).state.presented;
    assert_eq!(frames.len(), 3);
    for &(time, refresh, seq) in frames {
        assert!(!time.is_zero());
        assert_eq!(refresh, 6_944_444);
        assert!(seq > 0);
    }
    for pair in frames.windows(2) {
        assert!(pair[0].0 < pair[1].0 && pair[0].2 < pair[1].2);
    }
}

#[test]
fn virtual_output_presents_sticky_window() {
    let mut f = Fixture::new();
    let (id, surface) = setup_client_window(&mut f);
    present_frame(&mut f, id, &surface);

    f.niri().layout.toggle_window_sticky(None);
    present_frame(&mut f, id, &surface);

    // Sticky windows remain visible on other workspaces.
    f.niri().layout.switch_workspace_down(true);
    f.niri_complete_animations();
    present_frame(&mut f, id, &surface);
}

#[test]
fn virtual_output_presents_hidden_workspace_only_in_overview() {
    let mut f = Fixture::new();
    let (id, surface) = setup_client_window(&mut f);
    present_frame(&mut f, id, &surface);

    f.niri().layout.switch_workspace_down(true);
    f.niri_complete_animations();
    assert_not_presented(&mut f, id, &surface);

    let count = f.client(id).state.presented.len();
    f.niri().layout.open_overview();
    f.niri_complete_animations();
    f.niri().queue_redraw_all();
    wait_presented(&mut f, id, count + 1);
}

#[test]
fn virtual_output_skips_offscreen_workspace_in_overview() {
    let config = niri_config::Config::parse_mem(
        r#"
        workspace "a"
        workspace "b"
        workspace "c"
        workspace "d"
        workspace "e"
        workspace "f"
        "#,
    )
    .unwrap();
    let mut f = Fixture::with_config(config);
    let (id, surface) = setup_client_window(&mut f);
    present_frame(&mut f, id, &surface);

    // The first workspace is outside the viewport even after zooming out.
    for _ in 0..5 {
        f.niri().layout.switch_workspace_down(false);
        f.niri_complete_animations();
    }
    f.niri().layout.open_overview();
    f.niri_complete_animations();
    assert_not_presented(&mut f, id, &surface);
}

#[test]
fn virtual_output_keeps_isolated_workspace_hidden_during_overview() {
    let config = niri_config::Config::parse_mem(r#"output "HEADLESS-1" { isolated; }"#).unwrap();
    let mut f = Fixture::with_config(config);
    let (id, surface) = setup_client_window(&mut f);
    present_frame(&mut f, id, &surface);

    f.niri().layout.switch_workspace_down(true);
    f.niri_complete_animations();
    f.add_output(2, (1280, 720));
    f.niri_focus_output(2);
    f.niri().layout.open_overview();
    f.niri_complete_animations();
    assert_not_presented(&mut f, id, &surface);
}

#[test]
fn virtual_output_presents_carousel_faces() {
    let config = niri_config::Config::parse_mem("overview { consolidated-carousel {}; }").unwrap();
    let mut f = Fixture::with_config(config);
    let (id, surface) = setup_client_window(&mut f);
    present_frame(&mut f, id, &surface);
    let output = f.niri_output(1);
    let workspace = f.niri().layout.active_workspace().unwrap().id();

    f.niri().layout.switch_workspace_down(true);
    f.niri().layout.open_overview();
    f.niri_complete_animations();
    assert_not_presented(&mut f, id, &surface);

    // Submitting the carousel face makes the window visible.
    let count = f.client(id).state.presented.len();
    let quad = ProjectedQuad::new([[0., 0.], [100., 0.], [100., 100.], [0., 100.]]).unwrap();
    f.niri().output_state[&output]
        .panel_hits
        .borrow_mut()
        .push(PanelHit {
            source: output.clone(),
            workspace,
            quad,
            view: Size::from((100., 100.)),
            content: Rectangle::from_size(Size::from((100., 100.))),
        });
    f.niri().queue_redraw_all();
    wait_presented(&mut f, id, count + 1);
}

fn lock_session(f: &mut Fixture, id: ClientId) -> ExtSessionLockV1 {
    let client = f.client(id);
    let manager = client.state.session_lock_manager.as_ref().unwrap();
    let lock = manager.lock(&client.qh, ());
    client.connection.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !f.niri().is_locked() {
        assert!(Instant::now() < deadline, "session did not lock");
        dispatch_once(f);
    }
    dispatch_for(f, Duration::from_millis(50));
    lock
}

#[test]
fn virtual_output_does_not_present_windows_while_locked() {
    let mut f = Fixture::new();
    let (id, surface) = setup_client_window(&mut f);
    present_frame(&mut f, id, &surface);

    let lock = lock_session(&mut f, id);
    assert_not_presented(&mut f, id, &surface);

    let count = f.client(id).state.presented.len();
    lock.unlock_and_destroy();
    f.client(id).connection.flush().unwrap();
    wait_presented(&mut f, id, count + 1);
}

#[test]
fn virtual_output_only_presents_visible_input_method_layers_while_locked() {
    let mut f = Fixture::new();
    let (id, _) = setup_client_window(&mut f);
    let client = f.client(id);
    let manager = client.state.input_method_manager.as_ref().unwrap();
    let seat = client.state.seats.keys().next().unwrap();
    let _ime = manager.get_input_method(seat, &client.qh, ());
    let lock = lock_session(&mut f, id);

    for layer in [Layer::Background, Layer::Bottom, Layer::Top, Layer::Overlay] {
        let surface = f
            .client(id)
            .create_layer(None, layer, "ime")
            .surface
            .clone();
        let mapped = f.client(id).layer(&surface);
        mapped.set_configure_props(client::LayerConfigureProps {
            size: Some((100, 100)),
            ..Default::default()
        });
        mapped.commit();
        f.roundtrip(id);

        let client = f.client(id);
        let count = client.state.presented.len();
        let presentation = client.state.presentation.as_ref().unwrap();
        presentation.feedback(&surface, &client.qh, ());
        let mapped = client.layer(&surface);
        mapped.attach_new_buffer();
        mapped.set_size(100, 100);
        mapped.ack_last_and_commit();
        f.double_roundtrip(id);
        f.niri().queue_redraw_all();
        if matches!(layer, Layer::Top | Layer::Overlay) {
            wait_presented(&mut f, id, count + 1);
        } else {
            dispatch_for(&mut f, Duration::from_millis(100));
            assert_eq!(f.client(id).state.presented.len(), count, "{layer:?}");
        }
    }

    lock.unlock_and_destroy();
    f.client(id).connection.flush().unwrap();
    wait_presented(&mut f, id, 4);
}
