//! Convert ICC-tagged surfaces into sRGB, then calibrate the final SDR display.
//! Captures share the source conversion but skip the device transform.
use std::path::Path;

use anyhow::{ensure, Result};
use lcms2::{
    ColorSpaceSignature, Intent, PixelFormat, Profile, ProfileClassSignature, Tag, TagSignature,
    Transform as CmsTransform,
};
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::{Element, Id, Kind, RenderElement};
use smithay::backend::renderer::gles::{GlesError, GlesFrame, GlesRenderer, GlesTexture, Uniform};
use smithay::backend::renderer::utils::CommitCounter;
use smithay::backend::renderer::{Frame as _, FrameContext as _, ImportMem, Offscreen};
use smithay::output::Output;
use smithay::utils::user_data::UserDataMap;
use smithay::utils::{Buffer, Logical, Physical, Rectangle, Scale, Transform};

use super::capture;
use super::renderer::AsGlesFrame as _;
use super::shader_element::ShaderRenderElement;
use super::shaders::{ProgramType, Shaders};
use crate::backend::tty::{TtyFrame, TtyRenderer, TtyRendererError};
use crate::utils::{expand_home, output_size};

const N: usize = 33;

fn display_lut(data: &[u8]) -> Result<Vec<u8>> {
    let display = Profile::new_icc(data)?;
    ensure!(
        display.device_class() == ProfileClassSignature::DisplayClass
            && display.color_space() == ColorSpaceSignature::RgbData,
        "expected an RGB display profile"
    );
    build_lut(&Profile::new_srgb(), &display, Intent::RelativeColorimetric)
}

pub fn source_lut(data: &[u8]) -> Result<Vec<u8>> {
    ensure!(matches!(data.get(8), Some(2 | 4)), "expected ICC v2 or v4");
    let source = Profile::new_icc(data)?;
    ensure!(
        matches!(
            source.device_class(),
            ProfileClassSignature::DisplayClass | ProfileClassSignature::ColorSpaceClass
        ) && source.color_space() == ColorSpaceSignature::RgbData,
        "expected an RGB profile"
    );
    build_lut(&source, &Profile::new_srgb(), Intent::Perceptual)
}

fn build_lut(source: &Profile, display: &Profile, intent: Intent) -> Result<Vec<u8>> {
    let transform = CmsTransform::<[u16; 3], [u16; 3]>::new(
        source,
        PixelFormat::RGB_16,
        display,
        PixelFormat::RGB_16,
        intent,
    )?;
    // Each row packs N blue slices side by side. Keep the layout in sync with lut.frag.
    let mut pixels: Vec<_> = (0..N * N * N)
        .map(|i| {
            [i % N, i / (N * N), i / N % N].map(|c| ((c * 65535 + (N - 1) / 2) / (N - 1)) as u16)
        })
        .collect();
    transform.transform_in_place(&mut pixels);
    if let Tag::VcgtCurves(curves) = display.read_tag(TagSignature::VcgtTag) {
        for pixel in &mut pixels {
            for (channel, curve) in pixel.iter_mut().zip(curves.iter()) {
                *channel = curve.eval(*channel);
            }
        }
    }
    let mut bytes = Vec::with_capacity(pixels.len() * 8);
    for shift in [8, 0] {
        for pixel in &pixels {
            bytes.extend(pixel.map(|v| (v >> shift) as u8));
            bytes.push(255);
        }
    }
    Ok(bytes)
}

#[derive(Debug, Default)]
pub struct OutputProfile {
    path: Option<String>,
    active: Option<(Id, GlesTexture)>,
}

impl OutputProfile {
    fn load(renderer: &mut GlesRenderer, path: &Path) -> Result<GlesTexture> {
        ensure!(
            Shaders::get(renderer).icc.is_some(),
            "ICC shader unavailable"
        );
        let expanded = expand_home(path)?;
        let data = std::fs::read(expanded.as_deref().unwrap_or(path))?;
        let lut = display_lut(&data)?;
        Ok(renderer.import_memory(
            &lut,
            Fourcc::Abgr8888,
            ((N * N) as i32, (N * 2) as i32).into(),
            false,
        )?)
    }

