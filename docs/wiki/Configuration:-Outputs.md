### Overview

By default, niri will attempt to turn on all connected monitors using their preferred modes.
You can disable or adjust this with `output` sections.

Here's what it looks like with all properties written out:

```kdl
output "eDP-1" {
    // off
    // create-virtual
    mode "1920x1080@120.030"
    scale 2.0
    transform "90"
    position x=1280 y=0
    variable-refresh-rate // on-demand=true
    // drm-lease
    focus-at-startup
    // isolated
    backdrop-color "#001100"
    // max-bpc 8
    // hdr
    // icc-profile "~/profiles/laptop.icc"

    hot-corners {
        // off
        top-left
        // top-right
        // bottom-left
        // bottom-right
    }

    layout {
        // ...layout settings for eDP-1...
    }

    // Custom modes. Caution: may damage your display.
    // mode custom=true "1920x1080@100"
    // modeline 173.00  1920 2048 2248 2576  1080 1083 1088 1120 "-hsync" "+vsync"
}

output "HDMI-A-1" {
    // ...settings for HDMI-A-1...
}

output "Some Company CoolMonitor 1234" {
    // ...settings for CoolMonitor...
}
```

Outputs are matched by connector name (i.e. `eDP-1`, `HDMI-A-1`), or by monitor manufacturer, model, and serial, separated by a single space each.
You can find all of these by running `niri msg outputs`.

Usually, the built-in monitor in laptops will be called `eDP-1`.

<sup>Since: 0.1.6</sup> The output name is case-insensitive.

<sup>Since: 0.1.9</sup> Outputs can be matched by manufacturer, model, and serial.
Before, they could be matched only by the connector name.

### `off`

This flag turns off that output entirely.

```kdl
// Turn off that monitor.
output "HDMI-A-1" {
    off
}
```

### `create-virtual`

This flag makes niri create a virtual (headless) output with this name if it doesn't already
exist.

It is useful for always having a stable output name for remote streaming setups (e.g.
Sunshine/Moonlight).

Notes:

- Only supported on the TTY and Headless backends (not supported on Winit).
- Niri will create the output at compositor startup and on config reload.
- Niri will not automatically remove outputs that you delete from the config.

```kdl
output "sunshine" {
    create-virtual
    mode "1920x1080@144.000"
}
```

### `mode`

Set the monitor resolution and refresh rate.

The format is `<width>x<height>` or `<width>x<height>@<refresh rate>`.
If the refresh rate is omitted, niri will pick the highest refresh rate for the resolution.

If the mode is omitted altogether or doesn't work, niri will try to pick one automatically.

Run `niri msg outputs` while inside a niri instance to list all outputs and their modes.
The refresh rate that you set here must match *exactly*, down to the three decimal digits, to what you see in `niri msg outputs`.

```kdl
// Set a high refresh rate for this monitor.
// High refresh rate monitors tend to use 60 Hz as their preferred mode,
// requiring a manual mode setting.
output "HDMI-A-1" {
    mode "2560x1440@143.912"
}

// Use a lower resolution on the built-in laptop monitor
// (for example, for testing purposes).
output "eDP-1" {
    mode "1280x720"
}
```

#### `mode custom=true`

<sup>Since: 25.11</sup>

You can configure a custom mode (not offered by the monitor) by setting `custom=true`.
In this case, the refresh rate is mandatory.

Custom modes are not guaranteed to work.
Niri is asking the monitor to run in a mode that is not supported by the manufacturer.
Use at your own risk.

> [!CAUTION]
> Custom modes may damage your monitor, especially if it's a CRT.
> Follow the maximum supported limits in your monitor's instructions.

```kdl
// Use a custom mode for this display.
output "HDMI-A-1" {
    mode custom=true "2560x1440@143.912"
}
```

### `modeline`

<sup>Since: 25.11</sup>

