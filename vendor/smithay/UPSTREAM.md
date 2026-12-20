# Vendored Smithay provenance

Upstream: https://github.com/Smithay/smithay

Base: `ac5991ed2ac4280bf2af99003f21279dc7a9275f`.
This includes all 17 upstream commits after the `2bfaac35` base of Biri PR #66.

Local changes: the HDR/color-management delta from
https://github.com/barrulus/biri/pull/66 (head `12b9fffc81dbe90f7b33f9405a5b70144e956c01`),
ported with a three-way application against the current base. The cursor bounds,
SHM resize, subsurface ordering, session-lock and DRM lease fixes are retained.

The local delta changes DRM connector color state, the GLES renderer, and Wayland
color-management/representation protocols. `protocols/color-representation-v1.xml`
is included. The manifest adds wayland-scanner and enables wayland-backend for
wayland_frontend; workspace members, example/bench targets and the release-with-debug
profile are omitted because only the library is vendored. Other library source files come from the pinned upstream revision, apart from
removing trailing whitespace in one DRM output doc comment. The upstream rustfmt
configuration is retained to avoid reformatting the vendored library. The upstream MIT license is retained.

Keep smithay-drm-extras pinned to this same upstream revision. When refreshing,
compare the local delta against this base and apply it to the new upstream tree;
do not replace security and lifecycle fixes with the older HDR fork's full tree.
Nix must include this directory in its source fileset. Native packaging places
Cargo-downloaded dependencies in `vendor/cargo`, leaving this tracked library intact.

Hardware validation is required before merging the HDR integration: SDR and HDR
outputs, transitions and rollback, hotplug/modesets, screen capture and session lock.
