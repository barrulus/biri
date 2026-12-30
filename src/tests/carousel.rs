use niri_config::Config;
use smithay::utils::Point;

use super::*;

fn render_host(
    f: &mut Fixture,
    include_pointer: bool,
) -> (smithay::utils::Size<i32, smithay::utils::Physical>, Vec<u8>) {
    use smithay::backend::allocator::Fourcc;
    use smithay::utils::{Scale, Transform};

    use crate::render_helpers::{render_to_vec, RenderCtx, RenderTarget};

    let state = f.niri_state();
    state.niri.redraw_queued_outputs(&mut state.backend);
    let output = state.niri.layout.active_output().unwrap().clone();
    state.niri.layout.update_render_elements(None);
    let size = output
        .current_transform()
        .transform_size(output.current_mode().unwrap().size);
    let scale = Scale::from(output.current_scale().fractional_scale());
    let pixels = state
        .backend
        .with_primary_renderer(|renderer| {
            let elements = state.niri.render_to_vec(
                RenderCtx {
                    renderer,
                    target: RenderTarget::Output,
                    xray: None,
                    shader_time: 0.,
                },
                &output,
                include_pointer,
            );
            render_to_vec(
                renderer,
                size,
                scale,
                Transform::Normal,
                Fourcc::Abgr8888,
                elements.iter().rev(),
            )
            .unwrap()
        })
        .expect("carousel render tests require EGL");
    (size, pixels)
}

fn rendered_setup(count: u8, mixed: bool, elevation: f64) -> Fixture {
    let mut config = Config::parse_mem(
        r#"
        hotkey-overlay { skip-at-startup; }
        overview { zoom-presets 0.5 0.35 0.22; consolidated-carousel {}; }
        layout { border { off; }; focus-ring { off; }; }
        window-rule { default-column-width { fixed 400; }; }
        animations {
            overview-open-close { duration-ms 300; curve "linear"; }
            overview-zoom { duration-ms 300; curve "linear"; }
        }
    "#,
    )
    .unwrap();
    config
        .overview
        .consolidated_carousel
        .as_mut()
        .unwrap()
        .pointer_elevation = elevation;
    let mut f = Fixture::with_config(config);
    f.niri_state().backend.headless().add_renderer().unwrap();
    for output in 1..=count {
        f.add_output(
            output,
            if mixed && output == 2 {
                (800, 1200)
            } else {
                (960, 640)
            },
        );
    }
    if mixed {
        use smithay::output::Scale;
        use smithay::utils::Transform;
        if count >= 2 {
            let output = f.niri_output(2);
            output.change_current_state(None, None, Some(Scale::Fractional(1.25)), None);
            f.niri().layout.update_output_size(&output);
        }
        if count >= 3 {
            let output = f.niri_output(3);
            output.change_current_state(None, Some(Transform::_90), None, None);
            f.niri().layout.update_output_size(&output);
        }
    }
    let id = f.add_client();
    for output in 1..=count {
        f.niri_focus_output(output);
        let window = f.client(id).create_window();
        let surface = window.surface.clone();
        window.commit();
        f.roundtrip(id);
        let window = f.client(id).window(&surface);
        let mut color = [0, 0, 0, u32::MAX];
        color[usize::from(output - 1) % 3] = u32::MAX;
        window.attach_color_buffer(color);
        let marker_size = if mixed { 160 } else { 400 };
        window.set_size(marker_size, marker_size);
        window.ack_last_and_commit();
        f.double_roundtrip(id);
        f.niri_complete_animations();
    }
    f.niri_focus_output(1);
    f.niri_state().move_cursor((480., 320.).into());
    f.niri().clock.set_rate(0.);
    f
}

fn workspace_source(
    f: &mut Fixture,
    output: &smithay::output::Output,
) -> std::rc::Rc<crate::niri::WorkspacePanelSource> {
    let niri = f.niri();
    let id = niri
        .layout
        .monitor_for_output(output)
        .unwrap()
        .active_workspace_ref()
        .id();
    niri.output_state[output].panel_sources.borrow()[&id].clone()
}

fn rendered_workspace_rings(outputs: u8) -> Fixture {
    let mut f = rendered_setup(outputs, false, 0.);
    let client = f.state.clients[0].id;
    for output in 1..=outputs {
        f.niri_focus_output(output);
        for index in 1..3 {
            f.niri().layout.switch_workspace_down(true);
            f.niri_complete_animations();
            let window = f.client(client).create_window();
            let surface = window.surface.clone();
            window.commit();
            f.roundtrip(client);
            let window = f.client(client).window(&surface);
            let mut color = [0, 0, 0, u32::MAX];
            color[index] = u32::MAX;
            window.attach_color_buffer(color);
            window.set_size(400, 400);
            window.ack_last_and_commit();
            f.double_roundtrip(client);
            f.niri_complete_animations();
        }
        f.niri().layout.switch_workspace_up(true);
        f.niri_complete_animations();
        f.niri().layout.switch_workspace_up(true);
        f.niri_complete_animations();
    }
    f.niri_focus_output(1);
    f
}

fn rendered_overflow_workspace(
    vertical: bool,
    count: usize,
) -> (Fixture, Vec<(crate::window::mapped::MappedId, usize)>) {
    let mut f = rendered_setup(1, false, 0.);
    if vertical {
        let config = Config::parse_mem(
            r#"
            hotkey-overlay { skip-at-startup; }
            overview { consolidated-carousel { pointer-elevation 0; }; }
            layout { main-axis "vertical"; border { off; }; focus-ring { off; }; }
            window-rule { default-column-width { fixed 400; }; }
        "#,
        )
        .unwrap();
        f.niri_state().reload_config(Ok(config));
        f.niri_complete_animations();
    }
    let host = f.niri_output(1);
    let mut windows = vec![(
        f.niri()
            .layout
            .monitor_for_output(&host)
            .unwrap()
            .active_window()
            .unwrap()
            .id(),
        0,
    )];
    let client = f.state.clients[0].id;
    for index in 1..count {
        let window = f.client(client).create_window();
        let surface = window.surface.clone();
        window.commit();
        f.roundtrip(client);
        let window = f.client(client).window(&surface);
        let mut color = [0, 0, 0, u32::MAX];
        color[index % 3] = u32::MAX;
        window.attach_color_buffer(color);
        window.set_size(400, 400);
        window.ack_last_and_commit();
        f.double_roundtrip(client);
        f.niri_complete_animations();
        windows.push((
            f.niri()
                .layout
                .monitor_for_output(&host)
                .unwrap()
                .active_window()
                .unwrap()
                .id(),
            index % 3,
        ));
    }
    (f, windows)
}

fn advance_frame(f: &mut Fixture, ms: u64) {
    let niri = f.niri();
    let now = niri.clock.now_unadjusted();
    niri.clock.set_rate(1.);
    niri.clock
        .set_unadjusted(now + std::time::Duration::from_millis(ms));
    let _ = niri.clock.now();
    niri.clock.set_rate(0.);
    niri.advance_animations();
}

