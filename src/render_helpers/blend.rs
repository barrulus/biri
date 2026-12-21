//! Managed outputs blend premultiplied linear Rec.2020 in FP16. The fallback
//! renders directly in the connector encoding (sRGB or PQ).

use std::cell::Cell;

use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::{Element, Id, Kind, RenderElement, UnderlyingStorage};
use smithay::backend::renderer::gles::{GlesError, GlesFrame, GlesRenderer, Uniform};
use smithay::backend::renderer::utils::{CommitCounter, DamageSet, OpaqueRegions};
use smithay::backend::renderer::{Color32F, ImportAll, Renderer};
use smithay::utils::user_data::UserDataMap;
use smithay::utils::{Buffer, Physical, Point, Rectangle, Scale, Transform};
use smithay::wayland::color::management::{
    ImageDescription, Primaries as CmPrimaries, TransferFunction as CmTransferFunction,
};

use super::renderer::{AsGlesFrame as _, AsGlesRenderer as _};
use super::shaders::Shaders;
use crate::backend::tty::{TtyFrame, TtyRenderer, TtyRendererError};

/// Default SDR reference white in cd/m² (BT.2408).
pub const DEFAULT_REFERENCE_LUMINANCE: f64 = 203.;

/// How a surface's content relates to the output blend space, derived from its committed
/// image description.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ContentColor {
    /// Electrical sRGB content; encoded into the blend space on HDR outputs.
    #[default]
    Sdr,
    /// A named or custom RGB gamut requiring a matrix before compositing.
    Parametric(ImageDescription),
    /// ICC source LUT with gamma 2.2 Rec.2020 output.
    Icc(std::sync::Arc<[u8]>),
    /// PQ-encoded Rec.2020. Only a PQ framebuffer can take this directly.
    HdrPq,
    /// Extended linear RGB, including Windows scRGB. Use absolute luminance
    /// for HDR and reference-relative tone mapping for SDR.
    Linear {
        /// The container primaries are BT.2020 rather than BT.709/sRGB.
        bt2020: bool,
        /// Luminance of encoded 1.0 in cd/m² (80 for scRGB and default ext_linear).
        max_lum: u32,
        /// Reference white luminance in cd/m² (203 for scRGB, 80 for default ext_linear).
        ref_lum: u32,
    },
}

impl ContentColor {
    /// The content color of a surface with the given committed image description.
    pub fn from_description(desc: Option<ImageDescription>) -> Self {
        let Some(desc) = desc else {
            return ContentColor::Sdr;
        };
        let standard = matches!(
            desc.primaries.named,
            Some(CmPrimaries::Srgb | CmPrimaries::Bt2020)
        );
        if !standard
            || (desc.transfer == CmTransferFunction::St2084Pq
                && desc.primaries.named != Some(CmPrimaries::Bt2020))
        {
            return Self::Parametric(desc);
        }
        if desc.windows_scrgb || desc.transfer == CmTransferFunction::ExtLinear {
            let (_, max_lum, ref_lum) = desc.luminances_or_default();
            return ContentColor::Linear {
                bt2020: desc.primaries.named == Some(CmPrimaries::Bt2020),
                max_lum: max_lum.max(1),
                ref_lum: ref_lum.max(1),
            };
        }
        if desc.transfer == CmTransferFunction::St2084Pq {
            ContentColor::HdrPq
        } else if desc.primaries.named == Some(CmPrimaries::Bt2020)
            || desc.transfer == CmTransferFunction::Gamma22
        {
            Self::Parametric(desc)
        } else {
            ContentColor::Sdr
        }
    }
}

/// The blend state of the frame currently being rendered, stored in the renderer's EGL user
/// data (like [`super::shaders::Shaders`]).
///
/// Shader uniform values persist in GL program objects across draws, so on HDR frames every
/// draw sets the blend uniforms from this state, and on SDR frames sets them back to zero.
#[derive(Debug, Default)]
pub struct FrameBlendState {
    hdr_pq: Cell<bool>,
    scene: Cell<bool>,
    capture: Cell<Option<f64>>,
    ref_lum_scale: Cell<f32>,
}

impl FrameBlendState {
    pub fn init(renderer: &mut GlesRenderer) {
        let data = renderer.egl_context().user_data();
        data.insert_if_missing(FrameBlendState::default);
    }

    fn get(renderer: &GlesRenderer) -> &Self {
        renderer
            .egl_context()
            .user_data()
            .get()
            .expect("FrameBlendState::init() must be called when creating the renderer")
    }