Directly configures the monitor's mode via a modeline, overriding any configured `mode`.
The modeline can be calculated via utilities such as [cvt](https://man.archlinux.org/man/cvt.1.en) or [gtf](https://man.archlinux.org/man/gtf.1.en).

Modelines are not guaranteed to work.
Niri is asking the monitor to run in a mode not supported by the manufacturer.
Use at your own risk.

> [!CAUTION]
> Out of spec modelines may damage your monitor, especially if it's a CRT.
> Follow the maximum supported limits in your monitor's instructions.

```kdl
// Use a modeline for this display.
output "eDP-3" {
    modeline 173.00  1920 2048 2248 2576  1080 1083 1088 1120 "-hsync" "+vsync"
}
```

### `scale`

Set the scale of the monitor.

<sup>Since: 0.1.6</sup> If scale is unset, niri will guess an appropriate scale based on the physical dimensions and the resolution of the monitor.

<sup>Since: 0.1.7</sup> You can use fractional scale values, for example `scale 1.5` for 150% scale.

<sup>Since: 0.1.7</sup> Dot is no longer needed for integer scale, for example you can write `scale 2` instead of `scale 2.0`.

<sup>Since: 0.1.7</sup> Scale below 0 and above 10 will now fail during config parsing. Scale was previously clamped to these values anyway.

```kdl
output "eDP-1" {
    scale 2.0
}
```

### `transform`

Rotate the output counter-clockwise.

Valid values are: `"normal"`, `"90"`, `"180"`, `"270"`, `"flipped"`, `"flipped-90"`, `"flipped-180"` and `"flipped-270"`.
Values with `flipped` additionally flip the output.

```kdl
output "HDMI-A-1" {
    transform "90"
}
```

### `position`

Set the position of the output in the global coordinate space.

This affects directional monitor actions like `focus-monitor-left`, and cursor movement.
The cursor can only move between directly adjacent outputs.

> [!NOTE]
> Output scale and rotation has to be taken into account for positioning: outputs are sized in logical, or scaled, pixels.
> For example, a 3840×2160 output with scale 2.0 will have a logical size of 1920×1080, so to put another output directly adjacent to it on the right, set its x to 1920.
> If the position is unset or results in an overlap, the output is instead placed automatically.

```kdl
output "HDMI-A-1" {
    position x=1280 y=0
}
```

#### Automatic Positioning

Niri repositions outputs from scratch every time the output configuration changes (which includes monitors disconnecting and connecting).
The following algorithm is used for positioning outputs.

1. Collect all connected monitors and their logical sizes.
1. Sort them by their name. This makes it so the automatic positioning does not depend on the order the monitors are connected. This is important because the connection order is non-deterministic at compositor startup.
1. Try to place every output with explicitly configured `position`, in order. If the output overlaps previously placed outputs, place it to the right of all previously placed outputs. In this case, niri will also print a warning.
1. Place every output without explicitly configured `position` by putting it to the right of all previously placed outputs.

### `variable-refresh-rate`

<sup>Since: 0.1.5</sup>

This flag enables variable refresh rate (VRR, also known as adaptive sync, FreeSync, or G-Sync), if the output supports it.

You can check whether an output supports VRR in `niri msg outputs`.

> [!NOTE]
> Some drivers have various issues with VRR.
>
> If the cursor moves at a low framerate with VRR, try setting the [`disable-cursor-plane` debug flag](./Configuration:-Debug-Options.md#disable-cursor-plane) and reconnecting the monitor.
>
> If a monitor is not detected as VRR-capable when it should, sometimes unplugging a different monitor fixes it.
>
> Some monitors will continuously modeset (flash black) with VRR enabled; I'm not sure if there's a way to fix it.

```kdl
output "HDMI-A-1" {
    variable-refresh-rate
}
```

<sup>Since: 0.1.9</sup> You can also set the `on-demand=true` property, which will only enable VRR when this output shows a window matching the `variable-refresh-rate` window rule.
This is helpful to avoid various issues with VRR, since it can be disabled most of the time, and only enabled for specific windows, like games or video players.

```kdl
output "HDMI-A-1" {
    variable-refresh-rate on-demand=true
}
```

### `drm-lease`

<sup>Since: next release</sup>

Force this output to be offered for [DRM leasing](https://wayland.app/protocols/drm-lease-v1) instead of being used as a regular monitor.

Normally, niri automatically offers connectors with the `non-desktop` DRM property for DRM leasing (e.g. VR headsets).
However, some drivers (notably NVIDIA) do not always set this property.
In that case, you can use `drm-lease` to manually mark the output for leasing.

```kdl
output "Your VR Headset Name" {
    drm-lease
}
```

### `focus-at-startup`

<sup>Since: 25.05</sup>

Focus this output by default when niri starts.

If multiple outputs with `focus-at-startup` are connected, they are prioritized in the order that they appear in the config.

When none of the connected outputs are explicitly `focus-at-startup`, niri will focus the first one sorted by name (same output sorting as used elsewhere in niri).

```kdl
// Focus HDMI-A-1 by default.
output "HDMI-A-1" {
    focus-at-startup
}

// ...if HDMI-A-1 wasn't connected, focus DP-2 instead.
output "DP-2" {
    focus-at-startup
}
```

### `isolated`

Mark this output as isolated from compositor UI.

This is intended for outputs used as a dedicated display surface — projection, digital signage, "shop-front" style visuals, or a clean OBS/capture feed — where the compositor's own UI should never appear.

On an isolated output, niri does not draw:

- the overview (the output stays at its normal zoom even while the overview is open elsewhere),
- the Alt-Tab window switcher,
- the hotkey overlay,
- the config error notification.

Windows and layer-shell surfaces still render normally, so the output remains fully usable — you can open windows on it and work with them as usual. The Alt-Tab switcher still works; it is simply displayed on a non-isolated output.

Isolated outputs can also stay powered on when the rest are turned off: call the [`power-off-monitors`](./Configuration:-Key-Bindings.md) action with `skip-isolated=true` (typically from your idle daemon). This keeps a signage/projection display lit while everything else sleeps.

> [!NOTE]
> Application notifications are drawn by notification daemons as layer-shell surfaces, which niri does not currently filter, so those can still appear on an isolated output.

```kdl
// Keep compositor UI off the signage display.
output "HDMI-A-1" {
    isolated
}
```

#### Recipes

**Signage that stays lit on idle.** Mark the output `isolated`, and point your idle daemon's power-off command at `power-off-monitors skip-isolated=true` instead of the plain `power-off-monitors`. Your normal screens sleep on idle; the signage output stays on and keeps rendering.

**A fully passive "just wallpaper" display.** `isolated` removes the compositor's own UI, but windows can still be opened on the output (and it renders layer-shell surfaces normally). To make it show only a wallpaper — with any window that ends up there hidden — run a wallpaper client on the **overlay** layer, which niri draws above windows. Combined with `isolated`, the result is an output that shows only your wallpaper/video and nothing else:

- New windows open on the *active* output, and an isolated signage output is one you never focus, so windows rarely land there in the first place.
- If one does (an explicit move, or an `open-on-output` rule), the overlay-layer wallpaper covers it.
- Note that this depends on your wallpaper tool being able to target the `overlay` layer; not all can (many are background-only). The wallpaper hides windows visually, but whether it also blocks clicks depends on the client's input handling.

You can also push windows away from the output with a catch-all `open-on-output` [window rule](./Configuration:-Window-Rules.md) pointing at another output, though that affects placement globally and does not prevent manual moves.

### `background-color`

<sup>Since: 0.1.8</sup>

Set the background color that niri draws for workspaces on this output.
This is visible when you're not using any background tools like swaybg.

<sup>Until: 25.05</sup> The alpha channel for this color will be ignored.

<sup>Since: 25.11</sup> This setting is deprecated, set `background-color` in the [output `layout {}` block](#layout-config-overrides) instead.

```kdl
output "HDMI-A-1" {
    background-color "#003300"
}
```

### `backdrop-color`

<sup>Since: 25.05</sup>

Set the backdrop color that niri draws for this output.
This is visible between workspaces or in the overview.

The alpha channel for this color will be ignored.

```kdl
output "HDMI-A-1" {
    backdrop-color "#001100"
}
```

### `max-bpc`

<sup>Since: next release</sup>

Set the maximum bits per channel (BPC) for this output.

You *do not* need to set this option normally.
It influences the encoding of the display signal on the wire and *is not* directly related to the color bitness or framebuffer format.

Setting `max-bpc` to a low value may help if you hit a bandwidth issue (can't set a monitor configuration that works on other compositor).
Otherwise, you're advised to leave it unset (keeping a default, usually high value) and let the GPU driver figure things out automatically.

Valid values are `6`, `8`, `10`, `12`, `14`, `16`.

```kdl
// Set 8 max-bpc on HDMI-A-1 to lower the bandwidth.
output "HDMI-A-1" {
    max-bpc 8
}
```

### `icc-profile`

Use a measured RGB display profile for each physical monitor. For example,

```kdl
output "eDP-1" {
    icc-profile "~/.local/share/icc/laptop.icc"
}
```

On the TTY backend, Biri converts the composited desktop to the monitor's
device values using Little CMS. The output setting `icc-intent` accepts
`"relative-colorimetric"` (default), `"absolute-colorimetric"`, `"perceptual"`
or `"saturation"`. The result depends on the tables supplied by the profile.
The same intent applies to SDR and HDR calibration. Biri applies
embedded video card calibration curves (`vcgt`) after conversion. Avoid loading
the same calibration with a separate gamma utility. The cursor is composited
in software and direct scanout is disabled while calibration is active.
Screenshots and screencasts omit the monitor transform. HDR frames bypass
the SDR profile, which resumes when the output returns to SDR.

Use an absolute path or one starting with `~/`. Changing the path takes
effect on configuration reload. Biri checks the active file once a second
and builds the transform in the background. An invalid replacement keeps
the previous transform until a valid file appears. Removing a file clears
its transform. Frames can appear uncalibrated while a profile first loads.

For automatic SDR matching, set `icc-profile "auto"`. Biri checks these in order.

1. `Make Model Serial.icc` under `$XDG_DATA_HOME/icc` (normally `~/.local/share/icc`).
2. The connector name in the same directory, for example `DP-1.icc`.
3. The active colord assignment for a device matching the full EDID checksum.
   Builds with D-Bus support check the system service every 15 seconds.
4. `edid-<hash>.icc` in the same directory, where the hash is the lowercase
   MD5 checksum of the complete EDID including extension blocks.

Filename matching is case sensitive. Biri tries `.icm` after `.icc` for each
name. A disabled colord device or a profiling inhibitor suppresses the EDID
filename fallback. With no match the output uses uncalibrated sRGB.

### `linear-compositing`

On the TTY backend, use this flag to blend in linear light on an SDR display
without a profile. Configuring `icc-profile` or `hdr` enables this automatically.

```kdl
output "DP-1" {
    linear-compositing
}
```

Biri uses a half-float RGBA framebuffer with linear Rec.2020 primaries. It
converts colors to the display encoding and dithers at the output bit depth.
This uses an extra eight bytes per pixel and disables direct scanout and
hardware cursor planes. If the GPU cannot render to this format, Biri falls
back to blending in the output encoding.

Any of these three settings at startup enables Wayland color management.
Clients can supply RGB ICC v2 or v4 display or color-space profiles, Display P3,
Rec.2020, sRGB or custom primaries. Untagged surfaces, including untagged
XWayland windows, use sRGB. Restart after enabling the first or removing the
last color-managed output to change protocol availability.

When Biri starts its own on-demand XWayland server with color management
enabled, it advertises sRGB through the root `_ICC_PROFILE` property if unset.
This avoids applying the physical monitor conversion twice.

By default screenshots and screencasts use SDR sRGB. They apply source conversions and
tone map HDR highlights without embedding the monitor calibration. Managed
captures blend in linear light and retain window transparency. Global shaders
sampling the composited desktop on a managed output receive linear Rec.2020
values and can encounter values above 1.0.

### `hdr`

<sup>Since: next release</sup>

HDR10 is experimental and off by default. Add an `hdr` node to an output and
restart Biri so applications can discover Wayland color management. The protocol
also stays available when an `icc-profile` is configured at startup.

On the TTY backend, Biri checks the display for PQ (ST 2084) support and
the connector for BT.2020 and HDR metadata. Check `hdr_supported` in
`niri msg --json outputs` for each connected display. The separate `hdr_active` field reports
whether the last presented frame used HDR10 signalling. Biri tries 10-bit scanout and can fall back to 8-bit
if the driver rejects the 10-bit formats. An explicit `max-bpc` takes precedence.

The optional `mode` property controls when the output is in HDR:

- `mode="auto"` (the default): the output stays SDR and switches into HDR while a fullscreen
  application shows HDR content. Applications are told to prefer HDR (PQ / BT.2020)
  once they are the active fullscreen window, so clients that listen for preference changes (SDL3
  games, mpv with `--target-colorspace-hint`) switch to HDR when they go fullscreen. Entering and
  leaving HDR is a modeset (expect a brief blank).
- `mode="on"`: the output is always in HDR. SDR content (the desktop, windowed applications) is
  composited into the HDR blend space, windowed HDR content displays correctly alongside it, and
  applications are told to prefer HDR upfront — use this for games that only probe HDR support once
  at startup. There is no modeset when entering or leaving fullscreen. Linear compositing disables direct scanout and hardware cursor planes.

The optional `reference-luminance` child (in cd/m²) is the luminance that SDR white (full white in
an SDR application) is displayed at while the output is in HDR. Defaults to 203 (the BT.2408
reference); raise it if the SDR desktop looks too dim next to HDR content.

For optional calibration, use a separate RGB display profile measured in
HDR mode. The nested `icc-profile` requires an explicit path to a full-range
PQ profile with a `cICP` tag. SDR profiles and automatic matching are
unsuitable here. HDR calibration and highlight compression require FP16.

```kdl
output "DP-1" {
    icc-profile "auto"
    icc-intent "relative-colorimetric"
    hdr mode="on" {
        reference-luminance 203
        icc-profile "~/profiles/panel-pq.icc"
        peak-luminance 600
        screenshots
    }
}
```

Use `tone-map` to compress highlights toward the EDID peak, or set
`peak-luminance` in cd/m² to enable compression with an explicit peak.
Compression is off by default and skipped if the peak is unknown or at
or below reference white. It starts at 75% of peak or reference white,
whichever is higher. Avoid enabling this if the display already maps highlights.

The optional `screenshots` flag saves whole-output screenshots in HDR mode
as 16-bit RGB PNGs with 10-bit BT.2020 PQ samples and a `cICP` chunk.
These omit display calibration and peak compression. Use an HDR-aware viewer.
If PQ capture fails, Biri retries in SDR. Window and selection captures and
screencasts continue to use SDR.

```kdl
// Enable HDR on the internal display.
output "eDP-1" {
    hdr
}

// Games that only probe HDR at startup: advertise HDR upfront.
output "DP-1" {
    hdr mode="on" {
        reference-luminance 203
    }
}
```

#### Mixed HDR and SDR monitors

Configure each connector independently. For example, use automatic switching on
an HDR monitor and leave the second monitor in SDR.

```kdl
output "DP-1" {
    hdr mode="auto"
}

output "HDMI-A-1" {
    // SDR
}
```

Run `niri msg outputs` while playing fullscreen HDR video. DP-1 should report
HDR10 once the player supplies HDR content. Moving keyboard focus to HDMI-A-1
keeps the video in HDR on DP-1. Moving the video itself to HDMI-A-1 returns
DP-1 to SDR. HDMI-A-1 stays in SDR throughout. Leaving fullscreen also returns
an automatic output to SDR.

If an SDR-only monitor replaces the HDR monitor on DP-1, Biri ignores the
HDR request and uses the usual SDR format selection. An explicit `max-bpc`
still applies.

### `hot-corners`

<sup>Since: 25.11</sup>

Customize the hot corners for this output.
By default, hot corners [in the gestures settings](./Configuration:-Gestures.md#hot-corners) are used for all outputs.

Hot corners toggle the overview when you put your mouse at the very corner of a monitor.

`off` will disable the hot corners on this output, and writing specific corners will enable only those hot corners on this output.

```kdl
// Enable the bottom-left and bottom-right hot corners on HDMI-A-1.
output "HDMI-A-1" {
    hot-corners {
        bottom-left
        bottom-right
    }
}

// Disable the hot corners on DP-2.
output "DP-2" {
    hot-corners {
        off
    }
}
```

### `shader`

Apply a post-process shader to this output, either hand-written GLSL or one of the built-in colour filters (`grayscale`, `invert`, `saturation`, `temperature`) — no GLSL required for the built-ins.

```kdl
output "eDP-1" {
    shader {
        preset "grayscale"
    }
}
```

See [Per-output shaders](./Configuration:-Global-Shader.md#per-output-shaders) on the Global Shader page for the full field reference, the built-in filter table, preset resolution rules, compositing order, and the `toggle-output-shader` / `cycle-output-shader` actions.

### Layout config overrides

<sup>Since: 25.11</sup>

You can customize layout settings for an output with a `layout {}` block:

```kdl
output "SomeCompany VerticalMonitor 1234" {
    transform "90"

    // Layout config overrides just for this output.
    layout {
        default-column-width { proportion 1.0; }

        // ...any other setting.
    }
}

output "SomeCompany UltrawideMonitor 1234" {
    // Narrower proportions and more presets for an ultrawide.
    layout {
        default-column-width { proportion 0.25; }

        preset-column-widths {
            proportion 0.2
            proportion 0.25
            proportion 0.5
            proportion 0.75
            proportion 0.8
        }
    }
}
```

It accepts all the same options as [the top-level `layout {}` block](./Configuration:-Layout.md).

In order to unset a flag, write it with `false`, e.g.:

```kdl
layout {
    // Enabled globally.
    always-center-single-column
}

output "eDP-1" {
    layout {
        // Unset on this output.
        always-center-single-column false
    }
}
```
