<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/Lamproom/brand/main/lockups/gantry-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/Lamproom/brand/main/lockups/gantry-light.svg">
    <img alt="Gantry" src="https://raw.githubusercontent.com/Lamproom/brand/main/lockups/gantry-dark.svg" height="48">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/Lamproom/gantry/releases/latest"><img src="https://img.shields.io/github/v/release/Lamproom/gantry?color=88c0d0&label=release" alt="Release"></a>
  <img src="https://img.shields.io/badge/pkg-lamproom--gantry--bin-88c0d0" alt="lamproom-gantry-bin">
  <img src="https://img.shields.io/badge/status-pre--1.0-ebcb8b" alt="Pre-1.0">
  <img src="https://img.shields.io/badge/platform-Linux%20Wayland-a3be8c" alt="Linux Wayland">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-b48ead" alt="MIT license"></a>
</p>

<p align="center">
  <img src="docs/assets/hero.svg" alt="A dark Hyprland desktop under a floating 38 px Gantry bar of frosted Nord pills, with Neovide open on ~/Sites/gantry and a kitty terminal showing gantry status with 16 supervised lamp processes. On the left, scrolling-tape workspaces display AppShape icons beside Tannoy's animated 3-bar equalizer, rounded cover art, and continuous progress underline. In the lamps pill, Switchyard switches to pulsing amber with three step bars, Roundhouse's three concentric gauge rings turn red, Waybill counts one open decision, Signal Box's draining grant ring pulses amber, and Logbook's 5-bar VU meter turns red while lighting a matching mic pip on workspace 4. The view pans right to Points' inline volume fader moving to the headset, Coupler's battery gauge turning amber with a warm yellow Kelvin dot for the key lights, the desk chevron expanding Gantry's native quiet drawer to reveal Layover, Daypress, Concourse, and Power, Layover promoting out into the bar in red with 1h, and Timetable's clock and day-strip ribbon turning amber then red beside the Steam and tray icons." width="100%">
</p>

<!-- docs -->
<p align="center"><a href="https://lamproom.github.io/gantry/"><b>Docs</b></a>: setup, every command and every config key, on one page.</p>
<!-- /docs -->

Gantry (`LR-19`) is a native Rust + GTK4 layer-shell bar built for the [Lamproom](https://github.com/Lamproom) suite on Wayland (Hyprland, sway, niri). It keeps every existing Waybar JSON `bar` stream working unchanged while unlocking capabilities a generic bar cannot provide:

- **Single-exec supervision:** one child process per lamp shared across every monitor, with PID/RSS/latency tracking and 0 ms downtime hot reloads when unchanged lamps stay running.
- **Native quiet-drawer promotion:** replaces `lamp.sh` + `jq` wrappers with a Pango-safe `gtk::Revealer` accordion that slides out smoothly without CSS transform scaling.
- **Exact `bar-anchor` handoff:** writes exact widget bounds through `BAR_ANCHOR_JSON` and `bar-click.json` on every click.
- **Damped-spring 0 Hz frame clock:** sliding workspace focus pill, FLIP reflow on promotion, urgent vertical nudge kicks, and Fresnel bloom rings driven by GTK4 `add_tick_callback` (auto-pauses at 0 Hz when idle).
- **6 compositor-native workspace modes:** `tape` (Hyprland scrolling column widths), `rail` (siding branches with WS 10 playpen), `shapes` (app-class shape grammar), `blueprint` (2D scaled window floorplan), `heat` (activity bars), and `text`, plus Points mute and Logbook mic pips.
- **3 lamp rendering styles:** `instruments` (Cairo micro-gauges, 3-aspect Fresnel signal, draining grant pies, 5-bar VU, continuous Tannoy progress underline + cached cover art, 4-tank Tender fuel bars, inline Points fader, Coupler battery + Kelvin dot, Timetable day-strip ribbon), `waybar`, and `fresnel`.
- **Native SNI tray & Steam:** `zbus` `StatusNotifierWatcher` (including Electron >= 43.4 combined registration), `com.canonical.dbusmenu` GTK4 popover menus, `xdg_activation_v1` + `focus_map` fallback (`slack = 2`, `discord = 3`), and built-in Steam Friends toggle and menu.
- **Live hover-peeks, `gantry edit` & Day 2 push bus:** structured non-focus-stealing popovers with keybind chips, live layout/theme/style inspector, and `$XDG_RUNTIME_DIR/gantry/lamps.sock` for zero-child daemon pushes.

## Install

On Arch Linux via [Lamproom/pkgbuilds](https://github.com/Lamproom/pkgbuilds#install):

```sh
paru -Sy --pkgbuilds && paru -S lamproom-gantry-bin
gantry init --write
systemctl --user enable --now gantry.service
```

## CLI

```sh
gantry run                    # start gantry-bar
gantry init --dry-run         # auto-discover installed Lamproom apps
gantry doctor                 # check compositor, GTK4, config and apps
gantry status [--json]        # live PID, RSS and latency per lamp
gantry reload                 # hot-reload gantry.toml (0 ms downtime)
gantry theme <name>           # nord | gruvbox | catppuccin | paper | daypress
gantry ws-style <mode>        # tape | rail | shapes | blueprint | heat | text
gantry lamp-style <mode>      # instruments | waybar | fresnel
gantry edit                   # toggle live bar inspector and editor
gantry push <id> '<json>'     # push a frame onto lamps.sock
gantry toggle                 # show or hide the bar
gantry shoot out.png --demo   # render headless screenshot via Broadway
```

## Build from source

```sh
cargo build --release --locked -p gantry -p gantry-bar
cargo test --workspace --locked
```

## License

[MIT](LICENSE)