fn marker_bounds(
    size: smithay::utils::Size<i32, smithay::utils::Physical>,
    pixels: &[u8],
    channel: usize,
) -> Option<(i32, i32, i32, i32)> {
    let mut bounds: Option<(i32, i32, i32, i32)> = None;
    for (i, p) in pixels.chunks_exact(4).enumerate() {
        if p[channel] > 100 && (0..3).filter(|c| *c != channel).all(|c| p[c] < 50) {
            let (x, y) = (i as i32 % size.w, i as i32 / size.w);
            bounds = Some(bounds.map_or((x, y, x, y), |b| {
                (b.0.min(x), b.1.min(y), b.2.max(x), b.3.max(y))
            }));
        }
    }
    bounds.map(|(x, y, right, bottom)| (x, y, right - x + 1, bottom - y + 1))
}

fn save_frame(f: &mut Fixture, destination: &str, name: &str) {
    let (size, pixels) = render_host(f, true);
    let file = std::fs::File::create(format!("{destination}/{name}.png")).unwrap();
    let mut encoder = png::Encoder::new(file, size.w as u32, size.h as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&pixels)
        .unwrap();
}

#[test]
fn egl_carousel_full_workspace_strip_renders_and_picks_offscreen_windows() {
    use smithay::backend::renderer::Texture;

    use crate::render_helpers::panel_quad::unit_to_quad_homography;
    for vertical in [false, true] {
        let (mut f, windows) = rendered_overflow_workspace(vertical, 12);
        let host = f.niri_output(1);
        f.niri().layout.open_overview();
        f.niri_complete_animations();
        f.niri().layout.set_carousel_camera_elevation(0.);
        let (size, pixels) = render_host(&mut f, false);
        let workspace = f.niri().layout.carousel_workspace_selected(&host).unwrap();
        let hit = f.niri().output_state[&host]
            .panel_hits
            .borrow()
            .iter()
            .find(|hit| hit.workspace == workspace)
            .unwrap()
            .clone();
        assert!(if vertical {
            hit.content.size.h > 4000.
        } else {
            hit.content.size.w > 4000.
        });
        let texture = workspace_source(&mut f, &host)
            .source
            .borrow()
            .elem
            .as_ref()
            .unwrap()
            .texture()
            .size();
        assert!(
            texture.w <= 4096 && texture.h <= 4096,
            "long strips have bounded textures: {texture:?}"
        );
        let h = unit_to_quad_homography(&hit.quad.corners).unwrap();
        let mon = f.niri().layout.monitor_for_output(&host).unwrap();
        let ws = mon.active_workspace_ref();
        let mut click = None;
        for (id, channel) in &windows {
            let (tile, pos, _) = ws
                .tiles_with_render_positions()
                .find(|(tile, _, _)| tile.window().id() == *id)
                .unwrap();
            let center = pos + tile.animated_tile_size().to_point().upscale(0.5);
            let u = (center.x - hit.content.loc.x) / hit.content.size.w;
            let v = (center.y - hit.content.loc.y) / hit.content.size.h;
            let q = h[2][0] * u + h[2][1] * v + h[2][2];
            let point = (
                (h[0][0] * u + h[0][1] * v + h[0][2]) / q,
                (h[1][0] * u + h[1][1] * v + h[1][2]) / q,
            );
            assert!(
                point.0 >= 0.
                    && point.1 >= 0.
                    && point.0 < size.w as f64
                    && point.1 < size.h as f64
            );
            let i = (point.1 as usize * size.w as usize + point.0 as usize) * 4;
            assert!(
                pixels[i + channel] > 100
                    && (0..3).filter(|c| c != channel).all(|c| pixels[i + c] < 50),
                "window {id:?} missing at {point:?}: {:?}",
                &pixels[i..i + 4]
            );
            let uv = hit.quad.uv(point).unwrap();
            let native = hit.content.loc
                + Point::from((uv.0 * hit.content.size.w, uv.1 * hit.content.size.h));
            assert_eq!(
                mon.window_under_in_workspace(workspace, native)
                    .unwrap()
                    .0
                    .id(),
                *id
            );
            if !smithay::utils::Rectangle::from_size(mon.view_size()).contains(center) {
                click = Some((*id, point));
            }
        }
        let (id, point) = click.expect("at least one window is off the physical viewport");
        f.niri_state().move_cursor(point.into());
        let client = f.state.clients[0].id;
        f.client(client).state.virtual_pointer().button(
            0,
            0x110,
            wayland_client::protocol::wl_pointer::ButtonState::Pressed,
        );
        f.double_roundtrip(client);
        assert!(!f.niri().layout.is_overview_open());
        assert_eq!(
            f.niri()
                .layout
                .monitor_for_output(&host)
                .unwrap()
                .active_window()
                .unwrap()
                .id(),
            id
        );
    }
}

#[test]
fn egl_carousel_workspace_bounds_include_sticky_and_shrink_after_unmap() {
    use smithay::backend::renderer::Texture;
    let (mut f, _) = rendered_overflow_workspace(false, 3);
    let host = f.niri_output(1);
    f.niri().layout.toggle_window_sticky(None);
    f.niri().layout.move_floating_window(
        None,
        niri_ipc::PositionChange::SetFixed(-200.),
        niri_ipc::PositionChange::SetFixed(-120.),
        false,
    );
    f.niri_complete_animations();
    f.niri().layout.open_overview();
    f.niri_complete_animations();
    let (size, pixels) = render_host(&mut f, false);
    assert!(
        marker_bounds(size, &pixels, 2).is_some(),
        "sticky window remains visible"
    );
    let workspace = f.niri().layout.carousel_workspace_selected(&host).unwrap();
    let bounds = f
        .niri()
        .layout
        .monitor_for_output(&host)
        .unwrap()
        .carousel_workspace_bounds(workspace)
        .unwrap();
    assert!(bounds.loc.x < 0. && bounds.loc.y < 0.);
    let sticky_point = (-100., -50.).into();
    let sticky_id = f
        .niri()
        .layout
        .monitor_for_output(&host)
        .unwrap()
        .window_under_in_workspace(workspace, sticky_point)
        .unwrap()
        .0
        .id();
    f.niri().layout.hide_floating_windows();
    f.niri_complete_animations();
    let (size, pixels) = render_host(&mut f, false);
    assert!(marker_bounds(size, &pixels, 2).is_none());
    let mon = f.niri().layout.monitor_for_output(&host).unwrap();
    assert_eq!(mon.carousel_workspace_bounds(workspace).unwrap().loc.y, 0.);
    assert!(!mon
        .window_under_in_workspace(workspace, sticky_point)
        .is_some_and(|(window, _)| window.id() == sticky_id));
    f.niri().layout.unhide_floating_windows();
    f.niri_complete_animations();
    let (size, pixels) = render_host(&mut f, false);
    assert!(marker_bounds(size, &pixels, 2).is_some());
    let mon = f.niri().layout.monitor_for_output(&host).unwrap();
    assert_eq!(mon.carousel_workspace_bounds(workspace).unwrap(), bounds);
    assert_eq!(
        mon.window_under_in_workspace(workspace, sticky_point)
            .unwrap()
            .0
            .id(),
        sticky_id
    );
    let generation = workspace_source(&mut f, &host).source.borrow().generation;
    let client = f.state.clients[0].id;
    for window in f.client(client).state.windows.iter().skip(1) {
        window.attach_null();
        window.commit();
    }
    f.double_roundtrip(client);
    f.niri_complete_animations();
    render_host(&mut f, false);
    let bounds = f
        .niri()
        .layout
        .monitor_for_output(&host)
        .unwrap()
        .carousel_workspace_bounds(workspace)
        .unwrap();
    assert_eq!(
        bounds,
        smithay::utils::Rectangle::from_size((960., 640.).into())
    );
    let storage = workspace_source(&mut f, &host);
    let source = storage.source.borrow();
    assert!(source.generation > generation);
    assert_eq!(
        source.elem.as_ref().unwrap().texture().size(),
        (960, 640).into()
    );
}

