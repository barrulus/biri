//! Window layout logic.
//!
//! Niri implements scrollable tiling with dynamic workspaces. The scrollable tiling is mostly
//! orthogonal to any particular workspace system, though outputs living in separate coordinate
//! spaces suggest per-output workspaces.
//!
//! I chose a dynamic workspace system because I think it works very well. In particular, it works
//! naturally across outputs getting added and removed, since workspaces can move between outputs
//! as necessary.
//!
//! In the layout, one output (the first one to be added) is designated as *primary*. This is where
//! workspaces from disconnected outputs will move. Currently, the primary output has no other
//! distinction from other outputs.
//!
//! Where possible, niri tries to follow these principles with regards to outputs:
//!
//! 1. Disconnecting and reconnecting the same output must not change the layout.
//!    * This includes both secondary outputs and the primary output.
//! 2. Connecting an output must not change the layout for any workspaces that were never on that
//!    output.
//!
//! Therefore, we implement the following logic: every workspace keeps track of its ordered
//! original output candidates. When an output disconnects, its workspaces move to the first
//! connected candidate or the (potentially new) primary output. When a higher-priority candidate
//! connects, matching workspaces move to it.
//!
//! In order to avoid surprising behavior, if the user creates or moves any new windows onto a
//! workspace, it forgets its original output, and its current output becomes its original output.
//! Imagine a scenario: the user works with a laptop and a monitor at home, then takes their laptop
//! with them, disconnecting the monitor, and keeps working as normal, using the second monitor's
//! workspace just like any other. Then they come back, reconnect the second monitor, and now we
//! don't want an unassuming workspace to end up on it.

use std::collections::HashMap;
use std::mem;
use std::rc::Rc;
use std::time::Duration;

use monitor::{InsertHint, InsertPosition, InsertWorkspace, MonitorAddWindowTarget};
use niri_config::utils::MergeWith as _;
use niri_config::{
    Config, CornerRadius, LayoutPart, OutputName, PresetSize, Workspace as WorkspaceConfig,
    WorkspaceReference,
};
use niri_ipc::{ColumnDisplay, PositionChange, SizeChange, WindowLayout};
use scrolling::{Column, ColumnWidth};
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::utils::RescaleRenderElement;
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::output::{self, Output};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle, Scale, Serial, Size, Transform};
use tile::{Tile, TileRenderElement};
use workspace::{WorkspaceAddWindowTarget, WorkspaceId};

pub use self::monitor::MonitorRenderElement;
use self::monitor::{Monitor, WorkspaceSwitch};
use self::workspace::{OutputId, Workspace};
use crate::animation::{Animation, Clock};
use crate::input::swipe_tracker::SwipeTracker;
use crate::layout::scrolling::ScrollDirection;
use crate::niri_render_elements;
use crate::render_helpers::background_effect::BackgroundEffectElement;
use crate::render_helpers::offscreen::OffscreenData;
use crate::render_helpers::renderer::NiriRenderer;
use crate::render_helpers::snapshot::RenderSnapshot;
use crate::render_helpers::solid_color::{SolidColorBuffer, SolidColorRenderElement};
use crate::render_helpers::texture::TextureBuffer;
use crate::render_helpers::xray::{Xray, XrayPos};
use crate::render_helpers::{BakedBuffer, RenderCtx};
use crate::rubber_band::RubberBand;
use crate::utils::transaction::{Transaction, TransactionBlocker};
use crate::utils::{
    ensure_min_max_size_maybe_zero, output_matches_name, output_size,
    round_logical_in_physical_max1, ResizeEdge,
};
use crate::window::ResolvedWindowRules;

pub mod axis;
pub mod carousel;
pub mod closing_window;
pub mod floating;
pub mod focus_ring;
pub mod insert_hint_element;
pub mod monitor;
pub mod opening_window;
pub mod scrolling;
pub mod shadow;
pub mod tab_indicator;
pub mod tile;
pub mod workspace;

#[cfg(test)]
mod tests;

/// Size changes up to this many pixels don't animate.
pub const RESIZE_ANIMATION_THRESHOLD: f64 = 10.;

/// Pointer needs to move this far to pull a window from the layout.
const INTERACTIVE_MOVE_START_THRESHOLD: f64 = 256. * 256.;

/// Opacity of interactively moved tiles targeting the scrolling layout.
const INTERACTIVE_MOVE_ALPHA: f64 = 0.75;

/// Amount of touchpad movement to toggle the overview.
const OVERVIEW_GESTURE_MOVEMENT: f64 = 300.;

const OVERVIEW_GESTURE_RUBBER_BAND: RubberBand = RubberBand {
    stiffness: 0.5,
    limit: 0.05,
};

/// Size-relative units.
pub struct SizeFrac;

niri_render_elements! {
    LayoutElementRenderElement<R> => {
        Wayland = WaylandSurfaceRenderElement<R>,
        SolidColor = SolidColorRenderElement,
        BackgroundEffect = BackgroundEffectElement,
    }
}

pub type LayoutElementRenderSnapshot =
    RenderSnapshot<BakedBuffer<TextureBuffer<GlesTexture>>, BakedBuffer<SolidColorBuffer>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizingMode {
    Normal,
    Maximized,
    Fullscreen,
}

pub trait LayoutElement {
    /// Type that can be used as a unique ID of this element.
    type Id: PartialEq + std::fmt::Debug + Clone;

    /// Unique ID of this element.
    fn id(&self) -> &Self::Id;

    /// Updates the config for the element.
    fn update_config(&mut self, blur_config: niri_config::Blur) {
        let _ = blur_config;
    }

    /// Visual size of the element.
    ///
    /// This is what the user would consider the size, i.e. excluding CSD shadows and whatnot.
    /// Corresponds to the Wayland window geometry size.
    fn size(&self) -> Size<i32, Logical>;

    /// Returns the location of the element's buffer relative to the element's visual geometry.
    ///
    /// I.e. if the element has CSD shadows, its buffer location will have negative coordinates.
    fn buf_loc(&self) -> Point<i32, Logical>;

    /// Checks whether a point is in the element's input region.
    ///
    /// The point is relative to the element's visual geometry.
    fn is_in_input_region(&self, point: Point<f64, Logical>) -> bool;

    /// Renders the element at the given visual location.
    ///
    /// The element should be rendered in such a way that its visual geometry ends up at the given
    /// location.
    fn render<R: NiriRenderer>(
        &self,
        mut ctx: RenderCtx<R>,
        location: Point<f64, Logical>,
        scale: Scale<f64>,
        alpha: f32,
        xray_pos: XrayPos,
        push: &mut dyn FnMut(LayoutElementRenderElement<R>),
    ) {
        self.render_popups(ctx.r(), location, scale, alpha, xray_pos, push);
        self.render_normal(ctx.r(), location, scale, alpha, push);
    }

    /// Renders the non-popup parts of the element.
    fn render_normal<R: NiriRenderer>(
        &self,
        ctx: RenderCtx<R>,
        location: Point<f64, Logical>,
        scale: Scale<f64>,
        alpha: f32,
        push: &mut dyn FnMut(LayoutElementRenderElement<R>),
    ) {
        let _ = (ctx, location, scale, alpha, push);
    }

    /// Renders the popups of the element.
    fn render_popups<R: NiriRenderer>(
        &self,
        ctx: RenderCtx<R>,
        location: Point<f64, Logical>,
        scale: Scale<f64>,
        alpha: f32,
        xray_pos: XrayPos,
        push: &mut dyn FnMut(LayoutElementRenderElement<R>),
    ) {
        let _ = (ctx, location, scale, alpha, xray_pos, push);
    }

    /// Renders the background effect behind the main surface of the element.
    fn render_background_effect(
        &self,
        _ctx: RenderCtx<GlesRenderer>,
        _geometry: Rectangle<f64, Logical>,
        _scale: f64,
        _clip_to_geometry: bool,
        _surface_anim_scale: Scale<f64>,
        _radius: CornerRadius,
        _xray_pos: XrayPos,
        _push: &mut dyn FnMut(BackgroundEffectElement),
    ) {
    }

    /// Requests the element to change its size.
    ///
    /// The size request is stored and will be continuously sent to the element on any further
    /// state changes.
    fn request_size(
        &mut self,
        size: Size<i32, Logical>,
        mode: SizingMode,
        animate: bool,
        transaction: Option<Transaction>,
    );

    /// Requests the element to change size once, clearing the request afterwards.
    fn request_size_once(&mut self, size: Size<i32, Logical>, animate: bool) {
        self.request_size(size, SizingMode::Normal, animate, None);
    }

    fn min_size(&self) -> Size<i32, Logical>;
    fn max_size(&self) -> Size<i32, Logical>;
    fn is_wl_surface(&self, wl_surface: &WlSurface) -> bool;
    fn has_ssd(&self) -> bool;
    fn set_preferred_scale_transform(&self, scale: output::Scale, transform: Transform);
    fn output_enter(&self, output: &Output);
    fn output_leave(&self, output: &Output);
    fn set_offscreen_data(&self, data: Option<OffscreenData>);
    fn set_activated(&mut self, active: bool);
    fn set_active_in_column(&mut self, active: bool);
    fn set_floating(&mut self, floating: bool);
    fn set_sticky(&mut self, sticky: bool);
    fn set_bounds(&self, bounds: Size<i32, Logical>);
    fn is_ignoring_opacity_window_rule(&self) -> bool;

    fn is_urgent(&self) -> bool;

    fn configure_intent(&self) -> ConfigureIntent;
    fn send_pending_configure(&mut self);

    /// The element's current sizing mode.
    ///
    /// This will *not* switch immediately after a [`LayoutElement::request_size()`] call.
    fn sizing_mode(&self) -> SizingMode;

    /// The sizing mode that we're requesting the element to assume.
    ///
    /// This *will* switch immediately after a [`LayoutElement::request_size()`] call.
    fn pending_sizing_mode(&self) -> SizingMode;

    /// Size previously requested through [`LayoutElement::request_size()`].
    fn requested_size(&self) -> Option<Size<i32, Logical>>;

    /// Non-fullscreen size that we expect this window has or will shortly have.
    ///
    /// This can be different from [`requested_size()`](LayoutElement::requested_size()). For
    /// example, for floating windows this will generally return the current window size, rather
    /// than the last size that we requested, since we want floating windows to be able to change
    /// size freely. But not always: if we just requested a floating window to resize and it hasn't
    /// responded to it yet, this will return the newly requested size.
    ///
    /// This function should never return a 0 size component. `None` means there's no known
    /// expected size (for example, the window is fullscreen).
    ///
    /// The default impl is for testing only, it will not preserve the window's own size changes.
    fn expected_size(&self) -> Option<Size<i32, Logical>> {
        if self.sizing_mode().is_fullscreen() {
            return None;
        }

        let mut requested = self.requested_size().unwrap_or_default();
        let current = self.size();
        if requested.w == 0 {
            requested.w = current.w;
        }
        if requested.h == 0 {
            requested.h = current.h;
        }
        Some(requested)
    }

    fn is_windowed_fullscreen(&self) -> bool {
        false
    }
    fn is_pending_windowed_fullscreen(&self) -> bool {
        false
    }
    fn request_windowed_fullscreen(&mut self, value: bool) {
        let _ = value;
    }

    /// The effective geometry corner radius for this element.
    ///
    /// Returns zero when the element is in windowed fullscreen, since fullscreen windows have
    /// square corners.
    ///
    /// This method only handles windowed fullscreen and not maximized/real fullscreen. This is
    /// because windowed fullscreen is handled by the element itself, whereas other sizing modes
    /// are handled externally by the Tile, so the corner radius changes for those modes is also
    /// handled externally.
    fn geometry_corner_radius(&self) -> CornerRadius {
        let rules = self.rules();

        // When windows think they're fullscreen, they square their corners.
        //
        // However, if the user is clipping the window to geometry, they are likely going for
        // consistent corner radius, and want this radius to remain in windowed fullscreen.
        if self.is_windowed_fullscreen() && rules.clip_to_geometry != Some(true) {
            return CornerRadius::default();
        }

        rules.geometry_corner_radius.unwrap_or_default()
    }

    fn is_child_of(&self, parent: &Self) -> bool;

    fn rules(&self) -> &ResolvedWindowRules;

    /// The shader that should render for this window right now: the runtime override (from the
    /// toggle/cycle-window-shader actions) if one is active, the window-rule shader otherwise.
    fn effective_shader(&self) -> Option<&crate::window::ResolvedShader> {
        self.rules().shader.as_ref()
    }

    /// Runs periodic clean-up tasks.
    fn refresh(&self);

    fn take_animation_snapshot(&mut self) -> Option<LayoutElementRenderSnapshot>;

    fn set_interactive_resize(&mut self, data: Option<InteractiveResizeData>);
    fn cancel_interactive_resize(&mut self);
    fn interactive_resize_data(&self) -> Option<InteractiveResizeData>;

    fn on_commit(&mut self, serial: Serial);
}

#[derive(Debug)]
pub struct Layout<W: LayoutElement> {
    /// Monitors and workspaes in the layout.
    monitor_set: MonitorSet<W>,
    /// Whether the layout should draw as active.
    ///
    /// This normally indicates that the layout has keyboard focus, but not always. E.g. when the
    /// screenshot UI is open, it keeps the layout drawing as active.
    is_active: bool,
    /// Map from monitor name to id of its last active workspace.
    ///
    /// This data is stored upon monitor removal and is used to restore the active workspace when
    /// the monitor is reconnected.
    ///
    /// The workspace id does not necessarily point to a valid workspace. If it doesn't, then it is
    /// simply ignored.
    last_active_workspace_id: HashMap<String, WorkspaceId>,
    /// Ongoing interactive move.
    interactive_move: Option<InteractiveMoveState<W>>,
    /// Ongoing drag-and-drop operation.
    dnd: Option<DndData<W>>,
    /// Clock for driving animations.
    clock: Clock,
    /// Time that we last updated render elements for.
    update_render_elements_time: Duration,
    /// Whether the overview is open.
    ///
    /// This is a boolean flag that controls things like where input goes to. The actual animation
    /// is controlled by overview_progress.
    overview_open: bool,
    /// The overview zoom progress.
    overview_progress: Option<OverviewProgress>,
    /// Settled target rotation for the consolidated carousel, in ring-position
    /// units (see `carousel::ring_positions`): 0.0 = centered on the host
    /// (active) output. Initialized to 0.
    carousel_rotation: f64,
    /// Source identities and slots from the last reconciled ring.
    carousel_sources: Vec<(Output, f64)>,
    workspace_carousels: HashMap<Output, WorkspaceCarousel>,
    /// Explicit drag angle, retained until the next overview session.
    carousel_camera_elevation: Option<f64>,
    /// Presented pose at close; interpolated by the existing overview animation.
    carousel_closing: Option<(f64, f64, f64, f64)>,
    /// In-flight animation from the previous rotation target to
    /// `carousel_rotation`. `None` once settled.
    carousel_rotation_anim: Option<Animation>,
    /// In-flight pull-back choreography (zoom out to assembled, rotate,
    /// zoom back in) driven when a rotation is requested while the carousel
    /// hasn't reached the assembled band yet. `None` when idle.
    carousel_pullback: Option<Pullback>,
    /// Whether floating windows are currently hidden.
    floating_hidden: bool,
    /// Configurable properties of the layout.
    options: Rc<Options>,
}

/// Browsing a workspace ring does not switch the physical output's workspace.
#[derive(Debug)]
struct WorkspaceCarousel {
    order: Vec<WorkspaceId>,
    active: WorkspaceId,
    target: f64,
    animation: Option<Animation>,
    gesture: Option<(SwipeTracker, f64, bool)>,
}

impl WorkspaceCarousel {
    fn selected(&self) -> WorkspaceId {
        self.order[(self.target.round() as isize).rem_euclid(self.order.len() as isize) as usize]
    }

    fn rotation(&self) -> f64 {
        if let Some((tracker, start, _)) = &self.gesture {
            start + tracker.pos() / OVERVIEW_GESTURE_MOVEMENT
        } else {
            self.animation
                .as_ref()
                .map_or(self.target, Animation::value)
        }
    }
}

/// Phase of an in-flight `Pullback` choreography.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PullbackPhase {
    /// Zooming the active monitor out to `assembled_zoom` so the whole ring
    /// is visible before rotating.
    ZoomOut,
    /// Rotating the carousel to `Pullback::target`.
    Rotate,
    /// Zooming the active monitor back in to `Pullback::restore_zoom`.
    ZoomIn,
}

/// State for an in-flight carousel pull-back: a rotation requested while
/// not yet at the assembled zoom band first zooms out, then rotates, then
/// zooms back in to where the user had parked their zoom.
#[derive(Debug, Clone, Copy)]
struct Pullback {
    phase: PullbackPhase,
    /// Ring-position target for the rotation step.
    target: f64,
    /// Zoom target to restore once the rotation settles. Captured at
    /// request time (not the animated value), so repeated rotations return
    /// to where the user parked their zoom.
    restore_zoom: f64,
}

#[derive(Debug)]
enum MonitorSet<W: LayoutElement> {
    /// At least one output is connected.
    Normal {
        /// Connected monitors.
        monitors: Vec<Monitor<W>>,
        /// Index of the primary monitor.
        primary_idx: usize,
        /// Index of the active monitor.
        active_monitor_idx: usize,
    },
    /// No outputs are connected, and these are the workspaces.
    NoOutputs {
        /// The workspaces.
        workspaces: Vec<Workspace<W>>,
    },
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Options {
    pub layout: niri_config::Layout,
    pub animations: niri_config::Animations,
    pub gestures: niri_config::Gestures,
    pub overview: niri_config::Overview,
    pub blur: niri_config::Blur,
    // Debug flags.
    pub disable_resize_throttling: bool,
    pub disable_transactions: bool,
    pub deactivate_unfocused_windows: bool,
    pub shaders_in_capture: bool,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
enum InteractiveMoveState<W: LayoutElement> {
    /// Initial rubberbanding; the window remains in the layout.
    Starting {
        /// The window we're moving.
        window_id: W::Id,
        /// Current pointer delta from the starting location.
        pointer_delta: Point<f64, Logical>,
        /// Pointer location within the visual window geometry as ratio from geometry size.
        ///
        /// This helps the pointer remain inside the window as it resizes.
        pointer_ratio_within_window: (f64, f64),
    },
    /// Moving; the window is no longer in the layout.
    Moving(InteractiveMoveData<W>),
}

#[derive(Debug)]
struct InteractiveMoveData<W: LayoutElement> {
    /// The window being moved.
    pub(self) tile: Tile<W>,
    /// Output where the window is currently located/rendered.
    pub(self) output: Output,
    /// Current pointer position within output.
    pub(self) pointer_pos_within_output: Point<f64, Logical>,
    /// Window column width.
    pub(self) width: ColumnWidth,
    /// Whether the window column was full-width.
    pub(self) is_full_width: bool,
    /// Whether the window targets the floating layout.
    pub(self) is_floating: bool,
    /// Whether the window is sticky.
    pub(self) is_sticky: bool,
    /// Pointer location within the visual window geometry as ratio from geometry size.
    ///
    /// This helps the pointer remain inside the window as it resizes.
    pub(self) pointer_ratio_within_window: (f64, f64),
    /// Config overrides for the output where the window is currently located.
    ///
    /// Cached here to be accessible while an output is removed.
    pub(self) output_config: Option<niri_config::LayoutPart>,
    /// Config overrides for the workspace where the window is currently located.
    ///
    /// To avoid sudden window changes when starting an interactive move, it will remember the
    /// config overrides for the workspace where the move originated from. As soon as the window
    /// moves over some different workspace though, this override will reset.
    pub(self) workspace_config: Option<(WorkspaceId, niri_config::LayoutPart)>,
}

#[derive(Debug)]
pub struct DndData<W: LayoutElement> {
    /// Output where the pointer is currently located.
    output: Output,
    /// Current pointer position within output.
    pointer_pos_within_output: Point<f64, Logical>,
    /// Ongoing DnD hold to activate something.
    hold: Option<DndHold<W>>,
}

#[derive(Debug)]
struct DndHold<W: LayoutElement> {
    /// Time when we started holding on the target.
    start_time: Duration,
    target: DndHoldTarget<W::Id>,
}

#[derive(Debug, PartialEq, Eq)]
enum DndHoldTarget<WindowId> {
    Window(WindowId),
    Workspace(WorkspaceId),
}

#[derive(Debug, Clone, Copy)]
pub struct InteractiveResizeData {
    pub(self) edges: ResizeEdge,
}

#[derive(Debug, Clone, Copy)]
pub enum ConfigureIntent {
    /// A configure is not needed (no changes to server pending state).
    NotNeeded,
    /// A configure is throttled (due to resizing too fast for example).
    Throttled,
    /// Can send the configure if it isn't throttled externally (only size changed).
    CanSend,
    /// Should send the configure regardless of external throttling (something other than size
    /// changed).
    ShouldSend,
}

/// Tile that was just removed from the layout.
pub struct RemovedTile<W: LayoutElement> {
    tile: Tile<W>,
    /// Width of the column the tile was in.
    width: ColumnWidth,
    /// Whether the column the tile was in was full-width.
    is_full_width: bool,
    /// Whether the tile was floating.
    is_floating: bool,
    /// Whether the tile was sticky.
    is_sticky: bool,
}

#[derive(Debug, Clone)]
pub(super) enum StickyRestorePosition {
    Floating,
    Tiling { column_idx: usize, tile_idx: usize },
}

#[derive(Debug, Clone)]
pub(super) struct StickyRestoreInfo<WindowId> {
    workspace_id: WorkspaceId,
    position: StickyRestorePosition,
    next_to: Option<WindowId>,
}

/// Whether to activate a newly added window.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ActivateWindow {
    /// Activate unconditionally.
    Yes,
    /// Activate based on heuristics.
    #[default]
    Smart,
    /// Do not activate.
    No,
}

/// Where to put a newly added window.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum AddWindowTarget<'a, W: LayoutElement> {
    /// No particular preference.
    #[default]
    Auto,
    /// On this output.
    Output(&'a Output),
    /// On this workspace.
    Workspace(WorkspaceId),
    /// Next to this existing window.
    NextTo(&'a W::Id),
}

/// Type of the window hit from `window_under()`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HitType {
    /// The hit is within a window's input region and can be used for sending events to it.
    Input {
        /// Position of the window's buffer.
        win_pos: Point<f64, Logical>,
    },
    /// The hit can activate a window, but it is not in the input region so cannot send events.
    ///
    /// For example, this could be clicking on a tile border outside the window.
    Activate {
        /// Whether the hit was on the tab indicator.
        is_tab_indicator: bool,
    },
}

#[derive(Debug)]
enum OverviewProgress {
    Animation(Animation),
    Gesture(OverviewGesture),
    Open,
}

#[derive(Debug)]
struct OverviewGesture {
    tracker: SwipeTracker,
    /// Start point.
    start: f64,
    /// Current progress.
    value: f64,
}

/// Layer of windows to render.
#[derive(Clone, Copy)]
pub enum RenderLayer {
    Normal,
    /// Windows currently moving between workspaces.
    MovingBetweenWorkspaces,
}

impl SizingMode {
    #[must_use]
    pub fn is_normal(&self) -> bool {
        matches!(self, Self::Normal)
    }

    #[must_use]
    pub fn is_fullscreen(&self) -> bool {
        matches!(self, Self::Fullscreen)
    }

    #[must_use]
    pub fn is_maximized(&self) -> bool {
        matches!(self, Self::Maximized)
    }
}

impl<W: LayoutElement> InteractiveMoveState<W> {
    fn moving(&self) -> Option<&InteractiveMoveData<W>> {
        match self {
            InteractiveMoveState::Moving(move_) => Some(move_),
            _ => None,
        }
    }

    fn moving_mut(&mut self) -> Option<&mut InteractiveMoveData<W>> {
        match self {
            InteractiveMoveState::Moving(move_) => Some(move_),
            _ => None,
        }
    }
}

impl<W: LayoutElement> InteractiveMoveData<W> {
    fn tile_render_location(&self, zoom: f64) -> Point<f64, Logical> {
        let scale = Scale::from(self.output.current_scale().fractional_scale());

        // A detached tile and its pointer anchor are both in physical coordinates.
        let window_size = self.tile.window_size();
        let window_loc = self.tile.window_loc();

        let pointer_offset_within_window = Point::from((
            window_size.w * self.pointer_ratio_within_window.0,
            window_size.h * self.pointer_ratio_within_window.1,
        ));
        let pos = self.pointer_pos_within_output
            - (pointer_offset_within_window + window_loc - self.tile.render_offset()).upscale(zoom);
        // Round to physical pixels.
        pos.to_physical_precise_round(scale).to_logical(scale)
    }
}

impl ActivateWindow {
    pub fn map_smart(self, f: impl FnOnce() -> bool) -> bool {
        match self {
            ActivateWindow::Yes => true,
            ActivateWindow::Smart => f(),
            ActivateWindow::No => false,
        }
    }
}

impl HitType {
    pub fn offset_win_pos(mut self, offset: Point<f64, Logical>) -> Self {
        match &mut self {
            HitType::Input { win_pos } => *win_pos += offset,
            HitType::Activate { .. } => (),
        }
        self
    }

    pub fn hit_tile<W: LayoutElement>(
        tile: &Tile<W>,
        tile_pos: Point<f64, Logical>,
        point: Point<f64, Logical>,
    ) -> Option<(&W, Self)> {
        let pos_within_tile = point - tile_pos;
        tile.hit(pos_within_tile)
            .map(|hit| (tile.window(), hit.offset_win_pos(tile_pos)))
    }

    pub fn to_activate(self) -> Self {
        match self {
            HitType::Input { .. } => HitType::Activate {
                is_tab_indicator: false,
            },
            HitType::Activate { .. } => self,
        }
    }
}

impl Options {
    fn from_config(config: &Config) -> Self {
        Self {
            layout: config.layout.clone(),
            animations: config.animations.clone(),
            gestures: config.gestures,
            overview: config.overview.clone(),
            blur: config.blur,
            disable_resize_throttling: config.debug.disable_resize_throttling,
            disable_transactions: config.debug.disable_transactions,
            deactivate_unfocused_windows: config.debug.deactivate_unfocused_windows,
            shaders_in_capture: config.shaders_in_capture,
        }
    }

    fn with_merged_layout(mut self, part: Option<&niri_config::LayoutPart>) -> Self {
        if let Some(part) = part {
            self.layout.merge_with(part);
        }
        self
    }

    fn adjusted_for_scale(mut self, scale: f64) -> Self {
        self.layout.gaps = round_logical_in_physical_max1(scale, self.layout.gaps);
        self
    }
}

impl OverviewProgress {
    fn value(&self) -> f64 {
        match self {
            OverviewProgress::Animation(anim) => anim.value(),
            OverviewProgress::Gesture(gesture) => gesture.value,
            OverviewProgress::Open => 1.,
        }
    }

