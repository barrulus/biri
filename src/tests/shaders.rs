use niri_config::Config;

use super::Fixture;
use crate::render_helpers::shaders::Shaders;

#[test]
fn egl_headless_shaders_startup_and_reload() {
    let config = || {
        Config::parse_mem(
            r#"
        layout {
            focus-ring { shader { source "vec4 ring_color(vec2 p) { return vec4(0.1); }"; }; }
        }
        workspace "rings" {
            layout { border { shader { source "vec4 ring_color(vec2 p) { return vec4(0.2); }"; }; }; }
        }
        global-shader {
            enable true
            source "vec4 global_color(vec3 c) { return vec4(1.0); }"
        }
        region-shader {
            geometry x=0 y=0 width=100 height=100
            source "vec4 global_color(vec3 c) { return vec4(0.1); }"
        }
        window-rule {
            focus-ring { shader { source "vec4 ring_color(vec2 p) { return vec4(0.3); }"; }; }
            shader {
                source "vec4 global_color(vec3 c) { return vec4(0.2); }"
            }
        }
        window-shaders {
            preset "window" {
                source "vec4 global_color(vec3 c) { return vec4(0.3); }"
            }
        }
        output "headless-1" {
            layout { focus-ring { shader { source "vec4 ring_color(vec2 p) { return vec4(0.4); }"; }; }; }
            shader {
                source "vec4 global_color(vec3 c) { return vec4(0.4); }"
            }
        }
        output-shaders {
            preset "output" {
                source "vec4 global_color(vec3 c) { return vec4(0.5); }"
            }
        }
        "#,
        )
        .unwrap()
    };
    let mut f = Fixture::with_config(config());
    let state = f.niri_state();
    let programs = |renderer: &mut smithay::backend::renderer::gles::GlesRenderer| {
        let shaders = Shaders::get(renderer);
        let global = shaders.custom_global_passes.borrow().clone();
        let scoped = shaders.scoped.borrow().clone();
        let decorations = shaders.decorations.borrow().clone();
        (global, scoped, decorations)
    };
    let initial = state.backend.with_primary_renderer(programs).unwrap();
    assert_eq!(initial.0.len(), 1, "global shader must compile at startup");
    assert_eq!(
        initial.1.len(),
        5,
        "all scoped shaders must compile at startup"
    );
    assert!(initial.1.values().all(|chain| chain.len() == 1));
    assert_eq!(
        initial.2.len(),
        4,
        "global, output, workspace and window ring shaders compile at startup"
    );

    // ShaderProgram equality checks identity, so this detects recompilation as well as
    // accidentally adding or dropping programs on an unchanged/unrelated reload.
    state.reload_config(Ok(config()));
    assert_eq!(
        state.backend.with_primary_renderer(programs).unwrap(),
        initial
    );
    let mut changed = config();
    changed.shaders_in_capture = !changed.shaders_in_capture;
    // Changing geometry refreshes the scoped registry but should reuse its programs.
    changed.region_shaders[0].geometry.width = 200.0;
    state.reload_config(Ok(changed));
    assert_eq!(
        state.backend.with_primary_renderer(programs).unwrap(),
        initial
    );

    let mut changed = config();
    changed.global_shader.source =
        Some("vec4 global_color(vec3 c) { return vec4(0.6); }".to_owned());
    state.reload_config(Ok(changed));
    let reloaded = state.backend.with_primary_renderer(programs).unwrap();
    assert_eq!(reloaded.0.len(), 1);
    assert_ne!(reloaded.0, initial.0);
    assert_eq!(reloaded.1, initial.1);

    let mut changed = config();
    changed.layout.focus_ring.shader = Config::parse_mem(
        r#"layout { focus-ring { shader { source "vec4 ring_color(vec2 p) { return vec4(0.8); }"; }; }; }"#,
    ).unwrap().layout.focus_ring.shader;
    state.reload_config(Ok(changed));
    let reloaded = state.backend.with_primary_renderer(programs).unwrap();
    assert_eq!(reloaded.2.len(), 4);
    assert_ne!(reloaded.2, initial.2);

    state.reload_config(Ok(Config::default()));
    let cleared = state.backend.with_primary_renderer(programs).unwrap();
    assert!(cleared.0.is_empty());
    assert!(cleared.1.is_empty());
    assert!(cleared.2.is_empty());
}