#[test]
fn egl_carousel_wallpaper_covers_overflow() {
    use smithay::reexports::wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer;
    use smithay::reexports::wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::Anchor;

    use crate::tests::client::LayerConfigureProps;

    for vertical in [false, true] {
        for backdrop in [false, true] {
            let (mut f, _) = rendered_overflow_workspace(vertical, 5);
            let mut config = Config::parse_mem(&format!(
                r#"
                hotkey-overlay {{ skip-at-startup; }}
                overview {{ consolidated-carousel {{ pointer-elevation 0; }}; }}
                layout {{ main-axis "{}"; background-color "transparent"; border {{ off; }}; focus-ring {{ off; }}; }}
                window-rule {{ default-column-width {{ fixed 400; }}; }}
                "#,
                if vertical { "vertical" } else { "horizontal" },
            )).unwrap();
            if backdrop {
                config.layer_rules = Config::parse_mem(
                    r#"layer-rule { match namespace="wallpaper"; place-within-backdrop true; }"#,
                )
                .unwrap()
                .layer_rules;
            }
            f.niri_state().reload_config(Ok(config));
            let client = f.state.clients[0].id;
            let layer = f
                .client(client)
                .create_layer(None, Layer::Background, "wallpaper");
            let surface = layer.surface.clone();
            layer.set_configure_props(LayerConfigureProps {
                anchor: Some(Anchor::Left | Anchor::Right | Anchor::Top | Anchor::Bottom),
                size: Some((0, 0)),
                exclusive_zone: Some(-1),
                ..Default::default()
            });
            layer.commit();
            f.roundtrip(client);
            let layer = f.client(client).layer(&surface);
            layer.attach_color_buffer([u32::MAX, u32::MAX, 0, u32::MAX]);
            layer.set_size(960, 640);
            layer.ack_last_and_commit();
            f.double_roundtrip(client);
            f.niri().layout.open_overview();
            f.niri_complete_animations();
            f.niri().layout.set_carousel_camera_elevation(0.);
            let host = f.niri_output(1);
            let (size, pixels) = render_host(&mut f, false);
            let workspace = f.niri().layout.carousel_workspace_selected(&host).unwrap();
            let hits = f.niri().output_state[&host].panel_hits.borrow();
            let hit = hits.iter().find(|hit| hit.workspace == workspace).unwrap();
            assert!(hit.content.loc.x < 0. || hit.content.loc.y < 0.);
            // Sample the exposed margin across the whole strip, including both
            // ends outside the physical output.
            let (x, y, w, h) = hit.quad.bounds;
            for step in 1..20 {
                let t = f64::from(step) / 20.;
                let (u, v) = if vertical { (0.005, t) } else { (t, 0.005) };
                let px = (x + w * u) as usize;
                let py = (y + h * v) as usize;
                let i = (py * size.w as usize + px) * 4;
                assert!(pixels[i] > 150 && pixels[i + 1] > 150 && pixels[i + 2] < 50,
                    "wallpaper missing: vertical={vertical}, backdrop={backdrop}, step={step}, pixel={:?}",
                    &pixels[i..i + 4]);
            }
        }
    }
}

#[test]
fn egl_carousel_zoom_in_preserves_orbit_and_occlusion() {
    let mut f = rendered_workspace_rings(1);
    let host = f.niri_output(1);
    f.niri().layout.open_overview();
    f.niri_complete_animations();
    f.niri().layout.set_carousel_camera_elevation(0.);
    let mut baseline: Option<Vec<(_, [[f64; 2]; 4])>> = None;
    for zoom in [0.5, 0.65, 0.7, 0.75] {
        f.niri()
            .layout
            .monitor_for_output_mut(&host)
            .unwrap()
            .set_zoom_target_no_anim(zoom);
        render_host(&mut f, false);
        let hits = f.niri().output_state[&host].panel_hits.borrow().clone();
        let front = &hits[0];
        let rear = hits.last().unwrap();
        let center = (480., 320.);
        assert!(front.quad.uv(center).is_some());
        assert!(
            rear.quad.uv(center).is_some(),
            "rear workspace must pass behind the front at zoom {zoom}"
        );
        let normalized: Vec<_> = hits
            .iter()
            .map(|hit| {
                (
                    hit.workspace,
                    hit.quad
                        .corners
                        .map(|p| [(p[0] - center.0) / zoom, (p[1] - center.1) / zoom]),
                )
            })
            .collect();
        if let Some(baseline) = &baseline {
            assert_eq!(normalized.len(), baseline.len());
            for ((id, corners), (expected_id, expected)) in normalized.iter().zip(baseline) {
                assert_eq!(id, expected_id);
                for (actual, expected) in corners.iter().flatten().zip(expected.iter().flatten()) {
                    assert!(
                        (actual - expected).abs() < 1e-6,
                        "zoom must scale the orbit without reshaping it"
                    );
                }
            }
        } else {
            baseline = Some(normalized);
        }
    }
    f.niri().layout.close_overview();
    advance_frame(&mut f, 150);
    assert!((0.1..0.9).contains(&f.niri().layout.carousel_workspace_reveal()));
    f.niri_complete_animations();
    assert_eq!(f.niri().layout.carousel_workspace_reveal(), 0.);
}

