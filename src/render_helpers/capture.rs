use smithay::backend::renderer::gles::{
    ffi, GlesError, GlesFrame, GlesRenderer, GlesTarget, GlesTexture,
};
use smithay::backend::renderer::sync::SyncPoint;
use smithay::backend::renderer::Texture as _;
use smithay::utils::{Physical, Rectangle, Size};

/// Shader chains sample in output coordinates, while GL blits read the
/// underlying framebuffer. Normalize the capture once, before any pass or
/// feedback texture consumes it. Normal outputs need only the original blit.
pub(super) fn capture_shader_input(
    frame: &mut GlesFrame<'_, '_>,
    dst: Rectangle<i32, Physical>,
) -> Result<GlesTexture, GlesError> {
    use smithay::backend::renderer::{Bind, Frame, FrameContext, Offscreen, Renderer};
    use smithay::utils::Transform;

    let transform = frame.transformation();
    let src = transform.transform_rect_in(dst, &frame.output_size());
    let format = super::blend::FrameBlendState::intermediate_format(frame.renderer().as_ref());
    let raw_size = src.size.to_logical(1).to_buffer(1, Transform::Normal);
    let raw = frame.renderer().as_mut().create_buffer(format, raw_size)?;
    capture_framebuffer_region(frame, src, &raw)?;
    if transform == Transform::Normal {
        return Ok(raw);
    }

    let mut guard = frame.renderer();
    let renderer = guard.as_mut();
    let mut upright = renderer.create_buffer(
        format,
        dst.size.to_logical(1).to_buffer(1, Transform::Normal),
    )?;
    {
        let mut target = renderer.bind(&mut upright)?;
        let mut copy = renderer.render(&mut target, dst.size, Transform::Normal)?;
        // Preserve the existing blend space and alpha, including HDR highlights.
        copy.clear_tex_program_override();
        let area = Rectangle::from_size(dst.size);
        copy.render_texture_from_to(
            &raw,
            Rectangle::from_size(raw_size.to_f64()),
            area,
            &[area],
            &[area],
            transform.invert(),
            1.,
            None,
            &[],
        )?;
        let _sync = copy.finish()?;
    }
    Ok(upright)
}

/// Blit the `dst` region of the frame's current DRAW framebuffer into `into`.
///
/// Binds a temporary FBO with `into` as `COLOR_ATTACHMENT0`, disables the scissor test,
/// blits the `dst` region into `(0, 0, size)` of `into`, then restores the previous state
/// and deletes the temporary FBO.
pub fn capture_framebuffer_region(
    frame: &mut GlesFrame<'_, '_>,
    dst: Rectangle<i32, Physical>,
    into: &GlesTexture,
) -> Result<(), GlesError> {
    let size = into.size();
    frame.with_context(|gl| unsafe {
        while gl.GetError() != ffi::NO_ERROR {}

        let mut current_fbo = 0i32;
        gl.GetIntegerv(ffi::DRAW_FRAMEBUFFER_BINDING, &mut current_fbo as *mut _);

        // BlitFramebuffer is affected by the scissor test, we don't want that.
        gl.Disable(ffi::SCISSOR_TEST);

        let mut fbo = 0;
        gl.GenFramebuffers(1, &mut fbo as *mut _);
        gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, fbo);

        gl.FramebufferTexture2D(
            ffi::DRAW_FRAMEBUFFER,
            ffi::COLOR_ATTACHMENT0,
            ffi::TEXTURE_2D,
            into.tex_id(),
            0,
        );

        gl.BlitFramebuffer(
            dst.loc.x,
            dst.loc.y,
            dst.loc.x + dst.size.w,
            dst.loc.y + dst.size.h,
            0,
            0,
            size.w,
            size.h,
            ffi::COLOR_BUFFER_BIT,
            ffi::LINEAR,
        );

        // Restore state set by GlesFrame that we just modified.
        gl.BindFramebuffer(ffi::DRAW_FRAMEBUFFER, current_fbo as u32);
        gl.Enable(ffi::SCISSOR_TEST);

        gl.DeleteFramebuffers(1, &mut fbo as *mut _);

        if gl.GetError() != ffi::NO_ERROR {
            Err(GlesError::BlitError)
        } else {
            Ok(())
        }
    })?
}

// Retain one scratch texture per context for repeated screencast frames.
// Take it out while drawing so nested captures cannot alias the active target.
#[derive(Default)]
struct CaptureScratch(std::cell::Cell<Option<GlesTexture>>);

impl CaptureScratch {
    fn get(renderer: &GlesRenderer) -> &Self {
        let data = renderer.egl_context().user_data();
        data.insert_if_missing(Self::default);
        data.get().unwrap()
    }
}