    pub fn element(
        &mut self,
        renderer: &mut GlesRenderer,
        output: &Output,
        path: Option<String>,
        hdr: bool,
    ) -> Option<IccElement> {
        if self.path != path {
            self.path = path;
            self.active =
                self.path
                    .as_deref()
                    .and_then(|path| match Self::load(renderer, Path::new(path)) {
                        Ok(tex) => Some((Id::new(), tex)),
                        Err(err) => {
                            warn!(
                                "cannot apply ICC profile {path:?} to {}: {err:#}",
                                output.name()
                            );
                            None
                        }
                    });
        }
        if hdr {
            return None;
        }
        let (id, lut) = self.active.as_ref()?;
        Some(IccElement {
            id: id.clone(),
            lut: lut.clone(),
            area: Rectangle::from_size(output_size(output)),
        })
    }
}

#[derive(Debug, Clone)]
pub struct IccElement {
    id: Id,
    lut: GlesTexture,
    area: Rectangle<f64, Logical>,
}

impl Element for IccElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        CommitCounter::default()
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        let size = self.area.size.to_buffer(1., Transform::Normal);
        Rectangle::from_size(size)
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.area.to_physical_precise_round(scale)
    }

    // Leave opaque regions empty so the scene below is rendered before the lookup.
}

impl RenderElement<GlesRenderer> for IccElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        _src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        let size = frame.transformation().transform_size(dst.size);
        let capture = {
            let mut guard = frame.renderer();
            guard.as_mut().create_buffer(
                Fourcc::Abgr8888,
                size.to_logical(1).to_buffer(1, Transform::Normal),
            )?
        };
        capture::capture_framebuffer_region(frame, Rectangle::from_size(size), &capture)?;
        let shader = ShaderRenderElement::new(
            ProgramType::Icc,
            self.area.size,
            None,
            1.,
            1.,
            vec![Uniform::new("screen_size", (size.w as f32, size.h as f32))].into(),
            [
                ("screen_tex".into(), capture),
                ("icc_lut".into(), self.lut.clone()),
            ]
            .into(),
            Kind::Unspecified,
        );
        RenderElement::<GlesRenderer>::draw(
            &shader,
            frame,
            Rectangle::from_size((1., 1.).into()),
            dst,
            damage,
            &[],
            None,
        )
    }
}

impl<'render> RenderElement<TtyRenderer<'render>> for IccElement {
    fn draw(
        &self,
        frame: &mut TtyFrame<'_, '_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), TtyRendererError<'render>> {
        let gles_frame = frame.as_gles_frame();
        RenderElement::<GlesRenderer>::draw(
            self,
            gles_frame,
            src,
            dst,
            damage,
            opaque_regions,
            cache,
        )?;
        Ok(())
    }
}

/// Resize animations keep a bare texture after the original surface is gone.
/// Bake its source conversion into that texture, independent of the destination monitor.
pub(super) fn snapshot(
    renderer: &mut GlesRenderer,
    texture: &GlesTexture,
    lut: std::sync::Arc<[u8]>,
) -> Result<GlesTexture> {
    use super::blend::{ContentColor, FrameBlendState};
    use smithay::backend::renderer::{Bind, Color32F, Frame, Renderer, Texture};

    let program = Shaders::get(renderer)
        .texture_hdr
        .clone()
        .ok_or_else(|| anyhow::anyhow!("ICC texture program unavailable"))?;
    let size = texture.size();
    let area = Rectangle::from_size(size.to_logical(1, Transform::Normal).to_physical(1));
    let mut target: GlesTexture = renderer.create_buffer(Fourcc::Abgr8888, size)?;
    let mut fb = renderer.bind(&mut target)?;
    let mut frame = renderer.render(&mut fb, area.size, Transform::Normal)?;
    frame.clear(Color32F::TRANSPARENT, &[area])?;
    let content = ContentColor::Icc(lut);
    content.bind_icc(&mut frame)?;
    let mut uniforms = FrameBlendState::uniforms_for_blend_space(&frame).to_vec();
    uniforms.extend(content.icc_uniforms());
    let result = frame.render_texture_from_to(
        texture,
        Rectangle::from_size(size.to_f64()),
        area,
        &[area],
        &[],
        Transform::Normal,
        1.,
        Some(&program),
        &uniforms,
    );
    content.unbind_icc(&mut frame)?;
    result?;
    let _ = frame.finish()?;
    drop(fb);
    Ok(target)
}

