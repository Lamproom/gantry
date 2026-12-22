#!/usr/bin/env python3
"""Writes docs/assets/hero.svg: Gantry's animated README hero.

A 16 second loop on Lamproom's canonical Tuesday afternoon desk using
dot-files' docs/bar/herokit. Starts on the left/center of the 38 px floating
Gantry bar (launcher, scrolling-tape workspaces with AppShape glyphs, window
title, Tannoy EQ + cover + progress underline, and the lamps pill coming alive
with Switchyard's 3-aspect signal and step bars, Roundhouse's concentric gauge
rings, Waybill's decision count, Signal Box's pulsing grant ring, and
Logbook's red 5-bar VU meter + active workspace mic pip). Then pans right
across Points' inline fader, Coupler's battery gauge and warm Kelvin key-light
dot, the quiet-drawer chevron opening to reveal and promote Layover, Timetable's
day-strip ribbon turning amber then red, and the native SNI tray.

    python3 docs/assets/hero.py
"""

import os
import sys
from pathlib import Path

sys.dont_write_bytecode = True  # leave no __pycache__ in dot-files
if "herokit" not in sys.modules:  # dot-files' build.py has it loaded already
    sys.path[:0] = [p for p in [os.environ.get("HEROKIT") or os.path.expanduser("~/Sites/herokit"), os.path.join(os.environ.get("DOT_FILES", os.path.expanduser("~/Sites/dot-files")), "docs/bar")] if os.path.isdir(p)]
import herokit as kit  # noqa: E402
from svgkit import BOLD, DIM, FG, FROST, GO, REG, at, visible_points  # noqa: E402

T = 16.0
STILL = 4.6  # reduced motion: active left/center micro-instruments + Logbook pip

ALT = (
    "A dark Hyprland desktop under a floating 38 px Gantry bar of frosted Nord pills, with Neovide open on "
    "~/Sites/gantry and a kitty terminal showing gantry status with 16 supervised lamp processes. On the left, "
    "scrolling-tape workspaces display AppShape icons beside Tannoy's animated 3-bar equalizer, rounded cover art, "
    "and continuous progress underline. In the lamps pill, Switchyard switches to pulsing amber with three step "
    "bars, Roundhouse's three concentric gauge rings turn red, Waybill turns amber for an open decision, Signal Box's "
    "draining grant ring pulses amber, and Logbook's 5-bar VU meter turns red while lighting a matching mic pip on "
    "workspace 4. The view pans right to Points' inline volume fader moving to the headset, Coupler's battery gauge "
    "turning amber with a warm yellow Kelvin dot for the key lights, the desk chevron expanding Gantry's native "
    "quiet drawer to reveal Layover, Daypress, Concourse, and Power, Layover promoting out into the bar in red "
    "with 1h, and Timetable's clock and day-strip ribbon turning amber then red beside the Steam and tray icons."
)

# Timeline beats (every module returns to its starting state before T).
SW_BUILD = 1.0
RH_ACT = 1.7
WB_NEEDS = 2.4
BR_ASK = 3.1
LB_REC = 3.8

PAN_RIGHT = 5.8
RESET_LEFT = 6.2
PT_HEAD = 6.9
CP_LIT = 7.6
CLICK_CHEVRON = 8.8
CLICK_HOLD = 10.2
TT_SOON = 11.4
TT_NOW = 12.6
CLOSE_DESK = 13.7
PAN_BACK = 14.3

hero = kit.Hero(
    T,
    STILL,
    ALT,
    made_by="docs/assets/hero.py with dot-files' docs/bar/herokit",
    changes={
        "custom/tannoy": [(0.0, "playing"), (PAN_RIGHT, "stopped"), (PAN_BACK + 0.1, "playing")],
        "custom/switchyard": [(SW_BUILD, "building"), (RESET_LEFT, "idle")],
        "custom/roundhouse": [(RH_ACT, "act"), (RESET_LEFT, "calm")],
        "custom/waybill": [(WB_NEEDS, "needs"), (RESET_LEFT, "calm")],
        "custom/broker": [(BR_ASK, "asking"), (RESET_LEFT, "live")],
        "custom/logbook": [(LB_REC, "recording"), (RESET_LEFT, "off")],
        "custom/points": [(PT_HEAD, "headset"), (PAN_BACK, "speakers")],
        "custom/coupler": [(CP_LIT, "headset-lit"), (PAN_BACK, "ok")],
        "group/desk-drawer": [(CLICK_CHEVRON, "open"), (CLICK_HOLD, "closed")],
        "custom/layover": [(CLICK_HOLD, "held"), (CLOSE_DESK, "armed")],
        "custom/timetable": [(TT_SOON, "soon"), (TT_NOW, "now"), (PAN_BACK, "upcoming")],
    },
)

# Left view spans the gap after launcher (53.6) to the gap between lamps (1207.1) and audio (1213.1).
V_LEFT_X, V_LEFT_W = 53.6, 1156.5
V_LEFT = kit.View(V_LEFT_X, 1080.0 - V_LEFT_W * kit.CANVAS_H / kit.CANVAS_W, V_LEFT_W)
# Right view spans 720..1920 (tannoy stopped), keeping all right-side pills whole even when desk opens.
V_RIGHT = kit.View(720.0, 1080.0 - kit.CANVAS_H, kit.CANVAS_W)
hero.view(V_LEFT, 0.0)
hero.view(V_RIGHT, PAN_RIGHT)
hero.view(V_LEFT, PAN_BACK)