    /// Marks the frames rendered from now on as HDR with the given SDR reference luminance,
    /// or as SDR (`None`).
    pub fn set(renderer: &mut GlesRenderer, reference_luminance: Option<f64>) {
        let state = Self::get(renderer);
        state.capture.set(None);
        match reference_luminance {
            Some(lum) => {
                state.hdr_pq.set(true);
                state.ref_lum_scale.set((lum / 10000.) as f32);
            }
            None => Self::set_sdr_capture(renderer, DEFAULT_REFERENCE_LUMINANCE),
        }
    }

    pub fn set_sdr_capture(renderer: &mut GlesRenderer, reference_luminance: f64) {
        let state = Self::get(renderer);
        state.scene.set(false);
        state.hdr_pq.set(false);
        state
            .ref_lum_scale
            .set((reference_luminance / 10000.) as f32);
    }

    fn from_frame<'a>(frame: &'a GlesFrame) -> &'a Self {
        frame
            .egl_context()
            .user_data()
            .get()
            .expect("missing frame blend state")
    }

    fn output_mode(&self) -> f32 {
        // Bit zero selects PQ output, bit one selects linear composition.
        (2 * u8::from(self.scene.get()) + u8::from(self.hdr_pq.get())) as f32
    }

    pub(super) fn capture_reference(renderer: &GlesRenderer) -> Option<f64> {
        renderer
            .egl_context()
            .user_data()
            .get::<Self>()?
            .capture
            .get()
    }

    pub(super) fn intermediate_format(renderer: &GlesRenderer) -> Fourcc {
        if renderer
            .egl_context()
            .user_data()
            .get::<Self>()
            .is_some_and(|s| s.scene.get())
        {
            Fourcc::Abgr16161616f
        } else {
            Fourcc::Abgr8888
        }
    }

    /// The `niri_blend` uniform values for content already rendered in the frame blend space.
    pub fn uniforms_for_blend_space(frame: &GlesFrame) -> [Uniform<'static>; 6] {
        let scale = Self::from_frame(frame).ref_lum_scale.get();
        [
            Uniform::new("niri_hdr_pq", 0.0f32),
            Uniform::new("niri_ref_lum_scale", scale),
            Uniform::new("niri_linear", 0.0f32),
            Uniform::new("niri_linear_scale", 0.0f32),
            Uniform::new("niri_linear_to_ref", 0.0f32),
            Uniform::new("niri_hdr_to_sdr", 0.0f32),
        ]
    }

    /// The `niri_blend` uniform values for a draw of SDR content in this frame.
    pub fn uniforms(frame: &GlesFrame) -> [Uniform<'static>; 6] {
        Self::uniforms_for_content(frame, ContentColor::Sdr)
    }

    /// Blend, gamut and ICC uniforms for a source texture.
    pub(super) fn texture_uniforms(
        frame: &GlesFrame,
        content: &ContentColor,
    ) -> impl Iterator<Item = Uniform<'static>> {
        Self::uniforms_for_content(frame, content.clone())
            .into_iter()
            .chain(content.icc_uniforms())
    }

    /// The `niri_blend` uniform values for a draw in this frame; [`ContentColor::HdrPq`]
    /// exempts client content already encoded in HDR PQ from SDR-to-HDR conversion,
    /// [`ContentColor::Linear`] selects the absolute extended-linear encode. HDR PQ content is
    /// converted back to SDR when drawn into SDR capture buffers.
    pub fn uniforms_for_content(frame: &GlesFrame, content: ContentColor) -> [Uniform<'static>; 6] {
        let state = Self::from_frame(frame);
        let output = state.output_mode();
        let scale = state.ref_lum_scale.get();
        let hdr_to_sdr = content == ContentColor::HdrPq;
        let (linear, linear_scale, linear_to_ref) = match content {
            ContentColor::Linear {
                bt2020,
                max_lum,
                ref_lum,
            } => (
                if bt2020 { 2.0f32 } else { 1.0 },
                max_lum as f32 / 10000.,
                max_lum as f32 / ref_lum as f32,
            ),
            ContentColor::Icc(_) => (3., 0., 0.),
            ContentColor::Parametric(desc) => {
                let (_, max, white) = desc.luminances_or_default();
                let mode = match desc.transfer {
                    CmTransferFunction::Gamma22 => 5.,
                    CmTransferFunction::St2084Pq => 6.,
                    CmTransferFunction::ExtLinear => 7.,
                    _ => 4.,
                };
                (mode, max as f32 / 10000., max as f32 / white.max(1) as f32)
            }
            _ => (0.0, 0.0, 0.0),
        };
        [
            Uniform::new("niri_hdr_pq", output),
            Uniform::new("niri_ref_lum_scale", scale),
            Uniform::new("niri_linear", linear),
            Uniform::new("niri_linear_scale", linear_scale),
            Uniform::new("niri_linear_to_ref", linear_to_ref),
            Uniform::new("niri_hdr_to_sdr", if hdr_to_sdr { 1.0f32 } else { 0.0 }),
        ]
    }
}