/// Capture targets are redrawn with buffer age zero. Render in native target
/// coordinates and encode once, preserving transparency for window captures.
pub(super) fn render_sdr(
    renderer: &mut GlesRenderer,
    target: &mut GlesTarget,
    size: Size<i32, Physical>,
    draw: impl FnOnce(&mut GlesRenderer, &mut GlesTarget) -> anyhow::Result<SyncPoint>,
) -> anyhow::Result<SyncPoint> {
    use smithay::backend::allocator::Fourcc;
    use smithay::backend::renderer::gles::Uniform;
    use smithay::backend::renderer::{Bind, Color32F, Frame, Offscreen, Renderer};
    use smithay::utils::Transform;

    use super::blend::{begin_linear_capture, set_sdr_capture_blend, FrameBlendState};
    use super::shaders::Shaders;

    let Some(reference) = FrameBlendState::capture_reference(renderer) else {
        return draw(renderer, target);
    };
    let Some(program) = Shaders::get(renderer).texture_hdr.clone() else {
        return draw(renderer, target);
    };
    let buffer_size = size.to_logical(1).to_buffer(1, Transform::Normal);
    let cached = CaptureScratch::get(renderer).0.take();
    let mut scene = match cached.filter(|tex| tex.size() == buffer_size) {
        Some(tex) => tex,
        None => match renderer.create_buffer(Fourcc::Abgr16161616f, buffer_size) {
            Ok(tex) => tex,
            Err(_) => return draw(renderer, target),
        },
    };
    let Ok(mut fb) = renderer.bind(&mut scene) else {
        return draw(renderer, target);
    };
    begin_linear_capture(renderer, reference);
    let result = draw(renderer, &mut fb);
    drop(fb);
    set_sdr_capture_blend(renderer, Some(reference));
    let _sync = result?;

    let area = Rectangle::from_size(size);
    let mut frame = renderer.render(target, size, Transform::Normal)?;
    frame.clear(Color32F::TRANSPARENT, &[area])?;
    frame.render_texture_from_to(
        &scene,
        Rectangle::from_size(buffer_size.to_f64()),
        area,
        &[area],
        &[],
        Transform::Normal,
        1.,
        Some(&program),
        &[
            Uniform::new("niri_hdr_pq", 0f32),
            Uniform::new("niri_linear", 8f32),
            Uniform::new("niri_icc", 0f32),
            Uniform::new("icc_lut", 1i32),
        ],
    )?;
    let sync = frame.finish()?;
    CaptureScratch::get(renderer).0.set(Some(scene));
    Ok(sync)
}

#[test]
fn egl_shader_capture_preserves_output_coordinates() {
    use smithay::backend::allocator::Fourcc;
    use smithay::backend::egl::native::EGLSurfacelessDisplay;
    use smithay::backend::egl::{EGLContext, EGLDisplay};
    use smithay::backend::renderer::{Bind, Color32F, ExportMem, Frame, Offscreen, Renderer};
    use smithay::utils::Transform;

    let mut renderer = unsafe {
        let display = EGLDisplay::new(EGLSurfacelessDisplay).unwrap();
        GlesRenderer::new(EGLContext::new(&display).unwrap()).unwrap()
    };
    super::blend::FrameBlendState::init(&mut renderer);
    let format = Fourcc::Abgr8888;
    let mut target: GlesTexture = renderer.create_buffer(format, (13, 10).into()).unwrap();
    let region = Rectangle::new((2, 3).into(), (6, 4).into());
    for transform in [
        Transform::Normal,
        Transform::_90,
        Transform::_180,
        Transform::_270,
        Transform::Flipped,
        Transform::Flipped90,
        Transform::Flipped180,
        Transform::Flipped270,
    ] {
        let mut fb = renderer.bind(&mut target).unwrap();
        let mut frame = renderer
            .render(&mut fb, (13, 10).into(), transform)
            .unwrap();
        let full = Rectangle::from_size(frame.output_size());
        frame.clear(Color32F::TRANSPARENT, &[full]).unwrap();
        for y in 0..4 {
            for x in 0..6 {
                let rect = Rectangle::new((2 + x, 3 + y).into(), (1, 1).into());
                frame
                    .clear(Color32F::new(x as f32 / 5., y as f32 / 3., 0., 1.), &[rect])
                    .unwrap();
            }
        }
        let mut tex = capture_shader_input(&mut frame, region).unwrap();
        let _sync = frame.finish().unwrap();
        drop(fb);
        let fb = renderer.bind(&mut tex).unwrap();
        let map = renderer
            .copy_framebuffer(&fb, Rectangle::from_size((6, 4).into()), format)
            .unwrap();
        drop(fb);
        for (i, pixel) in renderer
            .map_texture(&map)
            .unwrap()
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
        {
            assert_eq!(
                *pixel,
                [51 * (i % 6) as u8, 85 * (i / 6) as u8, 0, 255],
                "{transform:?} pixel {i}"
            );
        }
    }
}
