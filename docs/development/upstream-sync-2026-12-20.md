# Upstream synchronization: 2026-12-20

This integration preserves the ancestry of Niri main at
`d9656a7b99bf4f8e53af4bda1912092cbda6bd15` and PRs #67–#72, based on Biri main
`c4883ed687aa2f3cb010fda106a59b2d2b432c03`. Merge this integration without squashing
so future upstream merges and the original backport PRs retain their ancestry.

Smithay and smithay-drm-extras are pinned to
`ac5991ed2ac4280bf2af99003f21279dc7a9275f`. HDR (#66) remains a separate follow-up.

## Biri adaptations

- Preserve hidden workspaces, sticky windows, carousel behavior, and multiple actions
  per binding in overlapping upstream changes. Wrap xx-hotkey actions in Biri action lists.
- Account for submitted carousel faces and virtual-output layout visibility when
  deciding whether to suspend windows. Conservatively keep windows in a submitted
  face awake; exact occlusion inside a panel is not represented by final scanout state.
  Virtual-output ordinary overview also uses conservative workspace visibility.
- Fix the screenshot IPC test constructors for the new notification option.
- Install the upstream application icon and desktop entry through Biri's shared
  native-package installer as well as upstream Cargo/Nix packaging. Keep compatible
  niri executable, icon and desktop IDs; use Biri as the displayed application name.
- Preserve Biri's binary-cache configuration while adopting upstream's locked Nix input.

Local uncommitted carousel work in the original checkout is excluded from this sync.

## Upstream coverage

All commits below are included through the upstream merge; the backport column
records where equivalent patches were already present before it.

| Commit | Change | Existing backport commit |
| --- | --- | --- |
| `6b23973d` | Clear primary scanout output if surface not presented | `1a543322` |
| `98bb15a9` | Signal Suspended XDG toplevel state to invisible windows | `de43750a` |
| `c872f635` | mapped: Avoid unnecessary second server state clone | `814eca32` |
| `57fceb56` | mapped: Avoid extra frame callback if only setting Suspended | `bfdfbaa8` |
| `17111dbd` | actions: add option to disable animation when switching workspaces | `c6091b02` |
| `06c349bd` | wiki: Make "Since: next release" more prominent | — |
| `87b89442` | Document Global Shortcuts | — |
| `0cc53dd7` | Use libdisplay-info fork supporting 0.4 (#4916) | — |
| `a218f7e0` | resources: add icon and desktop file | — |
| `9c80f4c2` | nix: switch to tarball release | — |
| `05a5f8d7` | nix: install icon and desktop file | — |
| `db46c447` | rpkg: install icon and desktop file | — |
| `50438d69` | utils: use niri icons for screenshot, move preview to hints | — |
| `7763706e` | Add icons and desktop file to cargo-rpm/deb and wiki | — |
| `a5ccae64` | Update Smithay (fix cursor unbound mem write) | `f6480531` |
| `5737cb4d` | clear unmap snapshot on subsurface commit (#4918) | `a845bf55` |
| `1c42182a` | nix: use `libdisplay-info` 0.4 | — |
| `9f38f682` | Disallow non-keyboard keys from GlobalShortcuts | `3e776a09` |
| `c438d344` | feat: implement xx-hotkey-v1 (#4145) | — |
| `a39237aa` | wiki: Document xx-hotkey-v1 | — |
| `042784b7` | wiki: Add xx-hotkey-v1 video | — |
| `bd5b30cc` | ipc: Allow only absolute XDG_RUNTIME_DIR | — |
| `0a7be692` | Add a -restricted Wayland socket | — |
| `c30b0bfc` | Update Smithay (drm-lease None) | `04e21259` |
| `dd622d1f` | Remove extra space in comment | — |
| `73f503ec` | Add send-notification flag to screenshot actions | `1d5338d0` |
| `dc43d1b9` | default-config: Recommend a niri bind to switch layout | — |
| `5e10102d` | wiki: Recommend a release bind to switch layout | — |
| `34aa9f53` | Add focus-panel-next/previous actions | — |
| `d9656a7b` | Add wp_pointer_warp_v1 protocol support (#4878) | — |

## Validation and merge gates

Run the workspace library tests including software-EGL carousel regressions, feature
checks, formatting and package tests. Inspect CI for the exact integration head.
The HDR follow-up additionally needs a packaged Nix build and physical HDR/SDR,
output hotplug, modeset, screen capture, and session-lock checks before release.