# Desktop windows: Neovide (left) and kitty (right).
svg = hero.svg
NX, NY, NW, NH = 72, 520, 620, 440
hero.window(NX, NY, NW, NH, "neovide \u00b7 ~/Sites/gantry")
code_lines = [
    ("// crates/gantry-bar/src/lamp_view.rs", DIM),
    ("fn instrument_width(id: &str, f: Option<&LampFrame>) -> i32 {", FG),
    ('    match id {', FG),
    ('        "roundhouse" => 30,', FROST),
    ('        "switchyard" => if building { 38 } else { 20 },', FROST),
    ('        "broker"     => 24,', FROST),
    ('        "logbook"    => if active { 28 } else { 0 },', FROST),
    ('        "tender"     => 30,', FROST),
    ('        "points"     => 34,', FROST),
    ('        "coupler"    => if lights_on { 38 } else { 28 },', FROST),
    ('        _            => 0,', DIM),
    ("    }", FG),
    ("}", FG),
]
for i, (line, col) in enumerate(code_lines):
    svg.text(NX + 20, NY + 64 + i * 26, line, 14, col)

TX, TY, TW, TH = 760, 520, 1080, 440
hero.window(TX, TY, TW, TH, "kitty \u00b7 ~/Sites/gantry")
term_lines = [
    ("$ gantry status", FROST),
    ("gantry 0.1.1 (pid 87034, theme=nord, visible=true)", FG),
    ("monitors: DP-2, DP-3", DIM),
    ("lamps   : 16 procs (163.3 MiB RSS, 0 restarts)", GO),
    ("  roundhouse  pid=87062   rss= 4.6M  quiet=false  latency=10us", FG),
    ("  switchyard  pid=87082   rss= 6.4M  quiet=false  latency=5us", FG),
    ("  broker      pid=87050   rss=69.1M  quiet=false  latency=11us", FG),
    ("  points      pid=87064   rss= 3.7M  quiet=false  latency=9us", FG),
    ("  coupler     pid=87059   rss= 3.9M  quiet=false  latency=5us", FG),
    ("  layover     pid=87056   rss= 5.0M  quiet=true   latency=4us", DIM),
    ("  daypress    pid=87054   rss= 5.8M  quiet=true   latency=4us", DIM),
    ("  concourse   pid=87049   rss= 3.5M  quiet=true   latency=7us", DIM),
]
for i, (line, col) in enumerate(term_lines):
    svg.text(TX + 22, TY + 64 + i * 28, line, 15, col)

# Subtle caption pills anchored in screen space via hero.over? Wait: hero.over is in desk coords,
# so draw captions in each view's desk coordinates right above the windows.
def desk_caption(view: kit.View, spans: list[tuple[float, float]], label: str, text: str):
    scale = view.w / kit.CANVAS_W
    fs = 15 * scale
    lbl = f"{label}  "
    w = BOLD.width(lbl, fs) + REG.width(text, fs) + 34 * scale
    h = 34 * scale
    x0 = view.x + (view.w - w) / 2
    y0 = view.y + 18 * scale
    name = svg.keyframes("opacity", visible_points(spans, fade=0.2, loop=T))
    op = 1 if at(spans, STILL) else 0
    svg.add(f'<g class="a" style="animation-name:{name}" opacity="{op}">')
    svg.add(f'<rect x="{x0:.1f}" y="{y0:.1f}" width="{w:.1f}" height="{h:.1f}" rx="{h / 2:.1f}" fill="#101216" stroke="#3b4048"/>')
    svg.text(x0 + 17 * scale, y0 + h * 0.65, lbl, fs, FROST, 700)
    svg.text(x0 + 17 * scale + BOLD.width(lbl, fs), y0 + h * 0.65, text, fs, FG)
    svg.add("</g>")


desk_caption(V_LEFT, [(0.2, 2.2)], "Gantry", "38 px frosted pills, scrolling-tape workspaces and Tannoy EQ")
desk_caption(V_LEFT, [(2.4, 5.4)], "Micro-instruments", "3-aspect signal, 3-ring gauge, grant pie and red VU + WS mic pip")
desk_caption(V_RIGHT, [(6.6, 8.6)], "Audio & lights", "inline Points fader, Coupler battery and warm Kelvin dot")
desk_caption(V_RIGHT, [(9.0, 11.2)], "Quiet drawer", "native revealer promotion with zero lamp.sh wrappers")
desk_caption(V_RIGHT, [(11.4, 13.8)], "Timetable", "micro day-strip ribbon turning amber then red to join")

hero.click(CLICK_CHEVRON, "custom/desk-handle")
hero.hover(CLICK_HOLD - 0.1, "custom/layover")
hero.rest = hero.to_canvas((NX + 360, NY + 220), 0.0)

out = hero.render()
Path(__file__).with_name("hero.svg").write_text(out, encoding="utf-8")
print(f"wrote hero.svg ({len(out) // 1024} KB)")
