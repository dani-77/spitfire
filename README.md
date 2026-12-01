<p align="center"><img src="assets/logo/spitfire-wc-icon-192.png" width="96" alt="spitfire logo"></p>

<h1 align="center">spitfire</h1>

<p align="center">A tiling Wayland compositor for Linux, in the spirit of <a href="https://dwm.suckless.org/">dwm</a> —
one config file, reloadable without ever restarting your session.</p>

---

spitfire is a window manager/compositor for Wayland. If you've used **dwm**, the master-
stack tiling and the "one config file, no menus" philosophy will feel immediately
familiar — the difference is the config file is **Lua**, not something you recompile,
so changing a keybinding or a color takes a save and a keypress, not a rebuild.

It doesn't come bundled with a bar, launcher, or wallpaper app — you either use the
small bar built into spitfire itself, or point it at whatever you already like
(waybar, eww, your own Quickshell shell, ...). Either way, spitfire itself is just
the window manager.

## Features

- **Five layouts**, switchable per workspace at any time: `tile` (master-stack, like
  dwm), `floating`, `fibonacci` (spiral split), `monocle` (one window at a time,
  full-screen), and `scroller` — niri's scrolling "paper" layout: every window a
  full-height column on a strip that scrolls to keep the focused one in view, new
  windows opening right after the focused one. `spitfire.window.cycle_width()` steps a
  column through `spitfire.scroller.widths` (niri's Mod+R),
  `spitfire.window.maximize_column()` toggles it between full width and its previous
  width (niri's Mod+F), and
  `spitfire.scroller.default_width` sets a new column's width. Every workspace starts in
  `spitfire.layout.default` (`"tile"` unless set; `"paper"` for a niri-like desktop).
- **One config file** (`~/.config/spitfire/config.lua`) — keybindings, colors, gaps,
  keyboard layout, autostart apps, all in one place, reloaded live with a keypress. A
  mistake in it never goes unnoticed: spitfire shows the error and its line at the top
  of the screen (and sends it as a notification), starting with defaults or keeping
  the previous config, and says so again once it loads. A setting spitfire doesn't know
  — a typo such as `spitfire.anim.enabeld` — gets an orange warning naming it, since
  Lua itself would just accept it and nothing would change.
- **Dynamic workspaces** — there's no fixed number to set up in advance; asking to jump
  to workspace 7 just creates it. Cycle relative to whichever one you're on with
  `spitfire.workspace.next()`/`.prev()` (capped at `spitfire.workspace.max`, default 9,
  so a repeated swipe doesn't just keep going), or pin an app to always open on a given
  one with `spitfire.rule({ app_id = "...", workspace = n })`.
- **Workspace overview** — browse scaled previews with the keyboard or mouse
  and drag windows between workspaces.
- **Built-in status bar** — the example config enables the workspace list, active
  layout, CPU/RAM, battery, network, clock and date. Set `spitfire.bar.enable` to
  `false` in the example config to use your own bar.
- **Window borders and gaps**, colored however you like (`#RRGGBBAA` for a
  translucent border) — with optional rounded corners, which clip the window's own
  content too, so no square corner shows outside the border.
- **Drop shadows** — soft shadows behind windows (focused, unfocused and floating ones
  can differ) and, by namespace, under layer-shell panels and popups, via
  `spitfire.shadow`.
- **Blur-behind for translucent windows** — a terminal with real opacity set
  (alacritty's `window.opacity`, kitty's `background_opacity`, foot's `alpha`) shows a
  frosted-glass blur of whatever's behind it instead of the sharp original, via
  `spitfire.rule({ app_id = "...", blur = true })` and one global strength knob,
  `spitfire.blur = { radius = n }`. To see through a translucent terminal without
  blur, as other compositors show it, use `spitfire.rule({ app_id = "...", backdrop =
  false })` instead. Panels and popups (layer-shell clients such as
  a Quickshell shell) can ask for frosted glass behind them through
  `ext-background-effect-v1`; they get the wallpaper blurred, cached so it costs
  nothing while the screen is idle.
- **Docks and taskbars work** — `wlr-foreign-toplevel-management` lets them list every
  window, focus it (switching workspace if needed), minimize, restore and close it;
  `spitfirectl list-windows` lists every window as JSON, and `spitfirectl overview`
  toggles the overview. [pmMac](https://github.com/d77void/pmMac) runs on spitfire
  this way.
- **Window animations** — a quick scale-in ("pop") when a window opens, a smooth tween
  whenever the tiling layout moves or resizes it, and a slide when you switch
  workspaces. Configurable via `spitfire.anim` in `config.lua`.
- **Focus-follows-mouse**, opt-in — hover a window to focus it, no click needed.
  Doesn't raise/reorder on hover (that stays click-only), and hovering empty space
  leaves focus where it was. Off by default; turn it on with
  `spitfire.focus_follows_mouse = true`.
- **Touchpad gestures** — bind 3-/4-finger swipes (left/right/up/down) to any action via
  `spitfire.gesture` in `config.lua`: switch workspace, cycle layout, toggle a
  scratchpad, whatever a keybinding could do.
- **Hotkey overlay**, niri-style — give a binding a title,
  `spitfire.bind("Mod4", "t", fn, "Open a terminal")`, and `spitfire.hotkeys()` (bind
  it to Mod4+Shift+slash, as niri does) lists every titled binding in a panel in the
  middle of the screen; any key closes it.
- **Fullscreen on demand** — `spitfire.window.toggle_fullscreen()` puts the focused
  window in or out of fullscreen (niri's Mod+Shift+F), whether or not the app offers it.
- **Quitting asks first** — `spitfire.quit()` and `spitfirectl quit` show "Quit spitfire?
  Enter to confirm, Escape to cancel" at the top of the screen, as niri does;
  `spitfire.quit({ skip_confirmation = true })` and `spitfirectl quit --skip-confirmation`
  quit right away.
- **Built-in screenshots** — `spitfirectl screenshot screen | window | region`
  captures the output, the focused window, or a region you drag on a dimmed screen
  (Enter takes it, Escape cancels), saves a PNG in the Screenshots folder of your
  pictures folder (`XDG_PICTURES_DIR`, so localized), copies it to the clipboard, and
  prints the path. `--pointer` keeps the cursor in, `--path` picks the file. No grim,
  slurp or wl-copy needed.
- **Screenshots and screen-sharing** — both `wlr-screencopy-unstable-v1` (`grim` and
  friends) and the newer `ext-image-copy-capture-v1` are supported, so screen-sharing tools
  pick spitfire up automatically. Mark a window to stay off any capture entirely
  (screenshots, screen-share, recording) while remaining fully visible to you, with
  `spitfire.rule({ hide_from_capture = true })`.
- **Night light** — `wlr-gamma-control-unstable-v1` lets `wlsunset`, `gammastep` or
  `wl-gammarelay` warm up the screen's colors in the evening. spitfire sets each
  monitor's gamma on the native (DRM/KMS) backend and goes back to neutral when the
  tool quits (and when a session starts, so a previous one's night light never sticks); a nested window has no gamma to set, so there it reports no support.
- **Session environment** — `spitfire.environment = { QT_QPA_PLATFORMTHEME = "gtk3" }`
  sets variables on spitfire itself, so every app it starts inherits them (niri's
  `environment {}`); D-Bus-activated apps get them too.
- **Per-monitor settings**, niri-style — `spitfire.outputs = { ["eDP-1"] = { mode =
  "1920x1080@60", scale = 1.25, position = { x = 0, y = 0 }, transform = "90" } }` sets
  each monitor's mode, scale, place and rotation by connector name, applied when it
  appears and on every reload. `spitfirectl list-outputs` shows each monitor's
  settings and the modes it offers, and `spitfirectl output eDP-1 scale 1.5` (or
  `mode`, `position`, `transform`) changes one until the next reload.
- **Output scale**, niri-style — set a starting value in `config.lua`, or rescale live
  at any time with `Mod+Shift+P`/`M`.
- **Scratchpad windows** — a single hidden slot for whatever's focused, or a named,
  app-specific one (a drop-down terminal, XMonad/LeftWM-style: same keybind spawns it
  the first time, shows/hides that exact instance every time after).
- **A lock screen that actually works** (`ext-session-lock-v1`) — compatible with
  `swaylock` and any other standard Wayland lock screen.
- **Runs your existing Linux apps**, X11 ones included — through
  [xwayland-satellite](https://github.com/Supreeeme/xwayland-satellite) when it's installed
  (as niri does), so X11 apps such as Steam get their menus and popups right; spitfire's
  built-in XWayland support is the fallback.
- Works as a real login-screen session (via `greetd` and similar) or nested inside
  another desktop session for trying it out first.
- **Desktop integration** — the installed session launcher starts a D-Bus
  session. The included portal configuration selects the GTK backend for general
  requests and the wlroots backend for screenshots and screen sharing when the
  corresponding portal packages are installed.

## Installing

On Arch, install [`spitfire` from the AUR](https://aur.archlinux.org/packages/spitfire).
On Void with the [d77void package repository](https://sourceforge.net/projects/d77void/files/d77void-repo/)
configured, run `sudo xbps-install -S spitfire`. See the
[packaging notes](packaging/README.md) for the recipes.

### Build from source

You'll need a [Rust toolchain](https://rustup.rs/) and development packages:

<details>
<summary><b>Void Linux</b></summary>

```sh
sudo xbps-install -S base-devel wayland-devel libxkbcommon-devel MesaLib-devel \
    libseat-devel libinput-devel libdisplay-info-devel pixman-devel wayland-protocols
```
</details>

<details>
<summary><b>Arch Linux</b></summary>

```sh
sudo pacman -S base-devel wayland libxkbcommon mesa seatd libinput libdisplay-info \
    pixman wayland-protocols
```
</details>

<details>
<summary><b>Debian / Ubuntu</b></summary>

```sh
sudo apt install build-essential pkg-config libwayland-dev libxkbcommon-dev \
    libegl1-mesa-dev libgbm-dev libseat-dev libinput-dev libdisplay-info-dev \
    libpixman-1-dev wayland-protocols
```
</details>

Then clone and install:

```sh
git clone https://github.com/dani-77/spitfire.git
cd spitfire
make
sudo make install
```

`make` builds spitfire in release mode as your user, and `sudo make install` installs the `spitfire`/`spitfirectl` binaries,
an app icon, and a session entry so your login screen (greetd, GDM, SDDM, ...) can offer
**spitfire** as a login option, the same way it already offers GNOME, Hyprland, etc. It
also installs the portal configuration and an example Lua config under
`/usr/share/spitfire/config.lua`. To start the installed session, log out and pick
spitfire from the session list.

To try it out first without logging out — nested inside your current desktop session,
in a window:

```sh
cargo run -p spitfire -- --winit
```

To uninstall later: `sudo make uninstall`.

## Getting started

Spitfire reads `${XDG_CONFIG_HOME:-$HOME/.config}/spitfire/config.lua`.
The shortcuts below come from the example config. With a fresh install, copy
the example shipped with the installed binary:

```sh
config_dir="${XDG_CONFIG_HOME:-$HOME/.config}/spitfire"
mkdir -p "$config_dir"
cp -n /usr/share/spitfire/config.lua "$config_dir/config.lua"
```

When running a build from the checkout, use `examples/config.lua` as the source.

Open it in an editor and change the one line that spawns a terminal (`alacritty` by
default — swap it for whatever terminal you actually have installed), then reload
spitfire (`Mod+Shift+R`, see below) or just log back in.

### Default keybindings

`Mod` is the Super/Windows key by default (`Mod4` in the config) — every single one of
these is just a line in `config.lua`, so rebind anything to anything.

| Keys | Action |
| --- | --- |
| `Mod` + `Return` | Open a terminal |
| `Mod` + `T` / `F` / `M` | Switch layout: tile / fibonacci (spiral) / monocle |
| `Mod` + `Shift` + `Space` | Switch to floating layout |
| `Mod` + `Space` | Cycle through layouts |
| `Mod` + `L` / `H` | Grow / shrink the master area |
| `Mod` + `I` / `D` | More / fewer windows in the master area |
| `Mod` + `1`-`9` | Switch to workspace 1-9 |
| `Mod` + `O` | Toggle the workspace overview |
| `Alt` + `1`-`9` | Move the focused window to workspace 1-9 |
| `Mod` + `Q` | Close the focused window |
| `Mod` + `J` / `K` | Move keyboard focus to the next / previous window |
| `Mod` + `Shift` + `J` / `K` | Swap the focused window with the next / previous window |
| `Mod` + `Shift` + `` ` `` | Toggle the scratchpad: stash the focused window, or bring back whatever's stashed |
| `Mod` + `` ` `` | Toggle a named scratchpad drop-down terminal (spawns it the first time) |
| `Mod` + `Shift` + `Q` | Quit spitfire (ends the session) |
| `Mod` + `Shift` + `R` | Reload `config.lua` — no logout needed |
| `Mod` + `Shift` + `P` / `M` | Scale the output up / down live (see `spitfire.output` below for a starting value instead of always `1.0`) |

### Workspace overview

The overview shows a scaled view of the selected workspace and its neighbours.
Scroll or press Up/Down to browse, press Enter or click a preview to switch,
and press Esc to return to the current workspace. Drag a window onto an
adjacent workspace preview to move it. The window preview follows the pointer
and the destination workspace is highlighted. The example config also binds
an upward four-finger swipe on the native backend.

The overview arrived in v0.8.0. To use it with an existing config, add
these bindings:

```lua
spitfire.bind("Mod4", "o", function() spitfire.workspace.toggle_overview() end)
spitfire.gesture(4, "up", function() spitfire.workspace.toggle_overview() end)
```

## Configuring

Everything lives in `~/.config/spitfire/config.lua`. `examples/config.lua` in this repo
is both the default and a fully-commented reference — the easiest way to learn the
config is to read through it. A few of the things you can set:

```lua
-- Colors and spacing (radius rounds the border's corners; keep width
-- comfortably thick relative to it so it fully covers the window's own
-- square corners — see examples/config.lua for the full explanation)
spitfire.border = { width = 5, active = "#7aa2f7", inactive = "#414868", radius = 12 }
spitfire.gaps = { inner = 20, outer = 10 }

-- Window animations: scale-in ("pop") on open, tween on tiling re-flow, slide
-- on workspace switch. Purely visual — layout, focus, and hit-testing are
-- unaffected. duration is milliseconds; enabled = false (or duration = 0)
-- turns all three off.
spitfire.anim = { enabled = true, duration = 150 }

-- Focus-follows-mouse (sloppy focus), off by default — hovering a window
-- focuses it (no raise/reorder, no click needed); hovering empty space
-- keeps the last focus.
-- spitfire.focus_follows_mouse = true

-- Output scale (niri-style), >= 1.0, default 1.0 — same live rescale
-- Mod+Shift+P/M already does at runtime, just as a starting value
-- spitfire.output = { scale = 1.0 }

-- Keyboard layout (leave unset for the system default)
spitfire.keyboard = {
  layout = "de",  -- or "pt", "fr", whatever setxkbmap would take
  -- How long a key must be held before it starts auto-repeating (ms), and
  -- how fast it repeats after that (repeats/second). Defaults (600/25)
  -- match typical desktop norms — lower repeat_delay if it feels sluggish,
  -- but see doc/README.md before going below ~400: a normal keystroke can
  -- easily hold for 150-200ms, and too tight a delay reads as "keys
  -- repeating randomly".
  repeat_delay = 600,
  repeat_rate = 25,
}

-- Drop shadows (off by default). floating overrides fields for floating
-- windows; layers adds shadows under layer-shell surfaces by namespace.
spitfire.shadow = {
  enable = true, softness = 30, spread = 5, offset = { x = 0, y = 5 },
  color = "#00000070", inactive = "#00000038",
  -- floating = { softness = 55, offset = { x = 0, y = 20 } },
  -- layers = { { namespace = "my-panel", radius = 12 } },
}

-- The built-in bar (enabled in the example config)
spitfire.bar = { enable = true, height = 28 }

-- Whatever you want started with the session — a bar, wallpaper, launcher, etc.
-- (skip this entirely if the built-in bar above is all you need)
spitfire.autostart({
  "swaybg -i ~/wallpaper.png",
})
```

Any change takes effect the moment you save the file and press `Mod+Shift+R` (or run
`spitfirectl reload` from a terminal) — no logout required.

## License

MIT — see [LICENSE](LICENSE). Third-party code this project builds on is credited in
[NOTICE.md](NOTICE.md).

Looking to build or contribute to spitfire itself, rather than just use it? See
[`doc/README.md`](doc/README.md) for the technical/architecture overview.