    fn is_animation(&self) -> bool {
        matches!(self, OverviewProgress::Animation(_))
    }
}

impl RenderLayer {
    /// Returns `true` if the render layer is [`Normal`].
    ///
    /// [`Normal`]: RenderLayer::Normal
    #[must_use]
    pub fn is_normal(&self) -> bool {
        matches!(self, Self::Normal)
    }
}

impl<W: LayoutElement> Layout<W> {
    pub fn new(clock: Clock, config: &Config) -> Self {
        Self::with_options_and_workspaces(clock, config, Options::from_config(config))
    }

    pub fn with_options(clock: Clock, options: Options) -> Self {
        Self {
            monitor_set: MonitorSet::NoOutputs { workspaces: vec![] },
            is_active: true,
            last_active_workspace_id: HashMap::new(),
            interactive_move: None,
            dnd: None,
            clock,
            update_render_elements_time: Duration::ZERO,
            overview_open: false,
            overview_progress: None,
            carousel_rotation: 0.,
            carousel_sources: Vec::new(),
            workspace_carousels: HashMap::new(),
            carousel_camera_elevation: None,
            carousel_closing: None,
            carousel_rotation_anim: None,
            carousel_pullback: None,
            floating_hidden: false,
            options: Rc::new(options),
        }
    }

    fn with_options_and_workspaces(clock: Clock, config: &Config, options: Options) -> Self {
        let opts = Rc::new(options);
        let floating_hidden = false;

        let workspaces = config
            .workspaces
            .iter()
            .map(|ws| {
                Workspace::new_with_config_no_outputs(
                    Some(ws.clone()),
                    clock.clone(),
                    opts.clone(),
                    floating_hidden,
                )
            })
            .collect();

        Self {
            monitor_set: MonitorSet::NoOutputs { workspaces },
            is_active: true,
            last_active_workspace_id: HashMap::new(),
            interactive_move: None,
            dnd: None,
            clock,
            update_render_elements_time: Duration::ZERO,
            overview_open: false,
            overview_progress: None,
            carousel_rotation: 0.,
            carousel_sources: Vec::new(),
            workspace_carousels: HashMap::new(),
            carousel_camera_elevation: None,
            carousel_closing: None,
            carousel_rotation_anim: None,
            carousel_pullback: None,
            floating_hidden,
            options: opts,
        }
    }

    /// Toggles a named workspace between hidden and visible.
    ///
    /// Returns the new visibility (`Some(true)` when the workspace is now visible), or `None`
    /// when there is no workspace with that name.
    pub fn toggle_workspace_visibility(&mut self, workspace_name: String) -> Option<bool> {
        let monitor = self.monitor_for_workspace_mut(&workspace_name)?;
        let ws_idx = monitor.find_named_workspace_index(&workspace_name)?;

        if monitor.workspaces[ws_idx].hidden {
            self.unhide_workspace(&workspace_name);
            Some(true)
        } else {
            self.hide_workspace(&workspace_name);
            Some(false)
        }
    }

    /// Hides a named workspace.
    ///
    /// Returns `Some(true)` if the workspace was hidden by this call, `Some(false)` if it was
    /// already hidden, or `None` when there is no workspace with that name.
    pub fn hide_workspace(&mut self, workspace_name: &str) -> Option<bool> {
        let monitor = self.monitor_for_workspace_mut(workspace_name)?;
        let ws_idx = monitor.find_named_workspace_index(workspace_name)?;

        if monitor.workspaces[ws_idx].hidden {
            return Some(false);
        }

        monitor.hide_workspace_by_idx(ws_idx);
        Some(true)
    }

    /// Makes a named workspace permanently visible.
    ///
    /// A workspace that was only temporarily shown (focused by name while hidden, so it would
    /// re-hide on leaving) becomes permanently visible too. Returns `Some(true)` if anything
    /// changed, `Some(false)` if the workspace was already visible, or `None` when there is no
    /// workspace with that name.
    pub fn unhide_workspace(&mut self, workspace_name: &str) -> Option<bool> {
        let monitor = self.monitor_for_workspace_mut(workspace_name)?;
        let ws_idx = monitor.find_named_workspace_index(workspace_name)?;
        let ws = &mut monitor.workspaces[ws_idx];

        if !ws.hidden {
            let was_temporary = ws.needs_hidden;
            ws.needs_hidden = false;
            return Some(was_temporary);
        }

        let id = ws.id();
        monitor.unhide_workspace_by_id(id, false);
        monitor.clean_up_workspaces();
        Some(true)
    }

    pub fn add_output(
        &mut self,
        output: Output,
        layout_config: Option<LayoutPart>,
        isolated: bool,
    ) {
        self.monitor_set = match mem::take(&mut self.monitor_set) {
            MonitorSet::Normal {
                mut monitors,
                primary_idx,
                active_monitor_idx,
            } => {
                let new_output_idx = monitors.len();
                let mut workspaces = vec![];
                for source_idx in 0..monitors.len() {
                    let mut stopped_ws_switch = false;

                    for i in (0..monitors[source_idx].workspaces.len()).rev() {
                        let preferred = monitors[source_idx].workspaces[i].find_preferred_output(
                            monitors
                                .iter()
                                .map(|monitor| &monitor.output)
                                .chain(std::iter::once(&output)),
                        ) == Some(new_output_idx);
                        if !preferred {
                            continue;
                        }

                        let source = &mut monitors[source_idx];
                        let ws = source.workspaces.remove(i);

                        // FIXME: this can be coded in a way that the workspace switch won't be
                        // affected if the removed workspace is invisible. But this is good enough
                        // for now.
                        if source.workspace_switch.is_some() {
                            source.workspace_switch = None;
                            stopped_ws_switch = true;
                        }

                        // The user could've closed a window while remaining on this workspace, on
                        // another monitor. However, we will add an empty workspace in the end
                        // instead.
                        if ws.has_windows_or_name() {
                            workspaces.push(ws);
                        }

                        if i <= source.active_workspace_idx
                            // Generally when moving the currently active workspace, we want to
                            // fall back to the workspace above, so as not to end up on the last
                            // empty workspace. However, with empty workspace above first, when
                            // moving the workspace at index 1 (first non-empty), we want to stay
                            // at index 1, so as once again not to end up on an empty workspace.
                            //
                            // This comes into play at compositor startup when having named
                            // workspaces set up across multiple monitors. Without this check, the
                            // first monitor to connect can end up with the first empty workspace
                            // focused instead of the first named workspace.
                            && !(source.options.layout.empty_workspace_above_first
                                && source.active_workspace_idx == 1)
                        {
                            source.active_workspace_idx =
                                source.active_workspace_idx.saturating_sub(1);
                        }
                    }

                    let source = &mut monitors[source_idx];

                    // If we stopped a workspace switch, then we might need to clean up workspaces.
                    // Also if empty_workspace_above_first is set and there are only 2 workspaces
                    // left, both will be empty and one of them needs to be removed.
                    // clean_up_workspaces takes care of this.
                    //
                    // The second case can also be hit with a workspace switch still active
                    // (nothing was moved to the new output, but e.g. an overview gesture is in
                    // progress) — there, len == 2 may include a hidden workspace rather than two
                    // empty ones, and clean_up_workspaces asserts no switch is active. Defer to
                    // the cleanup that runs when the switch finishes.
                    if stopped_ws_switch
                        || (source.workspace_switch.is_none()
                            && source.options.layout.empty_workspace_above_first
                            && source.workspaces.len() == 2)
                    {
                        source.clean_up_workspaces();
                    }
                }
                workspaces.reverse();

                let ws_id_to_activate = self.last_active_workspace_id.remove(&output.name());

                let mut monitor = Monitor::new(
                    output,
                    workspaces,
                    ws_id_to_activate,
                    self.clock.clone(),
                    self.floating_hidden,
                    self.options.clone(),
                    layout_config,
                    isolated,
                );
                // Isolated outputs never enter the overview. In consolidated mode a
                // hotplugged output is never the active (host) monitor, so it joins on
                // its live desktop: no overview flag and no progress (see
                // `set_monitors_overview_state`).
                let consolidated = self.options.overview.consolidated_carousel.is_some();
                monitor.overview_open = self.overview_open && !isolated && !consolidated;
                let progress = if consolidated {
                    None
                } else {
                    self.overview_progress.as_ref()
                };
                monitor.set_overview_progress(progress);
                monitors.push(monitor);

                MonitorSet::Normal {
                    monitors,
                    primary_idx,
                    active_monitor_idx,
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                let ws_id_to_activate = self.last_active_workspace_id.remove(&output.name());

                let mut monitor = Monitor::new(
                    output,
                    workspaces,
                    ws_id_to_activate,
                    self.clock.clone(),
                    self.floating_hidden,
                    self.options.clone(),
                    layout_config,
                    isolated,
                );
                // Isolated outputs never enter the overview.
                monitor.overview_open = self.overview_open && !isolated;
                monitor.set_overview_progress(self.overview_progress.as_ref());

                MonitorSet::Normal {
                    monitors: vec![monitor],
                    primary_idx: 0,
                    active_monitor_idx: 0,
                }
            }
        }
    }

    pub fn remove_output(&mut self, output: &Output) {
        self.monitor_set = match mem::take(&mut self.monitor_set) {
            MonitorSet::Normal {
                mut monitors,
                mut primary_idx,
                mut active_monitor_idx,
            } => {
                let Some(idx) = monitors.iter().position(|mon| &mon.output == output) else {
                    return;
                };
                let monitor = monitors.remove(idx);

                self.last_active_workspace_id.insert(
                    monitor.output_name().clone(),
                    monitor.workspaces[monitor.active_workspace_idx].id(),
                );

                let (mut workspaces, sticky_tiles) = monitor.into_workspaces_and_sticky();

                if monitors.is_empty() {
                    // Removed the last monitor.

                    for ws in &mut workspaces {
                        // Reset base options to layout ones.
                        ws.update_config(self.options.clone());
                    }

                    // Sticky tiles need a workspace to live in; an empty unnamed
                    // workspace is otherwise not allowed in NoOutputs.
                    if workspaces.is_empty() && !sticky_tiles.is_empty() {
                        workspaces.push(Workspace::new_no_outputs(
                            self.clock.clone(),
                            self.options.clone(),
                            self.floating_hidden,
                        ));
                    }

                    if !sticky_tiles.is_empty() {
                        let ws = &mut workspaces[0];
                        for tile in sticky_tiles {
                            let width = ColumnWidth::Fixed(tile.tile_expected_or_current_size().w);
                            ws.add_tile(
                                tile,
                                WorkspaceAddWindowTarget::Auto,
                                ActivateWindow::No,
                                width,
                                false,
                                true,
                                None,
                            );
                        }
                    }

                    MonitorSet::NoOutputs { workspaces }
                } else {
                    if primary_idx >= idx {
                        // Update primary_idx to either still point at the same monitor, or at some
                        // other monitor if the primary has been removed.
                        primary_idx = primary_idx.saturating_sub(1);
                    }
                    if active_monitor_idx >= idx {
                        // Update active_monitor_idx to either still point at the same monitor, or
                        // at some other monitor if the active monitor has
                        // been removed.
                        active_monitor_idx = active_monitor_idx.saturating_sub(1);
                    }

                    for target_idx in 0..monitors.len() {
                        let target_workspaces = workspaces
                            .extract_if(.., |ws| {
                                ws.find_preferred_output(
                                    monitors.iter().map(|monitor| &monitor.output),
                                )
                                .unwrap_or(primary_idx)
                                    == target_idx
                            })
                            .collect();
                        monitors[target_idx].append_workspaces(target_workspaces);
                    }

                    let primary = &mut monitors[primary_idx];
                    for tile in sticky_tiles {
                        primary.add_sticky_tile(tile, false);
                    }

                    MonitorSet::Normal {
                        monitors,
                        primary_idx,
                        active_monitor_idx,
                    }
                }
            }
            MonitorSet::NoOutputs { .. } => {
                panic!("tried to remove output when there were already none")
            }
        };

        self.reconcile_carousel_sources();

        // If the removed output was the active one, active_monitor_idx above
        // silently shifted onto whichever monitor now sits at that index.
        // Per-monitor overview participation (`Monitor::overview_open`) is
        // keyed off the active monitor in consolidated mode, so it needs to
        // be recomputed for the new active monitor, same as focus_output's
        // active-change path does.
        if self.overview_open {
            self.set_monitors_overview_state();
        }
    }

    pub fn add_column_by_idx(
        &mut self,
        monitor_idx: usize,
        workspace_idx: usize,
        column: Column<W>,
        activate: bool,
    ) {
        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            panic!()
        };

        monitors[monitor_idx].add_column(workspace_idx, column, activate, None);

        if activate {
            *active_monitor_idx = monitor_idx;
        }
    }

    /// Adds a new window to the layout.
    ///
    /// Returns an output that the window was added to, if there were any outputs.
    pub fn add_window(
        &mut self,
        window: W,
        target: AddWindowTarget<W>,
        width: Option<PresetSize>,
        height: Option<PresetSize>,
        is_full_width: bool,
        is_floating: bool,
        is_sticky: bool,
        activate: ActivateWindow,
        force_unhide_workspace: bool,
    ) -> Option<Output> {
        let scrolling_height = height.map(SizeChange::from);
        let id = window.id().clone();

        match &mut self.monitor_set {
            MonitorSet::Normal {
                monitors,
                active_monitor_idx,
                ..
            } => {
                let (mon_idx, target) = match target {
                    AddWindowTarget::Auto => (*active_monitor_idx, MonitorAddWindowTarget::Auto),
                    AddWindowTarget::Output(output) => {
                        let mon_idx = monitors
                            .iter()
                            .position(|mon| mon.output == *output)
                            .unwrap();

                        (mon_idx, MonitorAddWindowTarget::Auto)
                    }
                    AddWindowTarget::Workspace(ws_id) => {
                        let mon_idx = monitors.iter().position(|mon| mon.has_ws(ws_id)).unwrap();

                        (
                            mon_idx,
                            MonitorAddWindowTarget::Workspace {
                                id: ws_id,
                                column_idx: None,
                            },
                        )
                    }
                    AddWindowTarget::NextTo(next_to) => {
                        if let Some(output) = self
                            .interactive_move
                            .as_ref()
                            .and_then(|move_| {
                                if let InteractiveMoveState::Moving(move_) = move_ {
                                    Some(move_)
                                } else {
                                    None
                                }
                            })
                            .filter(|move_| next_to == move_.tile.window().id())
                            .map(|move_| move_.output.clone())
                        {
                            // The next_to window is being interactively moved.
                            let mon_idx = monitors
                                .iter()
                                .position(|mon| mon.output == output)
                                .unwrap_or(*active_monitor_idx);

                            (mon_idx, MonitorAddWindowTarget::Auto)
                        } else {
                            if let Some(mon_idx) = monitors
                                .iter()
                                .position(|mon| mon.sticky_has_window(next_to))
                            {
                                (mon_idx, MonitorAddWindowTarget::Auto)
                            } else {
                                let mon_idx = monitors
                                    .iter()
                                    .position(|mon| {
                                        mon.workspaces.iter().any(|ws| ws.has_window(next_to))
                                    })
                                    .unwrap();
                                (mon_idx, MonitorAddWindowTarget::NextTo(next_to))
                            }
                        }
                    }
                };
                let mon = &mut monitors[mon_idx];

                let (ws_idx, _) = mon.resolve_add_window_target(target);
                let ws = &mon.workspaces[ws_idx];
                let scrolling_width = ws.resolve_scrolling_width(&window, width);

                mon.add_window(
                    window,
                    target,
                    activate,
                    scrolling_width,
                    is_full_width,
                    is_floating,
                    is_sticky,
                    force_unhide_workspace,
                );

                if activate.map_smart(|| false) {
                    *active_monitor_idx = mon_idx;
                }

                // Set the default height for scrolling windows.
                if !is_floating {
                    if let Some(change) = scrolling_height {
                        let ws = mon
                            .workspaces
                            .iter_mut()
                            .find(|ws| ws.has_window(&id))
                            .unwrap();
                        ws.set_window_height(Some(&id), change);
                    }
                }
                let output = mon.output.clone();
                if (is_floating || is_sticky) && activate != ActivateWindow::No {
                    self.reconcile_floating_hidden();
                }
                Some(output)
            }
            MonitorSet::NoOutputs { workspaces } => {
                let (ws_idx, target) = match target {
                    AddWindowTarget::Auto => {
                        if workspaces.is_empty() {
                            workspaces.push(Workspace::new_no_outputs(
                                self.clock.clone(),
                                self.options.clone(),
                                self.floating_hidden,
                            ));
                        }

                        (0, WorkspaceAddWindowTarget::Auto)
                    }
                    AddWindowTarget::Output(_) => panic!(),
                    AddWindowTarget::Workspace(ws_id) => {
                        let ws_idx = workspaces.iter().position(|ws| ws.id() == ws_id).unwrap();
                        (ws_idx, WorkspaceAddWindowTarget::Auto)
                    }
                    AddWindowTarget::NextTo(next_to) => {
                        if self
                            .interactive_move
                            .as_ref()
                            .and_then(|move_| {
                                if let InteractiveMoveState::Moving(move_) = move_ {
                                    Some(move_)
                                } else {
                                    None
                                }
                            })
                            .filter(|move_| next_to == move_.tile.window().id())
                            .is_some()
                        {
                            // The next_to window is being interactively moved. If there are no
                            // other windows, we may have no workspaces at all.
                            if workspaces.is_empty() {
                                workspaces.push(Workspace::new_no_outputs(
                                    self.clock.clone(),
                                    self.options.clone(),
                                    self.floating_hidden,
                                ));
                            }

                            (0, WorkspaceAddWindowTarget::Auto)
                        } else {
                            let ws_idx = workspaces
                                .iter()
                                .position(|ws| ws.has_window(next_to))
                                .unwrap();
                            (ws_idx, WorkspaceAddWindowTarget::NextTo(next_to))
                        }
                    }
                };
                let ws = &mut workspaces[ws_idx];

                let scrolling_width = ws.resolve_scrolling_width(&window, width);

                let tile = ws.make_tile(window);
                ws.add_tile(
                    tile,
                    target,
                    activate,
                    scrolling_width,
                    is_full_width,
                    is_floating || is_sticky,
                    None,
                );

                // Set the default height for scrolling windows.
                if !is_floating {
                    if let Some(change) = scrolling_height {
                        ws.set_window_height(Some(&id), change);
                    }
                }
                if (is_floating || is_sticky) && activate != ActivateWindow::No {
                    self.reconcile_floating_hidden();
                }

                None
            }
        }
    }

    pub fn remove_window(
        &mut self,
        window: &W::Id,
        transaction: Transaction,
    ) -> Option<RemovedTile<W>> {
        let on_active_workspace = self
            .active_workspace()
            .is_some_and(|ws| ws.has_window(window));

        let removed = self.take_window(window, transaction)?;

        // Removing the last tiled window on the focused workspace hands focus to its floating
        // windows, so they have to become visible.
        if self.floating_hidden
            && on_active_workspace
            && !removed.is_floating
            && self
                .active_workspace()
                .is_some_and(|ws| ws.scrolling().is_empty() && !ws.floating().is_empty())
        {
            self.set_floating_hidden(false);
        }

        Some(removed)
    }

    /// Removes the window from the layout without unhiding floating windows.
    fn take_window(&mut self, window: &W::Id, transaction: Transaction) -> Option<RemovedTile<W>> {
        if let Some(state) = &self.interactive_move {
            match state {
                InteractiveMoveState::Starting { window_id, .. } => {
                    if window_id == window {
                        self.interactive_move_end(window);
                    }
                }
                InteractiveMoveState::Moving(move_) => {
                    if move_.tile.window().id() == window {
                        let Some(InteractiveMoveState::Moving(mut move_)) =
                            self.interactive_move.take()
                        else {
                            unreachable!()
                        };

                        for mon in self.monitors_mut() {
                            mon.dnd_scroll_gesture_end();
                        }

                        // Unlock the view on the workspaces.
                        for ws in self.workspaces_mut() {
                            ws.dnd_scroll_gesture_end();
                        }

                        if let Some(physics) = &mut move_.tile.drag_physics {
                            physics.grabbed = false;
                        }

                        return Some(RemovedTile {
                            tile: move_.tile,
                            width: move_.width,
                            is_full_width: move_.is_full_width,
                            is_floating: move_.is_floating,
                            is_sticky: move_.is_sticky,
                        });
                    }
                }
            }
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if let Some(removed) = mon.remove_sticky_tile(window) {
                        return Some(removed);
                    }

                    for (idx, ws) in mon.workspaces.iter_mut().enumerate() {
                        if ws.has_window(window) {
                            let removed = ws.remove_tile(window, transaction);

                            // Clean up empty workspaces that are not active and not last.
                            if !ws.has_windows_or_name()
                                && idx != mon.active_workspace_idx
                                && idx != mon.workspaces.len() - 1
                                && mon.workspace_switch.is_none()
                            {
                                mon.workspaces.remove(idx);
                                mon.shift_hidden_original_indices_for_removal(idx);

                                if idx < mon.active_workspace_idx {
                                    mon.active_workspace_idx -= 1;
                                }
                            }

                            // Special case handling when empty_workspace_above_first is set and all
                            // workspaces are empty. With a hidden workspace present
                            // ([empty, hidden-named]) there is nothing to collapse.
                            if mon.options.layout.empty_workspace_above_first
                                && mon.workspaces.len() == 2
                                && mon.workspace_switch.is_none()
                                && !mon.workspaces.iter().any(|ws| ws.hidden)
                            {
                                assert!(!mon.workspaces[0].has_windows_or_name());
                                assert!(!mon.workspaces[1].has_windows_or_name());
                                mon.workspaces.remove(1);
                                mon.active_workspace_idx = 0;
                            }
                            return Some(removed);
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for (idx, ws) in workspaces.iter_mut().enumerate() {
                    if ws.has_window(window) {
                        let removed = ws.remove_tile(window, transaction);

                        // Clean up empty workspaces.
                        if !ws.has_windows_or_name() {
                            workspaces.remove(idx);
                        }

                        return Some(removed);
                    }
                }
            }
        }

        None
    }

    pub fn descendants_added(&mut self, id: &W::Id) -> bool {
        for mon in self.monitors_mut() {
            if mon.sticky.descendants_added(id) {
                return true;
            }
        }

        for ws in self.workspaces_mut() {
            if ws.descendants_added(id) {
                return true;
            }
        }

        false
    }

    pub fn update_window(&mut self, window: &W::Id, serial: Option<Serial>) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if move_.tile.window().id() == window {
                // Do this before calling update_window() so it can get up-to-date info.
                if let Some(serial) = serial {
                    move_.tile.window_mut().on_commit(serial);
                }

                move_.tile.update_window();
                return;
            }
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if mon.sticky.has_window(window) {
                        mon.sticky.update_window(window, serial);
                        return;
                    }

                    for ws in &mut mon.workspaces {
                        if ws.has_window(window) {
                            ws.update_window(window, serial);
                            return;
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for ws in workspaces {
                    if ws.has_window(window) {
                        ws.update_window(window, serial);
                        return;
                    }
                }
            }
        }
    }