/// Configures the renderer for rendering frames in the given blend space: `Some(reference
/// luminance)` = HDR (PQ/BT.2020), `None` = SDR.
///
/// In HDR, texture draws using the default program go through the blend-space texture shader,
/// solid colors are encoded on the CPU, and niri's own shader programs read the frame blend
/// state for their `niri_blend` stage. Call with `None` after rendering the output so
/// screencasts, screenshots and other outputs stay SDR.
pub fn set_frame_blend(renderer: &mut GlesRenderer, reference_luminance: Option<f64>, scene: bool) {
    FrameBlendState::set(renderer, reference_luminance);
    FrameBlendState::get(renderer).scene.set(scene);
    let reference_luminance = reference_luminance.or(scene.then_some(DEFAULT_REFERENCE_LUMINANCE));

    match reference_luminance {
        Some(lum) => {
            let scale = (lum / 10000.) as f32;
            let program = Shaders::get(renderer).texture_hdr.clone();
            if let Some(program) = program {
                renderer.set_default_tex_program_override(Some((
                    program,
                    vec![
                        Uniform::new("niri_hdr_pq", FrameBlendState::get(renderer).output_mode()),
                        Uniform::new("niri_ref_lum_scale", scale),
                        // Uniform values persist in the program object; reset the
                        // extended-linear state that BlendSurfaceRenderElement sets for
                        // linear-content draws.
                        Uniform::new("niri_linear", 0.0f32),
                        Uniform::new("niri_linear_scale", 0.0f32),
                        Uniform::new("niri_linear_to_ref", 0.0f32),
                        Uniform::new("icc_lut", 1i32),
                        Uniform::new("niri_icc", 0.0f32),
                        Uniform::new("niri_hdr_to_sdr", 0.0f32),
                    ],
                )));
            } else {
                warn!("HDR texture shader missing; SDR content will render raw");
            }
            renderer.set_solid_color_transform(Some(Box::new(move |color| {
                if scene {
                    srgb_to_linear(color)
                } else {
                    srgb_to_pq(color, scale)
                }
            })));
        }
        None => {
            renderer.set_default_tex_program_override(None);
            renderer.set_solid_color_transform(None);
        }
    }
}

/// A managed output supplies its white level for linear capture. Unmanaged
/// outputs retain direct sRGB compositing and the default HDR reference.
pub fn set_sdr_capture_blend(renderer: &mut GlesRenderer, reference: Option<f64>) {
    FrameBlendState::set_sdr_capture(renderer, reference.unwrap_or(DEFAULT_REFERENCE_LUMINANCE));
    FrameBlendState::get(renderer).capture.set(reference);
    renderer.set_default_tex_program_override(None);
    renderer.set_solid_color_transform(None);
}

/// Keep the source reference white while rendering an SDR capture into FP16.
pub(super) fn begin_linear_capture(renderer: &mut GlesRenderer, reference: f64) {
    set_frame_blend(renderer, None, true);
    FrameBlendState::get(renderer)
        .ref_lum_scale
        .set((reference / 10000.) as f32);
}

/// CPU counterpart of the shaders' `niri_blend`: encodes an electrical sRGB premultiplied
/// color into PQ/BT.2020 for the given SDR reference luminance scale (reference / 10000).
pub fn srgb_to_pq(color: Color32F, ref_lum_scale: f32) -> Color32F {
    let linear = srgb_to_linear(color);
    let a = linear.a();
    if a == 0. {
        return linear;
    }
    let pq = |lin: f32| {
        const M1: f32 = 0.1593017578125;
        const M2: f32 = 78.84375;
        const C1: f32 = 0.8359375;
        const C2: f32 = 18.8515625;
        const C3: f32 = 18.6875;
        let y = lin.clamp(0., 1.).powf(M1);
        ((C1 + C2 * y) / (1. + C3 * y)).powf(M2)
    };

    Color32F::new(
        pq(linear.r() / a * ref_lum_scale) * a,
        pq(linear.g() / a * ref_lum_scale) * a,
        pq(linear.b() / a * ref_lum_scale) * a,
        a,
    )
}

