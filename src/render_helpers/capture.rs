use smithay::backend::renderer::gles::{
    ffi, GlesError, GlesFrame, GlesRenderer, GlesTarget, GlesTexture,
};
use smithay::backend::renderer::sync::SyncPoint;
use smithay::backend::renderer::Texture as _;
use smithay::utils::{Physical, Rectangle, Size};

/// Shader coordinates follow the logical output orientation. GL blits
/// operate in native framebuffer coordinates and cannot transpose axes.
pub(super) fn capture_shader_region(
    frame: &mut GlesFrame<'_, '_>,
    dst: Rectangle<i32, Physical>,
    into: &mut GlesTexture,
) -> Result<(), GlesError> {
    use smithay::backend::renderer::{Bind, Frame, FrameContext, Offscreen, Renderer};
    use smithay::utils::Transform;
    let transform = frame.transformation();
    if transform == Transform::Normal {
        return capture_framebuffer_region(frame, dst, into);
    }
    let native = transform.transform_rect_in(dst, &frame.output_size());
    let size = native.size.to_logical(1).to_buffer(1, Transform::Normal);
    let source: GlesTexture = frame.renderer().as_mut().create_buffer(
        into.format().ok_or(GlesError::FramebufferBindingError)?,
        size,
    )?;
    capture_framebuffer_region(frame, native, &source)?;
    let mut guard = frame.renderer();
    let renderer = guard.as_mut();
    let mut target = renderer.bind(into)?;
    let mut pass = renderer.render(&mut target, dst.size, Transform::Normal)?;
    // The source is already in the scene's working space.
    pass.clear_tex_program_override();
    let area = Rectangle::from_size(dst.size);
    pass.render_texture_from_to(
        &source,
        Rectangle::from_size(size.to_f64()),
        area,
        &[area],
        &[area],
        transform.invert(),
        1.,
        None,
        &[],
    )?;
    let _sync = pass.finish()?;
    Ok(())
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
    render_capture(renderer, target, size, false, draw)
}

pub(crate) fn render_pq(
    renderer: &mut GlesRenderer,
    size: Size<i32, Physical>,
    draw: impl FnOnce(&mut GlesRenderer, &mut GlesTarget) -> anyhow::Result<SyncPoint>,
) -> anyhow::Result<Vec<u8>> {
    use smithay::backend::allocator::Fourcc;
    use smithay::backend::renderer::{Bind, ExportMem};
    let format = Fourcc::Abgr2101010;
    let mut texture = super::create_texture(renderer, size, format)?;
    let mut target = renderer.bind(&mut texture)?;
    let _sync = render_capture(renderer, &mut target, size, true, draw)?;
    let mapping = super::copy_framebuffer(renderer, &target, format)?;
    anyhow::ensure!(
        mapping.format() == Some(format),
        "unexpected PQ readback format"
    );
    Ok(renderer.map_texture(&mapping)?.to_vec())
}

fn render_capture(
    renderer: &mut GlesRenderer,
    target: &mut GlesTarget,
    size: Size<i32, Physical>,
    pq: bool,
    draw: impl FnOnce(&mut GlesRenderer, &mut GlesTarget) -> anyhow::Result<SyncPoint>,
) -> anyhow::Result<SyncPoint> {
    use smithay::backend::allocator::Fourcc;
    use smithay::backend::renderer::gles::Uniform;
    use smithay::backend::renderer::{Bind, Color32F, Frame, Offscreen, Renderer};
    use smithay::utils::Transform;

    use super::blend::{begin_linear_capture, set_sdr_capture_blend, FrameBlendState};
    use super::shaders::Shaders;

    fn fallback(
        pq: bool,
        renderer: &mut GlesRenderer,
        target: &mut GlesTarget,
        draw: impl FnOnce(&mut GlesRenderer, &mut GlesTarget) -> anyhow::Result<SyncPoint>,
    ) -> anyhow::Result<SyncPoint> {
        anyhow::ensure!(
            !pq,
            "HDR capture requires FP16 rendering and color conversion"
        );
        draw(renderer, target)
    }
    let Some(reference) = FrameBlendState::capture_reference(renderer) else {
        return fallback(pq, renderer, target, draw);
    };
    let Some(program) = Shaders::get(renderer).texture_hdr.clone() else {
        return fallback(pq, renderer, target, draw);
    };
    let buffer_size = size.to_logical(1).to_buffer(1, Transform::Normal);
    let cached = CaptureScratch::get(renderer).0.take();
    let mut scene = match cached.filter(|tex| tex.size() == buffer_size) {
        Some(tex) => tex,
        None => match renderer.create_buffer(Fourcc::Abgr16161616f, buffer_size) {
            Ok(tex) => tex,
            Err(_) => return fallback(pq, renderer, target, draw),
        },
    };
    let Ok(mut fb) = renderer.bind(&mut scene) else {
        return fallback(pq, renderer, target, draw);
    };
    if pq {
        super::blend::set_frame_blend(renderer, Some(reference), true);
    } else {
        begin_linear_capture(renderer, reference);
    }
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
            Uniform::new("niri_linear", if pq { 9f32 } else { 8f32 }),
            Uniform::new("niri_ref_lum_scale", (reference / 10000.) as f32),
            Uniform::new("niri_icc", 0f32),
            Uniform::new("icc_lut", 1i32),
        ],
    )?;
    let sync = frame.finish()?;
    CaptureScratch::get(renderer).0.set(Some(scene));
    Ok(sync)
}
