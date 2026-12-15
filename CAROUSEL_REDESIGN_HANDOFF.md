# Carousel design correction — 2026-12-14

The user clarified the intended interaction after trying the first VM build:

- Each output has its own ring.
- Every face in a ring is one workspace on that output. Its plane covers the full window layout, including off-screen columns and outlying floating/sticky windows. Long workspaces must produce longer faces with consistent window scale, as in the user’s Umbriel reference. Do not crop each face to the physical output viewport.
- Workspaces sit on a horizontal ring in shared 3D camera space. Tilt all corners of the workspace planes, not only their centres. Rear workspaces should pass behind the front at eye level and become visible above or below it as the camera tilts. A vertical wheel of upright billboards does not meet the design.
- Opening/zooming out forms the current output's workspace ring, including on one monitor.
- Zooming out further reveals the second output's ring (and other eligible output rings).
- Choosing another ring brings it into the closer view on the host. Browsing does not move seat focus or switch physical workspaces until confirmation.
- Keep Alt as Mod in the test VM, the existing zoom actions/presets, and native Rust/Smithay rendering.

This supersedes the earlier handoff's statement that output overviews were the faces of an outer ring. That statement led to the wrong implementation. Do not reintroduce it.

## Current implementation and validation

`Layout::workspace_carousels` owns independent workspace identity, unwrapped rotation, animation and gesture state per output. Output selection determines which ring receives navigation. `Monitor::render_workspace_face` shares the overview renderer but bakes one full-layout workspace. `WorkspacePanelSource` retains per-workspace ping-pong textures, while `PanelHit` carries the output and workspace identity, the captured content rectangle (including negative scroll coordinates), and the exact projected quad used for drawing. Rendering and picking map through the same full bounds. Texture dimensions are capped at 4096 by downsampling, without changing the logical workspace plane.

`project_workspace_face` forms workspace faces during the first overview zoom. The cards have bounded yaw around a horizontal orbit; a common camera rotates every corner. A rotation-independent scene envelope fits the whole ring without pumping during turns. Hover tilt defaults to ±60° around a 20° resting angle; the camera supports ±80°. Right-button drag tilts vertically and rotates horizontally, retaining its angle until the next overview session. Explicit mouse bindings win; grabs must terminate on overview/config/output teardown. Other rings are spaced apart and the group fits the host at full reveal. The existing `reveal-zoom` to `assembled-zoom` band reveals separate output rings. The old output-selection/pullback helpers remain for compatibility with existing layout callers, but workspace navigation uses the per-output workspace state.

Maintain these contracts:

- Hidden workspaces and isolated outputs stay excluded; an eligible output's normal empty workspace is a real selectable face.
- Browsing a ring does not activate a physical workspace. Enter confirms even an empty face; a centered-window click confirms the actual hit. Background misses do nothing.
- Stable workspace IDs protect selection and textures during workspace removal/reordering.
- Shared quads/inverses determine rendering and picking. Preserve near-plane/invalid-winding rejection (rear cards face the camera), source aspect/scale, retained element IDs and damage-gated publication.
- Camera-only movement reuses source textures. Source updates must still redraw the host. Do not render sources recursively under the host layer-map lock.
- Retain zoom cycling in both directions, zoom floor, automatic open/close and persistence.
- Verify all windows in horizontal and vertical scrolling strips, off-screen pixel picking, sticky/floating bounds and shrinking captures after unmap. Check real occlusion at eye level, visible rear pixels and picking from above and below, plus absolute/relative drag input and lifecycle cleanup. Test one output with several workspaces, independent rings on two outputs, zoom revealing the second ring, wrap, mixed aspect/scale, projected clicks, gestures, confirmation and lifecycle cleanup.

Use existing geometry, layout and EGL fixture tests. Run formatting, Clippy, the full suite excluding `niri-visual-tests`, and the strict docs build described in `CONTRIBUTING.md`. The ignored `egl_carousel_demonstration` writes actual rendered frames when `BIRI_CAROUSEL_DEMO` is set.

The VM is in `/home/barrulus/dev/vms`; it pins a source snapshot under `.state` and uses Alt shortcuts. Preserve its disk, other input pins and personal guest configuration. Rebuild its launcher without restarting a live guest.