// Cache uploads per EGL context without keeping destroyed descriptions alive.
type SourceTextures = std::cell::RefCell<Vec<(std::sync::Weak<[u8]>, GlesTexture)>>;

impl super::blend::ContentColor {
    pub(super) fn icc_uniforms(&self) -> [Uniform<'static>; 2] {
        [
            Uniform::new("icc_lut", 1i32),
            Uniform::new(
                "niri_icc",
                if matches!(self, Self::Icc(_)) {
                    1f32
                } else {
                    0f32
                },
            ),
        ]
    }

    pub(super) fn bind_icc(&self, frame: &mut GlesFrame) -> Result<(), GlesError> {
        let Self::Icc(lut) = self else { return Ok(()) };
        let key = std::sync::Arc::downgrade(lut);
        let data = frame.egl_context().user_data();
        data.insert_if_missing(SourceTextures::default);
        let cached = {
            let mut entries = data.get::<SourceTextures>().unwrap().borrow_mut();
            entries.retain(|(k, _)| k.strong_count() > 0);
            entries
                .iter()
                .find(|(k, _)| k.ptr_eq(&key))
                .map(|(_, v)| v.clone())
        };
        let texture = if let Some(texture) = cached {
            texture
        } else {
            let texture = frame.renderer().as_mut().import_memory(
                lut,
                Fourcc::Abgr8888,
                ((N * N) as i32, (N * 2) as i32).into(),
                false,
            )?;
            frame
                .egl_context()
                .user_data()
                .get::<SourceTextures>()
                .unwrap()
                .borrow_mut()
                .push((key, texture.clone()));
            texture
        };
        frame.with_context(|gl| unsafe {
            super::aux_texture::bind(
                gl,
                1,
                texture.tex_id(),
                smithay::backend::renderer::gles::ffi::CLAMP_TO_EDGE,
            )
        })
    }