    pub fn find_workspace_by_id(&self, id: WorkspaceId) -> Option<(usize, &Workspace<W>)> {
        match &self.monitor_set {
            MonitorSet::Normal { ref monitors, .. } => {
                for mon in monitors {
                    if let Some(index) = mon.idx_of_ws(id) {
                        let workspace = &mon.workspaces[index];
                        return Some((index, workspace));
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                if let Some((index, workspace)) =
                    workspaces.iter().enumerate().find(|(_, w)| w.id() == id)
                {
                    return Some((index, workspace));
                }
            }
        }

        None
    }

    /// Whether `window` currently sits on a hidden workspace.
    ///
    /// Used when placing a child window: a dialog must not follow its parent onto a hidden
    /// workspace, where it would be invisible and unreachable.
    pub fn window_is_on_hidden_workspace(&self, window: &W::Id) -> bool {
        self.workspaces()
            .any(|(_, _, ws)| ws.hidden && ws.has_window(window))
    }

    pub fn find_workspace_by_name(&self, workspace_name: &str) -> Option<(usize, &Workspace<W>)> {
        match &self.monitor_set {
            MonitorSet::Normal { ref monitors, .. } => {
                for mon in monitors {
                    if let Some((index, workspace)) =
                        mon.workspaces.iter().enumerate().find(|(_, w)| {
                            w.name
                                .as_ref()
                                .is_some_and(|name| name.eq_ignore_ascii_case(workspace_name))
                        })
                    {
                        return Some((index, workspace));
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                if let Some((index, workspace)) = workspaces.iter().enumerate().find(|(_, w)| {
                    w.name
                        .as_ref()
                        .is_some_and(|name| name.eq_ignore_ascii_case(workspace_name))
                }) {
                    return Some((index, workspace));
                }
            }
        }

        None
    }

    pub fn find_workspace_by_ref(
        &mut self,
        reference: WorkspaceReference,
    ) -> Option<&mut Workspace<W>> {
        if let WorkspaceReference::Index(index) = reference {
            self.active_monitor().and_then(|m| {
                // A plain workspace index addresses the visible region; hidden workspaces
                // sit past its end and are only reachable by name or id.
                let visible_count = m.visible_workspace_count();
                let index = index.saturating_sub(1) as usize;
                (index < visible_count).then(|| &mut m.workspaces[index])
            })
        } else {
            self.workspaces_mut().find(|ws| match &reference {
                WorkspaceReference::Name(ref_name) => ws
                    .name
                    .as_ref()
                    .is_some_and(|name| name.eq_ignore_ascii_case(ref_name)),
                WorkspaceReference::Id(id) => ws.id().get() == *id,
                WorkspaceReference::Index(_) => unreachable!(),
            })
        }
    }

    pub fn unname_workspace(&mut self, workspace_name: &str) {
        self.unname_workspace_by_ref(WorkspaceReference::Name(workspace_name.into()));
    }

    pub fn unname_workspace_by_ref(&mut self, reference: WorkspaceReference) {
        let id = self.find_workspace_by_ref(reference).map(|ws| ws.id());
        if let Some(id) = id {
            self.unname_workspace_by_id(id);
        }
    }

    pub fn unname_workspace_by_id(&mut self, id: WorkspaceId) {
        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if mon.unname_workspace(id) {
                        return;
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                for (idx, ws) in workspaces.iter_mut().enumerate() {
                    if ws.id() == id {
                        // Unnaming removes the only way to unhide this workspace later
                        // (unhide/toggle-visibility both look workspaces up by name), so
                        // it must not be left hidden or pending a hide-on-switch-away.
                        ws.hidden = false;
                        ws.needs_hidden = false;
                        ws.unname();

                        // Clean up empty workspaces.
                        if !ws.has_windows() {
                            workspaces.remove(idx);
                        }

                        return;
                    }
                }
            }
        }
    }

    pub fn find_window_and_output(&self, wl_surface: &WlSurface) -> Option<(&W, Option<&Output>)> {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().is_wl_surface(wl_surface) {
                return Some((move_.tile.window(), Some(&move_.output)));
            }
        }

        match &self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if let Some(window) = mon
                        .sticky
                        .tiles()
                        .find(|tile| tile.window().is_wl_surface(wl_surface))
                        .map(Tile::window)
                    {
                        return Some((window, Some(&mon.output)));
                    }

                    for ws in &mon.workspaces {
                        if let Some(window) = ws.find_wl_surface(wl_surface) {
                            return Some((window, Some(&mon.output)));
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                for ws in workspaces {
                    if let Some(window) = ws.find_wl_surface(wl_surface) {
                        return Some((window, None));
                    }
                }
            }
        }

        None
    }

    pub fn find_window_and_output_mut(
        &mut self,
        wl_surface: &WlSurface,
    ) -> Option<(&mut W, Option<&Output>)> {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if move_.tile.window().is_wl_surface(wl_surface) {
                return Some((move_.tile.window_mut(), Some(&move_.output)));
            }
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if let Some(window) = mon
                        .sticky
                        .tiles_mut()
                        .find(|tile| tile.window().is_wl_surface(wl_surface))
                        .map(Tile::window_mut)
                    {
                        return Some((window, Some(&mon.output)));
                    }

                    for ws in &mut mon.workspaces {
                        if let Some(window) = ws.find_wl_surface_mut(wl_surface) {
                            return Some((window, Some(&mon.output)));
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                for ws in workspaces {
                    if let Some(window) = ws.find_wl_surface_mut(wl_surface) {
                        return Some((window, None));
                    }
                }
            }
        }

        None
    }

    /// Computes the window-geometry-relative target rect for popup unconstraining.
    ///
    /// We will try to fit popups inside this rect.
    ///
    /// If `overflow` is true, prefer to return the working area region even for the scrolling
    /// layout where popups are normally kept constrained to the column width. This is used for
    /// IME popups where this is a more expected behavior.
    pub fn popup_target_rect(&self, window: &W::Id, overflow: bool) -> Rectangle<f64, Logical> {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == window {
                // Follow the scrolling layout logic.
                let output_size = output_size(&move_.output);
                let tile_pos = move_.tile_render_location(1.);

                let target = if overflow {
                    let mut target = Rectangle::from_size(output_size);
                    target.loc -= tile_pos;
                    target.loc -= move_.tile.window_loc();
                    target
                } else {
                    let width = move_.tile.window_size().w;
                    let height = output_size.h;
                    let mut target = Rectangle::from_size(Size::from((width, height)));
                    // FIXME: ideally this shouldn't include the tile render offset, but the code
                    // duplication would be a bit annoying for this edge case.
                    target.loc.y -= tile_pos.y;
                    target.loc.y -= move_.tile.window_loc().y;
                    target
                };

                return target;
            }
        }

        if let MonitorSet::Normal { monitors, .. } = &self.monitor_set {
            if let Some(mon) = monitors.iter().find(|mon| mon.sticky_has_window(window)) {
                if let Some(target) = mon.sticky.popup_target_rect(window) {
                    return target;
                }
            }
        }

        self.workspaces()
            .find_map(|(_, _, ws)| ws.popup_target_rect(window, overflow))
            .unwrap()
    }

    pub fn update_output_size(&mut self, output: &Output) {
        let _span = tracy_client::span!("Layout::update_output_size");

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if move_.output == *output {
                let scale = move_.output.current_scale();
                move_
                    .tile
                    .window()
                    .set_preferred_scale_transform(scale, move_.output.current_transform());

                let view_size = output_size(&move_.output);
                let scale = scale.fractional_scale();
                let options = Options::clone(&self.options)
                    .with_merged_layout(move_.output_config.as_ref())
                    .with_merged_layout(move_.workspace_config.as_ref().map(|(_, c)| c))
                    .adjusted_for_scale(scale);
                move_.tile.update_config(view_size, scale, Rc::new(options));
            }
        }

        let Some(mon) = self.monitor_for_output_mut(output) else {
            error!("monitor missing in update_output_size()");
            return;
        };

        mon.update_output_size();
    }

    pub fn scroll_amount_to_activate(&self, window: &W::Id) -> f64 {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == window {
                return 0.;
            }
        }

        for mon in self.monitors() {
            for ws in &mon.workspaces {
                if ws.has_window(window) {
                    return ws.scroll_amount_to_activate(window);
                }
            }
        }

        0.
    }

    pub fn should_trigger_focus_follows_mouse_on(&self, window: &W::Id) -> bool {
        // During an animation, it's easy to trigger focus-follows-mouse on the previous workspace,
        // especially when clicking to switch workspace on a bar of some kind. This cancels the
        // workspace switch, which is annoying and not intended.
        //
        // This function allows focus-follows-mouse to trigger only on the animation target
        // workspace.
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == window {
                return true;
            }
        }

        let MonitorSet::Normal { monitors, .. } = &self.monitor_set else {
            return true;
        };

        if self.is_sticky_window(window) {
            return true;
        }

        let (mon, ws_idx) = monitors
            .iter()
            .find_map(|mon| {
                mon.workspaces
                    .iter()
                    .position(|ws| ws.has_window(window))
                    .map(|ws_idx| (mon, ws_idx))
            })
            .unwrap();

        // During a gesture, focus-follows-mouse does not cause any unintended workspace switches.
        if let Some(WorkspaceSwitch::Gesture(_)) = mon.workspace_switch {
            return true;
        }