#[test]
fn egl_carousel_rendered_zoom_and_idle() {
    use smithay::backend::renderer::element::Element;
    let mut f = rendered_setup(3, false, 0.);
    let host = f.niri_output(1);
    f.niri().layout.open_overview();
    f.niri_complete_animations();
    f.niri().layout.set_carousel_camera_elevation(0.);
    let mut previous_width = i32::MAX;
    for zoom in [0.5, 0.35, 0.22] {
        let mut host_width = 0;
        f.niri()
            .layout
            .monitor_for_output_mut(&host)
            .unwrap()
            .set_zoom_target_no_anim(zoom);
        for remote in [false, true] {
            f.niri().layout.reset_carousel_center();
            if remote {
                f.niri().layout.rotate_carousel(1);
            }
            f.niri_complete_animations();
            let (size, pixels) = render_host(&mut f, false);
            let bounds = marker_bounds(size, &pixels, usize::from(remote)).unwrap();
            assert!(
                (bounds.2 - bounds.3).abs() <= 1,
                "front marker remains square: {bounds:?}"
            );
            if remote {
                assert!(
                    (bounds.2 - host_width).abs() <= 1,
                    "equal source sizes have equal scale"
                );
            } else {
                assert!(bounds.2 < previous_width, "zoom out makes the ring smaller");
                previous_width = bounds.2;
                host_width = bounds.2;
            }
        }
    }
    // Warm both ping-pong buffers; resting sources must stop publishing.
    for _ in 0..4 {
        render_host(&mut f, false);
    }
    let niri = f.niri();
    let before: Vec<_> = niri
        .layout
        .carousel_outputs()
        .iter()
        .map(|m| {
            let s = &niri.output_state[m.output()];
            (
                m.output().clone(),
                s.panel_sources
                    .borrow()
                    .iter()
                    .map(|(id, storage)| (*id, storage.source.borrow().generation))
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    let commits: Vec<_> = f.niri().output_state[&host]
        .panel_elems
        .borrow()
        .iter()
        .map(|(o, e)| (*o, e.id().clone(), e.current_commit()))
        .collect();
    for _ in 0..3 {
        render_host(&mut f, false);
    }
    for (o, generations) in &before {
        for (id, generation) in generations {
            assert_eq!(
                f.niri().output_state[o].panel_sources.borrow()[id]
                    .source
                    .borrow()
                    .generation,
                *generation
            );
        }
    }
    for (o, id, commit) in &commits {
        let state = &f.niri().output_state[&host];
        let elements = state.panel_elems.borrow();
        assert_eq!(elements[o].id(), id);
        assert_eq!(elements[o].current_commit(), *commit);
    }
    // Geometry-only motion must reuse the already-baked source textures.
    f.niri().layout.rotate_carousel(1);
    advance_frame(&mut f, 150);
    render_host(&mut f, false);
    for (o, generations) in &before {
        for (id, generation) in generations {
            assert_eq!(
                f.niri().output_state[o].panel_sources.borrow()[id]
                    .source
                    .borrow()
                    .generation,
                *generation
            );
        }
    }
    // A hidden face keeps its retained identity but releases its texture. A
    // complete revolution must not allocate replacements just for camera motion.
    for _ in 0..3 {
        f.niri().layout.rotate_carousel(1);
        f.niri_complete_animations();
        render_host(&mut f, false);
    }
    for (o, id, _) in &commits {
        assert_eq!(
            f.niri().output_state[&host].panel_elems.borrow()[o].id(),
            id
        );
    }
}

#[test]
fn egl_carousel_projected_pixels_and_click_agree() {
    let mut f = rendered_setup(3, true, 20.);
    let host = f.niri_output(1);
    let target = f.niri_output(2);
    f.niri().layout.open_overview();
    f.niri_complete_animations();
    f.niri()
        .layout
        .monitor_for_output_mut(&host)
        .unwrap()
        .set_zoom_target_no_anim(0.22);
    f.niri().layout.rotate_carousel(1);
    f.niri_complete_animations();
    f.niri_state().move_cursor((480., 40.).into());
    let (size, pixels) = render_host(&mut f, false);
    let (x, y, w, h) = marker_bounds(size, &pixels, 1).expect("green source is rendered");
    let point = (f64::from(x + w / 2), f64::from(y + h / 2));
    let hit = f.niri().output_state[&host]
        .panel_hits
        .borrow()
        .iter()
        .find(|hit| hit.source == target)
        .unwrap()
        .clone();
    assert!(hit.quad.uv(point).is_some());
    let expected = f
        .niri()
        .layout
        .monitor_for_output(&target)
        .unwrap()
        .active_window()
        .unwrap()
        .id();
    let picked = |quad: crate::render_helpers::panel_quad::ProjectedQuad, f: &mut Fixture| {
        let uv = quad.uv(point)?;
        let mon = f.niri().layout.monitor_for_output(&target)?;
        mon.window_under_in_workspace(hit.workspace, (uv.0 * hit.view.w, uv.1 * hit.view.h).into())
            .map(|(win, _)| win.id())
    };
    assert_eq!(picked(hit.quad, &mut f), Some(expected));
    // Negative control: ignoring the camera/aspect fit cannot hit the same
    // marked window. This is the exact pixel-to-window assertion above.
    let wrong = crate::render_helpers::panel_quad::ProjectedQuad::new([
        [0., 0.],
        [960., 0.],
        [960., 640.],
        [0., 640.],
    ])
    .unwrap();
    assert_ne!(picked(wrong, &mut f), Some(expected));
    // Input consumes the presented inverse, even if the pointer has since moved.
    f.niri_state().move_cursor(point.into());
    let id = f.state.clients[0].id;
    f.client(id).state.virtual_pointer().button(
        0,
        0x110,
        wayland_client::protocol::wl_pointer::ButtonState::Pressed,
    );
    f.double_roundtrip(id);
    assert_eq!(f.niri().layout.active_output(), Some(&target));
    assert!(!f.niri().layout.is_overview_open());
    assert!(f.niri().keyboard_focus.is_layout());
}

#[test]
#[ignore = "writes controlled renderer demonstration; set BIRI_CAROUSEL_DEMO"]
fn egl_carousel_demonstration() {
    let destination = std::env::var("BIRI_CAROUSEL_DEMO").expect("set artifact directory");
    std::fs::create_dir_all(&destination).unwrap();
    let mut f = rendered_workspace_rings(2);
    let host = f.niri_output(1);
    save_frame(&mut f, &destination, "00-desktop");
    f.niri().layout.open_overview();
    for frame in 0..=20 {
        advance_frame(&mut f, 15);
        save_frame(&mut f, &destination, &format!("open-{frame:03}"));
    }
    for step in 0..4 {
        f.niri().layout.carousel_rotate_workspace(1);
        for frame in 0..=20 {
            advance_frame(&mut f, 15);
            save_frame(
                &mut f,
                &destination,
                &format!("rotate-{:03}", step * 21 + frame),
            );
        }
    }
    f.niri_state().do_action(
        niri_config::Action::OverviewZoomCycle(false),
        false,
        smithay::backend::input::InputTime::from_micros(0),
    );
    for frame in 0..=20 {
        advance_frame(&mut f, 15);
        save_frame(&mut f, &destination, &format!("reveal-{frame:03}"));
    }
    f.niri_state().do_action(
        niri_config::Action::OverviewZoomCycle(false),
        false,
        smithay::backend::input::InputTime::from_micros(0),
    );
    for frame in 0..=20 {
        advance_frame(&mut f, 15);
        save_frame(&mut f, &destination, &format!("all-rings-{frame:03}"));
    }
    let remote = f.niri_output(2);
    let ws = f
        .niri()
        .layout
        .monitor_for_output(&remote)
        .unwrap()
        .carousel_workspaces()
        .nth(1)
        .unwrap()
        .id();
    f.niri().layout.carousel_select_workspace(&remote, ws);
    for frame in 0..=20 {
        advance_frame(&mut f, 15);
        save_frame(&mut f, &destination, &format!("choose-ring-{frame:03}"));
    }
    assert_eq!(f.niri().layout.active_output(), Some(&host));
    assert!(f.niri_state().confirm_carousel_focus_jump(None));
    f.niri_complete_animations();
    save_frame(&mut f, &destination, "confirmed");
    let (mut wide, _) = rendered_overflow_workspace(false, 5);
    wide.niri().layout.open_overview();
    wide.niri_complete_animations();
    wide.niri()
        .layout
        .set_carousel_camera_elevation(-40_f64.to_radians());
    save_frame(&mut wide, &destination, "full-workspace-strip");
    let mut single = rendered_workspace_rings(1);
    single.niri().layout.open_overview();
    single.niri_complete_animations();
    single.niri().layout.carousel_rotate_workspace(1);
    advance_frame(&mut single, 150);
    save_frame(&mut single, &destination, "single-output-half-turn");
    single.niri_complete_animations();
    for angle in [-80_f64, -40., 0., 40., 80.] {
        single
            .niri()
            .layout
            .set_carousel_camera_elevation(angle.to_radians());
        save_frame(&mut single, &destination, &format!("camera-{angle:+03}"));
    }
}

fn setup(warp: bool) -> (Fixture, (f64, f64)) {
    let input = if warp {
        "input { warp-mouse-to-focus; }"
    } else {
        ""
    };
    let config = Config::parse_mem(&format!(
        "{input}\noverview {{ zoom 0.15; consolidated-carousel {{ reveal-zoom 0.4; assembled-zoom 0.15; }}; }}"
    )).unwrap();
    let mut f = Fixture::with_config(config);
    f.add_output(1, (1920, 1080));
    f.add_output(2, (1280, 720));
    let id = f.add_client();
    for output in [1, 2] {
        f.niri_focus_output(output);
        let window = f.client(id).create_window();
        let surface = window.surface.clone();
        window.commit();
        f.roundtrip(id);
        let window = f.client(id).window(&surface);
        window.attach_new_buffer();
        window.set_size(100, 100);
        window.ack_last_and_commit();
        f.double_roundtrip(id);
        f.niri_complete_animations();
    }

    let target = f.niri_output(2);
    let rect = f
        .niri()
        .layout
        .monitor_for_output(&target)
        .unwrap()
        .active_window_visual_rectangle()
        .unwrap();
    f.niri_focus_output(1);
    f.niri_state().move_cursor(Point::from((100., 100.)));
    f.niri().layout.toggle_overview();
    f.niri_complete_animations();
    f.niri().layout.carousel_request_rotate(1);
    f.niri_complete_animations();
    assert!(f.niri().layout.in_carousel_lens());
    f.niri_state().update_keyboard_focus();
    assert!(f.niri().keyboard_focus.is_overview());

    let layout = &f.niri().layout;
    let monitor = layout.monitor_for_output(&target).unwrap();
    let center = rect.loc + Point::from((rect.size.w / 2., rect.size.h / 2.));
    let view = monitor.view_size();
    (f, (center.x / view.w, center.y / view.h))
}

#[test]
fn carousel_confirmation_moves_pointer_to_selected_output() {
    for warp in [false, true] {
        for click in [false, true] {
            let (mut f, uv) = setup(warp);
            let target = f.niri_output(2);
            assert!(f
                .niri_state()
                .confirm_carousel_focus_jump(click.then_some(uv)));
            let niri = f.niri();
            assert_eq!(niri.layout.active_output(), Some(&target));
            assert!(!niri.layout.is_overview_open());
            assert!(niri.keyboard_focus.is_layout());
            let location = niri.seat.get_pointer().unwrap().current_location();
            let geo = niri.global_space.output_geometry(&target).unwrap();
            assert!(geo.to_f64().contains(location));
            if warp {
                let rect = niri
                    .layout
                    .monitor_for_output(&target)
                    .unwrap()
                    .active_window_visual_rectangle()
                    .unwrap();
                assert!(
                    smithay::utils::Rectangle::new(rect.loc + geo.loc.to_f64(), rect.size)
                        .contains(location)
                );
            }
        }
    }
}

#[test]
fn carousel_miss_does_not_move_pointer_or_close_overview() {
    let (mut f, _) = setup(true);
    let output = f.niri().layout.active_output().cloned();
    let location = f.niri().seat.get_pointer().unwrap().current_location();
    assert!(!f.niri_state().confirm_carousel_focus_jump(Some((-1., -1.))));
    assert_eq!(f.niri().layout.active_output(), output.as_ref());
    assert!(f.niri().layout.is_overview_open());
    assert_eq!(
        f.niri().seat.get_pointer().unwrap().current_location(),
        location
    );
}

#[test]
fn carousel_enter_moves_pointer_to_selected_output() {
    use smithay::backend::input::{InputEvent, InputTime, KeyState, Keycode};

    use super::test_input_backend::{TestInputBackend, TestKeyboardKeyEvent};

    let (mut f, _) = setup(false);
    let target = f.niri_output(2);
    f.niri_state()
        .process_input_event(InputEvent::<TestInputBackend>::Keyboard {
            event: TestKeyboardKeyEvent {
                time: InputTime::from_micros(0),
                code: Keycode::new(36), // XKB Return.
                state: KeyState::Pressed,
                count: 1,
            },
        });
    assert_eq!(f.niri().layout.active_output(), Some(&target));
    let location = f.niri().seat.get_pointer().unwrap().current_location();
    assert!(f
        .niri()
        .global_space
        .output_geometry(&target)
        .unwrap()
        .to_f64()
        .contains(location));
}

#[test]
fn carousel_click_moves_pointer_to_selected_output() {
    use wayland_client::protocol::wl_pointer;

    let (mut f, uv) = setup(false);
    let host = f.niri_output(1);
    let target = f.niri_output(2);
    let corners = [[50., 50.], [150., 50.], [150., 150.], [50., 150.]];
    let workspace = f
        .niri()
        .layout
        .carousel_workspace_selected(&target)
        .unwrap();
    f.niri()
        .output_state
        .get(&host)
        .unwrap()
        .panel_hits
        .replace(vec![crate::niri::PanelHit {
            source: target.clone(),
            workspace,
            quad: crate::render_helpers::panel_quad::ProjectedQuad::new(corners).unwrap(),
            view: (1280., 720.).into(),
            content: smithay::utils::Rectangle::from_size((1280., 720.).into()),
        }]);
    f.niri_state()
        .move_cursor(Point::from((50. + 100. * uv.0, 50. + 100. * uv.1)));
    let id = f.state.clients[0].id;
    f.client(id)
        .state
        .virtual_pointer()
        .button(0, 0x110, wl_pointer::ButtonState::Pressed);
    f.double_roundtrip(id);
    assert_eq!(f.niri().layout.active_output(), Some(&target));
    let location = f.niri().seat.get_pointer().unwrap().current_location();
    assert!(f
        .niri()
        .global_space
        .output_geometry(&target)
        .unwrap()
        .to_f64()
        .contains(location));
}

#[test]
fn egl_carousel_source_resize_and_live_update() {
    use smithay::backend::renderer::Texture;
    use smithay::output::{Mode, Scale};
    use smithay::reexports::wayland_server::Resource as _;
    use smithay::utils::Transform;
    use wayland_client::Proxy as _;
    let mut f = rendered_setup(2, false, 0.);
    let host = f.niri_output(1);
    let remote = f.niri_output(2);
    f.niri().layout.open_overview();
    f.niri_complete_animations();
    f.niri()
        .layout
        .monitor_for_output_mut(&host)
        .unwrap()
        .set_zoom_target_no_anim(0.22);
    f.niri().layout.rotate_carousel(1);
    f.niri_complete_animations();
    render_host(&mut f, false);
    for (size, scale, transform) in [
        ((800, 600), 1.25, Transform::_90),
        ((640, 480), 1., Transform::Normal),
    ] {
        remote.change_current_state(
            Some(Mode {
                size: size.into(),
                refresh: 60000,
            }),
            Some(transform),
            Some(Scale::Fractional(scale)),
            None,
        );
        f.niri().output_resized(&remote);
        let (host_size, pixels) = render_host(&mut f, false);
        assert!(marker_bounds(host_size, &pixels, 1).is_some());
        let storage = workspace_source(&mut f, &remote);
        let source = storage.source.borrow();
        let texture_size = source.elem.as_ref().unwrap().texture().size();
        assert_eq!(
            (texture_size.w, texture_size.h),
            if transform == Transform::_90 {
                (size.1, size.0)
            } else {
                size
            }
        );
    }
    let generation = workspace_source(&mut f, &remote).source.borrow().generation;
    // Change a real client buffer and verify the centered face publishes it.
    let id = f.state.clients[0].id;
    let surface_id = f
        .niri()
        .layout
        .monitor_for_output(&remote)
        .unwrap()
        .active_window()
        .unwrap()
        .toplevel()
        .wl_surface()
        .id()
        .protocol_id();
    let surface = f
        .client(id)
        .state
        .surfaces
        .keys()
        .find(|surface| surface.id().protocol_id() == surface_id)
        .cloned()
        .unwrap();
    let window = f.client(id).window(&surface);
    window.attach_color_buffer([0, 0, u32::MAX, u32::MAX]);
    window.commit();
    f.double_roundtrip(id);
    let (size, pixels) = render_host(&mut f, false);
    assert!(marker_bounds(size, &pixels, 2).is_some());
    assert!(marker_bounds(size, &pixels, 1).is_none());
    assert!(workspace_source(&mut f, &remote).source.borrow().generation > generation);
    f.niri().layout.close_overview();
    f.niri_complete_animations();
    render_host(&mut f, false);
    for state in f.niri().output_state.values() {
        assert!(state.panel_sources.borrow().is_empty());
        assert!(state.panel_elems.borrow().is_empty());
        assert!(state.panel_hits.borrow().is_empty());
    }
}

#[test]
fn carousel_configured_shift_wheel_zoom_wins_over_rotation() {
    use smithay::backend::input::{InputEvent, InputTime, KeyState, Keycode};
    use wayland_client::protocol::wl_pointer;

    use super::test_input_backend::{TestInputBackend, TestKeyboardKeyEvent};
    let (mut f, _) = setup(false);
    let config = Config::parse_mem(
        r#"
        overview { zoom 0.15; zoom-presets 0.5 0.35 0.15;
            consolidated-carousel { reveal-zoom 0.4; assembled-zoom 0.15; }; }
        binds { Shift+WheelScrollDown { overview-zoom-in; }; }
    "#,
    )
    .unwrap();
    f.niri_state().reload_config(Ok(config));
    let rotation = f.niri().layout.carousel_rotation_target();
    f.niri_state()
        .process_input_event(InputEvent::<TestInputBackend>::Keyboard {
            event: TestKeyboardKeyEvent {
                time: InputTime::from_micros(0),
                code: Keycode::new(50),
                state: KeyState::Pressed,
                count: 1,
            },
        });
    let id = f.state.clients[0].id;
    let pointer = f.client(id).state.virtual_pointer();
    pointer.axis_source(wl_pointer::AxisSource::Wheel);
    pointer.axis_discrete(0, wl_pointer::Axis::VerticalScroll, 15., 1);
    pointer.frame();
    f.double_roundtrip(id);
    f.niri_complete_animations();
    assert_eq!(f.niri().layout.carousel_rotation_target(), rotation);
    assert!((f.niri().layout.overview_zoom() - 0.35).abs() < 1e-6);
}

#[test]
fn egl_carousel_single_output_workspace_faces_and_wrap() {
    let mut f = rendered_workspace_rings(1);
    let host = f.niri_output(1);
    let active = f
        .niri()
        .layout
        .monitor_for_output(&host)
        .unwrap()
        .active_workspace_ref()
        .id();
    let ids: Vec<_> = f
        .niri()
        .layout
        .monitor_for_output(&host)
        .unwrap()
        .carousel_workspaces()
        .map(|ws| ws.id())
        .collect();
    assert_eq!(
        ids.len(),
        4,
        "three populated workspaces and the empty workspace"
    );
    f.niri().layout.open_overview();
    f.niri_complete_animations();
    render_host(&mut f, false);
    assert_eq!(
        f.niri().output_state[&host].panel_sources.borrow().len(),
        ids.len()
    );
    assert!(f.niri().output_state[&host]
        .panel_hits
        .borrow()
        .iter()
        .any(|hit| hit.workspace == active));
    f.niri().layout.carousel_rotate_workspace(1);
    advance_frame(&mut f, 150);
    let (size, pixels) = render_host(&mut f, false);
    assert!(marker_bounds(size, &pixels, 0).is_some());
    assert!(
        marker_bounds(size, &pixels, 1).is_some(),
        "neighbor workspace turns into view on a single output"
    );
    f.niri_complete_animations();
    assert_eq!(
        f.niri().layout.carousel_workspace_selected(&host),
        Some(ids[1])
    );
    assert_eq!(
        f.niri()
            .layout
            .monitor_for_output(&host)
            .unwrap()
            .active_workspace_ref()
            .id(),
        active,
        "preview does not activate the workspace"
    );
    for _ in 1..ids.len() {
        f.niri().layout.carousel_rotate_workspace(1);
        f.niri_complete_animations();
    }
    assert_eq!(
        f.niri().layout.carousel_workspace_selected(&host),
        Some(active)
    );
    let before = f.niri().layout.carousel_workspace_rotation(&host);
    f.niri().layout.carousel_rotate_workspace(1);
    advance_frame(&mut f, 150);
    let during = f.niri().layout.carousel_workspace_rotation(&host);
    assert!(
        before < during && during < before + 1.,
        "wrap keeps moving forward"
    );
    render_host(&mut f, false);
    f.niri_complete_animations();
    assert!(f.niri_state().confirm_carousel_focus_jump(None));
    assert_eq!(
        f.niri()
            .layout
            .monitor_for_output(&host)
            .unwrap()
            .active_workspace_ref()
            .id(),
        ids[1]
    );
    assert!(!f.niri().layout.is_overview_open());
}

#[test]
fn egl_carousel_rear_workspace_is_visible_and_clickable_at_rest() {
    let mut f = rendered_workspace_rings(1);
    let host = f.niri_output(1);
    let workspaces: Vec<_> = f
        .niri()
        .layout
        .monitor_for_output(&host)
        .unwrap()
        .carousel_workspaces()
        .map(|ws| ws.id())
        .collect();
    f.niri().layout.open_overview();
    f.niri_complete_animations();
    let (size, pixels) = render_host(&mut f, false);
    for channel in 0..3 {
        assert!(
            marker_bounds(size, &pixels, channel).is_some(),
            "workspace {channel} must be visible at rest"
        );
    }
    let hits = f.niri().output_state[&host].panel_hits.borrow().clone();
    assert_eq!(
        hits.len(),
        workspaces.len(),
        "including the empty workspace"
    );
    // Pick an actual blue rear-window pixel, respecting the same near-first
    // occlusion order as input. A submitted but hidden rear quad is insufficient.
    let point = pixels
        .chunks_exact(4)
        .enumerate()
        .find_map(|(i, p)| {
            if p[2] <= 100 || p[0] >= 50 || p[1] >= 50 {
                return None;
            }
            let point = (
                (i as i32 % size.w) as f64 + 0.5,
                (i as i32 / size.w) as f64 + 0.5,
            );
            let hit = hits.iter().find(|hit| hit.quad.uv(point).is_some())?;
            (hit.workspace == workspaces[2]).then_some(point)
        })
        .expect("blue rear workspace has visible clickable pixels");
    f.niri_state().move_cursor(point.into());
    let id = f.state.clients[0].id;
    f.client(id).state.virtual_pointer().button(
        0,
        0x110,
        wayland_client::protocol::wl_pointer::ButtonState::Pressed,
    );
    f.double_roundtrip(id);
    f.niri_complete_animations();
    assert_eq!(
        f.niri().layout.carousel_workspace_selected(&host),
        Some(workspaces[2])
    );
    assert!(
        f.niri().layout.is_overview_open(),
        "rear click turns the ring first"
    );
    assert_eq!(
        f.niri()
            .layout
            .monitor_for_output(&host)
            .unwrap()
            .active_workspace_ref()
            .id(),
        workspaces[0]
    );
    assert!(f.niri_state().confirm_carousel_focus_jump(None));
    assert_eq!(
        f.niri()
            .layout
            .monitor_for_output(&host)
            .unwrap()
            .active_workspace_ref()
            .id(),
        workspaces[2]
    );
}

#[test]
fn egl_carousel_drag_orbits_without_selecting_and_retains_angle() {
    use wayland_client::protocol::wl_pointer::ButtonState;
    let mut f = rendered_workspace_rings(1);
    let host = f.niri_output(1);
    let active = f
        .niri()
        .layout
        .monitor_for_output(&host)
        .unwrap()
        .active_workspace_ref()
        .id();
    f.niri().layout.open_overview();
    f.niri_complete_animations();
    for _ in 0..4 {
        render_host(&mut f, false);
    }
    let generation = workspace_source(&mut f, &host).source.borrow().generation;
    let client = f.state.clients[0].id;
    let pointer = f.client(client).state.virtual_pointer();
    pointer.button(0, 0x111, ButtonState::Pressed);
    f.double_roundtrip(client);
    assert!(f.niri().seat.get_pointer().unwrap().is_grabbed());
    // Absolute input (e.g. a VM tablet) tilts the whole camera below the ring.
    pointer.motion_absolute(10, 480, 80, 960, 640);
    pointer.frame();
    f.double_roundtrip(client);
    assert!(f.niri().carousel_camera_elevation(&host) < -30_f64.to_radians());
    render_host(&mut f, false);
    // Relative mouse motion keeps working at the screen edge, without applying
    // the accompanying absolute motion a second time.
    pointer.motion(20, -300., 640.);
    pointer.frame();
    f.double_roundtrip(client);
    assert_eq!(
        f.niri().carousel_camera_elevation(&host),
        crate::layout::carousel::MAX_ELEVATION
    );
    assert!((f.niri().layout.carousel_workspace_rotation(&host) - 1.).abs() < 1e-6);
    render_host(&mut f, false);
    assert_eq!(
        workspace_source(&mut f, &host).source.borrow().generation,
        generation
    );
    pointer.button(30, 0x111, ButtonState::Released);
    pointer.frame();
    f.double_roundtrip(client);
    assert!(!f.niri().seat.get_pointer().unwrap().is_grabbed());
    pointer.motion_absolute(40, 480, 320, 960, 640);
    pointer.frame();
    f.double_roundtrip(client);
    assert_eq!(
        f.niri().carousel_camera_elevation(&host),
        crate::layout::carousel::MAX_ELEVATION
    );
    assert!(f.niri().layout.is_overview_open());
    assert_eq!(
        f.niri()
            .layout
            .monitor_for_output(&host)
            .unwrap()
            .active_workspace_ref()
            .id(),
        active
    );
    f.niri().layout.close_overview();
    f.niri_complete_animations();
    f.niri().layout.open_overview();
    f.niri_complete_animations();
    assert!(
        (f.niri().carousel_camera_elevation(&host) - crate::layout::carousel::DEFAULT_ELEVATION)
            .abs()
            < 1e-6
    );
    // Closing during a second drag releases its grab on the next event.
    pointer.button(50, 0x111, ButtonState::Pressed);
    f.double_roundtrip(client);
    assert!(f.niri().seat.get_pointer().unwrap().is_grabbed());
    f.niri().layout.close_overview();
    pointer.motion(60, 0., 10.);
    pointer.frame();
    f.double_roundtrip(client);
    assert!(!f.niri().seat.get_pointer().unwrap().is_grabbed());
    pointer.button(70, 0x111, ButtonState::Released);
    f.double_roundtrip(client);
}

#[test]
fn egl_carousel_hover_spans_eye_level_and_right_bind_wins() {
    let mut f = rendered_setup(1, false, 60.);
    let host = f.niri_output(1);
    f.niri().layout.open_overview();
    f.niri_complete_animations();
    f.niri_state().move_cursor((480., 0.).into());
    assert!((f.niri().carousel_camera_elevation(&host).to_degrees() + 40.).abs() < 1e-6);
    f.niri_state().move_cursor((480., 639.).into());
    assert!(f.niri().carousel_camera_elevation(&host).to_degrees() > 79.);
    let config = Config::parse_mem(
        r#"
        overview { zoom-presets 0.5 0.35 0.22; consolidated-carousel {}; }
        binds { MouseRight { overview-zoom-out; }; }
    "#,
    )
    .unwrap();
    f.niri_state().reload_config(Ok(config));
    f.niri_state().move_cursor((480., 320.).into());
    let client = f.state.clients[0].id;
    let pointer = f.client(client).state.virtual_pointer();
    pointer.button(
        0,
        0x111,
        wayland_client::protocol::wl_pointer::ButtonState::Pressed,
    );
    f.double_roundtrip(client);
    f.niri_complete_animations();
    assert!(
        !f.niri().seat.get_pointer().unwrap().is_grabbed(),
        "configured binding wins over orbit drag"
    );
    assert!(f.niri().layout.overview_zoom() < 0.5);
    pointer.button(
        1,
        0x111,
        wayland_client::protocol::wl_pointer::ButtonState::Released,
    );
    f.double_roundtrip(client);
}

#[test]
fn egl_carousel_steep_camera_pixels_match_picking() {
    for angle in [-70_f64, 70.] {
        let mut f = rendered_workspace_rings(1);
        let host = f.niri_output(1);
        f.niri().layout.open_overview();
        f.niri_complete_animations();
        f.niri()
            .layout
            .set_carousel_camera_elevation(angle.to_radians());
        let (size, pixels) = render_host(&mut f, false);
        let hits = f.niri().output_state[&host].panel_hits.borrow().clone();
        let target = f
            .niri()
            .layout
            .monitor_for_output(&host)
            .unwrap()
            .carousel_workspaces()
            .nth(2)
            .unwrap()
            .id();
        let (x, y, w, h) = marker_bounds(size, &pixels, 2)
            .expect("rear window remains visible from above and below");
        let point = ((x + w / 2) as f64 + 0.5, (y + h / 2) as f64 + 0.5);
        let (hit, uv) = hits
            .iter()
            .find_map(|hit| hit.quad.uv(point).map(|uv| (hit, uv)))
            .unwrap();
        assert_eq!(
            hit.workspace, target,
            "visible rear window wins the actual hit order"
        );
        assert!(f
            .niri()
            .layout
            .monitor_for_output(&host)
            .unwrap()
            .window_under_in_workspace(target, (uv.0 * hit.view.w, uv.1 * hit.view.h).into())
            .is_some());
        f.niri_state().move_cursor(point.into());
        let client = f.state.clients[0].id;
        f.client(client).state.virtual_pointer().button(
            0,
            0x110,
            wayland_client::protocol::wl_pointer::ButtonState::Pressed,
        );
        f.double_roundtrip(client);
        assert_eq!(
            f.niri().layout.carousel_workspace_selected(&host),
            Some(target)
        );
        assert!(f.niri().layout.is_overview_open());
    }
}

#[test]
fn egl_carousel_zoom_reveals_independent_output_rings() {
    let mut f = rendered_workspace_rings(2);
    let host = f.niri_output(1);
    let remote = f.niri_output(2);
    let remote_active = f
        .niri()
        .layout
        .monitor_for_output(&remote)
        .unwrap()
        .active_workspace_ref()
        .id();
    f.niri().layout.open_overview();
    f.niri_complete_animations();
    render_host(&mut f, false);
    assert!(f.niri().output_state[&host]
        .panel_hits
        .borrow()
        .iter()
        .all(|hit| hit.source == host));
    f.niri().layout.carousel_rotate_workspace(1);
    f.niri_complete_animations();
    let host_selection = f.niri().layout.carousel_workspace_selected(&host);
    f.niri()
        .layout
        .monitor_for_output_mut(&host)
        .unwrap()
        .set_zoom_target_no_anim(0.22);
    render_host(&mut f, false);
    let hits = f.niri().output_state[&host].panel_hits.borrow().clone();
    assert!(hits.iter().any(|hit| hit.source == host));
    assert!(hits.iter().any(|hit| hit.source == remote));
    let face = hits
        .iter()
        .find(|hit| hit.source == remote && hit.workspace == remote_active)
        .unwrap();
    let point = face
        .quad
        .corners
        .iter()
        .fold((0., 0.), |(x, y), p| (x + p[0] / 4., y + p[1] / 4.));
    f.niri_state().move_cursor(point.into());
    let client = f.state.clients[0].id;
    f.client(client).state.virtual_pointer().button(
        0,
        0x110,
        wayland_client::protocol::wl_pointer::ButtonState::Pressed,
    );
    f.double_roundtrip(client);
    f.niri_complete_animations();
    assert_eq!(
        f.niri().layout.carousel_selected_output(),
        Some(remote.clone())
    );
    assert_eq!(f.niri().layout.active_output(), Some(&host));
    assert_eq!(
        f.niri().layout.carousel_reveal(),
        0.,
        "choosing another ring brings it into the first zoom stage"
    );
    f.niri().layout.carousel_rotate_workspace(1);
    f.niri_complete_animations();
    assert_eq!(
        f.niri().layout.carousel_workspace_selected(&host),
        host_selection
    );
    assert_ne!(
        f.niri().layout.carousel_workspace_selected(&remote),
        Some(remote_active)
    );
    assert_eq!(
        f.niri()
            .layout
            .monitor_for_output(&remote)
            .unwrap()
            .active_workspace_ref()
            .id(),
        remote_active
    );
}

// Suspension must account for indirect rendering and outputs without scanout.
fn update_scanout_from_render(f: &mut Fixture, output: &smithay::output::Output) {
    use smithay::backend::renderer::damage::OutputDamageTracker;

    use crate::render_helpers::{RenderCtx, RenderTarget};
    let state = f.niri_state();
    state.niri.layout.update_render_elements(None);
    let states = state
        .backend
        .with_primary_renderer(|renderer| {
            let elements = state.niri.render_to_vec(
                RenderCtx {
                    renderer,
                    target: RenderTarget::Output,
                    xray: None,
                    shader_time: 0.,
                },
                output,
                false,
            );
            let elements: Vec<_> = elements.into_iter().rev().collect();
            OutputDamageTracker::from_output(output)
                .damage_output(0, &elements)
                .unwrap()
                .1
        })
        .unwrap();
    state.niri.update_primary_scanout_output(output, &states);
    state.refresh_and_flush_clients();
}

#[test]
fn egl_carousel_visible_window_must_not_suspend() {
    let mut f = rendered_setup(1, false, 0.);
    let output = f.niri_output(1);
    update_scanout_from_render(&mut f, &output);

    f.niri().layout.open_overview();
    f.niri_complete_animations();
    let (size, pixels) = render_host(&mut f, false);
    assert!(
        marker_bounds(size, &pixels, 0).is_some(),
        "window is visibly rendered in carousel"
    );
    update_scanout_from_render(&mut f, &output);
    std::thread::sleep(std::time::Duration::from_millis(3100));
    let client = f.state.clients[0].id;
    f.double_roundtrip(client);
    let state = f.niri_state();
    let mapped = state
        .niri
        .layout
        .windows_for_output(&output)
        .next()
        .unwrap();
    let surface = mapped.toplevel().wl_surface();
    let suspended = smithay::wayland::compositor::with_states(surface, |states| {
        let attrs = states
            .data_map
            .get::<smithay::wayland::shell::xdg::XdgToplevelSurfaceData>()
            .unwrap()
            .lock()
            .unwrap();
        attrs.current_server_state().states.contains(
            smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State::Suspended)
    });
    assert!(
        !suspended,
        "carousel visibly displays this window, but received Suspended"
    );
}

#[test]
fn virtual_output_visible_window_must_not_suspend() {
    use smithay::reexports::wayland_protocols::xdg::shell::client::xdg_toplevel;
    let mut f = Fixture::new();
    f.add_output(1, (960, 640));
    let client = f.add_client();
    let window = f.client(client).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(client);
    let window = f.client(client).window(&surface);
    window.attach_color_buffer([u32::MAX, 0, 0, u32::MAX]);
    window.set_size(400, 400);
    window.ack_last_and_commit();
    f.double_roundtrip(client);
    f.niri_complete_animations();
    std::thread::sleep(std::time::Duration::from_millis(3100));
    f.double_roundtrip(client);
    let window = f.client(client).window(&surface);
    let last = &window.configures_received.last().unwrap().1;
    assert!(
        !last.states.contains(&xdg_toplevel::State::Suspended),
        "active visible window on a headless output received Suspended: {last:?}"
    );
}

#[test]
fn egl_hidden_window_suspends_and_carousel_resumes_it() {
    use smithay::reexports::wayland_protocols::xdg::shell::client::xdg_toplevel;

    let mut f = rendered_setup(1, false, 0.);
    let client = f.state.clients[0].id;
    let surface = f.state.clients[0].state.windows[0].surface.clone();
    let output = f.niri_output(1);
    f.niri().layout.switch_workspace_down(true);
    f.niri_complete_animations();
    update_scanout_from_render(&mut f, &output);
    std::thread::sleep(std::time::Duration::from_millis(3100));
    f.double_roundtrip(client);
    assert!(f
        .client(client)
        .window(&surface)
        .configures_received
        .last()
        .unwrap()
        .1
        .states
        .contains(&xdg_toplevel::State::Suspended));

    f.niri().layout.open_overview();
    f.niri_complete_animations();
    let (size, pixels) = render_host(&mut f, false);
    assert!(marker_bounds(size, &pixels, 0).is_some());
    update_scanout_from_render(&mut f, &output);
    f.double_roundtrip(client);
    assert!(!f
        .client(client)
        .window(&surface)
        .configures_received
        .last()
        .unwrap()
        .1
        .states
        .contains(&xdg_toplevel::State::Suspended));

    f.niri().layout.close_overview();
    f.niri_complete_animations();
    update_scanout_from_render(&mut f, &output);
    std::thread::sleep(std::time::Duration::from_millis(3100));
    f.double_roundtrip(client);
    assert!(f
        .client(client)
        .window(&surface)
        .configures_received
        .last()
        .unwrap()
        .1
        .states
        .contains(&xdg_toplevel::State::Suspended));

    f.niri().layout.switch_workspace_up(true);
    f.niri_complete_animations();
    f.double_roundtrip(client);
    assert!(!f
        .client(client)
        .window(&surface)
        .configures_received
        .last()
        .unwrap()
        .1
        .states
        .contains(&xdg_toplevel::State::Suspended));
}
