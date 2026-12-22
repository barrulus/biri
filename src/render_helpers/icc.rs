//! Convert ICC-tagged surfaces into Rec.2020, then calibrate the final SDR display.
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
use smithay::backend::renderer::{
    Frame as _, FrameContext as _, ImportMem, Offscreen, Texture as _,
};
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

// A gamma shaper gives the 33-cube enough samples near black. The shaders
// decode it before blending and apply its inverse before the display lookup.
fn working_profile() -> Result<Profile> {
    use lcms2::{CIExyY, CIExyYTRIPLE, ToneCurve};
    let xy = |x, y| CIExyY { x, y, Y: 1. };
    let primaries = CIExyYTRIPLE {
        Red: xy(0.708, 0.292),
        Green: xy(0.170, 0.797),
        Blue: xy(0.131, 0.046),
    };
    let curve = ToneCurve::new(2.2);
    Ok(Profile::new_rgb(
        &xy(0.3127, 0.3290),
        &primaries,
        &[&curve; 3],
    )?)
}

fn display_lut(data: &[u8], wide: bool) -> Result<Vec<u8>> {
    let display = Profile::new_icc(data)?;
    ensure!(
        display.device_class() == ProfileClassSignature::DisplayClass
            && display.color_space() == ColorSpaceSignature::RgbData,
        "expected an RGB display profile"
    );
    let input = if wide {
        working_profile()?
    } else {
        Profile::new_srgb()
    };
    build_lut(&input, &display, Intent::RelativeColorimetric)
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
    build_lut(&source, &working_profile()?, Intent::RelativeColorimetric)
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
    active: Option<GlesTexture>,
    scene: Option<GlesTexture>,
    id: Option<Id>,
    failed_size: Option<smithay::utils::Size<i32, Buffer>>,
    wide: bool,
    edid_stem: Option<String>,
    auto_name: Option<String>,
    auto_path: Option<String>,
}

impl OutputProfile {
    pub(crate) fn from_edid(data: Option<&[u8]>) -> Self {
        use pango::glib::{compute_checksum_for_data, ChecksumType};

        // colord names profiles after the entire raw EDID, including extension blocks.
        let edid_stem = data
            .filter(|bytes| !bytes.is_empty())
            .and_then(|bytes| compute_checksum_for_data(ChecksumType::Md5, bytes))
            .map(|digest| format!("edid-{digest}"));
        Self {
            edid_stem,
            ..Self::default()
        }
    }

    fn load(renderer: &mut GlesRenderer, path: &Path, wide: bool) -> Result<GlesTexture> {
        ensure!(
            Shaders::get(renderer).icc.is_some(),
            "ICC shader unavailable"
        );
        let expanded = expand_home(path)?;
        let data = std::fs::read(expanded.as_deref().unwrap_or(path))?;
        let lut = display_lut(&data, wide)?;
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
        name: &niri_config::OutputName,
        path: Option<String>,
        hdr: bool,
        linear: bool,
        levels: f32,
    ) -> Option<IccElement> {
        let path = if path.as_deref() == Some("auto") {
            let key = name.format_make_model_serial_or_connector();
            if self.auto_name.as_ref() != Some(&key) {
                self.auto_path = auto_profile(&key, &name.connector, self.edid_stem.as_deref());
                self.auto_name = Some(key);
            }
            self.auto_path.clone()
        } else {
            self.auto_name = None;
            path
        };
        let size = output
            .current_mode()?
            .size
            .to_logical(1)
            .to_buffer(1, Transform::Normal);
        if self.scene.as_ref().is_some_and(|tex| tex.size() != size) || !linear {
            self.scene = None;
        }
        // Avoid retrying every frame, but a smaller mode may fit even when
        // the previous FP16 allocation failed. Re-enabling also retries.
        if !linear || self.failed_size != Some(size) {
            self.failed_size = None;
        }
        if linear
            && self.failed_size.is_none()
            && Shaders::get(renderer).texture_hdr.is_some()
            && Shaders::get(renderer).icc.is_some()
        {
            let result = (|| -> Result<()> {
                if self.scene.is_none() {
                    self.scene = Some(renderer.create_buffer(Fourcc::Abgr16161616f, size)?);
                    self.id = None;
                }
                renderer.stage_scene(self.scene.as_ref().unwrap())?;
                Ok(())
            })();
            if let Err(err) = result {
                warn!("FP16 unavailable on {}: {err:#}", output.name());
                self.failed_size = Some(size);
                self.scene = None;
            }
        }
        let wide = self.scene.is_some();
        if self.path != path || self.wide != wide {
            self.id = None;
            self.wide = wide;
            self.path = path;
            self.active = self.path.as_deref().and_then(|path| {
                Self::load(renderer, Path::new(path), wide)
                    .map_err(|err| {
                        warn!(
                            "cannot apply ICC profile {path:?} to {}: {err:#}",
                            output.name()
                        );
                    })
                    .ok()
            });
        }
        let lut = if hdr { None } else { self.active.clone() };
        if !wide && lut.is_none() {
            return None;
        }
        Some(IccElement {
            id: self.id.get_or_insert_with(Id::new).clone(),
            lut,
            scene: self.scene.clone(),
            hdr,
            levels,
            area: Rectangle::from_size(output_size(output)),
        })
    }
}

