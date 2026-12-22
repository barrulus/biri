# Native gaming on DRM outputs

## Measuring presentation

Use a release build in a regular TTY session. For a short diagnostic run, set
`RUST_LOG=warn,biri_frame=debug` in the compositor's launch environment. Save
stderr or capture the session journal. The setting has to reach the compositor
before startup. Per-frame logging can perturb the measurements, so turn it off
for the final game benchmark.

1. Check `niri msg outputs` for the actual mode and VRR state. Record the game
   resolution, limiter, display scale, HDR, ICC profile and active shaders.
2. Warm up the same scene, then run a repeatable 60-second camera path. Use a
   fullscreen opaque game without overlays first. Repeat with the usual HUD,
   then with rapid cursor movement. Test alt-tab and returning to fullscreen.
3. If using the user journal, collect one output at a time, for example
   `journalctl --user -b _COMM=niri --since '60 seconds ago' -o cat | grep biri_frame | grep 'output=eDP-1 '`.
   Check for dropped journal messages.
4. Compare the game's frame times against the presentation intervals below.
   Compare builds with the same settings, including color management. Check
   the kernel journal for GPU resets, fence timeouts or page-flip failures
   if a visible hitch coincides with a long gap.

## Reading the log

- **presented** reports a completed DRM flip. Subtract successive
  `presentation_ns` values with `hardware_clock=true` on the same connector
  and divide by 1,000,000 for milliseconds. At fixed 120 Hz, a refresh takes
  8.33 ms. At 60 FPS on that display, 16.67 ms is expected. VRR deliberately
  varies intervals. Compare median, p95 and p99 across repeated runs.
  `dispatch_ns - presentation_ns` estimates delivery delay for hardware
  timestamps. A software timestamp cannot measure that delay.
- **rendered** reports a DRM render attempt before queueing. `empty=true`
  means no new frame to submit. Failed submissions and empty attempts make
  the two event counts differ. `direct=true` means a client element occupies
  the primary plane. It does not identify which client.
- **render_us** measures CPU elapsed time around DRM frame preparation,
  including render submission and shader bookkeeping. **wait_us** measures
  the explicit pre-queue wait when a fence cannot be handed to DRM or the
  debug wait is enabled. Neither measures total GPU time or input latency.
- **calibrated=true** indicates a final color processing pass. **scene=true**
  indicates an FP16 intermediate. These passes require composition. Removing
  an ICC profile changes color and may allow direct scanout if other conditions
  permit it. Keep calibration enabled when judging image quality.

## Regression checks

Run `cargo test --lib egl_fp16_scene` with the normal GPU driver and again with
`LIBGL_ALWAYS_SOFTWARE=1`. The tests cover repeated framebuffer use and release,
rotation, color conversion and fragmented damage with instancing disabled.
`cargo test --lib early_vblank` exercises delayed dispatch of an early event.
The throttle only applies to events arriving less than half a refresh apart.
