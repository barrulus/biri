### Overview

<sup>Since: 25.05</sup>

The Overview is a zoomed-out view of your workspaces and windows.
It lets you see what's going on at a glance, navigate, and drag windows around.

<video controls src="https://github.com/user-attachments/assets/379a5d1f-acdb-4c11-b36c-e85fd91f0995">

https://github.com/user-attachments/assets/379a5d1f-acdb-4c11-b36c-e85fd91f0995

</video>

Open it with the `toggle-overview` bind, via the top-left hot corner, or using a touchpad four-finger swipe up.
While in the overview, all keyboard shortcuts keep working, while pointing devices get easier:

- Mouse: left click and drag windows to move them, right click and drag to scroll windows along the main axis, scroll to switch workspaces or columns depending on the main axis (no holding Mod required; hold <kbd>Shift</kbd> to flip the default wheel behavior on devices without horizontal scrolling).
- Touchpad: two-finger scrolling that matches the normal three-finger gestures.
- Touchscreen: one-finger scrolling, or one-finger long press to move a window.

With Biri’s multi-monitor carousel enabled, <kbd>Shift</kbd>+wheel rotates between monitors instead.

> [!TIP]
> The overview needs to draw a background under every workspace.
> So, layer-shell surfaces work this way: the *background* and *bottom* layers zoom out together with the workspaces, while the *top* and *overlay* layers remain on top of the overview.
>
> Put your bar on the *top* layer.

Drag-and-drop will scroll the workspaces along the overview strip, and will activate a workspace when holding it for a moment.
Combined with the hot corner, this lets you do a mouse-only DnD across workspaces.

<video controls src="https://github.com/user-attachments/assets/5f09c5b7-ff40-462b-8b9c-f1b8073a2cbb">

https://github.com/user-attachments/assets/5f09c5b7-ff40-462b-8b9c-f1b8073a2cbb

</video>

You can also drag-and-drop a window to a new workspace above, below, or between existing workspaces.

<video controls src="https://github.com/user-attachments/assets/b76d5349-aa20-4889-ab90-0a51554c789d">

https://github.com/user-attachments/assets/b76d5349-aa20-4889-ab90-0a51554c789d

</video>

### Configuration

See the full documentation for the `overview {}` section [here](./Configuration:-Miscellaneous.md#overview).

You can set the zoom-out level like this:

```kdl
// Make workspaces four times smaller than normal in the overview.
overview {
    zoom 0.25
}
```

### Dynamic Zoom

You can dynamically adjust the zoom level while in the overview by cycling through preset values.
This lets you zoom in to focus on specific workspaces, or zoom out to get a broader view.

The zoom actions can also automatically open and close the overview:
`overview-zoom-out` and `overview-zoom-cycle` will auto-open the overview if it is closed, and `overview-zoom-in` will auto-close the overview when zoomed in past the highest preset.
This means you only need two binds (zoom-in and zoom-out) to fully control overview and zoom.

Zoom changes are animated smoothly. Closing and reopening the overview preserves the last zoom target; only the preset cycling index resets.
You can configure the animation in the [`animations` section](./Configuration:-Animations.md#overview-zoom).

```kdl
overview {
    zoom 0.5

    // Optional: preset levels for cycling
    zoom-presets 0.5 0.25 0.1
}

binds {
    // Scroll to zoom in/out — also opens/closes the overview
    Mod+WheelScrollUp   cooldown-ms=150 { overview-zoom-in; }
    Mod+WheelScrollDown cooldown-ms=150 { overview-zoom-out; }
}
```

To change the color behind the workspaces, use the `backdrop-color` setting:

```kdl
// Make the backdrop light.
overview {
    backdrop-color "#777777"
}
```

You can also disable the hot corner:

```kdl
// Disable the hot corners.
gestures {
    hot-corners {
        off
    }
}
```

### Backdrop customization

Apart from setting a custom backdrop color like described above, you can also put a layer-shell wallpaper into the backdrop with a [layer rule](./Configuration:-Layer-Rules.md#place-within-backdrop), for example:

```kdl
// Put swaybg inside the overview backdrop.
layer-rule {
    match namespace="^wallpaper$"
    place-within-backdrop true
}
```

This will only work for *background* layer surfaces that ignore exclusive zones (typical for wallpaper tools).

You can run two different wallpaper tools (like swaybg and awww), one for the backdrop and one for the normal workspace background.
This way you could set the backdrop one to a blurred version of the wallpaper for a nice effect.

You can also combine this with a transparent background color if you don't like the wallpaper moving together with workspaces:

```kdl
// Make the wallpaper stationary, rather than moving with workspaces.
layer-rule {
    // This is for swaybg; change for other wallpaper tools.
    // Find the right namespace by running niri msg layers.
    match namespace="^wallpaper$"
    place-within-backdrop true
}

// Set transparent workspace background color.
layout {
    background-color "transparent"
}

// Optionally, disable the workspace shadows in the overview.
overview {
    workspace-shadow {
        off
    }
}
```


## Workspace rings

Enable [`consolidated-carousel`](./Configuration:-Miscellaneous.md#consolidated-carousel) to give each output its own 3D ring. **Each face is one workspace belonging to that output**, including its empty workspace for opening new windows. Faces extend to include the full window layout, including columns scrolled off-screen and floating or sticky windows beyond the output edges. Long workspaces form longer faces, with a common window scale across each ring. Clicking an off-screen window in the preview activates it. Hidden workspaces and isolated outputs are excluded. This works on a single monitor; more monitors add separate rings.

Opening the overview zooms out and forms the current output's workspace ring. Workspaces sit around a horizontal ring in a shared 3D view. At eye level the front workspaces can occlude the rear; tilting above or below the ring reveals them, with the entire workspace planes turning in perspective. Zooming out further, between `reveal-zoom` and `assembled-zoom`, reveals the other outputs' rings alongside it. The workspaces remain grouped by output. Click a face on another ring to bring that output's ring into the closer view, without moving the pointer to its physical monitor.

Use `focus-column-left` / `focus-column-right`, Shift-wheel, workspace navigation, or a workspace-switch gesture to turn the selected ring. Clicking a side or rear workspace turns it to the front. Rotation continues in the same direction across the last/first workspace boundary. Each output remembers its own preview selection during the overview session.

Browsing does not switch a physical monitor's workspace. Click a window on the settled front face or press Enter to activate the selected workspace and close the overview. Confirming a workspace on another output transfers keyboard focus and the pointer to that output. Enter also selects an empty workspace; clicking a face's background does not confirm it.

Zoom actions, presets, reverse cycling and zoom persistence remain available. `assembled-zoom` is the zoom-out floor. Full-workspace textures are projected at the live zoom, so camera rotation and zoom can reuse unchanged content. Output aspect ratios and scales remain independent.

Move the pointer above or below the screen centre to tilt the camera. Hold the right mouse button and drag vertically to set the viewing angle, or horizontally to rotate the selected workspace ring. Dragging can reach 80° above or below eye level, and the angle stays where you leave it until the overview is reopened. Configured mouse bindings take precedence. `pointer-elevation 0` inside `consolidated-carousel` disables hover tilt; right-button dragging remains available. Other physical monitors keep their normal desktop presentation while their workspace rings are browsed on the host.