fn auto_profile(key: &str, connector: &str, edid: Option<&str>) -> Option<String> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            Some(std::path::PathBuf::from(std::env::var_os("HOME")?).join(".local/share"))
        })?;
    match match_profile(&base.join("icc"), key, connector, edid) {
        Some(file) => file.into_os_string().into_string().ok(),
        None => {
            warn!(
                "no ICC profile for {key:?} ({connector}) in {}",
                base.join("icc").display()
            );
            None
        }
    }
}

fn match_profile(
    directory: &Path,
    key: &str,
    connector: &str,
    edid: Option<&str>,
) -> Option<std::path::PathBuf> {
    for stem in [key, connector].into_iter().chain(edid) {
        if stem.contains('/') || stem.is_empty() {
            continue;
        }
        for ext in ["icc", "icm"] {
            let file = directory.join(format!("{stem}.{ext}"));
            if file.is_file() {
                return Some(file);
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct IccElement {
    id: Id,
    lut: Option<GlesTexture>,
    pub scene: Option<GlesTexture>,
    hdr: bool,
    levels: f32,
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
        let capture = if let Some(scene) = &self.scene {
            if !frame.resolve_scene()? {
                return Err(GlesError::FramebufferBindingError);
            }
            scene.clone()
        } else {
            let capture = {
                let mut guard = frame.renderer();
                guard.as_mut().create_buffer(
                    Fourcc::Abgr8888,
                    size.to_logical(1).to_buffer(1, Transform::Normal),
                )?
            };
            capture::capture_framebuffer_region(frame, Rectangle::from_size(size), &capture)?;
            capture
        };
        let mode = if self.scene.is_none() {
            0f32
        } else if self.hdr {
            3.
        } else if self.lut.is_some() {
            2.
        } else {
            1.
        };
        let shader = ShaderRenderElement::new(
            ProgramType::Icc,
            self.area.size,
            None,
            1.,
            1.,
            vec![
                Uniform::new("screen_size", (size.w as f32, size.h as f32)),
                Uniform::new("output_mode", mode),
                Uniform::new("levels", self.levels),
            ]
            .into(),
            [
                ("screen_tex".into(), capture.clone()),
                ("icc_lut".into(), self.lut.clone().unwrap_or(capture)),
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
    content: super::blend::ContentColor,
) -> Result<GlesTexture> {
    use smithay::backend::renderer::{Bind, Color32F, Frame, Renderer, Texture};

    use super::blend::FrameBlendState;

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
    content.bind_icc(&mut frame)?;
    let mut uniforms = FrameBlendState::uniforms_for_content(&frame, content.clone()).to_vec();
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
    pub(super) fn icc_uniforms(&self) -> impl Iterator<Item = Uniform<'static>> {
        let gamut = if let Self::Parametric(desc) = self {
            let m = super::primaries::to_rec2020(desc.primaries).unwrap_or_else(|| {
                super::primaries::to_rec2020(
                    smithay::wayland::color::management::ImageDescription::SRGB.primaries,
                )
                .unwrap()
            });
            Some(super::shaders::mat3_uniform("niri_gamut", m))
        } else {
            None
        };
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
        .into_iter()
        .chain(gamut)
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
        for bytes in [
            display_lut(&data, false).unwrap(),
            source_lut(&working_profile().unwrap().icc().unwrap()).unwrap(),
        ] {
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
        assert!(display_lut(&data, false).unwrap()[midpoint].abs_diff(64) <= 1);
        assert!(source_lut(&data).unwrap()[midpoint].abs_diff(127) <= 2);
    }

    #[test]
    fn match_by_identity_before_connector() {
        let dir = xshell::Shell::new().unwrap().create_temp_dir().unwrap();
        let path = dir.path();
        assert_eq!(match_profile(path, "Vendor Panel 42", "DP-1", None), None);
        std::fs::write(path.join("DP-1.icc"), []).unwrap();
        assert_eq!(
            match_profile(path, "../DP-1", "DP-1", None),
            Some(path.join("DP-1.icc"))
        );
        std::fs::write(path.join("Vendor Panel 42.icm"), []).unwrap();
        assert_eq!(
            match_profile(path, "Vendor Panel 42", "DP-1", None),
            Some(path.join("Vendor Panel 42.icm"))
        );
    }

    #[test]
    fn edid_profile_fallback() {
        let dir = xshell::Shell::new().unwrap().create_temp_dir().unwrap();
        let path = dir.path();
        let mut bytes: Vec<u8> = (0..=255).collect();
        let find = |data: Option<&[u8]>| {
            let output = OutputProfile::from_edid(data);
            match_profile(path, "Vendor Panel 42", "DP-1", output.edid_stem.as_deref())
        };
        let icc = path.join("edid-e2c865db4162bed963bfaa9ef6ac18f0.icc");
        let icm = icc.with_extension("icm");
        std::fs::write(&icm, []).unwrap();
        assert_eq!(find(Some(&bytes)), Some(icm));
        std::fs::write(&icc, []).unwrap();
        assert_eq!(find(Some(&bytes)), Some(icc));
        bytes[255] ^= 1;
        assert_eq!(find(Some(&bytes)), None);
        bytes[255] ^= 1;
        assert_eq!(find(None), None);
        assert!(OutputProfile::from_edid(Some(&[])).edid_stem.is_none());
        for name in ["DP-1.icm", "Vendor Panel 42.icc"] {
            let file = path.join(name);
            std::fs::write(&file, []).unwrap();
            assert_eq!(find(Some(&bytes)), Some(file));
        }
    }

    #[test]
    fn icc_bad_profiles() {
        assert!(source_lut(b"").is_err());
        assert!(display_lut(b"bad", false).is_err());
        let mut data = Profile::new_srgb().icc().unwrap();
        data[8] = 3;
        assert!(source_lut(&data).is_err());
    }
}

#[test]
fn egl_icc_gpu_lookup() {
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
    let mut bytes = display_lut(&Profile::new_srgb().icc().unwrap(), false).unwrap();
    for pixel in bytes.as_chunks_mut::<4>().0 {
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
            .import_memory(&[100, 50, 25, 125], Fourcc::Abgr8888, (1, 1).into(), false)
            .unwrap();
        use smithay::wayland::color::management::{
            Chromaticities, ImageDescription, Primaries, PrimariesOption,
        };

        use super::blend::ContentColor;
        let p3 = |named| {
            ContentColor::from_description(Some(ImageDescription {
                primaries: if named {
                    PrimariesOption {
                        named: Some(Primaries::DisplayP3),
                        values: None,
                    }
                } else {
                    PrimariesOption {
                        named: None,
                        values: Some(Chromaticities::from_named(Primaries::DisplayP3)),
                    }
                },
                ..ImageDescription::SRGB
            }))
        };
        let srgb = ContentColor::Icc(
            source_lut(&Profile::new_srgb().icc().unwrap())
                .unwrap()
                .into(),
        );
        // D65 Display P3 (0.8,0.4,0.2) transformed to sRGB, then premultiplied.
        for (content, expected) in [
            (srgb, [100, 50, 25, 125]),
            (p3(true), [107, 46, 15, 125]),
            (p3(false), [107, 46, 15, 125]),
        ] {
            let mut target = snapshot(&mut renderer, &tex, content).unwrap();
            let fb = renderer.bind(&mut target).unwrap();
            let mapping = renderer
                .copy_framebuffer(&fb, Rectangle::from_size((1, 1).into()), Fourcc::Abgr8888)
                .unwrap();
            drop(fb);
            let pixel = renderer.map_texture(&mapping).unwrap();
            assert!(
                pixel.iter().zip(expected).all(|(v, e)| v.abs_diff(e) <= 1),
                "{pixel:?}"
            );
        }
    }

    for transform in [Transform::Normal, Transform::_90] {
        let size = (32, 16).into();
        let mut target: GlesTexture = renderer.create_buffer(Fourcc::Abgr8888, size).unwrap();
        let mut tracker = OutputDamageTracker::new((32, 16), 1., transform);
        let mut fb = renderer.bind(&mut target).unwrap();
        let elem = IccElement {
            id: Id::new(),
            lut: Some(lut.clone()),
            scene: None,
            hdr: false,
            levels: 255.,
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
        for pixel in renderer.map_texture(&mapping).unwrap().as_chunks::<4>().0 {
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

#[test]
fn egl_fp16_scene_resolve() {
    check_scene_resolve(false);
}

#[test]
fn egl_fp16_scene_batched_damage() {
    check_scene_resolve(true);
}

#[cfg(test)]
fn check_scene_resolve(force_batches: bool) {
    use smithay::backend::egl::native::EGLSurfacelessDisplay;
    use smithay::backend::egl::{EGLContext, EGLDisplay};
    use smithay::backend::renderer::{Bind, Color32F, ExportMem, Frame, Renderer};
    use smithay::output::{Mode, PhysicalProperties, Subpixel};

    use super::blend::{set_frame_blend, FrameBlendState};
    use super::scoped_shader_element::{ScopedShaderElement, ScopedSource};

    let mut renderer = unsafe {
        let display = EGLDisplay::new(EGLSurfacelessDisplay).unwrap();
        let context = EGLContext::new(&display).unwrap();
        let mut caps = GlesRenderer::supported_capabilities(&context).unwrap();
        if force_batches {
            caps.retain(|cap| *cap != smithay::backend::renderer::gles::Capability::Instancing);
        }
        GlesRenderer::with_capabilities(context, caps).unwrap()
    };
    super::resources::init(&mut renderer);
    super::shaders::init(&mut renderer);
    FrameBlendState::init(&mut renderer);
    renderer
        .with_context(|gl| unsafe {
            use smithay::backend::renderer::gles::ffi;
            let renderer = gl.GetString(ffi::RENDERER);
            if !renderer.is_null() {
                eprintln!(
                    "FP16 test renderer {:?}",
                    std::ffi::CStr::from_ptr(renderer.cast())
                );
            }
        })
        .unwrap();
    let size = (16, 8).into();

    let name = niri_config::OutputName {
        connector: "DP-1".into(),
        make: None,
        model: None,
        serial: None,
    };
    let output = Output::new(
        name.connector.clone(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: String::new(),
            model: String::new(),
            serial_number: String::new(),
        },
    );
    let mode = Mode {
        size: (16, 8).into(),
        refresh: 60_000,
    };
    let dir = xshell::Shell::new().unwrap().create_temp_dir().unwrap();
    let path = dir.path().join("display.icc");
    let mut profile = Profile::new_srgb();
    let curve = lcms2::ToneCurve::new(2.);
    profile.write_tag(TagSignature::VcgtTag, Tag::VcgtCurves([&curve; 3]));
    std::fs::write(&path, profile.icc().unwrap()).unwrap();
    let path = Some(path.to_str().unwrap().to_owned());
    let bad = Some(dir.path().join("missing.icc").to_str().unwrap().to_owned());
    // Simulate a failed allocation. Keep the SDR calibration in fallback
    // mode, then retry FP16 when switching to the smaller test mode.
    let large = Mode {
        size: (32, 16).into(),
        ..mode
    };
    output.change_current_state(Some(large), None, None, None);
    let edid = std::env::var_os("BIRI_TEST_EDID").map(|file| std::fs::read(file).unwrap());
    let mut calibration = OutputProfile {
        failed_size: Some((32, 16).into()),
        ..OutputProfile::from_edid(edid.as_deref())
    };
    let fallback = calibration
        .element(
            &mut renderer,
            &output,
            &name,
            path.clone(),
            false,
            true,
            255.,
        )
        .unwrap();
    assert!(fallback.scene.is_none());
    assert!(fallback.lut.is_some());
    let mut target: GlesTexture = renderer.create_buffer(Fourcc::Abgr8888, size).unwrap();
    // Half-white encodes to 188 in sRGB. The display curve squares that
    // value to 138, but must be bypassed for HDR and restored afterward.
    let half_white = Color32F::new(0.5, 0.5, 0.5, 0.5);
    let mut cases = vec![
        (None, false, half_white, [188u8; 3]),
        (path.clone(), false, half_white, [138; 3]),
        (path.clone(), true, half_white, [130; 3]),
        (path.clone(), false, half_white, [138; 3]),
        (bad, false, half_white, [188; 3]),
        (path.clone(), false, half_white, [138; 3]),
        (None, false, half_white, [188; 3]),
    ];

    // Compare the entire GPU pipeline to a direct sRGB -> display transform.
    // Optionally exercise real monitor profiles without checking them into git.
    let extra = std::env::var_os("BIRI_TEST_ICC_PROFILES").unwrap_or_default();
    let paths = std::iter::once(dir.path().join("display.icc"))
        .chain(std::env::split_paths(&extra).filter(|p| !p.as_os_str().is_empty()));
    // With BIRI_TEST_EDID, also resolve a colord profile in XDG_DATA_HOME/icc.
    let auto = edid.as_ref().map(|_| {
        let stem = calibration.edid_stem.as_deref().unwrap();
        let file = auto_profile("DP-1", "DP-1", Some(stem)).unwrap();
        assert_eq!(Path::new(&file).file_stem().unwrap(), stem);
        std::path::PathBuf::from(file)
    });
    for file in paths.chain(auto.iter().cloned()) {
        let config = if auto.as_ref() == Some(&file) {
            "auto"
        } else {
            file.to_str().unwrap()
        };
        let data = std::fs::read(&file).unwrap();
        let display = Profile::new_icc(&data).unwrap();
        let reference = CmsTransform::<[u16; 3], [u16; 3]>::new(
            &Profile::new_srgb(),
            PixelFormat::RGB_16,
            &display,
            PixelFormat::RGB_16,
            Intent::RelativeColorimetric,
        )
        .unwrap();
        for rgb in [[204u8, 128, 89], [64, 160, 192]] {
            let mut pixel = [rgb.map(|v| u16::from(v) * 257)];
            reference.transform_in_place(&mut pixel);
            if let Tag::VcgtCurves(curves) = display.read_tag(TagSignature::VcgtTag) {
                for (v, curve) in pixel[0].iter_mut().zip(curves.iter()) {
                    *v = curve.eval(*v);
                }
            }
            let expected = pixel[0].map(|v| ((u32::from(v) + 128) / 257) as u8);
            let [r, g, b] = rgb.map(|v| f32::from(v) / 255.);
            cases.push((
                Some(config.to_owned()),
                false,
                Color32F::new(r, g, b, 1.),
                expected,
            ));
        }
    }
    // An identity window shader must preserve highlights above SDR white.
    // Extended sRGB 2.0 is ~4.95 linear, or ~1005 nits at 203 nit reference white.
    let identity = vec![(
        "vec4 global_color(vec3 c) { return tex2D_screen(c.xy); }".to_owned(),
        false,
    )];
    let key = super::shaders::scoped_key(&identity);
    super::shaders::set_scoped_programs(&mut renderer, &[identity]);
    assert!(Shaders::get(&mut renderer)
        .program(ProgramType::Scoped(key, 0))
        .is_some());
    cases.push((None, true, Color32F::new(2., 2., 2., 1.), [192; 3]));
    let mut scene_fbo = None;
    for transform in [Transform::Normal, Transform::_90] {
        output.change_current_state(Some(mode), Some(transform), None, None);
        for (config, hdr, color, expected) in cases.iter().cloned() {
            let area: Rectangle<i32, Physical> =
                Rectangle::from_size(transform.transform_size((16, 8).into()));
            let elem = calibration
                .element(
                    &mut renderer,
                    &output,
                    &name,
                    config.clone(),
                    hdr,
                    true,
                    255.,
                )
                .unwrap();
            assert!(elem.scene.is_some());
            if config.as_deref() == Some("auto") {
                assert_eq!(calibration.path.as_deref().map(Path::new), auto.as_deref());
                assert!(elem.lut.is_some());
            }
            set_frame_blend(&mut renderer, hdr.then_some(203.), true);
            let mut fb = renderer.bind(&mut target).unwrap();
            let mut frame = renderer.render(&mut fb, (16, 8).into(), transform).unwrap();
            frame.clear(Color32F::new(0., 0., 0., 1.), &[area]).unwrap();
            let bound = frame
                .with_context(|gl| unsafe {
                    let mut id = 0;
                    gl.GetIntegerv(
                        smithay::backend::renderer::gles::ffi::FRAMEBUFFER_BINDING,
                        &mut id,
                    );
                    id
                })
                .unwrap();
            assert_ne!(bound, 0);
            assert_eq!(*scene_fbo.get_or_insert(bound), bound);
            // Exceed the ten-quad static VBO in both solid and ICC draws.
            let damage = if force_batches {
                (0..area.size.h)
                    .flat_map(|y| {
                        (0..area.size.w).map(move |x| Rectangle::new((x, y).into(), (1, 1).into()))
                    })
                    .collect::<Vec<_>>()
            } else {
                vec![area]
            };
            frame.draw_solid(area, &damage, color).unwrap();
            if hdr && config.is_none() {
                let shader = ScopedShaderElement::new(
                    Id::new(),
                    Rectangle::from_size(area.size.to_f64().to_logical(1.)),
                    1.,
                    0.,
                    (0., 0.),
                    [0., 0., 1., 1.],
                    (area.size.w as f32, area.size.h as f32),
                    key,
                    1,
                    ScopedSource::Capture,
                    Vec::new(),
                );
                RenderElement::<GlesRenderer>::draw(
                    &shader,
                    &mut frame,
                    shader.src(),
                    area,
                    &[area],
                    &[],
                    None,
                )
                .unwrap();
            }
            RenderElement::<GlesRenderer>::draw(
                &elem,
                &mut frame,
                elem.src(),
                area,
                &damage,
                &[],
                None,
            )
            .unwrap();
            let _ = frame.finish().unwrap();
            set_frame_blend(&mut renderer, None, false);
            let mapping = renderer
                .copy_framebuffer(&fb, Rectangle::from_size(size), Fourcc::Abgr8888)
                .unwrap();
            drop(fb);
            for pixel in renderer.map_texture(&mapping).unwrap().as_chunks::<4>().0 {
                assert!(
                    pixel[..3].iter().zip(expected).all(|(v,e)| v.abs_diff(e) <= 2),
                    "{transform:?} HDR={hdr} profile={config:?} expected {expected:?}, got {pixel:?}"
                );
            }
        }
    }

    // Disabling linear compositing also clears a failure at the same size.
    calibration.failed_size = Some(size);
    assert!(calibration
        .element(&mut renderer, &output, &name, None, false, false, 255.)
        .is_none());
    // Releasing the output scene must also release its cached GL attachment.
    renderer.cleanup_texture_cache().unwrap();
    renderer
        .with_context(|gl| unsafe {
            assert_eq!(gl.IsFramebuffer(scene_fbo.unwrap() as u32), 0);
        })
        .unwrap();
    let retry = calibration
        .element(&mut renderer, &output, &name, None, false, true, 255.)
        .unwrap();
    assert!(retry.scene.is_some());
    renderer.cancel_scene();

    // Half-white over black should match the display. Over transparent black,
    // the encoded result must remain premultiplied and retain alpha.
    super::blend::set_sdr_capture_blend(&mut renderer, Some(203.));
    let mut fb = renderer.bind(&mut target).unwrap();
    let _sync = capture::render_sdr(
        &mut renderer,
        &mut fb,
        (16, 8).into(),
        |renderer, target| {
            let mut frame = renderer.render(target, (16, 8).into(), Transform::Normal)?;
            let full = Rectangle::from_size((16, 8).into());
            frame.clear(Color32F::TRANSPARENT, &[full])?;
            frame.clear(
                Color32F::new(0., 0., 0., 1.),
                &[Rectangle::from_size((8, 8).into())],
            )?;
            frame.draw_solid(full, &[full], Color32F::new(0.5, 0.5, 0.5, 0.5))?;
            Ok(frame.finish()?)
        },
    )
    .unwrap();
    let mapping = renderer
        .copy_framebuffer(&fb, Rectangle::from_size(size), Fourcc::Abgr8888)
        .unwrap();
    drop(fb);
    for (i, pixel) in renderer
        .map_texture(&mapping)
        .unwrap()
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
    {
        let expected = if i % 16 < 8 {
            [188, 188, 188, 255]
        } else {
            [128; 4]
        };
        assert!(
            pixel.iter().zip(expected).all(|(v, e)| v.abs_diff(e) <= 1),
            "{i}: {pixel:?}"
        );
    }
}