#[test]
fn egl_umbriel_shader_collection_compiles() {
    use smithay::backend::egl::native::EGLSurfacelessDisplay;
    use smithay::backend::egl::{EGLContext, EGLDisplay};
    use smithay::backend::renderer::gles::GlesRenderer;

    use crate::render_helpers::shaders;

    let mut renderer = unsafe {
        let display = EGLDisplay::new(EGLSurfacelessDisplay).unwrap();
        GlesRenderer::new(EGLContext::new(&display).unwrap()).unwrap()
    };
    crate::render_helpers::resources::init(&mut renderer);
    shaders::init(&mut renderer);
    assert!(Shaders::get(&mut renderer).drag_physics.is_some());
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/shaders");
    for entry in std::fs::read_dir(root.join("focus-ring")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "frag") {
            continue;
        }
        let config = Config::parse_mem(&format!(
            "layout {{ focus-ring {{ shader {{ path {:?}; draw-inside true; }}; }}; }}",
            path
        ))
        .unwrap();
        shaders::set_decoration_programs(&mut renderer, &config);
        let key = config.layout.focus_ring.shader.unwrap().key().unwrap();
        assert!(
            Shaders::get(&mut renderer)
                .decorations
                .borrow()
                .contains_key(&key),
            "{}",
            path.display()
        );
    }
    for entry in std::fs::read_dir(root.join("window")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "frag") {
            continue;
        }
        let chain = vec![(std::fs::read_to_string(&path).unwrap(), false)];
        shaders::set_scoped_programs(&mut renderer, &[chain]);
        assert_eq!(
            Shaders::get(&mut renderer)
                .scoped
                .borrow()
                .values()
                .filter(|p| !p.is_empty())
                .count(),
            1,
            "{}",
            path.display()
        );
    }
    let paper = Config::parse_mem(include_str!(
        "../../resources/shaders/close/close-paper.kdl"
    ))
    .unwrap();
    shaders::set_custom_open_program(
        &mut renderer,
        paper.animations.window_open.custom_shader.as_deref(),
    );
    shaders::set_custom_close_program(
        &mut renderer,
        paper.animations.window_close.custom_shader.as_deref(),
    );
    assert!(Shaders::get(&mut renderer).custom_open.borrow().is_some());
    assert!(Shaders::get(&mut renderer).custom_close.borrow().is_some());
    for dir in ["focus-ring", "drag", "window", "close"] {
        for entry in std::fs::read_dir(root.join(dir)).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "kdl") {
                let parsed = Config::parse(&path, &std::fs::read_to_string(&path).unwrap());
                assert!(
                    parsed.config.is_ok(),
                    "{}: {:?}",
                    path.display(),
                    parsed.config
                );
            }
        }
    }
}