fn srgb_to_linear(color: Color32F) -> Color32F {
    let a = color.a();
    if a <= 0. {
        return Color32F::TRANSPARENT;
    }
    let [r, g, b] = [color.r(), color.g(), color.b()].map(|v| {
        let x = (v / a).max(0.);
        if x <= 0.04045 {
            x / 12.92
        } else {
            ((x + 0.055) / 1.055).powf(2.4)
        }
    });
    // BT.709 -> BT.2020, linear light, D65.
    let r2020 = 0.627404 * r + 0.329283 * g + 0.043313 * b;
    let g2020 = 0.069097 * r + 0.919540 * g + 0.011362 * b;
    let b2020 = 0.016391 * r + 0.088013 * g + 0.895595 * b;

    Color32F::new(r2020 * a, g2020 * a, b2020 * a, a)
}

/// A surface-tree render element that knows how its content relates to the output blend space
/// (from its committed image description).
///
/// Only buffers matching the connector encoding can bypass conversion.
/// Managed composition additionally disables scanout at the output level.
#[derive(Debug)]
pub struct BlendSurfaceRenderElement<R: Renderer> {
    inner: WaylandSurfaceRenderElement<R>,
    content: ContentColor,
}

impl<R: Renderer> BlendSurfaceRenderElement<R> {
    pub fn new(inner: WaylandSurfaceRenderElement<R>, content: ContentColor) -> Self {
        Self { inner, content }
    }

    pub fn inner(&self) -> &WaylandSurfaceRenderElement<R> {
        &self.inner
    }

    pub fn into_inner(self) -> WaylandSurfaceRenderElement<R> {
        self.inner
    }

    pub fn content(&self) -> ContentColor {
        self.content.clone()
    }
}

/// Override the default sRGB texture program for a tagged surface. Only the
/// direct PQ fallback can skip decoding a PQ texture.
fn adjust_tex_program_for_content(
    frame: &mut GlesFrame,
    content: ContentColor,
) -> Option<
    Option<(
        smithay::backend::renderer::gles::GlesTexProgram,
        Vec<Uniform<'static>>,
    )>,
> {
    match content {
        ContentColor::Sdr => None,
        ContentColor::HdrPq if FrameBlendState::from_frame(frame).output_mode() == 1. => {
            frame.take_tex_program_override().map(Some)
        }
        ContentColor::HdrPq
        | ContentColor::Parametric(_)
        | ContentColor::Icc(_)
        | ContentColor::Linear { .. } => {
            let program = Shaders::get_from_frame(frame).texture_hdr.clone();
            let saved = frame.take_tex_program_override();
            // Prefer the frame override's program; on SDR frames (no override) fall back to
            // the blend shader directly.
            let Some(program) = saved.as_ref().map(|(p, _)| p.clone()).or(program) else {
                // Shader failed to compile at startup (already warned); render raw.
                return None;
            };
            let uniforms = FrameBlendState::texture_uniforms(frame, &content).collect();
            frame.set_tex_program_override(Some((program, uniforms)));
            Some(saved)
        }
    }
}

impl<R: Renderer + ImportAll> Element for BlendSurfaceRenderElement<R>
where
    R::TextureId: Clone + 'static,
{
    fn id(&self) -> &Id {
        self.inner.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.inner.location(scale)
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }

    fn transform(&self) -> Transform {
        self.inner.transform()
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.inner.damage_since(scale, commit)
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        self.inner.opaque_regions(scale)
    }

    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }

    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl RenderElement<GlesRenderer> for BlendSurfaceRenderElement<GlesRenderer> {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        self.content.bind_icc(frame)?;
        let saved = adjust_tex_program_for_content(frame, self.content.clone());
        let res = RenderElement::<GlesRenderer>::draw(
            &self.inner,
            frame,
            src,
            dst,
            damage,
            opaque_regions,
            cache,
        );
        if let Some(saved) = saved {
            frame.set_tex_program_override(saved);
        }
        self.content.unbind_icc(frame)?;
        res
    }

    fn underlying_storage(&self, renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        // Direct scanout bypasses the shader. Only matching encodings can skip it.
        let hdr = FrameBlendState::get(renderer.as_gles_renderer())
            .hdr_pq
            .get();
        if !matches!(
            (&self.content, hdr),
            (ContentColor::Sdr, false) | (ContentColor::HdrPq, true)
        ) {
            return None;
        }
        self.inner.underlying_storage(renderer)
    }
}