        ws_idx == mon.active_workspace_idx
    }

    pub fn activate_window(&mut self, window: &W::Id) {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == window {
                return;
            }
        }

        let mut monitor_changed = false;

        {
            let MonitorSet::Normal {
                monitors,
                active_monitor_idx,
                ..
            } = &mut self.monitor_set
            else {
                return;
            };

            let mut handled_sticky = false;
            for (monitor_idx, mon) in monitors.iter_mut().enumerate() {
                if mon.sticky_has_window(window) {
                    if mon.activate_sticky_window(window) {
                        monitor_changed = *active_monitor_idx != monitor_idx;
                        *active_monitor_idx = monitor_idx;
                    }
                    handled_sticky = true;
                    break;
                }
            }

            if !handled_sticky {
                'outer: for (monitor_idx, mon) in monitors.iter_mut().enumerate() {
                    for (workspace_idx, ws) in mon.workspaces.iter_mut().enumerate() {
                        if ws.activate_window(window) {
                            monitor_changed = *active_monitor_idx != monitor_idx;
                            *active_monitor_idx = monitor_idx;
                            mon.focus_workspace();

                            // If currently in the middle of a vertical swipe between the target
                            // workspace and some other, don't switch the
                            // workspace.
                            match &mon.workspace_switch {
                                Some(WorkspaceSwitch::Gesture(gesture))
                                    if gesture.current_idx.floor() == workspace_idx as f64
                                        || gesture.current_idx.ceil() == workspace_idx as f64 => {}
                                _ => mon.switch_workspace(workspace_idx, false, true),
                            }

                            break 'outer;
                        }
                    }
                }
            }
        }

        self.reconcile_floating_hidden();

        if monitor_changed {
            // Mirrors `focus_output`: cancel any in-flight pull-back (its
            // phase driver re-resolves the *active* monitor on every step,
            // so changing which monitor is active out from under it would
            // let it transition on the wrong monitor's settle), and — since
            // this can happen while the overview is open (e.g. a
            // `FocusWindow` bind to a window on another output, or the
            // carousel lens focus-jump) — rebase the rotation home and
            // recompute per-monitor overview participation for the new
            // active monitor so it doesn't go stale.
            self.on_active_monitor_changed();
        }
    }

    pub fn activate_window_without_raising(&mut self, window: &W::Id) {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == window {
                return;
            }
        }

        let mut monitor_changed = false;

        {
            let MonitorSet::Normal {
                monitors,
                active_monitor_idx,
                ..
            } = &mut self.monitor_set
            else {
                return;
            };

            let mut handled_sticky = false;
            for (monitor_idx, mon) in monitors.iter_mut().enumerate() {
                if mon.sticky_has_window(window) {
                    if mon.activate_sticky_window_without_raising(window) {
                        monitor_changed = *active_monitor_idx != monitor_idx;
                        *active_monitor_idx = monitor_idx;
                    }
                    handled_sticky = true;
                    break;
                }
            }

            if !handled_sticky {
                'outer: for (monitor_idx, mon) in monitors.iter_mut().enumerate() {
                    for (workspace_idx, ws) in mon.workspaces.iter_mut().enumerate() {
                        if ws.activate_window_without_raising(window) {
                            monitor_changed = *active_monitor_idx != monitor_idx;
                            *active_monitor_idx = monitor_idx;
                            mon.focus_workspace();

                            // If currently in the middle of a vertical swipe between the target
                            // workspace and some other, don't switch the
                            // workspace.
                            match &mon.workspace_switch {
                                Some(WorkspaceSwitch::Gesture(gesture))
                                    if gesture.current_idx.floor() == workspace_idx as f64
                                        || gesture.current_idx.ceil() == workspace_idx as f64 => {}
                                _ => mon.switch_workspace(workspace_idx, false, true),
                            }

                            break 'outer;
                        }
                    }
                }
            }
        }

        self.reconcile_floating_hidden();

        if monitor_changed {
            // Mirrors `focus_output`: cancel any in-flight pull-back (its
            // phase driver re-resolves the *active* monitor on every step,
            // so changing which monitor is active out from under it would
            // let it transition on the wrong monitor's settle), and — since
            // this can happen while the overview is open (e.g. a
            // `FocusWindow` bind to a window on another output, or the
            // carousel lens focus-jump) — rebase the rotation home and
            // recompute per-monitor overview participation for the new
            // active monitor so it doesn't go stale.
            self.on_active_monitor_changed();
        }
    }

    pub fn active_output(&self) -> Option<&Output> {
        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &self.monitor_set
        else {
            return None;
        };

        Some(&monitors[*active_monitor_idx].output)
    }

    pub fn active_workspace(&self) -> Option<&Workspace<W>> {
        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &self.monitor_set
        else {
            return None;
        };

        let mon = &monitors[*active_monitor_idx];
        Some(&mon.workspaces[mon.active_workspace_idx])
    }

    pub fn active_workspace_mut(&mut self) -> Option<&mut Workspace<W>> {
        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            return None;
        };

        let mon = &mut monitors[*active_monitor_idx];
        mon.focus_workspace();
        Some(&mut mon.workspaces[mon.active_workspace_idx])
    }

    pub fn windows_for_output(&self, output: &Output) -> impl Iterator<Item = &W> + '_ {
        let MonitorSet::Normal { monitors, .. } = &self.monitor_set else {
            panic!()
        };

        let moving_window = self
            .interactive_move
            .as_ref()
            .and_then(|x| x.moving())
            .filter(|move_| move_.output == *output)
            .map(|move_| move_.tile.window())
            .into_iter();

        let mon = monitors.iter().find(|mon| &mon.output == output).unwrap();
        let sticky_windows = mon.sticky.tiles().map(Tile::window);
        let mon_windows = mon.workspaces.iter().flat_map(|ws| ws.windows());

        moving_window.chain(sticky_windows).chain(mon_windows)
    }

    /// Windows currently visible on `output`: the on-screen tiles of the active workspace, sticky
    /// windows, plus any window being interactively moved onto this output. Unlike
    /// [`Self::windows_for_output`], this excludes inactive workspaces and columns scrolled off the
    /// viewport — used to decide whether an animating window shader must force continuous redraws,
    /// so hidden windows don't peg the GPU. NOTE: only meaningful when the overview is closed; in
    /// the overview several workspaces are shown zoomed out and the per-tile `visible` flag
    /// reflects normal-view culling, so callers should fall back to `windows_for_output` while the
    /// overview is open.
    pub fn visible_windows_for_output(&self, output: &Output) -> impl Iterator<Item = &W> + '_ {
        let MonitorSet::Normal { monitors, .. } = &self.monitor_set else {
            panic!()
        };

        let moving_window = self
            .interactive_move
            .as_ref()
            .and_then(|x| x.moving())
            .filter(|move_| move_.output == *output)
            .map(|move_| move_.tile.window())
            .into_iter();

        let mon = monitors.iter().find(|mon| &mon.output == output).unwrap();
        let visible_windows = mon
            .active_workspace_ref()
            .tiles_with_render_positions()
            .filter(|(_, _, visible)| *visible)
            .map(|(tile, _, _)| tile.window());

        moving_window
            .chain(mon.visible_sticky_windows())
            .chain(visible_windows)
    }

    /// Animated decorations on workspaces actually drawn on this output. Keep this separate
    /// from layout transitions so idle rings can use the shader FPS cap.
    pub fn decorations_are_animating(&self, output: &Output) -> bool {
        let MonitorSet::Normal { monitors, .. } = &self.monitor_set else {
            return false;
        };
        if let Some(move_) = self.interactive_move.as_ref().and_then(|x| x.moving()) {
            if move_.output == *output && move_.tile.decorations_are_animating(true) {
                return true;
            }
        }
        let Some(mon) = monitors.iter().find(|mon| &mon.output == output) else {
            return false;
        };
        let focus_ring = !self.interactive_move_is_moving_above_output(output);
        mon.decorations_are_animating(focus_ring)
    }

    pub fn windows_for_output_mut(&mut self, output: &Output) -> impl Iterator<Item = &mut W> + '_ {
        let MonitorSet::Normal { monitors, .. } = &mut self.monitor_set else {
            panic!()
        };

        let moving_window = self
            .interactive_move
            .as_mut()
            .and_then(|x| x.moving_mut())
            .filter(|move_| move_.output == *output)
            .map(|move_| move_.tile.window_mut())
            .into_iter();

        let mon = monitors
            .iter_mut()
            .find(|mon| &mon.output == output)
            .unwrap();
        let sticky_windows = mon.sticky.tiles_mut().map(Tile::window_mut);
        let mon_windows = mon.workspaces.iter_mut().flat_map(|ws| ws.windows_mut());

        moving_window.chain(sticky_windows).chain(mon_windows)
    }

    pub fn with_windows(
        &self,
        mut f: impl FnMut(&W, Option<&Output>, Option<WorkspaceId>, WindowLayout),
    ) {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            // We don't fill any positions for interactively moved windows.
            let layout = move_.tile.ipc_layout_template();
            f(move_.tile.window(), Some(&move_.output), None, layout);
        }

        match &self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    for (tile, layout) in mon.sticky.tiles_with_ipc_layouts() {
                        f(tile.window(), Some(&mon.output), None, layout);
                    }
                    for ws in &mon.workspaces {
                        for (tile, layout) in ws.tiles_with_ipc_layouts() {
                            let output = if ws.hidden { None } else { Some(&mon.output) };
                            f(tile.window(), output, Some(ws.id()), layout);
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                for ws in workspaces {
                    for (tile, layout) in ws.tiles_with_ipc_layouts() {
                        f(tile.window(), None, Some(ws.id()), layout);
                    }
                }
            }
        }
    }

    pub fn with_windows_mut(&mut self, mut f: impl FnMut(&mut W, Option<&Output>)) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            f(move_.tile.window_mut(), Some(&move_.output));
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    for win in mon.sticky.tiles_mut().map(Tile::window_mut) {
                        f(win, Some(&mon.output));
                    }
                    for ws in &mut mon.workspaces {
                        for win in ws.windows_mut() {
                            f(win, Some(&mon.output));
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                for ws in workspaces {
                    for win in ws.windows_mut() {
                        f(win, None);
                    }
                }
            }
        }
    }

    fn active_monitor(&mut self) -> Option<&mut Monitor<W>> {
        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            return None;
        };

        Some(&mut monitors[*active_monitor_idx])
    }

    pub fn active_monitor_ref(&self) -> Option<&Monitor<W>> {
        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &self.monitor_set
        else {
            return None;
        };

        Some(&monitors[*active_monitor_idx])
    }

    pub fn monitors(&self) -> impl Iterator<Item = &Monitor<W>> + '_ {
        let monitors = if let MonitorSet::Normal { monitors, .. } = &self.monitor_set {
            &monitors[..]
        } else {
            &[][..]
        };

        monitors.iter()
    }

    /// Every monitor eligible for the carousel — not isolated, non-empty — in layout
    /// order. The HOST is included (this is the full carousel set).
    pub fn carousel_outputs(&self) -> Vec<&Monitor<W>> {
        self.monitors()
            .filter(|m| !m.is_isolated())
            .filter(|m| m.has_windows())
            .collect()
    }

    fn reconcile_workspace_carousels(&mut self) {
        if !self.carousel_configured() {
            self.carousel_camera_elevation = None;
            self.workspace_carousels.clear();
            return;
        }
        let outputs: Vec<_> = self
            .carousel_outputs()
            .iter()
            .map(|m| {
                (
                    m.output().clone(),
                    m.carousel_workspaces()
                        .map(|ws| ws.id())
                        .collect::<Vec<_>>(),
                    m.active_workspace_ref().id(),
                )
            })
            .collect();
        self.workspace_carousels
            .retain(|output, _| outputs.iter().any(|(o, _, _)| o == output));
        for (output, order, active) in outputs {
            if order.is_empty() {
                continue;
            }
            let state =
                self.workspace_carousels
                    .entry(output)
                    .or_insert_with(|| WorkspaceCarousel {
                        target: order.iter().position(|id| *id == active).unwrap_or(0) as f64,
                        order: order.clone(),
                        active,
                        animation: None,
                        gesture: None,
                    });
            if state.order != order {
                let selected = state.selected();
                state.target = order
                    .iter()
                    .position(|id| *id == selected)
                    .or_else(|| order.iter().position(|id| *id == active))
                    .unwrap_or(0) as f64;
                state.order = order;
                state.animation = None;
                state.gesture = None;
            }
            if state.active != active {
                state.active = active;
                let index = state.order.iter().position(|id| *id == active).unwrap_or(0);
                let from = state.rotation();
                state.target = carousel::nearest_slot(index as f64, from, state.order.len());
                state.gesture = None;
                state.animation = Some(Animation::new(
                    self.clock.clone(),
                    from,
                    state.target,
                    0.,
                    self.options.animations.overview_open_close.0,
                ));
            }
            if state.animation.as_ref().is_some_and(|a| a.is_done()) {
                state.animation = None;
            }
        }
    }

    pub fn carousel_workspace_selected(&self, output: &Output) -> Option<WorkspaceId> {
        let mon = self.monitor_for_output(output)?;
        let selected = self
            .workspace_carousels
            .get(output)
            .map(WorkspaceCarousel::selected)
            .unwrap_or_else(|| mon.active_workspace_ref().id());
        mon.carousel_workspaces()
            .any(|ws| ws.id() == selected)
            .then_some(selected)
    }

    pub fn carousel_camera_elevation(&self, pointer_elevation: f64) -> f64 {
        self.carousel_camera_elevation.unwrap_or(
            (carousel::DEFAULT_ELEVATION + pointer_elevation)
                .clamp(-carousel::MAX_ELEVATION, carousel::MAX_ELEVATION),
        )
    }

    pub fn set_carousel_camera_elevation(&mut self, elevation: f64) {
        if self.overview_open && self.carousel_configured() && elevation.is_finite() {
            self.carousel_camera_elevation =
                Some(elevation.clamp(-carousel::MAX_ELEVATION, carousel::MAX_ELEVATION));
        }
    }

    pub fn carousel_workspace_rotation(&self, output: &Output) -> f64 {
        let Some(mon) = self.monitor_for_output(output) else {
            return 0.;
        };
        let rotation = self
            .workspace_carousels
            .get(output)
            .map_or(mon.workspace_render_idx(), WorkspaceCarousel::rotation);
        if self.carousel_is_closing() {
            let home = carousel::nearest_slot(
                mon.workspace_render_idx(),
                rotation,
                mon.carousel_workspaces().count(),
            );
            home + (rotation - home) * self.carousel_close_fraction()
        } else {
            rotation
        }
    }

    pub fn carousel_workspace_rotating(&self, output: &Output) -> bool {
        self.workspace_carousels
            .get(output)
            .is_some_and(|s| s.animation.is_some() || s.gesture.is_some())
    }

    /// Rotate workspace faces within the selected output's ring, including on a single monitor.
    pub fn carousel_rotate_workspace(&mut self, delta: isize) {
        if !self.overview_open || !self.carousel_configured() {
            return;
        }
        self.reconcile_workspace_carousels();
        let Some(output) = self.carousel_selected_output() else {
            return;
        };
        let Some(state) = self.workspace_carousels.get_mut(&output) else {
            return;
        };
        if state.order.len() < 2 {
            return;
        }
        let from = state.rotation();
        state.gesture = None;
        state.target += delta as f64;
        state.animation = Some(Animation::new(
            self.clock.clone(),
            from,
            state.target,
            0.,
            self.options.animations.overview_open_close.0,
        ));
    }

    pub fn carousel_select_workspace(&mut self, output: &Output, workspace: WorkspaceId) {
        let changing_output = self.carousel_selected_output().as_ref() != Some(output);
        self.reconcile_workspace_carousels();
        let Some(state) = self.workspace_carousels.get_mut(output) else {
            return;
        };
        let Some(index) = state.order.iter().position(|id| *id == workspace) else {
            return;
        };
        let from = state.rotation();
        state.gesture = None;
        state.target = carousel::nearest_slot(index as f64, from, state.order.len());
        state.animation = Some(Animation::new(
            self.clock.clone(),
            from,
            state.target,
            0.,
            self.options.animations.overview_open_close.0,
        ));
        if let Some(slot) = self.carousel_slot_for_output(output) {
            self.carousel_pullback = None;
            self.retarget_carousel_rotation(slot);
            if changing_output {
                if let Some(config) = self.options.overview.consolidated_carousel {
                    self.retarget_active_monitor_zoom(config.reveal_zoom);
                }
            }
        }
    }

    /// First zoom stage forms workspace faces; the existing reveal band then exposes other rings.
    pub fn carousel_workspace_reveal(&self) -> f64 {
        let Some(config) = self.options.overview.consolidated_carousel else {
            return 0.;
        };
        ((1. - self.carousel_presented_zoom())
            / (1. - config.reveal_zoom.max(self.options.overview.zoom)))
        .clamp(0., 1.)
    }

    /// Current animated rotation value, in ring-position units. Interpolates
    /// while `carousel_rotation_anim` is in flight; equals
    /// `carousel_rotation_target()` once settled.
    pub fn carousel_rotation(&self) -> f64 {
        self.carousel_rotation_anim
            .as_ref()
            .map_or(self.carousel_rotation, |anim| anim.value())
    }

    /// Settled rotation target, in ring-position units (0.0 = host/active
    /// output).
    pub fn carousel_rotation_target(&self) -> f64 {
        self.carousel_rotation
    }

    /// Whether the rotation animation is currently in flight (as opposed to
    /// settled at its target). Used by the render drawing rule to decide
    /// whether the host's live workspace strip must stay suppressed even
    /// while `carousel_rotation()` is transiently at an integer/zero value
    /// mid-animation.
    pub fn carousel_rotating(&self) -> bool {
        self.carousel_rotation_anim.is_some()
    }

    fn capture_carousel_close(&mut self) {
        if self.overview_open && self.carousel_configured() {
            self.carousel_closing = Some((
                self.carousel_rotation(),
                self.overview_zoom(),
                self.carousel_reveal(),
                self.overview_progress.as_ref().map_or(1., |p| p.value()),
            ));
            for state in self.workspace_carousels.values_mut() {
                state.target = state.rotation();
                state.animation = None;
                state.gesture = None;
            }
        }
    }

    fn carousel_close_fraction(&self) -> f64 {
        let from = self.carousel_closing.map_or(1., |(_, _, _, from)| from);
        let progress = self.overview_progress.as_ref().map_or(0., |p| p.value());
        (progress / from.max(1e-6)).clamp(0., 1.)
    }

    pub fn carousel_is_closing(&self) -> bool {
        !self.overview_open && self.carousel_closing.is_some() && self.overview_progress.is_some()
    }

    pub fn overview_presentation_progress(&self) -> f64 {
        self.overview_progress
            .as_ref()
            .map_or(0., |p| p.value().clamp(0., 1.))
    }

    pub fn carousel_presented_rotation(&self) -> f64 {
        if self.carousel_is_closing() {
            let rotation = self.carousel_closing.unwrap().0;
            let home = carousel::nearest_slot(0., rotation, self.carousel_ring().len());
            home + (rotation - home) * self.carousel_close_fraction()
        } else {
            self.carousel_rotation()
        }
    }

    pub fn carousel_presented_zoom(&self) -> f64 {
        if self.carousel_is_closing() {
            1. + (self.carousel_closing.unwrap().1 - 1.) * self.carousel_close_fraction()
        } else {
            self.overview_zoom()
        }
    }

    /// Ring position (see `carousel::ring_positions`) for every monitor in
    /// `carousel_outputs()`, paired with its index into that list. Positions
    /// are read from `Output::current_location()`; the host is the active
    /// output and always gets ring position 0.0. Empty if there's no active
    /// output or it isn't in `carousel_outputs()`.
    pub fn carousel_ring(&self) -> Vec<(usize, f64)> {
        let outputs = self.carousel_outputs();
        let Some(active) = self.active_output() else {
            return Vec::new();
        };
        let Some(host_idx) = outputs.iter().position(|m| m.output() == active) else {
            return Vec::new();
        };

        let positions: Vec<(i32, i32)> = outputs
            .iter()
            .map(|m| {
                let loc = m.output().current_location();
                (loc.x, loc.y)
            })
            .collect();

        carousel::ring_positions(&positions, host_idx)
            .into_iter()
            .enumerate()
            .collect()
    }

    /// Resolve periodic selection once, by output identity, for all consumers.
    pub fn carousel_selected_output(&self) -> Option<Output> {
        let outputs = self.carousel_outputs();
        if !self.carousel_sources.is_empty() {
            let (output, _) = self.carousel_sources.iter().find(|(_, slot)| {
                carousel::same_slot(
                    *slot,
                    self.carousel_rotation_target(),
                    self.carousel_sources.len(),
                )
            })?;
            return outputs
                .iter()
                .any(|m| m.output() == output)
                .then(|| output.clone());
        }
        let ring = self.carousel_ring();
        let (idx, _) = ring.iter().find(|(_, slot)| {
            carousel::same_slot(*slot, self.carousel_rotation_target(), ring.len())
        })?;
        Some(outputs[*idx].output().clone())
    }

    pub fn carousel_selected_is_host(&self) -> bool {
        self.carousel_selected_output().as_ref() == self.active_output()
    }

    pub fn carousel_slot_for_output(&self, output: &Output) -> Option<f64> {
        let outputs = self.carousel_outputs();
        self.carousel_ring()
            .into_iter()
            .find_map(|(idx, slot)| (outputs[idx].output() == output).then_some(slot))
    }

    /// Preserve the selected output across membership/order changes. A departed
    /// selection returns home; no texture or target can silently change identity.
    fn reconcile_carousel_sources(&mut self) {
        let outputs = self.carousel_outputs();
        let current: Vec<_> = self
            .carousel_ring()
            .into_iter()
            .map(|(idx, slot)| (outputs[idx].output().clone(), slot))
            .collect();
        if current == self.carousel_sources {
            return;
        }
        if !self.carousel_sources.is_empty() {
            self.carousel_closing = None;
            let target = self
                .carousel_pullback
                .as_ref()
                .map_or(self.carousel_rotation_target(), |p| p.target);
            let selected = self
                .carousel_sources
                .iter()
                .find(|(_, slot)| carousel::same_slot(*slot, target, self.carousel_sources.len()))
                .map(|(output, _)| output);
            let slot = current
                .iter()
                .find(|(output, _)| Some(output) == selected)
                .map_or(0., |(_, slot)| *slot);
            self.carousel_rotation = slot;
            self.carousel_rotation_anim = None;
            if let Some(pullback) = self.carousel_pullback.take() {
                self.retarget_active_monitor_zoom(pullback.restore_zoom);
            }
        }
        self.carousel_sources = current;
    }

    /// Snap the rotation to 0.0 (host/active output), instantly, canceling any
    /// in-flight animation. Called when the carousel/overview opens so it
    /// starts centered on the output the user is looking at. No-op if the
    /// active output isn't in `carousel_outputs()`.
    pub fn reset_carousel_center(&mut self) {
        let Some(active) = self.active_output().cloned() else {
            return;
        };
        if self
            .carousel_outputs()
            .iter()
            .any(|m| m.output() == &active)
        {
            self.carousel_rotation = 0.;
            self.carousel_sources.clear();
            self.carousel_rotation_anim = None;
        }
    }

    /// Retargets the carousel rotation by `delta` ring steps, wrapping over
    /// the ring extent (cyclic wrap preserved from the old index-based
    /// semantics). No-op if fewer than 2 outputs are eligible.
    pub fn rotate_carousel(&mut self, delta: isize) {
        self.reconcile_carousel_sources();
        let Some(new_target) = self.carousel_rotate_target(delta) else {
            return;
        };
        self.retarget_carousel_rotation(new_target);
    }

    /// Computes the ring-position target `delta` steps away from the
    /// current settled rotation target, without applying it. `None` if
    /// fewer than 2 outputs are eligible. Shared by `rotate_carousel` and
    /// the pull-back sequencer, which needs the target before it starts
    /// animating.
    fn carousel_rotate_target(&self, delta: isize) -> Option<f64> {
        let ring = self.carousel_ring();
        if ring.len() < 2 {
            return None;
        }

        let current = self
            .carousel_pullback
            .as_ref()
            .map_or(self.carousel_rotation_target(), |p| p.target);
        Some(current + delta as f64)
    }

    /// Retargets the carousel rotation directly to `target`, an absolute
    /// ring-position value (as opposed to `rotate_carousel`'s delta
    /// stepping). No-op if fewer than 2 outputs are eligible. Used by the
    /// pull-back sequencer, which already knows the absolute target it
    /// computed at request time.
    fn rotate_carousel_to(&mut self, target: f64) {
        if self.carousel_ring().len() < 2 {
            return;
        }
        self.retarget_carousel_rotation(target);
    }

    /// Entry point for a relative carousel rotation request (e.g. a
    /// next/prev-output keybind). If the carousel is already in the
    /// assembled band (`carousel_reveal() >= 1.`), rotates directly.
    /// Otherwise starts (or retargets) a pull-back: zoom out to the
    /// assembled band, rotate, zoom back in to where the user had parked
    /// their zoom. No-op when the overview is closed, the carousel isn't
    /// configured, or fewer than 2 outputs are eligible.
    pub fn carousel_request_rotate(&mut self, delta: isize) {
        self.reconcile_carousel_sources();
        if !self.overview_open || self.options.overview.consolidated_carousel.is_none() {
            return;
        }
        if self.carousel_ring().len() <= 1 {
            return;
        }

        if self.carousel_reveal() >= 1. && self.carousel_pullback.is_none() {
            self.rotate_carousel(delta);
            return;
        }

        let Some(target) = self.carousel_rotate_target(delta) else {
            return;
        };
        self.start_or_retarget_pullback(target);
    }

    /// Entry point for an absolute carousel rotation request (e.g. clicking
    /// a specific ring card). Same bypass/pull-back semantics as
    /// `carousel_request_rotate`, but takes the ring-position target
    /// directly rather than a step delta.
    pub fn carousel_request_rotate_to(&mut self, ring_target: f64) {
        self.reconcile_carousel_sources();
        let ring_target = carousel::nearest_slot(
            ring_target,
            self.carousel_rotation(),
            self.carousel_ring().len(),
        );
        if !self.overview_open || self.options.overview.consolidated_carousel.is_none() {
            return;
        }
        if self.carousel_ring().len() <= 1 {
            return;
        }

        if self.carousel_reveal() >= 1. && self.carousel_pullback.is_none() {
            self.rotate_carousel_to(ring_target);
            return;
        }

        self.start_or_retarget_pullback(ring_target);
    }

    /// Starts a new pull-back choreography targeting `target`, or — if one
    /// is already in flight — just replaces its target. Behavior depends on
    /// the in-flight pullback's phase:
    ///
    /// - `Rotate`: retargets the rotation animation immediately so it heads straight for the new
    ///   target instead of settling on the stale one first.
    /// - `ZoomIn`: the zoom is already heading back down to `restore_zoom`, past the point where a
    ///   rotation could still happen. Reset the phase to `ZoomOut` (keeping the original
    ///   `restore_zoom` so it still returns to where the user parked their zoom) and retarget the
    ///   zoom back out to `assembled_zoom`, otherwise the request would be silently dropped once
    ///   the ZoomIn leg completes.
    /// - `ZoomOut`: already heading the right way; nothing else to do.
    fn start_or_retarget_pullback(&mut self, target: f64) {
        if let Some(pullback) = self.carousel_pullback.as_mut() {
            pullback.target = target;
            let phase = pullback.phase;
            trace!(
                target: "carousel",
                "pullback retarget: phase {phase:?}, new target {target}"
            );
            match phase {
                PullbackPhase::Rotate => {
                    self.rotate_carousel_to(target);
                }
                PullbackPhase::ZoomIn => {
                    trace!(target: "carousel", "pullback ZoomIn -> ZoomOut reversal");
                    if let Some(pullback) = self.carousel_pullback.as_mut() {
                        pullback.phase = PullbackPhase::ZoomOut;
                    }
                    if let Some(cc) = self.options.overview.consolidated_carousel {
                        self.retarget_active_monitor_zoom(cc.assembled_zoom);
                    }
                }
                PullbackPhase::ZoomOut => {}
            }
            return;
        }

        let restore_zoom = self
            .active_monitor_ref()
            .map(|m| m.overview_zoom_target())
            .unwrap_or(self.options.overview.zoom);

        trace!(
            target: "carousel",
            "pullback start: target {target}, restore_zoom {restore_zoom}"
        );
        self.carousel_pullback = Some(Pullback {
            phase: PullbackPhase::ZoomOut,
            target,
            restore_zoom,
        });

        let Some(cc) = self.options.overview.consolidated_carousel else {
            return;
        };
        self.retarget_active_monitor_zoom(cc.assembled_zoom);
    }

    /// Cancels any in-flight carousel pull-back choreography without
    /// touching anything else: in-flight zoom/rotation animations just
    /// finish wherever they already are. The user always wins — a pullback
    /// yields to any other carousel/zoom input rather than fighting it.
    ///
    /// Call this at every user-initiated entry point that can retarget the
    /// active monitor's overview zoom or change which monitor is active,
    /// *except* the pull-back's own retargeting (`retarget_active_monitor_zoom`),
    /// which must stay cancel-free so the choreography can drive itself.
    pub fn cancel_carousel_pullback(&mut self) {
        self.carousel_pullback = None;
    }

    /// Retargets the active monitor's overview zoom animation to `target`,
    /// using the same animation config as `overview_zoom_in`/`_out`. Thin
    /// `Layout`-level wrapper around `Monitor::animate_zoom_to`, which is
    /// private to `monitor.rs`.
    fn retarget_active_monitor_zoom(&mut self, target: f64) {
        let config = self.options.animations.overview_open_close.0;
        if let Some(mon) = self.active_monitor() {
            mon.animate_zoom_to(target, config);
        }
    }

    /// Drives the pull-back state machine by one step, observing animation
    /// completion. Must run after monitor zoom animations have been
    /// advanced (so `overview_zoom_settled()` reflects this frame) and
    /// after the carousel rotation animation's own completion check.
    fn advance_carousel_pullback(&mut self) {
        let Some(mut pullback) = self.carousel_pullback.take() else {
            return;
        };

        match pullback.phase {
            PullbackPhase::ZoomOut => {
                let Some(cc) = self.options.overview.consolidated_carousel else {
                    return;
                };
                let zoom_settled = self
                    .active_monitor_ref()
                    .is_none_or(Monitor::overview_zoom_settled);
                if zoom_settled {
                    // Belt-and-suspenders against Finding 1: a user zoom
                    // action can also retarget the active monitor's zoom
                    // animation, so "settled" alone doesn't prove *we*
                    // drove it there. Only transition if it settled at the
                    // target we asked for; otherwise something else won,
                    // and the user always wins over the pullback.
                    let at_assembled = self
                        .active_monitor_ref()
                        .map(|m| (m.overview_zoom_target() - cc.assembled_zoom).abs() < 0.0001)
                        .unwrap_or(true);
                    if at_assembled {
                        trace!(target: "carousel", "pullback ZoomOut -> Rotate (target {})", pullback.target);
                        pullback.phase = PullbackPhase::Rotate;
                        self.rotate_carousel_to(pullback.target);
                    } else {
                        trace!(target: "carousel", "pullback canceled: zoom settled off-target (user won)");
                        self.carousel_pullback = None;
                        return;
                    }
                }
            }
            PullbackPhase::Rotate => {
                if self.carousel_rotation_anim.is_none() {
                    trace!(target: "carousel", "pullback Rotate -> ZoomIn (restore {})", pullback.restore_zoom);
                    pullback.phase = PullbackPhase::ZoomIn;
                    self.retarget_active_monitor_zoom(pullback.restore_zoom);
                }
            }
            PullbackPhase::ZoomIn => {
                let zoom_settled = self
                    .active_monitor_ref()
                    .is_none_or(Monitor::overview_zoom_settled);
                if zoom_settled {
                    let at_restore = self
                        .active_monitor_ref()
                        .map(|m| (m.overview_zoom_target() - pullback.restore_zoom).abs() < 0.0001)
                        .unwrap_or(true);
                    if !at_restore {
                        // Settled at the wrong target: a user zoom action
                        // hijacked the restore step. Cancel rather than
                        // fight it — the user always wins.
                        trace!(target: "carousel", "pullback canceled during ZoomIn: restore hijacked (user won)");
                        self.carousel_pullback = None;
                        return;
                    }
                    trace!(target: "carousel", "pullback complete");
                    // Done; don't reinsert.
                    return;
                }
            }
        }

        self.carousel_pullback = Some(pullback);
    }

    #[cfg(test)]
    fn carousel_pullback_is_active(&self) -> bool {
        self.carousel_pullback.is_some()
    }

    /// Start or retarget the rotation animation from the current animated
    /// value to `new_target`. Mirrors `Monitor::animate_zoom_to`
    /// (monitor.rs); uses the `overview_open_close` animation config, same as
    /// `toggle_overview`.
    fn retarget_carousel_rotation(&mut self, new_target: f64) {
        let current = self.carousel_rotation();
        let config = self.options.animations.overview_open_close.0;
        self.carousel_rotation = new_target;

        if config.off || (current - new_target).abs() < 0.0001 {
            self.carousel_rotation_anim = None;
        } else {
            self.carousel_rotation_anim = Some(Animation::new(
                self.clock.clone(),
                current,
                new_target,
                0.,
                config,
            ));
        }
    }

    pub fn monitors_mut(&mut self) -> impl Iterator<Item = &mut Monitor<W>> + '_ {
        let monitors = if let MonitorSet::Normal { monitors, .. } = &mut self.monitor_set {
            &mut monitors[..]
        } else {
            &mut [][..]
        };

        monitors.iter_mut()
    }

    pub fn monitor_for_output(&self, output: &Output) -> Option<&Monitor<W>> {
        self.monitors().find(|mon| &mon.output == output)
    }

    pub fn monitor_for_output_mut(&mut self, output: &Output) -> Option<&mut Monitor<W>> {
        self.monitors_mut().find(|mon| &mon.output == output)
    }

    pub fn monitor_for_workspace(&self, workspace_name: &str) -> Option<&Monitor<W>> {
        self.monitors().find(|monitor| {
            monitor.workspaces.iter().any(|ws| {
                ws.name
                    .as_ref()
                    .is_some_and(|name| name.eq_ignore_ascii_case(workspace_name))
            })
        })
    }

    pub fn monitor_for_workspace_mut(&mut self, workspace_name: &str) -> Option<&mut Monitor<W>> {
        self.monitors_mut().find(|monitor| {
            monitor.workspaces.iter().any(|ws| {
                ws.name
                    .as_ref()
                    .is_some_and(|name| name.eq_ignore_ascii_case(workspace_name))
            })
        })
    }

    pub fn outputs(&self) -> impl Iterator<Item = &Output> + '_ {
        self.monitors().map(|mon| &mon.output)
    }

    pub fn move_left(&mut self, focus: bool) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.move_left(focus);
    }

    pub fn move_right(&mut self, focus: bool) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.move_right(focus);
    }

    pub fn move_column_to_first(&mut self, focus: bool) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.move_column_to_first(focus);
    }

    pub fn move_column_to_last(&mut self, focus: bool) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.move_column_to_last(focus);
    }

    pub fn move_column_left_or_to_output(&mut self, output: &Output) -> bool {
        if let Some(workspace) = self.active_workspace_mut() {
            if workspace.move_left(true) {
                return false;
            }
        }

        self.move_column_to_output(output, None, true);
        true
    }

    pub fn move_column_right_or_to_output(&mut self, output: &Output) -> bool {
        if let Some(workspace) = self.active_workspace_mut() {
            if workspace.move_right(true) {
                return false;
            }
        }

        self.move_column_to_output(output, None, true);
        true
    }

    pub fn move_column_to_index(&mut self, index: usize, focus: bool) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.move_column_to_index(index, focus);
    }

    pub fn move_down(&mut self, focus: bool) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.move_down(focus);
    }

    pub fn move_up(&mut self, focus: bool) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.move_up(focus);
    }

    pub fn move_down_or_to_workspace_down(&mut self) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.move_down_or_to_workspace_down();
    }

    pub fn move_up_or_to_workspace_up(&mut self) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.move_up_or_to_workspace_up();
    }

    pub fn consume_or_expel_window_left(&mut self, window: Option<&W::Id>) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let Some(window) = window {
            if self.is_sticky_window(window) {
                return;
            }
        } else if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let workspace = if let Some(window) = window {
            self.workspace_for_window_mut(window)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.consume_or_expel_window_left(window);
    }

    pub fn consume_or_expel_window_right(&mut self, window: Option<&W::Id>) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let Some(window) = window {
            if self.is_sticky_window(window) {
                return;
            }
        } else if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let workspace = if let Some(window) = window {
            self.workspace_for_window_mut(window)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.consume_or_expel_window_right(window);
    }

    pub fn focus_left(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_left();
    }

    pub fn focus_right(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_right();
    }

    pub fn focus_column_first(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_column_first();
    }

    pub fn focus_column_last(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_column_last();
    }

    pub fn focus_column_right_or_first(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_column_right_or_first();
    }

    pub fn focus_column_left_or_last(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_column_left_or_last();
    }

    pub fn focus_column(&mut self, index: usize) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_column(index);
    }

    pub fn focus_window_up_or_output(&mut self, output: &Output) -> bool {
        if let Some(workspace) = self.active_workspace_mut() {
            if workspace.focus_up() {
                return false;
            }
        }

        self.focus_output(output);
        true
    }

    pub fn focus_window_down_or_output(&mut self, output: &Output) -> bool {
        if let Some(workspace) = self.active_workspace_mut() {
            if workspace.focus_down() {
                return false;
            }
        }

        self.focus_output(output);
        true
    }

    pub fn focus_column_left_or_output(&mut self, output: &Output) -> bool {
        if let Some(workspace) = self.active_workspace_mut() {
            if workspace.focus_left() {
                return false;
            }
        }

        self.focus_output(output);
        true
    }

    pub fn focus_column_right_or_output(&mut self, output: &Output) -> bool {
        if let Some(workspace) = self.active_workspace_mut() {
            if workspace.focus_right() {
                return false;
            }
        }

        self.focus_output(output);
        true
    }

    pub fn focus_window_in_column(&mut self, index: u8) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_window_in_column(index);
    }

    pub fn focus_down(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_down();
    }

    pub fn focus_up(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_up();
    }

    pub fn focus_down_or_left(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_down_or_left();
    }

    pub fn focus_down_or_right(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_down_or_right();
    }

    pub fn focus_up_or_left(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_up_or_left();
    }

    pub fn focus_up_or_right(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_up_or_right();
    }

    pub fn focus_window_or_workspace_down(&mut self) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.focus_window_or_workspace_down();
    }

    pub fn focus_window_or_workspace_up(&mut self) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.focus_window_or_workspace_up();
    }

    pub fn focus_window_top(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_window_top();
    }

    pub fn focus_window_bottom(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_window_bottom();
    }

    pub fn focus_window_down_or_top(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_window_down_or_top();
    }

    pub fn focus_window_up_or_bottom(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_window_up_or_bottom();
    }

    pub fn move_to_workspace_up(&mut self, focus: bool) {
        if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let Some(monitor) = self.active_monitor() else {
            return;
        };
        let activate = if focus {
            ActivateWindow::Smart
        } else {
            ActivateWindow::No
        };
        monitor.move_to_workspace_up(activate);
    }

    pub fn move_to_workspace_down(&mut self, focus: bool) {
        if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let Some(monitor) = self.active_monitor() else {
            return;
        };
        let activate = if focus {
            ActivateWindow::Smart
        } else {
            ActivateWindow::No
        };
        monitor.move_to_workspace_down(activate);
    }

    /// Moves a window to the workspace at `idx` on its own monitor.
    ///
    /// See [`Monitor::move_to_workspace`] for `allow_hidden`.
    pub fn move_to_workspace(
        &mut self,
        window: Option<&W::Id>,
        idx: usize,
        activate: ActivateWindow,
        allow_hidden: bool,
    ) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let Some(window) = window {
            if self.is_sticky_window(window) {
                return;
            }
        } else if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let monitor = if let Some(window) = window {
            match &mut self.monitor_set {
                MonitorSet::Normal { monitors, .. } => monitors
                    .iter_mut()
                    .find(|mon| mon.has_window(window))
                    .unwrap(),
                MonitorSet::NoOutputs { .. } => {
                    return;
                }
            }
        } else {
            let Some(monitor) = self.active_monitor() else {
                return;
            };
            monitor
        };
        monitor.move_to_workspace(window, idx, activate, allow_hidden);
        // Without an explicit window, the active one moves, and that one is never a hidden
        // floating window.
        if window.is_some() {
            self.reconcile_floating_hidden();
        }
    }

    /// Moves the focused window to a new workspace right below or above the reference workspace.
    ///
    /// Without a reference, uses the active workspace. A reference without an output means the
    /// active output.
    pub fn move_to_new_workspace(
        &mut self,
        reference: Option<(Option<Output>, usize)>,
        below: bool,
        focus: bool,
    ) {
        let Some((output, idx)) = self.add_workspace_for_move(reference, below) else {
            return;
        };

        let activate = if focus {
            ActivateWindow::Smart
        } else {
            ActivateWindow::No
        };

        if let Some(output) = output {
            self.move_to_output(None, &output, Some(idx), activate);
        } else {
            // This animates the window and the view the same way as move-window-to-workspace,
            // since the new workspace is a regular workspace by now.
            let monitor = self.active_monitor().unwrap();
            monitor.move_to_workspace(None, idx, activate, false);
        }
    }

    /// Moves the focused column to a new workspace right below or above the reference workspace.
    ///
    /// Without a reference, uses the active workspace. A reference without an output means the
    /// active output.
    pub fn move_column_to_new_workspace(
        &mut self,
        reference: Option<(Option<Output>, usize)>,
        below: bool,
        focus: bool,
    ) {
        let Some((output, idx)) = self.add_workspace_for_move(reference, below) else {
            return;
        };

        if let Some(output) = output {
            self.move_column_to_output(&output, Some(idx), focus);
        } else {
            let monitor = self.active_monitor().unwrap();
            monitor.move_column_to_workspace(idx, focus, false);
        }
    }

    /// Adds a workspace right below or above the reference workspace to move the focused window
    /// or column to.
    ///
    /// Returns the workspace's output (`None` for the active output) and index, or `None` if
    /// there's nothing to move.
    fn add_workspace_for_move(
        &mut self,
        reference: Option<(Option<Output>, usize)>,
        below: bool,
    ) -> Option<(Option<Output>, usize)> {
        if let Some(InteractiveMoveState::Moving(_)) = &self.interactive_move {
            return None;
        }

        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            return None;
        };

        // Sticky windows are not part of the active workspace and cannot be moved this way.
        if monitors[*active_monitor_idx].sticky_is_active() {
            return None;
        }
        // Check this before adding a workspace so that we don't leave a stray empty one.
        monitors[*active_monitor_idx].active_window()?;

        let (mon_idx, ref_idx) = match reference {
            Some((Some(output), ref_idx)) => {
                let mon_idx = monitors.iter().position(|mon| mon.output == output)?;
                (mon_idx, ref_idx)
            }
            Some((None, ref_idx)) => (*active_monitor_idx, ref_idx),
            None => {
                let mon_idx = *active_monitor_idx;
                (mon_idx, monitors[mon_idx].active_workspace_idx)
            }
        };

        let mon = &mut monitors[mon_idx];
        let ref_idx = ref_idx.min(mon.visible_workspace_count() - 1);
        let idx = if below { ref_idx + 1 } else { ref_idx };
        let new_idx = mon.add_or_reuse_empty_workspace_at(idx);

        let output = (mon_idx != *active_monitor_idx).then(|| mon.output.clone());
        Some((output, new_idx))
    }

    pub fn move_column_to_workspace_up(&mut self, activate: bool) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.move_column_to_workspace_up(activate);
    }

    pub fn move_column_to_workspace_down(&mut self, activate: bool) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.move_column_to_workspace_down(activate);
    }

    /// Moves the active column to the workspace at `idx` on the active monitor.
    ///
    /// See [`Monitor::move_to_workspace`] for `allow_hidden`.
    pub fn move_column_to_workspace(&mut self, idx: usize, activate: bool, allow_hidden: bool) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.move_column_to_workspace(idx, activate, allow_hidden);
    }

    pub fn switch_workspace_up(&mut self, animate: bool) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.switch_workspace_up(animate);
    }

    pub fn switch_workspace_down(&mut self, animate: bool) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.switch_workspace_down(animate);
    }

    pub fn switch_workspace(&mut self, idx: usize, force_unhide: bool, animate: bool) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.switch_workspace(idx, force_unhide, animate);
    }

    pub fn switch_workspace_auto_back_and_forth(&mut self, idx: usize, animate: bool) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.switch_workspace_auto_back_and_forth(idx, animate);
    }

    pub fn switch_workspace_previous(&mut self, animate: bool) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.switch_workspace_previous(animate);
    }

    pub fn consume_into_column(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.consume_into_column();
    }

    pub fn expel_from_column(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.expel_from_column();
    }

    pub fn swap_window_in_direction(&mut self, direction: ScrollDirection, focus: bool) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.swap_window_in_direction(direction, focus);
    }

    pub fn toggle_column_tabbed_display(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.toggle_column_tabbed_display();
    }

    pub fn set_column_display(&mut self, display: ColumnDisplay) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.set_column_display(display);
    }

    pub fn center_column(&mut self) {
        if let Some(monitor) = self.active_monitor().filter(|mon| mon.sticky_is_active()) {
            monitor.sticky.center_window(None);
            return;
        }
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.center_column();
    }

    pub fn center_window(&mut self, id: Option<&W::Id>) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if id.is_none() || id == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let Some(id) = id {
            if let MonitorSet::Normal { monitors, .. } = &mut self.monitor_set {
                if let Some(monitor) = monitors.iter_mut().find(|mon| mon.sticky_has_window(id)) {
                    monitor.sticky.center_window(Some(id));
                    return;
                }
            }
        } else if let Some(monitor) = self.active_monitor().filter(|mon| mon.sticky_is_active()) {
            monitor.sticky.center_window(None);
            return;
        }

        let workspace = if let Some(id) = id {
            self.workspace_for_window_mut(id)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.center_window(id);
    }

    pub fn center_visible_columns(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.center_visible_columns();
    }

    pub fn focus(&self) -> Option<&W> {
        self.focus_with_output().map(|(win, _out)| win)
    }

    pub fn focus_with_output(&self) -> Option<(&W, &Output)> {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            return Some((move_.tile.window(), &move_.output));
        }

        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &self.monitor_set
        else {
            return None;
        };

        let mon = &monitors[*active_monitor_idx];
        mon.active_window().map(|win| (win, &mon.output))
    }

    pub fn interactive_moved_window_under(
        &self,
        output: &Output,
        pos_within_output: Point<f64, Logical>,
    ) -> Option<(&W, HitType)> {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.output == *output {
                if self.overview_progress.is_some() {
                    let zoom = self.overview_zoom();
                    let tile_pos = move_.tile_render_location(zoom);
                    let pos_within_tile = (pos_within_output - tile_pos).downscale(zoom);
                    // During the overview animation, we cannot do input hits because we cannot
                    // really represent scaled windows properly.
                    let (win, hit) =
                        HitType::hit_tile(&move_.tile, Point::from((0., 0.)), pos_within_tile)?;
                    Some((win, hit.to_activate()))
                } else {
                    let tile_pos = move_.tile_render_location(1.);
                    HitType::hit_tile(&move_.tile, tile_pos, pos_within_output)
                }
            } else {
                None
            }
        } else {
            None
        }
    }

    /// Returns the window under the cursor and the hit type.
    pub fn window_under(
        &self,
        output: &Output,
        pos_within_output: Point<f64, Logical>,
    ) -> Option<(&W, HitType)> {
        let mon = self.monitor_for_output(output)?;
        mon.window_under(pos_within_output)
    }

    pub fn resize_edges_under(
        &self,
        output: &Output,
        pos_within_output: Point<f64, Logical>,
    ) -> Option<ResizeEdge> {
        let mon = self.monitor_for_output(output)?;
        mon.resize_edges_under(pos_within_output)
    }

    pub fn workspace_under(
        &self,
        extended_bounds: bool,
        output: &Output,
        pos_within_output: Point<f64, Logical>,
    ) -> Option<&Workspace<W>> {
        if self
            .interactive_moved_window_under(output, pos_within_output)
            .is_some()
        {
            return None;
        }

        let mon = self.monitor_for_output(output)?;
        if extended_bounds {
            mon.workspace_under(pos_within_output).map(|(ws, _)| ws)
        } else {
            mon.workspace_under_narrow(pos_within_output)
        }
    }

    pub fn overview_zoom(&self) -> f64 {
        self.active_monitor_ref().map_or_else(
            || {
                compute_overview_zoom(
                    self.options.overview.zoom,
                    self.overview_progress.as_ref().map(|p| p.value()),
                )
            },
            Monitor::overview_zoom,
        )
    }

    /// Carousel reveal progress: 0.0 when not configured, the overview is
    /// closed, or zoom hasn't reached `reveal_zoom` yet; ramps to 1.0 as zoom
    /// approaches `assembled_zoom`.
    pub fn carousel_reveal(&self) -> f64 {
        let Some(cc) = self.options.overview.consolidated_carousel else {
            return 0.;
        };
        if !self.overview_open {
            return self.carousel_closing.map_or(0., |(_, _, reveal, _)| {
                reveal * self.carousel_close_fraction()
            });
        }
        let zoom = self.overview_zoom();
        ((cc.reveal_zoom - zoom) / (cc.reveal_zoom - cc.assembled_zoom)).clamp(0., 1.)
    }

    /// Overview is open, the carousel is configured, and the rotation has
    /// settled (no animation in flight) on a non-host output.
    pub fn in_carousel_lens(&self) -> bool {
        if self.options.overview.consolidated_carousel.is_none() {
            return false;
        }
        self.overview_open
            && self.carousel_rotation_anim.is_none()
            && self.carousel_selected_output().is_some()
            && !self.carousel_selected_is_host()
    }

    /// Focus-jump from a settled carousel face (host or remote): maps `uv` (normalized `[0,1]^2`
    /// over the centered panel's quad, as produced by `point_in_quad_uv`) to a window on the target
    /// output, activates it, focuses the target output, and closes the overview. Returns `false`
    /// (no-op) while rotating or closed, or when no window is found under the
    /// mapped point (a click on the panel's backdrop/gaps).
    ///
    /// UV maps into the selected workspace's native output viewport. The camera
    /// inverse already accounts for the ring pose, aspect fit and overview zoom.
    pub fn carousel_focus_jump(&mut self, uv: (f64, f64)) -> bool {
        self.carousel_focus_jump_at(Some(uv))
    }

    /// Enter-confirm variant: jumps to the target's currently-focused window, skipping the `uv`
    /// hit-test entirely. Same gating/activation/close-overview behavior as
    /// [`Self::carousel_focus_jump`].
    pub fn carousel_focus_jump_to_focused(&mut self) -> bool {
        self.carousel_focus_jump_at(None)
    }

    fn carousel_focus_jump_at(&mut self, uv: Option<(f64, f64)>) -> bool {
        if !self.overview_open || self.carousel_rotating() {
            return false;
        }

        if self.active_output().is_none() {
            return false;
        }
        // Same zoom the panel prepass bakes with (the host is the active
        // output, so this is the host's live overview zoom).
        let Some(target_output) = self.carousel_selected_output() else {
            return false;
        };
        let Some(target_mon) = self.monitor_for_output(&target_output) else {
            return false;
        };

        let Some(workspace) = self.carousel_workspace_selected(&target_output) else {
            return false;
        };
        if self.carousel_workspace_rotating(&target_output) {
            return false;
        }
        let Some(ws) = target_mon
            .carousel_workspaces()
            .find(|ws| ws.id() == workspace)
        else {
            return false;
        };
        let window_id = match uv {
            Some((u, v)) => {
                let Some(bounds) = target_mon.carousel_workspace_bounds(workspace) else {
                    return false;
                };
                let point = bounds.loc + Point::from((u * bounds.size.w, v * bounds.size.h));
                let Some((win, _)) = target_mon.window_under_in_workspace(workspace, point) else {
                    return false;
                };
                Some(win.id().clone())
            }
            None => ws.active_window().map(|win| win.id().clone()),
        };
        if let Some(window) = window_id {
            self.activate_window(&window);
        } else if let Some(mon) = self.monitor_for_output_mut(&target_output) {
            let Some(index) = mon.idx_of_ws(workspace) else {
                return false;
            };
            mon.activate_workspace(index);
        }
        self.focus_output(&target_output);
        self.close_overview();
        true
    }

    /// Vertical workspace navigation while the carousel lens is settled on a
    /// remote output: the lens world's stage is that remote monitor, so
    /// workspace up/down must switch workspaces THERE, not on the physical
    /// monitor under the cursor (the 2026-08-04 hardware finding, screenshot
    /// -4: scrolling moved the host's workspaces behind an unmoving lens).
    /// Returns `false` (no-op) when `in_carousel_lens()` doesn't hold — the
    /// caller falls back to normal routing.
    pub fn carousel_lens_switch_workspace(&mut self, up: bool) -> bool {
        if !self.overview_open || !self.carousel_configured() {
            return false;
        }
        self.carousel_rotate_workspace(if up { -1 } else { 1 });
        true
    }

    /// Horizontal column navigation on the lens'd remote output, mirroring
    /// [`Self::carousel_lens_switch_workspace`]: side-scrolling with the lens
    /// settled must scroll the remote's active workspace, not the workspace
    /// under the cursor on the host.
    pub fn carousel_lens_focus_column(&mut self, right: bool) -> bool {
        if !self.overview_open || !self.carousel_configured() {
            return false;
        }
        let Some(output) = self.carousel_selected_output() else {
            return false;
        };
        let Some(workspace) = self.carousel_workspace_selected(&output) else {
            return false;
        };
        let Some(mon) = self.monitor_for_output_mut(&output) else {
            return false;
        };
        let Some(ws) = mon.workspaces.iter_mut().find(|ws| ws.id() == workspace) else {
            return false;
        };
        ws.focus_column_in_direction(right);
        true
    }

    /// Resolve gestures against the workspace actually shown in the selected ring.
    pub fn carousel_lens_main_axis(&self) -> Option<niri_config::MainAxis> {
        if !self.overview_open || !self.carousel_configured() {
            return None;
        }
        let output = self.carousel_selected_output()?;
        let workspace = self.carousel_workspace_selected(&output)?;
        let mon = self.monitor_for_output(&output)?;
        mon.carousel_workspaces()
            .find(|ws| ws.id() == workspace)
            .map(|ws| ws.main_axis())
    }

    #[cfg(test)]
    fn set_overview_zoom_for_test(&mut self, target: f64) {
        if let Some(monitor) = self.active_monitor() {
            monitor.set_zoom_target_no_anim(target);
        }
    }

    #[cfg(test)]
    fn verify_invariants(&self) {
        use std::collections::HashSet;

        use approx::assert_abs_diff_eq;

        let zoom = self.overview_zoom();

        if let MonitorSet::Normal { monitors, .. } = &self.monitor_set {
            for mon in monitors {
                assert_eq!(
                    mon.floating_hidden(),
                    self.floating_hidden,
                    "monitor floating_hidden must be synchronized with layout"
                );
                assert!(
                    !(self.floating_hidden && mon.sticky_is_active()),
                    "sticky windows cannot be focused while floating windows are hidden"
                );
            }
        }
        for (_, _, ws) in self.workspaces() {
            assert_eq!(
                ws.is_floating_hidden(),
                self.floating_hidden,
                "a workspace must be NoAndHidden exactly while floating windows are hidden"
            );
        }

        let mut move_win_id = None;
        if let Some(state) = &self.interactive_move {
            match state {
                InteractiveMoveState::Starting {
                    window_id,
                    pointer_delta: _,
                    pointer_ratio_within_window: _,
                } => {
                    assert!(
                        self.has_window(window_id),
                        "interactive move must be on an existing window"
                    );
                    move_win_id = Some(window_id.clone());
                }
                InteractiveMoveState::Moving(move_) => {
                    assert_eq!(self.clock, move_.tile.clock);
                    assert!(move_.tile.window().pending_sizing_mode().is_normal());

                    move_.tile.verify_invariants();

                    let scale = move_.output.current_scale().fractional_scale();
                    let options = Options::clone(&self.options)
                        .with_merged_layout(move_.output_config.as_ref())
                        .with_merged_layout(move_.workspace_config.as_ref().map(|(_, c)| c))
                        .adjusted_for_scale(scale);
                    assert_eq!(
                        &*move_.tile.options, &options,
                        "interactive moved tile options must be \
                         base options adjusted for output scale"
                    );

                    let tile_pos = move_.tile_render_location(zoom);
                    let rounded_pos = tile_pos.to_physical_precise_round(scale).to_logical(scale);

                    // Tile position must be rounded to physical pixels.
                    assert_abs_diff_eq!(tile_pos.x, rounded_pos.x, epsilon = 1e-5);
                    assert_abs_diff_eq!(tile_pos.y, rounded_pos.y, epsilon = 1e-5);

                    if let Some(alpha) = &move_.tile.alpha_animation {
                        if move_.is_floating {
                            assert_eq!(
                                alpha.anim.to(),
                                1.,
                                "interactively moved floating tile can animate alpha only to 1"
                            );

                            assert!(
                                !alpha.hold_after_done,
                                "interactively moved floating tile \
                                 cannot have held alpha animation"
                            );
                        } else {
                            assert_ne!(
                                alpha.anim.to(),
                                1.,
                                "interactively moved scrolling tile must animate alpha to not 1"
                            );

                            assert!(
                                alpha.hold_after_done,
                                "interactively moved scrolling tile \
                                 must have held alpha animation"
                            );
                        }
                    }
                }
            }
        }

        let mut seen_workspace_id = HashSet::new();
        let mut seen_workspace_name = Vec::<String>::new();

        let (monitors, &primary_idx, &active_monitor_idx) = match &self.monitor_set {
            MonitorSet::Normal {
                monitors,
                primary_idx,
                active_monitor_idx,
            } => (monitors, primary_idx, active_monitor_idx),
            MonitorSet::NoOutputs { workspaces } => {
                for workspace in workspaces {
                    assert!(
                        workspace.has_windows_or_name(),
                        "with no outputs there cannot be empty unnamed workspaces"
                    );

                    assert_eq!(self.clock, workspace.clock);

                    assert_eq!(
                        workspace.base_options, self.options,
                        "workspace base options must be synchronized with layout"
                    );

                    assert!(
                        seen_workspace_id.insert(workspace.id()),
                        "workspace id must be unique"
                    );

                    if let Some(name) = &workspace.name {
                        assert!(
                            !seen_workspace_name
                                .iter()
                                .any(|n| n.eq_ignore_ascii_case(name)),
                            "workspace name must be unique"
                        );
                        seen_workspace_name.push(name.clone());
                    }

                    workspace.verify_invariants(move_win_id.as_ref());
                }

                return;
            }
        };

        assert!(primary_idx < monitors.len());
        assert!(active_monitor_idx < monitors.len());

        let mut saw_view_offset_gesture = false;

        for (idx, monitor) in monitors.iter().enumerate() {
            assert_eq!(self.clock, monitor.clock);
            assert_eq!(
                monitor.base_options, self.options,
                "monitor base options must be synchronized with layout"
            );

            let consolidated = self.options.overview.consolidated_carousel.is_some();
            // In consolidated mode the overview is a lens on the host output only,
            // and the host is the active monitor. But that only holds once the
            // carousel has settled back at home (no in-flight animation and
            // `carousel_rotation == 0.0`): mid-rotation, or settled on a remote
            // output, the active monitor is not necessarily the host, so the
            // consolidated host-monitor clause cannot be asserted. The
            // isolated-output clause has no such dependency and still applies.
            let carousel_settled_home =
                self.carousel_rotation_anim.is_none() && self.carousel_selected_is_host();
            if consolidated && !carousel_settled_home {
                if monitor.isolated {
                    assert!(!monitor.overview_open);
                    assert_eq!(None, monitor.overview_progress_value());
                }
            } else {
                let expect_open = self.overview_open
                    && !monitor.isolated
                    && (!consolidated || idx == active_monitor_idx);
                assert_eq!(expect_open, monitor.overview_open);
                // Progress mirrors the same gating: isolated outputs never get it,
                // and in consolidated mode only the active (host) monitor does.
                let expect_progress =
                    if monitor.isolated || (consolidated && idx != active_monitor_idx) {
                        None
                    } else {
                        self.overview_progress.as_ref().map(|p| p.value())
                    };
                assert_eq!(expect_progress, monitor.overview_progress_value());
            }

            monitor.verify_invariants();

            for workspace in &monitor.workspaces {
                let preferred =
                    workspace.find_preferred_output(monitors.iter().map(|monitor| &monitor.output));
                let Some(preferred_idx) = preferred else {
                    assert_eq!(
                        idx, primary_idx,
                        "workspace without a connected output candidate must be on the primary monitor"
                    );
                    continue;
                };
                assert_eq!(
                    idx, preferred_idx,
                    "workspace must be on its preferred connected output"
                );
            }

            for workspace in &monitor.workspaces {
                assert!(
                    seen_workspace_id.insert(workspace.id()),
                    "workspace id must be unique"
                );

                if let Some(name) = &workspace.name {
                    assert!(
                        !seen_workspace_name
                            .iter()
                            .any(|n| n.eq_ignore_ascii_case(name)),
                        "workspace name must be unique"
                    );
                    seen_workspace_name.push(name.clone());
                }

                workspace.verify_invariants(move_win_id.as_ref());

                let has_view_offset_gesture = workspace.scrolling().view_offset().is_gesture();
                if self.dnd.is_some() || self.interactive_move.is_some() {
                    // We'd like to check that all workspaces have the gesture here, furthermore we
                    // want to check that they have the gesture only if the interactive move
                    // targets the scrolling layout. However, we cannot do that because we start
                    // and stop the gesture lazily. Otherwise the gesture code would pollute a lot
                    // of places like adding new workspaces, implicitly moving windows between
                    // floating and tiling on fullscreen, etc.
                    //
                    // assert!(
                    //     has_view_offset_gesture,
                    //     "during an interactive move in the scrolling layout, \
                    //      all workspaces should be in a view offset gesture"
                    // );
                } else if saw_view_offset_gesture {
                    assert!(
                        !has_view_offset_gesture,
                        "only one workspace can have an ongoing view offset gesture"
                    );
                }
                saw_view_offset_gesture = has_view_offset_gesture;
            }
        }
    }

    pub fn advance_animations(&mut self) {
        let _span = tracy_client::span!("Layout::advance_animations");

        let mut dnd_scroll = None;
        let mut is_dnd = false;
        if let Some(dnd) = &self.dnd {
            dnd_scroll = Some((dnd.output.clone(), dnd.pointer_pos_within_output, true));
            is_dnd = true;
        }

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            move_.tile.advance_animations();

            if dnd_scroll.is_none() {
                dnd_scroll = Some((
                    move_.output.clone(),
                    move_.pointer_pos_within_output,
                    !move_.is_floating,
                ));
            }
        }

        let is_overview_open = self.overview_open;

        // Scroll the view if needed.
        if let Some((output, pos_within_output, is_scrolling)) = dnd_scroll {
            if let Some(mon) = self.monitor_for_output_mut(&output) {
                let mut scrolled = false;

                let zoom = mon.overview_zoom();
                scrolled |= mon.dnd_scroll_gesture_scroll(pos_within_output, 1. / zoom);

                if is_scrolling {
                    if let Some((ws, geo)) = mon.workspace_under(pos_within_output) {
                        let idx = mon.idx_of_ws(ws.id()).unwrap();
                        let ws = &mut mon.workspaces[idx];
                        // As far as the DnD scroll gesture is concerned, the workspace spans across
                        // the whole monitor horizontally.
                        let ws_pos = Point::from((0., geo.loc.y));
                        scrolled |=
                            ws.dnd_scroll_gesture_scroll(pos_within_output - ws_pos, 1. / zoom);
                    }
                }

                if scrolled {
                    // Don't trigger DnD hold while scrolling.
                    if let Some(dnd) = &mut self.dnd {
                        dnd.hold = None;
                    }
                } else if is_dnd {
                    let target = mon
                        .window_under(pos_within_output)
                        .map(|(win, _)| DndHoldTarget::Window(win.id().clone()))
                        .or_else(|| {
                            mon.workspace_under_narrow(pos_within_output)
                                .map(|ws| DndHoldTarget::Workspace(ws.id()))
                        });

                    let dnd = self.dnd.as_mut().unwrap();
                    if let Some(target) = target {
                        let now = self.clock.now_unadjusted();
                        let start_time = if let Some(hold) = &mut dnd.hold {
                            if hold.target != target {
                                hold.start_time = now;
                            }
                            hold.target = target;
                            hold.start_time
                        } else {
                            let hold = dnd.hold.insert(DndHold {
                                start_time: now,
                                target,
                            });
                            hold.start_time
                        };

                        // Delay copied from gnome-shell.
                        let delay = Duration::from_millis(750);
                        if delay <= now.saturating_sub(start_time) {
                            let hold = dnd.hold.take().unwrap();

                            // Synchronize workspace switch to overview close to get a monotonic
                            // animation.
                            let config = is_overview_open
                                .then_some(self.options.animations.overview_open_close.0);

                            let mon = self.monitor_for_output_mut(&output).unwrap();

                            let ws_idx = match hold.target {
                                DndHoldTarget::Window(id) => mon
                                    .workspaces
                                    .iter_mut()
                                    .position(|ws| ws.activate_window(&id))
                                    .unwrap(),
                                DndHoldTarget::Workspace(id) => mon.idx_of_ws(id).unwrap(),
                            };

                            mon.dnd_scroll_gesture_end();
                            mon.activate_workspace_with_anim_config(ws_idx, config);

                            self.focus_output(&output);

                            if is_overview_open {
                                self.close_overview();
                            }
                        }
                    } else {
                        // No target, reset the hold timer.
                        dnd.hold = None;
                    }
                }
            }
        }

        if let Some(OverviewProgress::Animation(anim)) = &mut self.overview_progress {
            if anim.is_done() {
                if self.overview_open {
                    self.overview_progress = Some(OverviewProgress::Open);
                } else {
                    self.overview_progress = None;
                    self.carousel_closing = None;
                    self.carousel_sources.clear();
                    self.workspace_carousels.clear();
                }
            }
        }

        if let Some(anim) = &self.carousel_rotation_anim {
            if anim.is_done() {
                self.carousel_rotation_anim = None;
            }
        }

        if self.overview_open || self.carousel_is_closing() {
            self.reconcile_carousel_sources();
            self.reconcile_workspace_carousels();
        }

        match &mut self.monitor_set {
            MonitorSet::Normal {
                monitors,
                active_monitor_idx,
                ..
            } => {
                let consolidated = self.options.overview.consolidated_carousel.is_some();
                for (idx, mon) in monitors.iter_mut().enumerate() {
                    // Consolidated mode: only the active (host) monitor gets overview
                    // progress; siblings stay on their live desktops (see
                    // `set_monitors_overview_state`).
                    let progress = if consolidated && idx != *active_monitor_idx {
                        None
                    } else {
                        self.overview_progress.as_ref()
                    };
                    mon.set_overview_progress(progress);
                    mon.advance_animations();
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for ws in workspaces {
                    ws.advance_animations();
                }
            }
        }

        // Must run after the monitor loop above (which is what clears
        // `overview_zoom_anim` when it finishes) and after the rotation
        // anim completion check, so it observes both this frame.
        self.advance_carousel_pullback();
    }

    pub fn are_animations_ongoing(&self, output: Option<&Output>) -> bool {
        // Keep advancing animations if we might need to scroll the view.
        if let Some(dnd) = &self.dnd {
            if output.is_none_or(|output| *output == dnd.output) {
                return true;
            }
        }

        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if output.is_none_or(|output| *output == move_.output) {
                if move_.tile.are_animations_ongoing() {
                    return true;
                }

                // Keep advancing animations if we might need to scroll the view.
                if !move_.is_floating || self.overview_open {
                    return true;
                }
            }
        }

        if self
            .overview_progress
            .as_ref()
            .is_some_and(|p| p.is_animation())
        {
            return true;
        }

        if self.carousel_rotation_anim.is_some()
            || self
                .workspace_carousels
                .values()
                .any(|s| s.animation.is_some())
        {
            return true;
        }

        if self.carousel_pullback.is_some() {
            return true;
        }

        for mon in self.monitors() {
            if output.is_some_and(|output| mon.output != *output) {
                continue;
            }

            if mon.are_animations_ongoing() {
                return true;
            }
        }

        false
    }

    pub fn update_render_elements(&mut self, output: Option<&Output>) {
        let _span = tracy_client::span!("Layout::update_render_elements");

        self.update_render_elements_time = self.clock.now();

        let zoom = self.overview_zoom();
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if output.is_none_or(|output| move_.output == *output) {
                let pos_within_output = move_.tile_render_location(zoom);

                // We're not on any specific workspace so we can't compute a "workspace view" rect.
                // Let's instead compute a rect relative to the output.
                //
                // FIXME: we could make the colors match up better in the overview by figuring out
                // where a centered workspace would currently be, and computing the view rect
                // against that. Since most of the time the dragged window will be on a centered
                // workspace.
                let view_rect =
                    Rectangle::new(pos_within_output.upscale(-1.), output_size(&move_.output))
                        .downscale(zoom);

                move_.tile.update_render_elements(true, view_rect);
            }
        }

        self.update_insert_hint(output);

        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            if output.is_some() {
                error!("update_render_elements called with no monitors but Some output");
            }
            return;
        };

        let consolidated = self.options.overview.consolidated_carousel.is_some();
        let preparing_carousel = consolidated
            && self.overview_progress.is_some()
            && output.is_none_or(|output| monitors[*active_monitor_idx].output() == output);
        for (idx, mon) in monitors.iter_mut().enumerate() {
            if preparing_carousel || output.is_none_or(|output| mon.output == *output) {
                let is_active = self.is_active
                    && idx == *active_monitor_idx
                    && !matches!(self.interactive_move, Some(InteractiveMoveState::Moving(_)));
                // Consolidated mode: only the active (host) monitor gets overview
                // progress; siblings stay on their live desktops (see
                // `set_monitors_overview_state`).
                let progress = if consolidated && idx != *active_monitor_idx {
                    None
                } else {
                    self.overview_progress.as_ref()
                };
                mon.set_overview_progress(progress);
                mon.update_render_elements(is_active);
                if consolidated && self.overview_progress.is_some() {
                    mon.update_carousel_render_elements(is_active);
                }
            }
        }
    }

    pub fn update_shaders(&mut self) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            move_.tile.update_shaders();
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    mon.update_shaders();
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for ws in workspaces {
                    ws.update_shaders();
                }
            }
        }
    }

    fn update_insert_hint(&mut self, output: Option<&Output>) {
        let _span = tracy_client::span!("Layout::update_insert_hint");

        for mon in self.monitors_mut() {
            mon.insert_hint = None;
        }

        if !matches!(self.interactive_move, Some(InteractiveMoveState::Moving(_))) {
            return;
        }
        let Some(InteractiveMoveState::Moving(move_)) = self.interactive_move.take() else {
            unreachable!()
        };
        if output.is_some_and(|out| &move_.output != out) {
            self.interactive_move = Some(InteractiveMoveState::Moving(move_));
            return;
        }

        let _span = tracy_client::span!("Layout::update_insert_hint::update");

        if let Some(mon) = self.monitor_for_output_mut(&move_.output) {
            let zoom = mon.overview_zoom();
            let (insert_ws, geo) = mon.insert_position(move_.pointer_pos_within_output);
            match insert_ws {
                InsertWorkspace::Existing(ws_id) => {
                    let idx = mon.idx_of_ws(ws_id).unwrap();
                    let ws = &mut mon.workspaces[idx];
                    let pos_within_workspace =
                        (move_.pointer_pos_within_output - geo.loc).downscale(zoom);
                    let position = if move_.is_floating {
                        InsertPosition::Floating
                    } else {
                        ws.scrolling_insert_position(pos_within_workspace)
                    };

                    let border_width = move_.tile.effective_border_width().unwrap_or(0.);
                    let corner_radius = move_
                        .tile
                        .window()
                        .geometry_corner_radius()
                        .expanded_by(border_width as f32);
                    mon.insert_hint = Some(InsertHint {
                        workspace: insert_ws,
                        position,
                        corner_radius,
                    });
                }
                InsertWorkspace::NewAt(_) => {
                    let position = if move_.is_floating {
                        InsertPosition::Floating
                    } else {
                        InsertPosition::NewColumn(0)
                    };
                    mon.insert_hint = Some(InsertHint {
                        workspace: insert_ws,
                        position,
                        corner_radius: CornerRadius::default(),
                    });
                }
            }
        }

        self.interactive_move = Some(InteractiveMoveState::Moving(move_));
    }

    pub fn ensure_named_workspace(&mut self, ws_config: &WorkspaceConfig) {
        if self.find_workspace_by_name(&ws_config.name.0).is_some() {
            return;
        }

        let clock = self.clock.clone();
        let options = self.options.clone();

        match &mut self.monitor_set {
            MonitorSet::Normal {
                monitors,
                primary_idx,
                active_monitor_idx,
            } => {
                let mon_idx = if ws_config.open_on_output.is_empty() {
                    *active_monitor_idx
                } else {
                    ws_config
                        .open_on_output
                        .iter()
                        .find_map(|name| {
                            monitors
                                .iter()
                                .position(|monitor| output_matches_name(&monitor.output, name))
                        })
                        .unwrap_or(*primary_idx)
                };
                let mon = &mut monitors[mon_idx];

                let ws = Workspace::new_with_config(
                    mon.output.clone(),
                    Some(ws_config.clone()),
                    clock,
                    options,
                    self.floating_hidden,
                );
                if ws.hidden {
                    mon.insert_hidden_workspace(ws, 0);
                } else {
                    mon.insert_workspace(ws, 0, false);
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                let ws = Workspace::new_with_config_no_outputs(
                    Some(ws_config.clone()),
                    clock,
                    options,
                    self.floating_hidden,
                );
                workspaces.insert(0, ws);
            }
        }
    }

    pub fn update_config(&mut self, config: &Config) {
        // Update workspace-specific config for all named workspaces.
        for ws in self.workspaces_mut() {
            let Some(name) = ws.name() else { continue };
            if let Some(config) = config.workspaces.iter().find(|w| &w.name.0 == name) {
                ws.update_layout_config(config.layout.clone().map(|x| x.0));
            }
        }

        // Refresh the per-monitor `isolated` flag from config (it may have been toggled on reload),
        // and immediately drop isolated outputs out of the overview.
        if let MonitorSet::Normal { monitors, .. } = &mut self.monitor_set {
            for mon in monitors {
                mon.isolated = mon
                    .output
                    .user_data()
                    .get::<OutputName>()
                    .and_then(|name| config.outputs.find(name))
                    .is_some_and(|c| c.isolated);
                mon.overview_open &= !mon.isolated;
            }
        }

        self.update_options(Options::from_config(config));
    }

    fn update_options(&mut self, options: Options) {
        let options = Rc::new(options);

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            let view_size = output_size(&move_.output);
            let scale = move_.output.current_scale().fractional_scale();
            let options = Options::clone(&options)
                .with_merged_layout(move_.output_config.as_ref())
                .with_merged_layout(move_.workspace_config.as_ref().map(|(_, c)| c))
                .adjusted_for_scale(scale);
            move_.tile.update_config(view_size, scale, Rc::new(options));
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    mon.update_config(options.clone());
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                for ws in workspaces {
                    ws.update_config(options.clone());
                }
            }
        }

        self.options = options;
        if !self.carousel_configured() {
            self.carousel_camera_elevation = None;
            self.workspace_carousels.clear();
        }
    }

    pub fn toggle_width(&mut self, forwards: bool) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.toggle_width(forwards);
    }

    pub fn toggle_window_width(&mut self, window: Option<&W::Id>, forwards: bool) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let Some(window) = window {
            if self.is_sticky_window(window) {
                return;
            }
        } else if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let workspace = if let Some(window) = window {
            self.workspace_for_window_mut(window)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.toggle_window_width(window, forwards);
    }

    pub fn toggle_window_height(&mut self, window: Option<&W::Id>, forwards: bool) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let Some(window) = window {
            if self.is_sticky_window(window) {
                return;
            }
        } else if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let workspace = if let Some(window) = window {
            self.workspace_for_window_mut(window)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.toggle_window_height(window, forwards);
    }

    pub fn toggle_full_width(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.toggle_full_width();
    }

    pub fn set_column_width(&mut self, change: SizeChange) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.set_column_width(change);
    }

    pub fn set_window_width(&mut self, window: Option<&W::Id>, change: SizeChange) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let Some(window) = window {
            if self.is_sticky_window(window) {
                return;
            }
        } else if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let workspace = if let Some(window) = window {
            self.workspace_for_window_mut(window)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.set_window_width(window, change);
    }

    pub fn set_window_height(&mut self, window: Option<&W::Id>, change: SizeChange) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let Some(window) = window {
            if self.is_sticky_window(window) {
                return;
            }
        } else if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let workspace = if let Some(window) = window {
            self.workspace_for_window_mut(window)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.set_window_height(window, change);
    }

    pub fn reset_window_height(&mut self, window: Option<&W::Id>) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let Some(window) = window {
            if self.is_sticky_window(window) {
                return;
            }
        } else if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let workspace = if let Some(window) = window {
            self.workspace_for_window_mut(window)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.reset_window_height(window);
    }

    pub fn expand_column_to_available_width(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.expand_column_to_available_width();
    }

    pub fn toggle_window_floating(&mut self, window: Option<&W::Id>) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                if move_.is_sticky {
                    return;
                }

                move_.is_floating = !move_.is_floating;

                // When going to floating, restore the floating window size.
                if move_.is_floating {
                    let floating_size = move_.tile.floating_window_size;
                    let win = move_.tile.window_mut();
                    let mut size =
                        floating_size.unwrap_or_else(|| win.expected_size().unwrap_or_default());

                    // Apply min/max size window rules. If requesting a concrete size, apply
                    // completely; if requesting (0, 0), apply only when min/max results in a fixed
                    // size.
                    let min_size = win.min_size();
                    let max_size = win.max_size();
                    size.w = ensure_min_max_size_maybe_zero(size.w, min_size.w, max_size.w);
                    size.h = ensure_min_max_size_maybe_zero(size.h, min_size.h, max_size.h);

                    win.request_size_once(size, true);

                    // Animate the tile back to opaque.
                    move_.tile.animate_alpha(
                        INTERACTIVE_MOVE_ALPHA,
                        1.,
                        self.options.animations.window_movement.anim,
                    );

                    // Unlock the view on the workspaces.
                    for ws in self.workspaces_mut() {
                        ws.dnd_scroll_gesture_end();
                    }
                } else {
                    // Animate the tile back to semitransparent.
                    move_.tile.animate_alpha(
                        1.,
                        INTERACTIVE_MOVE_ALPHA,
                        self.options.animations.window_movement.anim,
                    );
                    move_.tile.hold_alpha_animation_after_done();
                }

                return;
            }
        }

        if let Some(window) = window {
            if self.is_sticky_window(window) {
                return;
            }
        } else if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let workspace = if let Some(window) = window {
            self.workspace_for_window_mut(window)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.toggle_window_floating(window);
        self.reconcile_floating_hidden();
    }

    pub fn toggle_window_sticky(&mut self, window: Option<&W::Id>) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        let target_id = if let Some(window) = window {
            window.clone()
        } else {
            let Some((win, _)) = self.focus_with_output() else {
                return;
            };
            win.id().clone()
        };

        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            return;
        };

        if let Some((mon_idx, _)) = monitors
            .iter()
            .enumerate()
            .find(|(_, mon)| mon.sticky_has_window(&target_id))
        {
            let activate = monitors[mon_idx]
                .active_window()
                .is_some_and(|win| win.id() == &target_id);
            let Some(mut removed) = monitors[mon_idx].remove_sticky_tile(&target_id) else {
                return;
            };
            removed.tile.stop_move_animations();

            let restore_info = removed.tile.sticky_restore_info.take();
            let (target_mon_idx, target_ws_idx) = restore_info
                .as_ref()
                .and_then(|info| {
                    monitors
                        .iter()
                        .enumerate()
                        .find_map(|(candidate_mon_idx, mon)| {
                            mon.workspaces
                                .iter()
                                .position(|ws| ws.id() == info.workspace_id)
                                .map(|candidate_ws_idx| (candidate_mon_idx, candidate_ws_idx))
                        })
                })
                .unwrap_or((mon_idx, monitors[mon_idx].active_workspace_idx));

            // If the origin workspace was hidden while the window was sticky and focus follows
            // the restore, force-unhide it — activating a workspace inside the hidden block is
            // invalid.
            let target_ws_idx =
                if activate && monitors[target_mon_idx].workspaces[target_ws_idx].hidden {
                    let ws_id = monitors[target_mon_idx].workspaces[target_ws_idx].id();
                    monitors[target_mon_idx]
                        .unhide_workspace_by_id(ws_id, true)
                        .unwrap_or(target_ws_idx)
                } else {
                    target_ws_idx
                };

            let target_ws_id = monitors[target_mon_idx].workspaces[target_ws_idx].id();
            let activate_window = if activate {
                ActivateWindow::Yes
            } else {
                ActivateWindow::No
            };

            let restore_position = restore_info.as_ref().map(|info| info.position.clone());
            let restore_next_to = restore_info.as_ref().and_then(|info| info.next_to.clone());

            match restore_position {
                Some(StickyRestorePosition::Tiling {
                    column_idx,
                    tile_idx,
                }) => {
                    let target_col_len = monitors[target_mon_idx].workspaces[target_ws_idx]
                        .tiling_column_len(column_idx);

                    if let Some(col_len) = target_col_len {
                        monitors[target_mon_idx].add_tile_to_column(
                            target_ws_idx,
                            column_idx,
                            Some(tile_idx.min(col_len)),
                            removed.tile,
                            activate,
                            true,
                        );
                    } else if let Some(next_to) = restore_next_to.as_ref().filter(|next_to| {
                        monitors[target_mon_idx].workspaces[target_ws_idx].has_window(next_to)
                    }) {
                        monitors[target_mon_idx].add_tile(
                            removed.tile,
                            MonitorAddWindowTarget::NextTo(next_to),
                            activate_window,
                            true,
                            removed.width,
                            removed.is_full_width,
                            false,
                            None,
                            false,
                        );
                    } else {
                        monitors[target_mon_idx].add_tile(
                            removed.tile,
                            MonitorAddWindowTarget::Workspace {
                                id: target_ws_id,
                                column_idx: Some(column_idx),
                            },
                            activate_window,
                            true,
                            removed.width,
                            removed.is_full_width,
                            false,
                            None,
                            false,
                        );
                    }
                }
                _ => {
                    monitors[target_mon_idx].add_tile(
                        removed.tile,
                        MonitorAddWindowTarget::Workspace {
                            id: target_ws_id,
                            column_idx: None,
                        },
                        activate_window,
                        true,
                        removed.width,
                        removed.is_full_width,
                        true,
                        None,
                        false,
                    );
                }
            }

            if activate {
                monitors[target_mon_idx].focus_workspace();
                *active_monitor_idx = target_mon_idx;
            }

            return;
        }

        let Some((mon_idx, ws_idx)) = monitors.iter().enumerate().find_map(|(mon_idx, mon)| {
            mon.workspaces
                .iter()
                .position(|ws| ws.has_window(&target_id))
                .map(|ws_idx| (mon_idx, ws_idx))
        }) else {
            return;
        };

        let mon = &mut monitors[mon_idx];
        let target_is_active = mon
            .active_window()
            .is_some_and(|win| win.id() == &target_id);

        let ws = &mut mon.workspaces[ws_idx];
        let restore_info =
            ws.sticky_restore_info_for_window(&target_id)
                .unwrap_or(StickyRestoreInfo {
                    workspace_id: ws.id(),
                    position: StickyRestorePosition::Floating,
                    next_to: None,
                });

        if !ws.is_floating(&target_id) {
            ws.set_window_floating(Some(&target_id), true);
        }

        let mut removed = ws.remove_tile(&target_id, Transaction::new());
        removed.tile.stop_move_animations();
        removed.tile.sticky_restore_info = Some(restore_info);

        mon.add_sticky_tile(removed.tile, target_is_active);

        if target_is_active {
            *active_monitor_idx = mon_idx;
        }
        self.reconcile_floating_hidden();
    }

    pub fn set_window_floating(&mut self, window: Option<&W::Id>, floating: bool) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                if move_.is_sticky {
                    return;
                }

                if move_.is_floating != floating {
                    self.toggle_window_floating(window);
                }
                return;
            }
        }

        if let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        {
            if let Some(window) = window {
                if monitors.iter().any(|mon| mon.sticky_has_window(window)) {
                    return;
                }
            } else if monitors[*active_monitor_idx].sticky_is_active() {
                return;
            }
        }

        let workspace = if let Some(window) = window {
            self.workspace_for_window_mut(window)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.set_window_floating(window, floating);
        if floating {
            self.reconcile_floating_hidden();
        }
    }

    pub fn focus_floating(&mut self) {
        // Unhide on every workspace even if the active one has no floating windows to focus.
        if self.floating_hidden {
            self.unhide_floating_windows();
        }

        if let Some(monitor) = self.active_monitor() {
            monitor.focus_floating();
        } else if let Some(workspace) = self.active_workspace_mut() {
            workspace.focus_floating();
        }
    }

    pub fn focus_tiling(&mut self) {
        if let Some(monitor) = self.active_monitor() {
            monitor.focus_tiling();
        } else if let Some(workspace) = self.active_workspace_mut() {
            workspace.focus_tiling();
        }
    }

    pub fn switch_focus_floating_tiling(&mut self) {
        if let Some(monitor) = self.active_monitor() {
            monitor.switch_focus_floating_tiling();
        } else if let Some(workspace) = self.active_workspace_mut() {
            workspace.switch_focus_floating_tiling();
        }
        self.reconcile_floating_hidden();
    }

    pub fn hide_floating_windows(&mut self) {
        if self.floating_hidden {
            return;
        }

        self.set_floating_hidden(true);
    }

    /// Shows the floating windows on every workspace.
    ///
    /// On the active workspace they are also raised without
    /// taking focus. This applies even if they weren't hidden.
    pub fn unhide_floating_windows(&mut self) {
        self.set_floating_hidden(false);

        if let Some(ws) = self.active_workspace_mut() {
            ws.raise_floating();
        }
    }

    /// Sets the floating hidden flag on the layout, every monitor and every workspace.
    fn set_floating_hidden(&mut self, floating_hidden: bool) {
        self.floating_hidden = floating_hidden;

        if let MonitorSet::Normal { monitors, .. } = &mut self.monitor_set {
            for mon in monitors {
                mon.set_floating_hidden(floating_hidden);
            }
        }

        for ws in self.workspaces_mut() {
            ws.set_floating_hidden(floating_hidden);
        }
    }

    pub fn toggle_floating_windows(&mut self) {
        if self.floating_hidden {
            self.unhide_floating_windows();
        } else {
            self.hide_floating_windows();
        }
    }

    /// Checks if any workspace has unhidden floating windows or any monitor has focused its sticky
    /// windows (such as from focusing them) and carries over the change everywhere.
    pub fn reconcile_floating_hidden(&mut self) {
        if !self.floating_hidden {
            return;
        }
        let sticky_focused = self.monitors().any(|mon| mon.sticky_is_active());
        if !sticky_focused && self.workspaces().all(|(_, _, ws)| ws.is_floating_hidden()) {
            return;
        }

        self.set_floating_hidden(false);
    }

    pub fn move_floating_window(
        &mut self,
        id: Option<&W::Id>,
        x: PositionChange,
        y: PositionChange,
        animate: bool,
    ) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if id.is_none() || id == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        {
            if let Some(id) = id {
                if let Some(mon) = monitors.iter_mut().find(|mon| mon.sticky_has_window(id)) {
                    mon.sticky.move_window(Some(id), x, y, animate);
                    mon.activate_sticky_window(id);
                    return;
                }
            } else {
                let mon = &mut monitors[*active_monitor_idx];
                if mon.sticky_is_active() {
                    mon.sticky.move_window(None, x, y, animate);
                    return;
                }
            }
        }

        let workspace = if let Some(id) = id {
            self.workspace_for_window_mut(id)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.move_floating_window(id, x, y, animate);
    }

    /// Reconciles carousel/overview state after the active monitor changes,
    /// regardless of which flow caused it (`focus_output`, or an
    /// `activate_window`/`activate_window_without_raising`-mediated jump to
    /// a window on another output). Cancels any in-flight pull-back (its
    /// ZoomOut/ZoomIn phases watch the *active* monitor's zoom animation;
    /// leaving it running would let it transition on the wrong monitor's
    /// settle), then — since the carousel ring is host-relative (ring
    /// position 0.0 = the active output) — rebases the rotation home and
    /// recomputes per-monitor overview participation for the new active
    /// monitor.
    ///
    /// Returns the cancelled pull-back, if any, so a caller that needs to
    /// restore a stranded zoom on the *previous* monitor (currently only
    /// `focus_output`, which knows the previous monitor's index) can do so.
    /// Callers that don't need that can just drop the return value.
    fn on_active_monitor_changed(&mut self) -> Option<Pullback> {
        let pullback = self.carousel_pullback.take();
        self.carousel_closing = None;

        if self.overview_open {
            trace!(
                target: "carousel",
                "host swap: rotation {} (anim: {}), pullback: {}, new active {:?}",
                self.carousel_rotation,
                self.carousel_rotation_anim.is_some(),
                pullback.is_some(),
                self.active_output().map(|o| o.name()),
            );
            self.carousel_rotation = 0.;
            self.carousel_sources.clear();
            self.carousel_rotation_anim = None;
            self.set_monitors_overview_state();
        }

        pullback
    }

    pub fn focus_output(&mut self, output: &Output) {
        let mut changed = false;
        let mut prev_idx = None;

        if let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        {
            for (idx, mon) in monitors.iter().enumerate() {
                if &mon.output == output {
                    changed = idx != *active_monitor_idx;
                    if changed {
                        prev_idx = Some(*active_monitor_idx);
                    }
                    *active_monitor_idx = idx;
                    break;
                }
            }
        }

        if changed {
            // Note: `activate_window`/`activate_window_without_raising`
            // -mediated flows (e.g. the carousel lens focus-jump, or a plain
            // `FocusWindow` bind to a window on another output) don't route
            // through `focus_output` at all when they change the active
            // monitor — they mutate `active_monitor_idx` directly and call
            // `on_active_monitor_changed` themselves. So this block only
            // ever fires for genuine `focus_output` callers (e.g.
            // `Action::FocusMonitor*`), and the carousel lens focus-jump's
            // subsequent `focus_output` call below is always a no-op
            // (`changed` is already false by the time it runs).
            //
            // `on_active_monitor_changed` cancels any in-flight pull-back and
            // (if the overview is open) rebases the rotation home and
            // recomputes per-monitor overview participation — but if a
            // pullback was actually mid-flight, the previous monitor's zoom
            // would be left stranded at the assembled zoom (or wherever the
            // choreography had gotten to) instead of back where the user had
            // it parked. That restore is specific to `focus_output` (the
            // only caller that still has the previous monitor's index handy
            // and cares about its zoom being visible again), so it's kept
            // here rather than folded into the shared helper.
            if let Some(pullback) = self.on_active_monitor_changed() {
                if let Some(prev_idx) = prev_idx {
                    if let MonitorSet::Normal { monitors, .. } = &mut self.monitor_set {
                        if let Some(mon) = monitors.get_mut(prev_idx) {
                            mon.set_zoom_target_no_anim(pullback.restore_zoom);
                        }
                    }
                }
            }
        }
    }

    pub fn move_to_output(
        &mut self,
        window: Option<&W::Id>,
        output: &Output,
        target_ws_idx: Option<usize>,
        activate: ActivateWindow,
    ) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        {
            let mut sticky_window_id = None;
            if window.is_none() && monitors[*active_monitor_idx].sticky_is_active() {
                if let Some(window) = monitors[*active_monitor_idx].sticky.active_window() {
                    sticky_window_id = Some(window.id().clone());
                }
            }
            let window = window.or(sticky_window_id.as_ref());

            let new_idx = monitors
                .iter()
                .position(|mon| &mon.output == output)
                .unwrap();

            if let Some(window) = window {
                if let Some((mon_idx, _)) = monitors
                    .iter()
                    .enumerate()
                    .find(|(_, mon)| mon.sticky_has_window(window))
                {
                    if mon_idx == new_idx {
                        return;
                    }

                    let activate = activate.map_smart(|| {
                        mon_idx == *active_monitor_idx
                            && monitors[mon_idx]
                                .active_window()
                                .is_some_and(|win| win.id() == window)
                    });

                    let Some(mut removed) = monitors[mon_idx].remove_sticky_tile(window) else {
                        return;
                    };
                    removed.tile.stop_move_animations();
                    removed
                        .tile
                        .window()
                        .output_leave(&monitors[mon_idx].output);
                    removed.tile.window().output_enter(output);
                    removed.tile.window().set_preferred_scale_transform(
                        output.current_scale(),
                        output.current_transform(),
                    );

                    let view_size = output_size(output);
                    let scale = output.current_scale().fractional_scale();
                    let options = Options::clone(&self.options)
                        .with_merged_layout(monitors[new_idx].layout_config())
                        .adjusted_for_scale(scale);
                    removed
                        .tile
                        .update_config(view_size, scale, Rc::new(options));

                    monitors[new_idx].add_sticky_tile(removed.tile, activate);
                    if activate {
                        *active_monitor_idx = new_idx;
                    }
                    self.reconcile_floating_hidden();
                    return;
                }
            }

            let (mon_idx, ws_idx) = if let Some(window) = window {
                monitors
                    .iter()
                    .enumerate()
                    .find_map(|(mon_idx, mon)| {
                        mon.workspaces
                            .iter()
                            .position(|ws| ws.has_window(window))
                            .map(|ws_idx| (mon_idx, ws_idx))
                    })
                    .unwrap()
            } else {
                let mon_idx = *active_monitor_idx;
                let mon = &monitors[mon_idx];
                (mon_idx, mon.active_workspace_idx)
            };

            let workspace_idx = target_ws_idx.unwrap_or(monitors[new_idx].active_workspace_idx);
            if mon_idx == new_idx && ws_idx == workspace_idx {
                return;
            }

            let mon = &monitors[new_idx];
            if mon.workspaces.len() <= workspace_idx {
                return;
            }

            let ws_id = mon.workspaces[workspace_idx].id();

            let mon = &mut monitors[mon_idx];
            let activate = activate.map_smart(|| {
                window.is_none_or(|win| {
                    mon_idx == *active_monitor_idx
                        && mon.active_window().map(|win| win.id()) == Some(win)
                })
            });
            let activate_window = if activate {
                ActivateWindow::Yes
            } else {
                ActivateWindow::No
            };

            let ws = &mut mon.workspaces[ws_idx];
            let Some(window) = window.or_else(|| ws.active_window().map(|win| win.id())) else {
                return;
            };
            let window = window.clone();

            let transaction = Transaction::new();
            let mut removed = ws.remove_tile(&window, transaction);

            removed.tile.stop_move_animations();

            let mon = &mut monitors[new_idx];
            mon.add_tile(
                removed.tile,
                MonitorAddWindowTarget::Workspace {
                    id: ws_id,
                    column_idx: None,
                },
                activate_window,
                true,
                removed.width,
                removed.is_full_width,
                removed.is_floating,
                None,
                // When focus follows the window into a hidden workspace, force-unhide it —
                // activating a workspace inside the hidden block is invalid.
                activate,
            );
            if activate {
                *active_monitor_idx = new_idx;
            }

            let mon = &mut monitors[mon_idx];
            if mon.workspace_switch.is_none() {
                monitors[mon_idx].clean_up_workspaces();
            }
            if activate {
                self.reconcile_floating_hidden();
            }
        }
    }

    pub fn move_column_to_output(
        &mut self,
        output: &Output,
        target_ws_idx: Option<usize>,
        activate: bool,
    ) {
        if let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        {
            let new_idx = monitors
                .iter()
                .position(|mon| &mon.output == output)
                .unwrap();

            let current = &mut monitors[*active_monitor_idx];
            let ws = current.active_workspace();

            if ws.floating_is_active() {
                let activate = if activate {
                    ActivateWindow::Smart
                } else {
                    ActivateWindow::No
                };
                self.move_to_output(None, output, target_ws_idx, activate);
                return;
            }

            let Some(column) = ws.remove_active_column() else {
                return;
            };

            let workspace_idx = target_ws_idx
                .unwrap_or(monitors[new_idx].active_workspace_idx)
                .min(monitors[new_idx].workspaces.len() - 1);
            self.add_column_by_idx(new_idx, workspace_idx, column, activate);
        }
    }

    pub fn move_workspace_to_output(&mut self, output: &Output) -> bool {
        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &self.monitor_set
        else {
            return false;
        };

        let idx = monitors[*active_monitor_idx].active_workspace_idx;
        self.move_workspace_to_output_by_id(idx, None, output)
    }

    // FIXME: accept workspace by id
    pub fn move_workspace_to_output_by_id(
        &mut self,
        old_idx: usize,
        old_output: Option<Output>,
        new_output: &Output,
    ) -> bool {
        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            return false;
        };

        let current_idx = if let Some(old_output) = old_output {
            monitors
                .iter()
                .position(|mon| mon.output == old_output)
                .unwrap()
        } else {
            *active_monitor_idx
        };
        let target_idx = monitors
            .iter()
            .position(|mon| mon.output == *new_output)
            .unwrap();

        let current = &mut monitors[current_idx];

        if current.workspaces.len() <= old_idx {
            return false;
        }

        // Do not do anything if the output is already correct
        if current_idx == target_idx {
            // Just update the original output since this is an explicit movement action.
            current.workspaces[old_idx].original_outputs = vec![OutputId::new(&current.output)];

            return false;
        }

        // Only switch active monitor if the workspace to be moved is the currently focused one on
        // the current monitor.
        let activate =
            current_idx == *active_monitor_idx && old_idx == current.active_workspace_idx;

        let mut ws = current.remove_workspace_by_idx(old_idx);
        ws.original_outputs = vec![OutputId::new(new_output)];

        let target = &mut monitors[target_idx];
        target.insert_workspace(ws, target.active_workspace_idx + 1, activate);

        if activate {
            *active_monitor_idx = target_idx;
        }

        activate
    }

    pub fn set_fullscreen(&mut self, id: &W::Id, is_fullscreen: bool) {
        // Check if this is a request to unset the windowed fullscreen state.
        if !is_fullscreen {
            let mut handled = false;
            self.with_windows_mut(|window, _| {
                if window.id() == id && window.is_pending_windowed_fullscreen() {
                    window.request_windowed_fullscreen(false);
                    handled = true;
                }
            });
            if handled {
                return;
            }
        }

        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == id {
                return;
            }
        }

        let Some(ws) = self.workspaces_mut().find(|ws| ws.has_window(id)) else {
            return;
        };
        ws.set_fullscreen(id, is_fullscreen);
        if !is_fullscreen {
            self.reconcile_floating_hidden();
        }
    }

    pub fn toggle_fullscreen(&mut self, id: &W::Id) {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == id {
                return;
            }
        }

        let Some(ws) = self.workspaces_mut().find(|ws| ws.has_window(id)) else {
            return;
        };
        ws.toggle_fullscreen(id);
        self.reconcile_floating_hidden();
    }

    pub fn set_windowed_fullscreen(&mut self, id: &W::Id, fullscreen: bool) {
        let (_, window) = self.windows().find(|(_, win)| win.id() == id).unwrap();

        if window.is_pending_windowed_fullscreen() == fullscreen {
            return;
        }

        if window.pending_sizing_mode().is_fullscreen() {
            // Remove the real fullscreen.
            for ws in self.workspaces_mut() {
                if ws.has_window(id) {
                    ws.set_fullscreen(id, false);
                    break;
                }
            }
            self.reconcile_floating_hidden();
        }

        // This will switch is_pending_fullscreen() to false right away.
        self.with_windows_mut(|window, _| {
            if window.id() == id {
                window.request_windowed_fullscreen(fullscreen);
            }
        });
    }

    pub fn toggle_windowed_fullscreen(&mut self, id: &W::Id) {
        let (_, window) = self.windows().find(|(_, win)| win.id() == id).unwrap();
        if window.pending_sizing_mode().is_fullscreen() {
            // Remove the real fullscreen.
            for ws in self.workspaces_mut() {
                if ws.has_window(id) {
                    ws.set_fullscreen(id, false);
                    break;
                }
            }
            self.reconcile_floating_hidden();
        }

        // This will switch is_pending_fullscreen() to false right away.
        self.with_windows_mut(|window, _| {
            if window.id() == id {
                window.request_windowed_fullscreen(!window.is_pending_windowed_fullscreen());
            }
        });
    }

    pub fn set_maximized(&mut self, id: &W::Id, maximize: bool) {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == id {
                return;
            }
        }

        let Some(ws) = self.workspaces_mut().find(|ws| ws.has_window(id)) else {
            return;
        };
        ws.set_maximized(id, maximize);
        if !maximize {
            self.reconcile_floating_hidden();
        }
    }

    pub fn toggle_maximized(&mut self, id: &W::Id) {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == id {
                return;
            }
        }

        let Some(ws) = self.workspaces_mut().find(|ws| ws.has_window(id)) else {
            return;
        };
        ws.toggle_maximized(id);
        self.reconcile_floating_hidden();
    }

    pub fn workspace_switch_gesture_begin(&mut self, output: &Output, is_touchpad: bool) {
        if self.overview_open && self.carousel_configured() {
            self.reconcile_workspace_carousels();
            let selected = self.carousel_selected_output();
            for (output, state) in &mut self.workspace_carousels {
                state.gesture = None;
                if Some(output) == selected.as_ref() {
                    let from = state.rotation();
                    state.animation = None;
                    state.gesture = Some((SwipeTracker::new(), from, is_touchpad));
                }
            }
            return;
        }
        let monitors = match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => monitors,
            MonitorSet::NoOutputs { .. } => unreachable!(),
        };

        for monitor in monitors {
            // Cancel the gesture on other outputs.
            if &monitor.output != output {
                monitor.workspace_switch_gesture_end(None);
                continue;
            }

            monitor.workspace_switch_gesture_begin(is_touchpad);
        }
    }

    pub fn workspace_switch_gesture_update(
        &mut self,
        delta_y: f64,
        timestamp: Duration,
        is_touchpad: bool,
    ) -> Option<Option<Output>> {
        for state in self.workspace_carousels.values_mut() {
            if let Some((tracker, start, touchpad)) = &mut state.gesture {
                if *touchpad == is_touchpad {
                    tracker.push(delta_y, timestamp);
                    state.target = (*start + tracker.pos() / OVERVIEW_GESTURE_MOVEMENT).round();
                    return Some(self.active_output().cloned());
                }
            }
        }
        let monitors = match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => monitors,
            MonitorSet::NoOutputs { .. } => return None,
        };

        for monitor in monitors {
            if let Some(refresh) =
                monitor.workspace_switch_gesture_update(delta_y, timestamp, is_touchpad)
            {
                if refresh {
                    return Some(Some(monitor.output.clone()));
                } else {
                    return Some(None);
                }
            }
        }

        None
    }

    pub fn workspace_switch_gesture_end(&mut self, is_touchpad: Option<bool>) -> Option<Output> {
        for state in self.workspace_carousels.values_mut() {
            if state
                .gesture
                .as_ref()
                .is_some_and(|(_, _, touchpad)| is_touchpad.is_none_or(|t| t == *touchpad))
            {
                let from = state.rotation();
                let (mut tracker, start, _) = state.gesture.take().unwrap();
                tracker.push(0., self.clock.now_unadjusted());
                state.target =
                    (start + tracker.projected_end_pos() / OVERVIEW_GESTURE_MOVEMENT).round();
                state.animation = Some(Animation::new(
                    self.clock.clone(),
                    from,
                    state.target,
                    tracker.velocity() / OVERVIEW_GESTURE_MOVEMENT,
                    self.options.animations.overview_open_close.0,
                ));
                return self.active_output().cloned();
            }
        }
        let monitors = match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => monitors,
            MonitorSet::NoOutputs { .. } => return None,
        };

        for monitor in monitors {
            if monitor.workspace_switch_gesture_end(is_touchpad) {
                return Some(monitor.output.clone());
            }
        }

        None
    }

    pub fn view_offset_gesture_begin(
        &mut self,
        output: &Output,
        workspace_idx: Option<usize>,
        is_touchpad: bool,
    ) {
        let selected = if self.overview_open && self.carousel_configured() {
            self.carousel_selected_output().and_then(|output| {
                let workspace = self.carousel_workspace_selected(&output)?;
                let index = self.monitor_for_output(&output)?.idx_of_ws(workspace)?;
                Some((output, index))
            })
        } else {
            None
        };
        let (output, workspace_idx) = selected
            .as_ref()
            .map_or((output, workspace_idx), |(output, index)| {
                (output, Some(*index))
            });
        let monitors = match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => monitors,
            MonitorSet::NoOutputs { .. } => unreachable!(),
        };

        for monitor in monitors {
            for (idx, ws) in monitor.workspaces.iter_mut().enumerate() {
                // Cancel the gesture on other workspaces.
                if &monitor.output != output
                    || idx != workspace_idx.unwrap_or(monitor.active_workspace_idx)
                {
                    ws.view_offset_gesture_end(None);
                    continue;
                }

                ws.view_offset_gesture_begin(is_touchpad);
            }
        }
    }

    pub fn view_offset_gesture_update(
        &mut self,
        delta_x: f64,
        timestamp: Duration,
        is_touchpad: bool,
    ) -> Option<Option<Output>> {
        let zoom = self.overview_zoom();
        let delta_x = delta_x / zoom;

        let monitors = match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => monitors,
            MonitorSet::NoOutputs { .. } => return None,
        };

        for monitor in monitors {
            for ws in &mut monitor.workspaces {
                if let Some(refresh) =
                    ws.view_offset_gesture_update(delta_x, timestamp, is_touchpad)
                {
                    if refresh {
                        return Some(Some(monitor.output.clone()));
                    } else {
                        return Some(None);
                    }
                }
            }
        }

        None
    }

    pub fn view_offset_gesture_end(&mut self, is_touchpad: Option<bool>) -> Option<Output> {
        let monitors = match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => monitors,
            MonitorSet::NoOutputs { .. } => return None,
        };

        for monitor in monitors {
            for ws in &mut monitor.workspaces {
                if ws.view_offset_gesture_end(is_touchpad) {
                    return Some(monitor.output.clone());
                }
            }
        }

        None
    }

    pub fn overview_gesture_begin(&mut self) {
        if !self.overview_open {
            self.carousel_camera_elevation = None;
        }
        self.overview_open = true;

        let value = self.overview_progress.take().map_or(0., |p| p.value());
        let gesture = OverviewGesture {
            tracker: SwipeTracker::new(),
            start: value,
            value,
        };
        self.overview_progress = Some(OverviewProgress::Gesture(gesture));

        self.set_monitors_overview_state();
    }

    pub fn overview_gesture_update(&mut self, delta_y: f64, timestamp: Duration) -> Option<bool> {
        let Some(OverviewProgress::Gesture(gesture)) = &mut self.overview_progress else {
            return None;
        };

        gesture.tracker.push(delta_y, timestamp);

        let total_height = OVERVIEW_GESTURE_MOVEMENT;
        let pos = gesture.tracker.pos() / total_height;
        let new_value = gesture.start + pos;
        let new_value = OVERVIEW_GESTURE_RUBBER_BAND.clamp(0., 1., new_value);

        if gesture.value == new_value {
            return Some(false);
        }

        gesture.value = new_value;
        self.set_monitors_overview_state();

        Some(true)
    }

    pub fn overview_gesture_end(&mut self) -> bool {
        let Some(OverviewProgress::Gesture(gesture)) = &mut self.overview_progress else {
            return false;
        };

        // Take into account any idle time between the last event and now.
        let now = self.clock.now_unadjusted();
        gesture.tracker.push(0., now);

        let total_height = OVERVIEW_GESTURE_MOVEMENT;

        let mut velocity = gesture.tracker.velocity() / total_height;
        let current_pos = gesture.tracker.pos() / total_height;
        let pos = gesture.tracker.projected_end_pos() / total_height;

        let new_value = gesture.start + pos;
        let new_value = new_value.clamp(0., 1.).round();

        velocity *=
            OVERVIEW_GESTURE_RUBBER_BAND.clamp_derivative(0., 1., gesture.start + current_pos);
        let from = gesture.value;

        if new_value == 0. {
            self.capture_carousel_close();
            self.carousel_rotation = 0.;
            self.carousel_sources.clear();
            self.carousel_rotation_anim = None;
            self.carousel_pullback = None;
            for monitor in self.monitors_mut() {
                monitor.reset_overview_zoom();
            }
        }

        self.overview_open = new_value == 1.;
        self.overview_progress = Some(OverviewProgress::Animation(Animation::new(
            self.clock.clone(),
            from,
            new_value,
            velocity,
            self.options.animations.overview_open_close.0,
        )));

        self.set_monitors_overview_state();

        true
    }

    pub fn interactive_move_begin(
        &mut self,
        window_id: W::Id,
        output: &Output,
        start_pos_within_output: Point<f64, Logical>,
    ) -> bool {
        if self.interactive_move.is_some() {
            return false;
        }

        let mut is_sticky = false;
        let (_mon, ws_geo, tile_offset, window_offset, zoom, is_floating) =
            if let Some((mon, ws_geo, tile_offset, window_offset, zoom)) =
                self.monitors().find_map(|mon| {
                    if !mon.sticky_has_window(&window_id) {
                        return None;
                    }
                    if mon.output() != output {
                        return None;
                    }

                    let zoom = mon.overview_zoom();
                    let ws_geo = mon
                        .workspace_under(start_pos_within_output)
                        .map(|(_, geo)| geo)
                        .unwrap_or_else(|| Rectangle::from_size(mon.view_size()));
                    let (tile, tile_offset) = mon
                        .sticky
                        .tiles_with_render_positions()
                        .find(|(tile, _)| tile.window().id() == &window_id)?;
                    let window_offset = tile.window_loc();

                    Some((mon, ws_geo, tile_offset, window_offset, zoom))
                })
            {
                is_sticky = true;
                (mon, ws_geo, tile_offset, window_offset, zoom, true)
            } else {
                let Some((mon, (ws, ws_geo))) = self.monitors().find_map(|mon| {
                    mon.workspaces_with_render_geo()
                        .find(|(ws, _)| ws.has_window(&window_id))
                        .map(|rv| (mon, rv))
                }) else {
                    return false;
                };

                if mon.output() != output {
                    return false;
                }

                let zoom = mon.overview_zoom();
                let is_floating = ws.is_floating(&window_id);
                let (tile, tile_offset, _visible) = ws
                    .tiles_with_render_positions()
                    .find(|(tile, _, _)| tile.window().id() == &window_id)
                    .unwrap();
                let window_offset = tile.window_loc();

                (mon, ws_geo, tile_offset, window_offset, zoom, is_floating)
            };

        let tile_pos = ws_geo.loc + tile_offset.upscale(zoom);

        let pointer_offset_within_window =
            start_pos_within_output - tile_pos - window_offset.upscale(zoom);
        let window_size = if is_sticky {
            self.monitor_for_output(output)
                .and_then(|mon| {
                    mon.sticky
                        .tiles()
                        .find(|tile| tile.window().id() == &window_id)
                        .map(|tile| tile.window_size())
                })
                .unwrap()
                .upscale(zoom)
        } else {
            self.monitors()
                .find_map(|mon| {
                    mon.workspaces_with_render_geo()
                        .find(|(ws, _)| ws.has_window(&window_id))
                        .and_then(|(ws, _)| {
                            ws.tiles()
                                .find(|tile| tile.window().id() == &window_id)
                                .map(|tile| tile.window_size())
                        })
                })
                .unwrap()
                .upscale(zoom)
        };
        let pointer_ratio_within_window = (
            f64::clamp(pointer_offset_within_window.x / window_size.w, 0., 1.),
            f64::clamp(pointer_offset_within_window.y / window_size.h, 0., 1.),
        );

        self.interactive_move = Some(InteractiveMoveState::Starting {
            window_id,
            pointer_delta: Point::from((0., 0.)),
            pointer_ratio_within_window,
        });

        for mon in self.monitors_mut() {
            mon.dnd_scroll_gesture_begin();
        }

        // Lock the view for scrolling interactive move.
        if !is_floating {
            for ws in self.workspaces_mut() {
                ws.dnd_scroll_gesture_begin();
            }
        }

        true
    }

    pub fn interactive_move_update(
        &mut self,
        window: &W::Id,
        delta: Point<f64, Logical>,
        output: Output,
        pointer_pos_within_output: Point<f64, Logical>,
    ) -> bool {
        let Some(state) = self.interactive_move.take() else {
            return false;
        };

        match state {
            InteractiveMoveState::Starting {
                window_id,
                mut pointer_delta,
                pointer_ratio_within_window,
            } => {
                if window_id != *window {
                    self.interactive_move = Some(InteractiveMoveState::Starting {
                        window_id,
                        pointer_delta,
                        pointer_ratio_within_window,
                    });
                    return false;
                }

                let zoom = self.overview_zoom();
                let delta = delta.downscale(zoom);

                pointer_delta += delta;

                let (cx, cy) = (pointer_delta.x, pointer_delta.y);
                let sq_dist = cx * cx + cy * cy;

                let factor = RubberBand {
                    stiffness: 1.0,
                    limit: 0.5,
                }
                .band(sq_dist / INTERACTIVE_MOVE_START_THRESHOLD);

                let mut is_sticky = false;
                let sticky_mon_idx = self
                    .monitors()
                    .position(|mon| mon.sticky_has_window(&window_id));
                let (is_floating, axis, tile, workspace_config) =
                    if let Some(mon_idx) = sticky_mon_idx {
                        is_sticky = true;
                        let mon = self.monitors_mut().nth(mon_idx).unwrap();
                        let tile = mon
                            .sticky
                            .tiles_mut()
                            .find(|tile| *tile.window().id() == window_id)
                            .unwrap();
                        (true, axis::AxisMap::default(), tile, None)
                    } else {
                        self.workspaces_mut()
                            .find(|ws| ws.has_window(&window_id))
                            .map(|ws| {
                                let workspace_config =
                                    ws.layout_config().cloned().map(|c| (ws.id(), c));
                                (
                                    ws.is_floating(&window_id),
                                    ws.axis(),
                                    ws.tiles_mut()
                                        .find(|tile| *tile.window().id() == window_id)
                                        .unwrap(),
                                    workspace_config,
                                )
                            })
                            .unwrap()
                    };
                tile.interactive_move_offset = if is_floating {
                    pointer_delta.upscale(factor)
                } else {
                    axis.point_in(pointer_delta.upscale(factor))
                };

                // Put it back to be able to easily return.
                self.interactive_move = Some(InteractiveMoveState::Starting {
                    window_id: window_id.clone(),
                    pointer_delta,
                    pointer_ratio_within_window,
                });

                if !is_floating && sq_dist < INTERACTIVE_MOVE_START_THRESHOLD {
                    return true;
                }

                let output_config = self
                    .monitors()
                    .find(|mon| mon.output() == &output)
                    .and_then(|mon| mon.layout_config().cloned());

                // If the pointer is currently on the window's own output, then we can animate the
                // window movement from its current (rubberbanded and possibly moved away) position
                // to the pointer. Otherwise, we just teleport it as the layout code is not aware
                // of monitor positions.
                //
                // FIXME: when and if the layout code knows about monitor positions, this will be
                // potentially animatable.
                let mut tile_pos = None;
                if let Some(mon) = self.monitor_for_output(&output) {
                    if is_sticky {
                        let zoom = mon.overview_zoom();
                        if let Some((_, tile_offset)) = mon
                            .sticky
                            .tiles_with_render_positions()
                            .find(|(tile, _)| tile.window().id() == window)
                        {
                            let ws_geo = mon
                                .workspace_under(pointer_pos_within_output)
                                .map(|(_, geo)| geo)
                                .unwrap_or_else(|| Rectangle::from_size(mon.view_size()));
                            tile_pos = Some((ws_geo.loc + tile_offset.upscale(zoom), zoom));
                        }
                    } else if let Some((ws, ws_geo)) = mon
                        .workspaces_with_render_geo()
                        .find(|(ws, _)| ws.has_window(window))
                    {
                        let (_, tile_offset, _) = ws
                            .tiles_with_render_positions()
                            .find(|(tile, _, _)| tile.window().id() == window)
                            .unwrap();

                        let zoom = mon.overview_zoom();
                        tile_pos = Some((ws_geo.loc + tile_offset.upscale(zoom), zoom));
                    }
                }

                // Clear it before calling remove_window() to avoid running interactive_move_end()
                // in the middle of interactive_move_update() and the confusion that causes.
                self.interactive_move = None;

                // Unset fullscreen before removing the tile. This will restore its size properly,
                // and move it to floating if needed, so we don't have to deal with that here.
                if !is_sticky {
                    if let Some(ws) = self.workspace_for_window_mut(&window_id) {
                        ws.set_fullscreen(window, false);
                        ws.set_maximized(window, false);
                    }
                    self.reconcile_floating_hidden();
                }

                let RemovedTile {
                    mut tile,
                    width,
                    is_full_width,
                    is_floating,
                    is_sticky,
                } = self.take_window(window, Transaction::new()).unwrap();

                tile.stop_move_animations();
                tile.interactive_move_offset = Point::from((0., 0.));
                tile.window().output_enter(&output);
                tile.window().set_preferred_scale_transform(
                    output.current_scale(),
                    output.current_transform(),
                );

                let view_size = output_size(&output);
                let scale = output.current_scale().fractional_scale();
                let options = Options::clone(&self.options)
                    .with_merged_layout(output_config.as_ref())
                    .with_merged_layout(workspace_config.as_ref().map(|(_, c)| c))
                    .adjusted_for_scale(scale);
                tile.update_config(view_size, scale, Rc::new(options));

                if is_floating {
                    // Unlock the view in case we locked it moving a fullscreen window that is
                    // going to unfullscreen to floating.
                    for ws in self.workspaces_mut() {
                        ws.dnd_scroll_gesture_end();
                    }
                } else {
                    // Animate to semitransparent.
                    tile.animate_alpha(
                        1.,
                        INTERACTIVE_MOVE_ALPHA,
                        self.options.animations.window_movement.anim,
                    );
                    tile.hold_alpha_animation_after_done();
                }

                tile.begin_drag_physics(pointer_ratio_within_window.into());
                tile.move_drag_physics(delta);
                let mut data = InteractiveMoveData {
                    tile,
                    output,
                    pointer_pos_within_output,
                    width,
                    is_full_width,
                    is_floating,
                    is_sticky,
                    pointer_ratio_within_window,
                    output_config,
                    workspace_config,
                };

                if let Some((tile_pos, zoom)) = tile_pos {
                    let new_tile_pos = data.tile_render_location(zoom);
                    data.tile
                        .animate_move_from((tile_pos - new_tile_pos).downscale(zoom));
                }

                self.interactive_move = Some(InteractiveMoveState::Moving(data));
            }
            InteractiveMoveState::Moving(mut move_) => {
                if window != move_.tile.window().id() {
                    self.interactive_move = Some(InteractiveMoveState::Moving(move_));
                    return false;
                }

                let mut update_config = false;
                if !move_.is_sticky {
                    let mut ws_id = None;
                    if let Some(mon) = self.monitor_for_output(&output) {
                        let (insert_ws, _) = mon.insert_position(move_.pointer_pos_within_output);
                        if let InsertWorkspace::Existing(id) = insert_ws {
                            ws_id = Some(id);
                        }
                    }

                    // If moved over a different workspace, reset the config override.
                    if let Some((id, _)) = &move_.workspace_config {
                        if Some(*id) != ws_id {
                            move_.workspace_config = None;
                            update_config = true;
                        }
                    }
                }

                if output != move_.output {
                    move_.tile.window().output_leave(&move_.output);
                    move_.tile.window().output_enter(&output);
                    move_.tile.window().set_preferred_scale_transform(
                        output.current_scale(),
                        output.current_transform(),
                    );
                    move_.output = output.clone();
                    self.focus_output(&output);

                    move_.output_config = self
                        .monitor_for_output(&output)
                        .and_then(|mon| mon.layout_config().cloned());

                    update_config = true;
                }

                if update_config {
                    let view_size = output_size(&output);
                    let scale = output.current_scale().fractional_scale();
                    let options = Options::clone(&self.options)
                        .with_merged_layout(move_.output_config.as_ref())
                        .with_merged_layout(move_.workspace_config.as_ref().map(|(_, c)| c))
                        .adjusted_for_scale(scale);
                    move_.tile.update_config(view_size, scale, Rc::new(options));
                }

                move_
                    .tile
                    .move_drag_physics(delta.downscale(self.overview_zoom()));
                move_.pointer_pos_within_output = pointer_pos_within_output;

                self.interactive_move = Some(InteractiveMoveState::Moving(move_));
            }
        }

        true
    }

    pub fn interactive_move_end(&mut self, window: &W::Id) {
        let Some(move_) = &self.interactive_move else {
            return;
        };

        let move_ = match move_ {
            InteractiveMoveState::Starting { window_id, .. } => {
                if window_id != window {
                    return;
                }

                let Some(InteractiveMoveState::Starting { window_id, .. }) =
                    self.interactive_move.take()
                else {
                    unreachable!()
                };

                for mon in self.monitors_mut() {
                    mon.dnd_scroll_gesture_end();
                }

                for ws in self.workspaces_mut() {
                    if let Some(tile) = ws.tiles_mut().find(|tile| *tile.window().id() == window_id)
                    {
                        let offset = tile.interactive_move_offset;
                        tile.interactive_move_offset = Point::from((0., 0.));
                        tile.animate_move_from(offset);
                    }

                    // Unlock the view on the workspaces, but if the moved window was active,
                    // preserve that.
                    let moved_tile_was_active =
                        ws.active_window().is_some_and(|win| *win.id() == window_id);

                    ws.dnd_scroll_gesture_end();

                    if moved_tile_was_active {
                        ws.activate_window(&window_id);
                    }
                }

                for mon in self.monitors_mut() {
                    let moved_tile_was_active = mon
                        .sticky
                        .active_window()
                        .is_some_and(|win| *win.id() == window_id);
                    if let Some(tile) = mon
                        .sticky
                        .tiles_mut()
                        .find(|tile| *tile.window().id() == window_id)
                    {
                        let offset = tile.interactive_move_offset;
                        tile.interactive_move_offset = Point::from((0., 0.));
                        tile.animate_move_from(offset);
                    }

                    if moved_tile_was_active {
                        mon.activate_sticky_window(&window_id);
                    }
                }

                return;
            }
            InteractiveMoveState::Moving(move_) => move_,
        };

        if window != move_.tile.window().id() {
            return;
        }

        let Some(InteractiveMoveState::Moving(mut move_)) = self.interactive_move.take() else {
            unreachable!()
        };

        for mon in self.monitors_mut() {
            mon.dnd_scroll_gesture_end();
        }

        if let Some(physics) = &mut move_.tile.drag_physics {
            physics.grabbed = false;
        }

        // Unlock the view on the workspaces.
        if !move_.is_floating {
            for ws in self.workspaces_mut() {
                ws.dnd_scroll_gesture_end();
            }

            // Also animate the tile back to opaque.
            move_.tile.animate_alpha(
                INTERACTIVE_MOVE_ALPHA,
                1.,
                self.options.animations.window_movement.anim,
            );
        }

        // Dragging in the overview shouldn't switch the workspace and so on.
        let allow_to_activate_workspace = !self.overview_open;

        match &mut self.monitor_set {
            MonitorSet::Normal {
                monitors,
                active_monitor_idx,
                ..
            } => {
                if move_.is_sticky {
                    let (mon, zoom) = if let Some(mon) =
                        monitors.iter_mut().find(|mon| mon.output == move_.output)
                    {
                        let zoom = mon.overview_zoom();
                        (mon, zoom)
                    } else {
                        let mon = &mut monitors[*active_monitor_idx];
                        let zoom = mon.overview_zoom();
                        (mon, zoom)
                    };

                    let ws_geo = mon
                        .workspace_under(move_.pointer_pos_within_output)
                        .map(|(_, geo)| geo)
                        .unwrap_or_else(|| Rectangle::from_size(mon.view_size()));

                    let tile_render_loc = move_.tile_render_location(zoom);
                    let mut tile = move_.tile;

                    let pos = (tile_render_loc - ws_geo.loc).downscale(zoom);
                    tile.floating_pos = Some(mon.sticky.logical_to_size_frac(pos));

                    if let Some(size) = tile.window().expected_size() {
                        tile.floating_window_size = Some(size);
                    }

                    let win_id = tile.window().id().clone();
                    mon.add_sticky_tile(tile, true);

                    if let Some((tile, tile_offset)) = mon
                        .sticky
                        .tiles_with_render_positions_mut(false)
                        .find(|(tile, _)| tile.window().id() == &win_id)
                    {
                        let new_tile_render_loc = ws_geo.loc + tile_offset.upscale(zoom);
                        tile.animate_move_from(
                            (tile_render_loc - new_tile_render_loc).downscale(zoom),
                        );
                    }

                    self.reconcile_floating_hidden();
                    return;
                }

                let (mon, insert_ws, position, offset, zoom) =
                    if let Some(mon) = monitors.iter_mut().find(|mon| mon.output == move_.output) {
                        let zoom = mon.overview_zoom();

                        let (insert_ws, geo) = mon.insert_position(move_.pointer_pos_within_output);
                        let (position, offset) = match insert_ws {
                            InsertWorkspace::Existing(ws_id) => {
                                let ws_idx = mon.idx_of_ws(ws_id).unwrap();

                                let position = if move_.is_floating {
                                    InsertPosition::Floating
                                } else {
                                    let pos_within_workspace =
                                        (move_.pointer_pos_within_output - geo.loc).downscale(zoom);
                                    let ws = &mut mon.workspaces[ws_idx];
                                    ws.scrolling_insert_position(pos_within_workspace)
                                };

                                (position, Some(geo.loc))
                            }
                            InsertWorkspace::NewAt(_) => {
                                let position = if move_.is_floating {
                                    InsertPosition::Floating
                                } else {
                                    InsertPosition::NewColumn(0)
                                };

                                (position, None)
                            }
                        };

                        (mon, insert_ws, position, offset, zoom)
                    } else {
                        let mon = &mut monitors[*active_monitor_idx];
                        let zoom = mon.overview_zoom();
                        // No point in trying to use the pointer position on the wrong output.
                        let ws = &mon.workspaces[0];
                        let ws_geo = mon.workspaces_render_geo().next().unwrap();

                        let position = if move_.is_floating {
                            InsertPosition::Floating
                        } else {
                            ws.scrolling_insert_position(Point::from((0., 0.)))
                        };

                        let insert_ws = InsertWorkspace::Existing(ws.id());
                        (mon, insert_ws, position, Some(ws_geo.loc), zoom)
                    };

                let win_id = move_.tile.window().id().clone();
                let tile_render_loc = move_.tile_render_location(zoom);

                let ws_idx = match insert_ws {
                    InsertWorkspace::Existing(ws_id) => mon.idx_of_ws(ws_id).unwrap(),
                    InsertWorkspace::NewAt(ws_idx) => mon.add_or_reuse_empty_workspace_at(ws_idx),
                };

                match position {
                    InsertPosition::NewColumn(column_idx) => {
                        let ws_id = mon.workspaces[ws_idx].id();
                        mon.add_tile(
                            move_.tile,
                            MonitorAddWindowTarget::Workspace {
                                id: ws_id,
                                column_idx: Some(column_idx),
                            },
                            ActivateWindow::Yes,
                            allow_to_activate_workspace,
                            move_.width,
                            move_.is_full_width,
                            false,
                            None,
                            false,
                        );
                    }
                    InsertPosition::InColumn(column_idx, tile_idx) => {
                        mon.add_tile_to_column(
                            ws_idx,
                            column_idx,
                            Some(tile_idx),
                            move_.tile,
                            true,
                            allow_to_activate_workspace,
                        );
                    }
                    InsertPosition::Floating => {
                        let mut tile = move_.tile;
                        tile.floating_pos = None;

                        match insert_ws {
                            InsertWorkspace::Existing(_) => {
                                if let Some(offset) = offset {
                                    let pos = (tile_render_loc - offset).downscale(zoom);
                                    let pos =
                                        mon.workspaces[ws_idx].floating_logical_to_size_frac(pos);
                                    tile.floating_pos = Some(pos);
                                } else {
                                    error!(
                                        "offset unset for inserting a floating tile \
                                         to existing workspace"
                                    );
                                }
                            }
                            InsertWorkspace::NewAt(_) => {
                                // When putting a floating tile on a new workspace, we don't really
                                // have a good pre-existing position.
                            }
                        }

                        // Set the floating size so it takes into account any window resizing that
                        // took place during the move.
                        if let Some(size) = tile.window().expected_size() {
                            tile.floating_window_size = Some(size);
                        }

                        let ws_id = mon.workspaces[ws_idx].id();
                        mon.add_tile(
                            tile,
                            MonitorAddWindowTarget::Workspace {
                                id: ws_id,
                                column_idx: None,
                            },
                            ActivateWindow::Yes,
                            allow_to_activate_workspace,
                            move_.width,
                            move_.is_full_width,
                            true,
                            None,
                            false,
                        );
                    }
                }

                // needed because empty_workspace_above_first could have modified the idx
                let (tile, tile_offset, ws_geo, axis) = mon
                    .workspaces_with_render_geo_mut(false)
                    .find_map(|(ws, geo)| {
                        let axis = if ws.is_floating(&win_id) {
                            axis::AxisMap::default()
                        } else {
                            ws.axis()
                        };
                        ws.tiles_with_render_positions_mut(false)
                            .find(|(tile, _)| tile.window().id() == &win_id)
                            .map(|(tile, tile_offset)| (tile, tile_offset, geo, axis))
                    })
                    .unwrap();
                let new_tile_render_loc = ws_geo.loc + tile_offset.upscale(zoom);

                tile.animate_move_from(
                    axis.point_in((tile_render_loc - new_tile_render_loc).downscale(zoom)),
                );

                // Interactive move into floating barely animates (it doesn't really move after
                // being dropped), so setting it as moving between workspaces would just cause it to
                // awkwardly sit unclipped for a moment before the animation runs out.
                if !matches!(position, InsertPosition::Floating) {
                    tile.set_anim_y_between_workspaces();
                }
                if position == InsertPosition::Floating {
                    self.reconcile_floating_hidden();
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                if workspaces.is_empty() {
                    workspaces.push(Workspace::new_no_outputs(
                        self.clock.clone(),
                        self.options.clone(),
                        self.floating_hidden,
                    ));
                }
                let ws = &mut workspaces[0];

                // No point in trying to use the pointer position without outputs.
                ws.add_tile(
                    move_.tile,
                    WorkspaceAddWindowTarget::Auto,
                    ActivateWindow::Yes,
                    move_.width,
                    move_.is_full_width,
                    move_.is_floating,
                    None,
                );
                if move_.is_floating {
                    self.reconcile_floating_hidden();
                }
            }
        }
    }

    pub fn interactive_move_is_moving_above_output(&self, output: &Output) -> bool {
        let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move else {
            return false;
        };

        move_.output == *output
    }

    pub fn interactive_move_is_moving(&self) -> bool {
        matches!(
            &self.interactive_move,
            Some(InteractiveMoveState::Moving(_))
        )
    }

    pub fn dnd_update(&mut self, output: Output, pointer_pos_within_output: Point<f64, Logical>) {
        let begin_gesture = self.dnd.is_none();

        self.dnd = Some(DndData {
            output,
            pointer_pos_within_output,
            hold: None,
        });

        if begin_gesture {
            for mon in self.monitors_mut() {
                mon.dnd_scroll_gesture_begin();
            }

            for ws in self.workspaces_mut() {
                ws.dnd_scroll_gesture_begin();
            }
        }
    }

    pub fn dnd_end(&mut self) {
        if self.dnd.is_none() {
            return;
        }

        self.dnd = None;

        for mon in self.monitors_mut() {
            mon.dnd_scroll_gesture_end();
        }

        for ws in self.workspaces_mut() {
            ws.dnd_scroll_gesture_end();
        }
    }

    pub fn interactive_resize_begin(&mut self, window: W::Id, edges: ResizeEdge) -> bool {
        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if mon.sticky.has_window(&window) {
                        return mon.sticky.interactive_resize_begin(window.clone(), edges);
                    }

                    for ws in &mut mon.workspaces {
                        if ws.has_window(&window) {
                            return ws.interactive_resize_begin(window, edges);
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for ws in workspaces {
                    if ws.has_window(&window) {
                        return ws.interactive_resize_begin(window, edges);
                    }
                }
            }
        }

        false
    }

    pub fn interactive_resize_update(
        &mut self,
        window: &W::Id,
        delta: Point<f64, Logical>,
    ) -> bool {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == window {
                return false;
            }
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if mon.sticky.has_window(window) {
                        return mon.sticky.interactive_resize_update(window, delta);
                    }

                    for ws in &mut mon.workspaces {
                        if ws.has_window(window) {
                            return ws.interactive_resize_update(window, delta);
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for ws in workspaces {
                    if ws.has_window(window) {
                        return ws.interactive_resize_update(window, delta);
                    }
                }
            }
        }

        false
    }

    pub fn interactive_resize_end(&mut self, window: &W::Id) {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == window {
                return;
            }
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if mon.sticky.has_window(window) {
                        mon.sticky.interactive_resize_end(Some(window));
                        return;
                    }

                    for ws in &mut mon.workspaces {
                        if ws.has_window(window) {
                            ws.interactive_resize_end(Some(window));
                            return;
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for ws in workspaces {
                    if ws.has_window(window) {
                        ws.interactive_resize_end(Some(window));
                        return;
                    }
                }
            }
        }
    }

    pub fn move_workspace_down(&mut self) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.move_workspace_down();
    }

    pub fn move_workspace_up(&mut self) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.move_workspace_up();
    }

    pub fn move_workspace_to_idx(
        &mut self,
        reference: Option<(Option<Output>, usize)>,
        new_idx: usize,
    ) {
        let (monitor, old_idx) = if let Some((output, old_idx)) = reference {
            let monitor = if let Some(output) = output {
                let Some(monitor) = self.monitor_for_output_mut(&output) else {
                    return;
                };
                monitor
            } else {
                // In case a numbered workspace reference is used, assume the active monitor
                let Some(monitor) = self.active_monitor() else {
                    return;
                };
                monitor
            };

            (monitor, old_idx)
        } else {
            let Some(monitor) = self.active_monitor() else {
                return;
            };
            let index = monitor.active_workspace_idx;
            (monitor, index)
        };

        monitor.move_workspace_to_idx(old_idx, new_idx);
    }

    pub fn set_workspace_name(&mut self, name: String, reference: Option<WorkspaceReference>) {
        // ignore the request if the name is already used by another workspace
        if self.find_workspace_by_name(&name).is_some() {
            return;
        }

        let ws = if let Some(reference) = reference {
            self.find_workspace_by_ref(reference)
        } else {
            self.active_workspace_mut()
        };
        let Some(ws) = ws else {
            return;
        };

        ws.name.replace(name);

        let wsid = ws.id();

        // if `empty_workspace_above_first` is set and `ws` is the first
        // workspace on a monitor, another empty workspace needs to
        // be added before.
        // Conversely, if `ws` was the last workspace on a monitor, an
        // empty workspace needs to be added after.

        if let MonitorSet::Normal { monitors, .. } = &mut self.monitor_set {
            // Apply the compensation on the monitor that actually owns the
            // workspace — it is not necessarily the active one.
            let Some(monitor) = monitors
                .iter_mut()
                .find(|mon| mon.workspaces.iter().any(|ws| ws.id() == wsid))
            else {
                return;
            };
            if monitor.options.layout.empty_workspace_above_first
                && monitor
                    .workspaces
                    .first()
                    .is_some_and(|first| first.id() == wsid)
            {
                monitor.add_workspace_top();
            }
            // The named workspace may have been the last visible one (the trailing
            // empty, doubling as the hidden-block guard) — restore an empty one
            // after it.
            let visible_end = monitor
                .workspaces
                .iter()
                .position(|ws| ws.hidden)
                .unwrap_or(monitor.workspaces.len());
            if visible_end > 0 && monitor.workspaces[visible_end - 1].id() == wsid {
                monitor.add_workspace_bottom();
            }
        }
    }

    pub fn unset_workspace_name(&mut self, reference: Option<WorkspaceReference>) {
        let ws = if let Some(reference) = reference {
            self.find_workspace_by_ref(reference)
        } else {
            self.active_workspace_mut()
        };
        let Some(ws) = ws else {
            return;
        };
        let id = ws.id();

        self.unname_workspace_by_id(id);
    }

    pub fn set_monitors_overview_state(&mut self) {
        let consolidated = self.options.overview.consolidated_carousel.is_some();
        let overview_open = self.overview_open;

        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            return;
        };
        let active_idx = *active_monitor_idx;

        for (idx, mon) in monitors.iter_mut().enumerate() {
            // Isolated outputs never enter the overview. In consolidated-carousel
            // mode the overview is a lens on the focused output only, so every
            // other physical output stays live.
            mon.overview_open =
                overview_open && !mon.isolated && (!consolidated || idx == active_idx);
            // The visual zoom is driven by `overview_progress`, not `overview_open`
            // (see `Monitor::set_overview_progress`), so in consolidated mode the
            // progress must also be withheld from non-active monitors — otherwise
            // sibling outputs still zoom into the overview visually.
            let progress = if consolidated && idx != active_idx {
                None
            } else {
                self.overview_progress.as_ref()
            };
            mon.set_overview_progress(progress);
        }
    }

    pub fn toggle_overview(&mut self) {
        self.capture_carousel_close();
        self.overview_open = !self.overview_open;

        if self.overview_open {
            self.carousel_camera_elevation = None;
            // Instant snap to host (ring position 0.0), not `reset_carousel_center()`:
            // the overview-open animation handles the visual transition, so no
            // rotation animation should run alongside it.
            self.carousel_rotation = 0.;
            self.carousel_sources.clear();
            self.carousel_closing = None;
            self.workspace_carousels.clear();
            self.carousel_rotation_anim = None;
            self.carousel_pullback = None;
        }

        // Reset preset cycling when closing overview; the zoom target is
        // kept so the close animates from the parked zoom and the next open
        // resumes there (see `Monitor::reset_overview_zoom`).
        if !self.overview_open {
            for monitor in self.monitors_mut() {
                monitor.reset_overview_zoom();
            }

            // Reset logical selection immediately. The captured presented pose
            // returns home using the existing overview close animation.
            self.carousel_rotation = 0.;
            self.carousel_sources.clear();
            self.carousel_rotation_anim = None;

            // Cancel any in-flight pull-back choreography outright; there's
            // nothing left for it to drive toward.
            self.carousel_pullback = None;
        }

        let from = self.overview_progress.take().map_or(0., |p| p.value());
        let to = if self.overview_open { 1. } else { 0. };

        self.overview_progress = Some(OverviewProgress::Animation(Animation::new(
            self.clock.clone(),
            from,
            to,
            0.,
            self.options.animations.overview_open_close.0,
        )));

        self.set_monitors_overview_state();
    }

    pub fn open_overview(&mut self) -> bool {
        if self.overview_open {
            return false;
        }

        self.toggle_overview();
        true
    }

    pub fn close_overview(&mut self) -> bool {
        if !self.overview_open {
            return false;
        }

        self.toggle_overview();
        true
    }

    /// Close the overview without resetting zoom level.
    ///
    /// Used when auto-closing from zoom-in so the close animation smoothly
    /// transitions from the current zoom level instead of snapping to the
    /// config default first.
    pub fn close_overview_preserving_zoom(&mut self) -> bool {
        if !self.overview_open {
            return false;
        }

        self.capture_carousel_close();
        self.overview_open = false;

        // Reset only the preset index so the next open starts fresh,
        // but keep the current zoom target/animation so the close
        // animation doesn't snap.
        for monitor in self.monitors_mut() {
            monitor.reset_overview_zoom_preset_idx();
        }

        // Reset logical selection; keep the presented pose until close finishes.
        self.carousel_rotation = 0.;
        self.carousel_sources.clear();
        self.carousel_rotation_anim = None;

        // Cancel any in-flight pull-back choreography outright; there's
        // nothing left for it to drive toward.
        self.carousel_pullback = None;

        let from = self.overview_progress.take().map_or(0., |p| p.value());
        self.overview_progress = Some(OverviewProgress::Animation(Animation::new(
            self.clock.clone(),
            from,
            0.,
            0.,
            self.options.animations.overview_open_close.0,
        )));

        self.set_monitors_overview_state();
        true
    }

    pub fn toggle_overview_to_workspace(&mut self, ws_idx: usize) {
        let config = self.options.animations.overview_open_close.0;
        if let Some(mon) = self.active_monitor() {
            mon.activate_workspace_with_anim_config(ws_idx, Some(config));
        }
        self.toggle_overview();
    }

    pub fn start_open_animation_for_window(&mut self, window: &W::Id) {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == window {
                return;
            }
        }

        if let MonitorSet::Normal { monitors, .. } = &mut self.monitor_set {
            for mon in monitors {
                if mon.sticky.start_open_animation(window) {
                    return;
                }
            }
        }

        for ws in self.workspaces_mut() {
            if ws.start_open_animation(window) {
                return;
            }
        }
    }

    pub fn store_unmap_snapshot(
        &mut self,
        renderer: &mut GlesRenderer,
        xray: Option<&mut Xray>,
        xray_has_blocked_out_layers: bool,
        window: &W::Id,
    ) {
        let _span = tracy_client::span!("Layout::store_unmap_snapshot");

        let zoom = self.overview_zoom();

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if move_.tile.window().id() == window {
                let pos_within_output = move_.tile_render_location(zoom);

                // Computation matches update_render_elements().
                let view_rect =
                    Rectangle::new(pos_within_output.upscale(-1.), output_size(&move_.output))
                        .downscale(zoom);
                move_.tile.update_render_elements(false, view_rect);

                move_.tile.store_unmap_snapshot_if_empty(
                    renderer,
                    xray,
                    xray_has_blocked_out_layers,
                    XrayPos::new(pos_within_output, zoom),
                );
                return;
            }
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if mon.sticky.has_window(window) {
                        mon.sticky.store_unmap_snapshot_if_empty(
                            renderer,
                            xray,
                            xray_has_blocked_out_layers,
                            XrayPos::new(Point::from((0., 0.)), zoom),
                            window,
                        );
                        return;
                    }

                    for (ws, geo) in mon.workspaces_with_render_geo_mut(false) {
                        if ws.has_window(window) {
                            ws.store_unmap_snapshot_if_empty(
                                renderer,
                                xray,
                                xray_has_blocked_out_layers,
                                XrayPos::new(geo.loc, zoom),
                                window,
                            );
                            return;
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for ws in workspaces {
                    if ws.has_window(window) {
                        ws.store_unmap_snapshot_if_empty(
                            renderer,
                            xray,
                            xray_has_blocked_out_layers,
                            XrayPos::default(),
                            window,
                        );
                        return;
                    }
                }
            }
        }
    }

    pub fn clear_unmap_snapshot(&mut self, window: &W::Id) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if move_.tile.window().id() == window {
                let _ = move_.tile.take_unmap_snapshot();
                return;
            }
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if mon.sticky.has_window(window) {
                        mon.sticky.clear_unmap_snapshot(window);
                        return;
                    }

                    for ws in &mut mon.workspaces {
                        if ws.has_window(window) {
                            ws.clear_unmap_snapshot(window);
                            return;
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for ws in workspaces {
                    if ws.has_window(window) {
                        ws.clear_unmap_snapshot(window);
                        return;
                    }
                }
            }
        }
    }

    pub fn start_close_animation_for_window(
        &mut self,
        renderer: &mut GlesRenderer,
        window: &W::Id,
        blocker: TransactionBlocker,
    ) {
        let _span = tracy_client::span!("Layout::start_close_animation_for_window");

        let zoom = self.overview_zoom();

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if move_.tile.window().id() == window {
                let Some(snapshot) = move_.tile.take_unmap_snapshot() else {
                    return;
                };
                let tile_pos = move_.tile_render_location(zoom);
                let tile_size = move_.tile.tile_size();

                let output = move_.output.clone();
                let pointer_pos_within_output = move_.pointer_pos_within_output;
                let Some(mon) = self.monitor_for_output_mut(&output) else {
                    return;
                };
                let Some((ws, ws_geo)) = mon.workspace_under(pointer_pos_within_output) else {
                    return;
                };
                let idx = mon.idx_of_ws(ws.id()).unwrap();
                let ws = &mut mon.workspaces[idx];

                let tile_pos = tile_pos - ws_geo.loc;
                ws.start_close_animation_for_tile(renderer, snapshot, tile_size, tile_pos, blocker);
                return;
            }
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if mon.sticky.has_window(window) {
                        mon.sticky
                            .start_close_animation_for_window(renderer, window, blocker);
                        return;
                    }

                    for ws in &mut mon.workspaces {
                        if ws.has_window(window) {
                            ws.start_close_animation_for_window(renderer, window, blocker);
                            return;
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for ws in workspaces {
                    if ws.has_window(window) {
                        ws.start_close_animation_for_window(renderer, window, blocker);
                        return;
                    }
                }
            }
        }
    }

    pub fn render_interactive_move_for_output<R: NiriRenderer>(
        &self,
        ctx: RenderCtx<R>,
        output: &Output,
        push: &mut dyn FnMut(RescaleRenderElement<TileRenderElement<R>>),
    ) {
        if self.update_render_elements_time != self.clock.now() {
            error!("clock moved between updating render elements and rendering");
        }

        let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move else {
            return;
        };

        if &move_.output != output {
            return;
        }

        let scale = Scale::from(move_.output.current_scale().fractional_scale());
        let zoom = self.overview_zoom();
        let pos_in_backdrop = move_.tile_render_location(zoom);
        let xray_pos = XrayPos::new(pos_in_backdrop, zoom);

        move_
            .tile
            .render(ctx, pos_in_backdrop, xray_pos, true, &mut |elem| {
                push(RescaleRenderElement::from_element(
                    elem,
                    pos_in_backdrop.to_physical_precise_round(scale),
                    zoom,
                ));
            });
    }

    pub fn refresh(&mut self, is_active: bool) {
        let _span = tracy_client::span!("Layout::refresh");
        self.reconcile_floating_hidden();

        self.is_active = is_active;

        let mut ongoing_scrolling_dnd = self.dnd.is_some().then_some(true);

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            move_.tile.update_focus(true, true);
            let win = move_.tile.window_mut();

            win.set_active_in_column(true);
            win.set_floating(move_.is_floating);
            win.set_sticky(move_.is_sticky);
            win.set_activated(true);

            win.set_interactive_resize(None);

            win.set_bounds(output_size(&move_.output).to_i32_round());

            win.send_pending_configure();
            win.refresh();

            ongoing_scrolling_dnd.get_or_insert(!move_.is_floating);
        } else if let Some(InteractiveMoveState::Starting { window_id, .. }) =
            &self.interactive_move
        {
            ongoing_scrolling_dnd.get_or_insert_with(|| {
                if self.is_sticky_window(window_id) {
                    false
                } else {
                    let (_, _, ws) = self
                        .workspaces()
                        .find(|(_, _, ws)| ws.has_window(window_id))
                        .unwrap();
                    !ws.is_floating(window_id)
                }
            });
        }

        match &mut self.monitor_set {
            MonitorSet::Normal {
                monitors,
                active_monitor_idx,
                ..
            } => {
                for (idx, mon) in monitors.iter_mut().enumerate() {
                    let is_active = self.is_active
                        && idx == *active_monitor_idx
                        && !matches!(self.interactive_move, Some(InteractiveMoveState::Moving(_)));

                    if ongoing_scrolling_dnd.is_some() && self.overview_open {
                        // Begin the scroll on new monitors and when opening the overview.
                        mon.dnd_scroll_gesture_begin();
                    } else if !self.overview_open {
                        mon.dnd_scroll_gesture_end();
                    }

                    let workspace_focus_ring = !mon.sticky_is_active();
                    let workspace_is_active = is_active && workspace_focus_ring;
                    for (ws_idx, ws) in mon.workspaces.iter_mut().enumerate() {
                        let is_focused = workspace_is_active && ws_idx == mon.active_workspace_idx;
                        ws.refresh(workspace_is_active, is_focused, workspace_focus_ring);

                        if let Some(is_scrolling) = ongoing_scrolling_dnd {
                            // Lock or unlock the view for scrolling interactive move.
                            if is_scrolling {
                                ws.dnd_scroll_gesture_begin();
                            } else {
                                ws.dnd_scroll_gesture_end();
                            }
                        } else {
                            // Cancel the view offset gesture after workspace switches, moves, etc.
                            if !self.overview_open && ws_idx != mon.active_workspace_idx {
                                ws.view_offset_gesture_end(None);
                            }
                        }
                    }

                    let sticky_is_active = is_active && mon.sticky_is_active();
                    let sticky_focus_ring = mon.sticky_is_active();
                    mon.sticky
                        .refresh(sticky_is_active, sticky_is_active, true, sticky_focus_ring);
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for ws in workspaces {
                    ws.refresh(false, false, true);
                    ws.view_offset_gesture_end(None);
                }
            }
        }
    }

    pub fn workspaces(
        &self,
    ) -> impl Iterator<Item = (Option<&Monitor<W>>, usize, &Workspace<W>)> + '_ {
        let (iter_normal, iter_no_outputs) = match &self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                let it = monitors.iter().flat_map(|mon| {
                    mon.workspaces
                        .iter()
                        .enumerate()
                        .map(move |(idx, ws)| (Some(mon), idx, ws))
                });

                (Some(it), None)
            }
            MonitorSet::NoOutputs { workspaces } => {
                let it = workspaces
                    .iter()
                    .enumerate()
                    .map(|(idx, ws)| (None, idx, ws));

                (None, Some(it))
            }
        };

        let iter_normal = iter_normal.into_iter().flatten();
        let iter_no_outputs = iter_no_outputs.into_iter().flatten();
        iter_normal.chain(iter_no_outputs)
    }

    pub fn workspaces_mut(&mut self) -> impl Iterator<Item = &mut Workspace<W>> + '_ {
        let (iter_normal, iter_no_outputs) = match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                let it = monitors
                    .iter_mut()
                    .flat_map(|mon| mon.workspaces.iter_mut());

                (Some(it), None)
            }
            MonitorSet::NoOutputs { workspaces } => {
                let it = workspaces.iter_mut();

                (None, Some(it))
            }
        };

        let iter_normal = iter_normal.into_iter().flatten();
        let iter_no_outputs = iter_no_outputs.into_iter().flatten();
        iter_normal.chain(iter_no_outputs)
    }

    fn workspace_for_window_mut(&mut self, window: &W::Id) -> Option<&mut Workspace<W>> {
        self.workspaces_mut().find(|ws| ws.has_window(window))
    }

    pub fn windows(&self) -> impl Iterator<Item = (Option<&Monitor<W>>, &W)> {
        let moving_window = self
            .interactive_move
            .as_ref()
            .and_then(|x| x.moving())
            .map(|move_| (self.monitor_for_output(&move_.output), move_.tile.window()))
            .into_iter();

        let sticky = self.monitors().flat_map(|mon| {
            mon.sticky
                .tiles()
                .map(move |tile| (Some(mon), tile.window()))
        });

        let rest = self
            .workspaces()
            .flat_map(|(mon, _, ws)| ws.windows().map(move |win| (mon, win)));

        moving_window.chain(sticky).chain(rest)
    }

    pub fn has_window(&self, window: &W::Id) -> bool {
        self.windows().any(|(_, win)| win.id() == window)
    }

    pub fn is_sticky_window(&self, window: &W::Id) -> bool {
        self.monitors().any(|mon| mon.sticky_has_window(window))
    }

    pub fn is_overview_open(&self) -> bool {
        self.overview_open
    }

    /// Whether the consolidated carousel is configured (regardless of
    /// overview state or output count). Used by input-intercept gates that
    /// need to decide whether to fall through to normal focus-column
    /// behavior before calling `carousel_request_rotate`.
    pub fn carousel_configured(&self) -> bool {
        self.options.overview.consolidated_carousel.is_some()
    }
}

impl<W: LayoutElement> Default for MonitorSet<W> {
    fn default() -> Self {
        Self::NoOutputs { workspaces: vec![] }
    }
}

fn compute_overview_zoom(target_zoom: f64, overview_progress: Option<f64>) -> f64 {
    // Clamp to some sane values.
    let zoom = target_zoom.clamp(0.0001, 0.75);

    if let Some(p) = overview_progress {
        (1. - p * (1. - zoom)).max(0.0001)
    } else {
        1.
    }
}