    pub(super) fn unbind_icc(&self, frame: &mut GlesFrame) -> Result<(), GlesError> {
        if matches!(self, Self::Icc(_)) {
            frame.with_context(|gl| unsafe { super::aux_texture::unbind(gl, 1) })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icc_identity_lattice() {
        let data = Profile::new_srgb().icc().unwrap();
        for bytes in [display_lut(&data).unwrap(), source_lut(&data).unwrap()] {
            assert_eq!(bytes.len(), N * N * N * 8);
            for (i, expected) in [
                (0, [0, 0, 0]),
                (32, [255, 0, 0]),
                (32 * N, [0, 0, 255]),
                (32 * N * N, [0, 255, 0]),
                (N * N * N - 1, [255; 3]),
            ] {
                assert_eq!(bytes[i * 4..i * 4 + 3], expected);
            }
        }
    }

    #[test]
    fn icc_v2_calibration_only_affects_the_display() {
        let mut profile = Profile::new_srgb();
        profile.set_version(2.4);
        let curve = lcms2::ToneCurve::new(2.);
        profile.write_tag(
            TagSignature::VcgtTag,
            Tag::VcgtCurves([&curve, &curve, &curve]),
        );
        let data = profile.icc().unwrap();
        let midpoint = N * N * N / 2 * 4;
        assert!(display_lut(&data).unwrap()[midpoint].abs_diff(64) <= 1);
        assert!(source_lut(&data).unwrap()[midpoint].abs_diff(128) <= 1);
    }

    #[test]
    fn icc_bad_profiles() {
        assert!(source_lut(b"").is_err());
        assert!(display_lut(b"bad").is_err());
        let mut data = Profile::new_srgb().icc().unwrap();
        data[8] = 3;
        assert!(source_lut(&data).is_err());
    }
}

#[test]
fn icc_gpu_lookup() {
    use smithay::backend::egl::native::EGLSurfacelessDisplay;
    use smithay::backend::egl::{EGLContext, EGLDisplay};
    use smithay::backend::renderer::damage::OutputDamageTracker;
    use smithay::backend::renderer::{Bind, Color32F, ExportMem};

    let mut renderer = unsafe {
        let display = EGLDisplay::new(EGLSurfacelessDisplay).unwrap();
        GlesRenderer::new(EGLContext::new(&display).unwrap()).unwrap()
    };
    super::resources::init(&mut renderer);
    super::shaders::init(&mut renderer);
    let shaders = Shaders::get(&mut renderer);
    assert!(shaders.icc.is_some());
    assert!(shaders.texture_hdr.is_some());
    assert!(shaders.clipped_surface.is_some());
    assert!(shaders.postprocess_and_clip.is_some());

    // Swap red and blue so a missing shader cannot pass as an identity transform.
    let mut bytes = display_lut(&Profile::new_srgb().icc().unwrap()).unwrap();
    for pixel in bytes.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let lut = renderer
        .import_memory(
            &bytes,
            Fourcc::Abgr8888,
            ((N * N) as i32, (2 * N) as i32).into(),
            false,
        )
        .unwrap();
    // Exercise the texture program used for tagged surfaces with premultiplied alpha.
    {
        use super::blend::FrameBlendState;

        FrameBlendState::init(&mut renderer);
        let tex = renderer
            .import_memory(&[25, 50, 100, 125], Fourcc::Abgr8888, (1, 1).into(), false)
            .unwrap();
        let mut target = snapshot(&mut renderer, &tex, bytes.into()).unwrap();
        let fb = renderer.bind(&mut target).unwrap();
        let mapping = renderer
            .copy_framebuffer(&fb, Rectangle::from_size((1, 1).into()), Fourcc::Abgr8888)
            .unwrap();
        drop(fb);
        let pixel = renderer.map_texture(&mapping).unwrap();
        assert!(
            pixel
                .iter()
                .zip([100, 50, 25, 125])
                .all(|(v, e)| v.abs_diff(e) <= 1),
            "{pixel:?}"
        );
    }

    for transform in [Transform::Normal, Transform::_90] {
        let size = (32, 16).into();
        let mut target: GlesTexture = renderer.create_buffer(Fourcc::Abgr8888, size).unwrap();
        let mut tracker = OutputDamageTracker::new((32, 16), 1., transform);
        let mut fb = renderer.bind(&mut target).unwrap();
        let elem = IccElement {
            id: Id::new(),
            lut: lut.clone(),
            area: Rectangle::from_size(transform.transform_size((32., 16.).into())),
        };
        tracker
            .render_output(
                &mut renderer,
                &mut fb,
                0,
                &[elem],
                Color32F::new(0.2, 0.4, 0.8, 1.),
            )
            .unwrap();
        let mapping = renderer
            .copy_framebuffer(&fb, Rectangle::from_size((32, 16).into()), Fourcc::Abgr8888)
            .unwrap();
        drop(fb);
        for pixel in renderer.map_texture(&mapping).unwrap().chunks_exact(4) {
            assert!(
                pixel
                    .iter()
                    .zip([204, 102, 51, 255])
                    .all(|(v, expected)| v.abs_diff(expected) <= 1),
                "{pixel:?}"
            );
        }
    }
}