impl<'render> RenderElement<TtyRenderer<'render>>
    for BlendSurfaceRenderElement<TtyRenderer<'render>>
{
    fn draw(
        &self,
        frame: &mut TtyFrame<'render, '_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), TtyRendererError<'render>> {
        let gles_frame = frame.as_gles_frame();
        self.content.bind_icc(gles_frame)?;
        let saved = adjust_tex_program_for_content(gles_frame, self.content.clone());
        let res = RenderElement::draw(&self.inner, frame, src, dst, damage, opaque_regions, cache);
        if let Some(saved) = saved {
            frame.as_gles_frame().set_tex_program_override(saved);
        }
        self.content.unbind_icc(frame.as_gles_frame())?;
        res
    }

    fn underlying_storage(
        &self,
        renderer: &mut TtyRenderer<'render>,
    ) -> Option<UnderlyingStorage<'_>> {
        // Direct scanout bypasses the shader. Only matching encodings can skip it.
        let hdr = FrameBlendState::get(renderer.as_gles_renderer())
            .hdr_pq
            .get();
        if !matches!(
            (&self.content, hdr),
            (ContentColor::Sdr, false) | (ContentColor::HdrPq, true)
        ) {
            return None;
        }
        self.inner.underlying_storage(renderer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_color_classification() {
        use smithay::wayland::color::management::PrimariesOption;

        assert_eq!(ContentColor::from_description(None), ContentColor::Sdr);
        assert_eq!(
            ContentColor::from_description(Some(ImageDescription::SRGB)),
            ContentColor::Sdr
        );

        // Windows scRGB: 1.0 = 80 cd/m² with a 203 cd/m² reference white.
        assert_eq!(
            ContentColor::from_description(Some(ImageDescription::WINDOWS_SCRGB)),
            ContentColor::Linear {
                bt2020: false,
                max_lum: 80,
                ref_lum: 203,
            }
        );

        // A parametric ext_linear + sRGB description (Mesa's WSI mapping for
        // VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT) with default luminances.
        let mesa_scrgb = ImageDescription {
            transfer: CmTransferFunction::ExtLinear,
            ..ImageDescription::SRGB
        };
        assert_eq!(
            ContentColor::from_description(Some(mesa_scrgb)),
            ContentColor::Linear {
                bt2020: false,
                max_lum: 80,
                ref_lum: 80,
            }
        );

        // BT.2020 linear content skips the 709 -> 2020 conversion.
        let bt2020_linear = ImageDescription {
            transfer: CmTransferFunction::ExtLinear,
            primaries: PrimariesOption {
                named: Some(CmPrimaries::Bt2020),
                values: None,
            },
            ..ImageDescription::SRGB
        };
        assert!(matches!(
            ContentColor::from_description(Some(bt2020_linear)),
            ContentColor::Linear { bt2020: true, .. }
        ));

        // PQ content passes through the blend space numerically.
        let pq = ImageDescription {
            transfer: CmTransferFunction::St2084Pq,
            primaries: PrimariesOption {
                named: Some(CmPrimaries::Bt2020),
                values: None,
            },
            ..ImageDescription::SRGB
        };
        assert_eq!(
            ContentColor::from_description(Some(pq)),
            ContentColor::HdrPq
        );
        assert_eq!(
            ContentColor::from_description(Some(ImageDescription::WINDOWS_BT2100)),
            ContentColor::HdrPq
        );
    }

    #[test]
    fn srgb_to_pq_reference_values() {
        let scale = (203. / 10000.) as f32;

        // Opaque white at reference luminance 203 cd/m²: PQ(0.0203) ≈ 0.5806.
        let white = srgb_to_pq(Color32F::new(1., 1., 1., 1.), scale);
        assert!((white.r() - 0.5806).abs() < 0.002, "got {}", white.r());
        // BT.709 white maps to BT.2020 white (rows sum to 1) => neutral stays neutral.
        assert!((white.r() - white.g()).abs() < 0.0005);
        assert!((white.g() - white.b()).abs() < 0.0005);

        // Black stays (essentially) black — PQ(0) is ~4e-7 — and alpha is preserved.
        let black = srgb_to_pq(Color32F::new(0., 0., 0., 0.5), scale);
        assert!(black.r() < 1e-6, "got {}", black.r());
        assert_eq!(black.a(), 0.5);

        // Premultiplied 50% white: unpremultiplied value is 1.0, so the encoded result is
        // the white point rescaled by alpha.
        let half = srgb_to_pq(Color32F::new(0.5, 0.5, 0.5, 0.5), scale);
        assert!((half.r() - white.r() * 0.5).abs() < 0.0005);
    }
}
