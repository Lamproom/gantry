# Gantry

Gantry is Lamproom's GTK4 layer-shell bar host (`LR-19`). It keeps every
Lamproom app Waybar-compatible while replacing Waybar's process duplication,
cursor-guessed drawer anchoring, shell wrappers and stepped CSS with one host.

## Crates

- `bar-anchor`: shared Lamproom crate for compositor anchoring, exact click-rect
  handoff (`bar_anchor::handoff`), drawer coordination, palette tokens and
  spring motion.
- `gantry-core`: pure models with no UI (`config`, `protocol`, `theme`,
  `discover`, `overflow`, `workspace`, `spring`, `anchor`, `ipc`).
- `gantry`: single-exec lamp runner library and CLI (`run`, `init`, `doctor`,
  `status`, `reload`, `theme`, `toggle`, `shoot`).
- `gantry-bar`: multi-monitor GTK4 layer-shell host with native quiet-lamp
  promotion, exact `bar-anchor` handoff, control socket and `--shoot` mode.

## Build and test

Always run cargo under `lowprio` on FROSTYARCH:

    lowprio cargo build --workspace --locked
    lowprio cargo test --workspace --locked
    lowprio cargo clippy --workspace --all-targets --locked -- -D warnings
    cargo fmt --all -- --check

## Isolation

Never replace or collide with a running desktop bar during development. Set
`GANTRY_RUNTIME_DIR=/tmp/gantry-dev` and verify visually via Broadway:

    gtk4-broadwayd :11 &
    GDK_BACKEND=broadway BROADWAY_DISPLAY=:11 GANTRY_RUNTIME_DIR=/tmp/gantry-dev \
      target/debug/gantry-bar --shoot /tmp/gantry-dev/bar.png --demo --theme nord

## Waybar compatibility

Every Lamproom lamp continues emitting standard Waybar JSON. Optional Gantry
fields (`progress`, `ring`, `rings`, `psi`, `aspect`, `steps`, `places`,
`grants`, `asking`, `levels`, `marks`, `tanks`, `locked`, `vol`, `bat`,
`kelvin`, `strip`) unlock micro-instrument rendering without breaking Waybar.
Do not add `docs/assets/suite.toml` until desktop cutover (Waybill task T12),
because `dot-files` pre-commit checks every sibling `suite.toml`.