/// A window shader redrawn only inside the damage must match a fresh full redraw. That holds
/// for per-pixel filters only, so partial redraws are reserved for shaders declared
/// `per-pixel`; anything else must be reshaded whole (fresh element id every frame).
#[test]
fn egl_window_shader_partial_redraw_matches_full_redraw() {
    use smithay::backend::allocator::Fourcc;
    use smithay::backend::egl::native::EGLSurfacelessDisplay;
    use smithay::backend::egl::{EGLContext, EGLDisplay};
    use smithay::backend::renderer::damage::OutputDamageTracker;
    use smithay::backend::renderer::element::memory::{
        MemoryRenderBuffer, MemoryRenderBufferRenderElement,
    };
    use smithay::backend::renderer::element::Kind;
    use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
    use smithay::backend::renderer::{Bind, Color32F, ExportMem, Offscreen};
    use smithay::render_elements;
    use smithay::utils::{Buffer, Rectangle, Size, Transform};

    use crate::render_helpers::scoped_shader_element::{
        ScopedShaderElement, ScopedShaderIdentity, ScopedSource,
    };
    use crate::render_helpers::shaders;

    render_elements! {
        TestElement<=GlesRenderer>;
        Shader=ScopedShaderElement,
        Memory=MemoryRenderBufferRenderElement<GlesRenderer>,
    }

    const W: i32 = 64;
    const H: i32 = 32;

    let mut renderer = unsafe {
        let display = EGLDisplay::new(EGLSurfacelessDisplay).unwrap();
        GlesRenderer::new(EGLContext::new(&display).unwrap()).unwrap()
    };
    crate::render_helpers::resources::init(&mut renderer);
    shaders::init(&mut renderer);

    let invert = vec![(
        "vec4 global_color(vec3 c) { vec4 s = tex2D_screen(c.xy); return vec4(s.a - s.rgb, s.a); }"
            .to_owned(),
        false,
    )];
    let neighbour = vec![(
        "vec4 global_color(vec3 c) { return 0.5 * (tex2D_screen(c.xy - vec2(0.1, 0.0)) + tex2D_screen(c.xy + vec2(0.1, 0.0))); }"
            .to_owned(),
        false,
    )];
    shaders::set_scoped_programs(&mut renderer, &[invert.clone(), neighbour.clone()]);

    // A deterministic pattern with distinct neighbours.
    let fill = |data: &mut [u8], x0: i32, x1: i32, seed: u8| {
        for y in 0..H {
            for x in x0..x1 {
                let i = ((y * W + x) * 4) as usize;
                data[i] = (x as u8).wrapping_mul(7).wrapping_add(seed);
                data[i + 1] = (y as u8).wrapping_mul(13).wrapping_add(seed);
                data[i + 2] = ((x + y) as u8).wrapping_mul(29);
                data[i + 3] = 255;
            }
        }
    };

    let render = |renderer: &mut GlesRenderer,
                  tracker: &mut OutputDamageTracker,
                  target: &mut GlesTexture,
                  age: usize,
                  buffer: &MemoryRenderBuffer,
                  identity: &ScopedShaderIdentity,
                  chain: &Vec<(String, bool)>,
                  partial: bool| {
        let key = shaders::scoped_key(chain);
        let (id, commit) = identity.next(key, partial);
        let shader = ScopedShaderElement::new(
            id,
            Rectangle::from_size((W as f64, H as f64).into()),
            1.,
            0.,
            (0., 0.),
            [0., 0., 1., 1.],
            (W as f32, H as f32),
            key,
            1,
            ScopedSource::Capture,
            Vec::new(),
        )
        .with_commit(commit);
        let memory = MemoryRenderBufferRenderElement::from_buffer(
            renderer,
            (0., 0.),
            buffer,
            None,
            None,
            None,
            Kind::Unspecified,
        )
        .unwrap();
        let elements = [TestElement::from(shader), TestElement::from(memory)];
        let mut fb = renderer.bind(target).unwrap();
        tracker
            .render_output(renderer, &mut fb, age, &elements, Color32F::TRANSPARENT)
            .unwrap();
        let mapping = renderer
            .copy_framebuffer(&fb, Rectangle::from_size((W, H).into()), Fourcc::Abgr8888)
            .unwrap();
        drop(fb);
        renderer.map_texture(&mapping).unwrap().to_vec()
    };

    // Returns how many pixels differ between an incremental update and a fresh full redraw.
    let mut differing = |chain: &Vec<(String, bool)>, partial: bool| -> usize {
        let size: Size<i32, Buffer> = (W, H).into();
        let mut buffer =
            MemoryRenderBuffer::new(Fourcc::Abgr8888, size, 1, Transform::Normal, None);
        buffer
            .render()
            .draw(|data| {
                fill(data, 0, W, 0);
                Ok::<_, ()>(vec![Rectangle::from_size(size)])
            })
            .unwrap();

        let mut target: GlesTexture = renderer.create_buffer(Fourcc::Abgr8888, size).unwrap();
        let mut tracker = OutputDamageTracker::new((W, H), 1., Transform::Normal);
        let identity = ScopedShaderIdentity::default();
        render(
            &mut renderer,
            &mut tracker,
            &mut target,
            0,
            &buffer,
            &identity,
            chain,
            partial,
        );

        // Change an 8-pixel-wide column band of the window.
        buffer
            .render()
            .draw(|data| {
                fill(data, 24, 32, 100);
                Ok::<_, ()>(vec![Rectangle::new((24, 0).into(), (8, H).into())])
            })
            .unwrap();
        let incremental = render(
            &mut renderer,
            &mut tracker,
            &mut target,
            1,
            &buffer,
            &identity,
            chain,
            partial,
        );

        let mut fresh_target: GlesTexture = renderer.create_buffer(Fourcc::Abgr8888, size).unwrap();
        let mut fresh_tracker = OutputDamageTracker::new((W, H), 1., Transform::Normal);
        let full = render(
            &mut renderer,
            &mut fresh_tracker,
            &mut fresh_target,
            0,
            &buffer,
            &ScopedShaderIdentity::default(),
            chain,
            partial,
        );

        incremental
            .chunks(4)
            .zip(full.chunks(4))
            .filter(|(a, b)| a.iter().zip(b.iter()).any(|(x, y)| x.abs_diff(*y) > 1))
            .count()
    };

    // Per-pixel filter redrawn partially: exact.
    assert_eq!(differing(&invert, true), 0);
    // Neighbour-sampling shader, not declared per-pixel: reshaded whole, exact.
    assert_eq!(differing(&neighbour, false), 0);
    // The hazard this guards against: the same shader wrongly redrawn partially is stale.
    assert_ne!(differing(&neighbour, true), 0);
}
