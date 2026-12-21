# niri media-key bindings for trollshell

Wires the laptop's `XF86Audio*` and `XF86MonBrightness*` keys to volume,
brightness, and media-transport actions, with the OSD picking up the
resulting state changes automatically (see task #30 for the OSD widget,
task #8 for the event-driven pipewire service, and the brightness service's
sysfs `inotify` watch).

niri delegates keybinds to external commands via its `spawn` action, so
these bindings shell out to `wpctl` (wireplumber), `brightnessctl`, and
`playerctl`. trollshell does not need a custom CLI helper — its services
listen on `pactl subscribe` and the backlight sysfs path, so external
mutations show up in the bar and OSD without further wiring.

## Volume ceiling

**Keep the `-l 1.5` on the raise-volume bind.** `wpctl` and PipeWire put no
upper limit on a sink's volume, so a `wpctl set-volume … 5%+` without `-l`
keeps going for as long as the key is held. One such bind reached about
45000 %, and the laptop's audio stayed broken until a CMOS reset (#1668).

trollshell can't catch this for you. The keys never pass through the shell:
niri runs `wpctl` directly. The shell only bounds the volume it writes itself
(the drawer slider, the bar chip's scroll and plugin effects). And no nix
module generates these binds, so whatever you copy into `config.kdl` is the
only guard there is. If you write your own raise bind, or adapt one from
another config, give it a `-l` too.

## Required packages

- `wireplumber` — provides `wpctl`, the volume / mute control used here.
  Most pipewire desktops already pull this in.
- `brightnessctl` — backlight control via sysfs (no root / no logind dance
  needed once the user is in the `video` group, or the udev rule from the
  package is installed).
- `playerctl` — MPRIS client for play/pause/next/prev across players
  (mpv, Firefox, Spotify, etc.).
- `hytte-plugin-niri-layouts` — this repo's own column-layout binary (#1019),
  used by the three `Mod+Shift+{E,G,S}` binds. It ships in this flake as
  `packages.hytte-plugin-niri-layouts`; the same binary is also the bar chip,
  so if you already run it as a plugin (`programs.trollshell.plugins`) the
  bind path needs it on `PATH` as well — the plugin launcher runs it from the
  nix store, which is not the same thing. `nix profile install` it, or add it
  to `home.packages`. Passing it `apply <layout>` makes it a one-shot: it
  talks to `$NIRI_SOCKET` directly, so the binds work with trollshell stopped.
- `trollshell-agent-window` — the per-agent companion window (#950), used by
  the commented-out `Mod+Alt+A` bind (#1306). It ships as
  `packages.trollshell-agent-window` and is installed for you by
  `programs.trollshell.agentWindow.enable`, which defaults on once a
  `plugins.agents` entry exists. `--open-all` makes it a one-shot, the same
  way `apply` does for the layouts binary above: it reads hyperhive's
  `host.sock` and `$NIRI_SOCKET` itself, so the bind works with trollshell
  stopped — what it needs running is the **hive**, not the shell.

Install on Arch:

```sh
sudo pacman -S wireplumber brightnessctl playerctl
```

If `playerctl` is missing the play/next/prev keys silently no-op (niri
still fires the spawn, the binary just doesn't exist). Same for the others.

## Install the bindings

niri does **not** support an `include` directive, so the snippet at
`etc/niri/binds.kdl` has to be merged into your config by hand. Two cases:

### You don't have a `binds { }` block yet

Open `~/.config/niri/config.kdl` and paste the entire `binds { … }` block
from `etc/niri/binds.kdl` near the top of the file. Reload niri (it picks
up config changes automatically; otherwise `niri msg action reload-config`).

### You already have a `binds { }` block

Copy every binding line (everything between `binds {` and the closing `}`)
into your existing `binds { }` block. Don't nest `binds` inside `binds` —
niri parses one block per name.

A quick way to view the bindings without leaving the repo:

```sh
cat etc/niri/binds.kdl
```

Then paste the inner lines.

## Verification

1. Press `XF86AudioRaiseVolume` (often `Fn+F3` on a laptop). The trollshell
   OSD should pop up showing the new volume level. Hold the key to confirm
   it ramps — niri auto-repeats spawn binds by default.

2. Confirm the actual sink moved:

   ```sh
   wpctl get-volume @DEFAULT_AUDIO_SINK@
   # e.g. Volume: 0.55
   ```

3. Press `XF86AudioMute`. The OSD should show the muted icon, and the
   volume chip in the bar should pick up the mute state. Press again to
   unmute.

4. Press `XF86MonBrightnessUp` / `Down`. The OSD should reflect the new
   brightness; `cat /sys/class/backlight/*/brightness` should match.

5. Start a player (`mpv some.mp3` is enough). `XF86AudioPlay` toggles
   pause; `XF86AudioNext` / `Prev` move tracks. The MPRIS bar widget
   updates in lockstep.

6. Lock the screen (`loginctl lock-session` or the trollshell bar Power button).
   The media-transport keys and mute keys should still work; volume and
   brightness keys should not — that's the `allow-when-locked=true` split.

If the OSD doesn't appear but `wpctl get-volume` reports a change, the
issue is in the OSD widget, not these bindings — check task #30's wiring.

## Niri version notes

- Niri auto-repeats spawn binds by default — no explicit `repeat=true` is
  needed (and no such keyword exists). To DISABLE auto-repeat on a specific
  bind (rare; not used here), use `repeat=false` — that keyword landed in
  niri ≥ 0.1.8.
- `allow-when-locked=true` requires niri ≥ 0.1.5. On older niri the binding
  is parsed but the keyword is treated as a single-fire binding that simply
  does not fire while the screen-lock client holds focus — i.e. the keys
  won't work from the lock screen, but nothing else breaks.
- `cooldown-ms=N` is also available on recent niri if you find a flaky media
  key double-triggers; not used in the shipped snippet.

If your niri is older than the above and the parser rejects the keywords
outright, drop them from the affected lines and re-load.

## Tuning

- The 5 % step on volume / brightness is conservative; bump to `10%+` if
  your hardware buttons feel sluggish.
- `wpctl set-volume … -l 1.5` caps the boost at 150 %. Lower it (e.g.
  `-l 1.0`) to forbid any boost above 100 %. Don't remove it: see
  [Volume ceiling](#volume-ceiling).
- For multi-MPRIS setups where `playerctl` picks the wrong player, add
  `--player=mpv,firefox,spotify` (priority order) to the playerctl spawns.

## What this does NOT do

- It does NOT call into trollshell over D-Bus. Volume / brightness state is
  read back via `pactl subscribe` (pipewire service) and sysfs `inotify`
  (brightness service); those are the existing event paths and the OSD
  hooks off them. A custom IPC channel was considered and rejected
  — `wpctl` and `brightnessctl` already do the right thing.
- It does NOT bind a power-menu shortcut (lock / logout / suspend / reboot /
  shutdown). Those actions live on a drawer page (`panel_power_menu` in
  `trollshell/src/panels/power_menu.rs`); reaching it from a keybind no
  longer needs new IPC — `trollshell/src/commands.rs` already registers
  `open-page`, `power-menu`, `toggle-sidebar`, `toggle-sidebar-right`, and
  `toggle-recording` as `org.gtk.Actions` on the shell's existing session-bus
  name (#219):

  ```sh
  busctl --user call mov.vibec0re.trollshell /mov/vibec0re/trollshell \
      org.gtk.Actions Activate 'sava{sv}' power-menu 0 0
  ```

  Whether/how to actually bind this in `binds.kdl` is left to the deployer —
  this file mirrors Annika's personal chords, and which key (if any) maps to
  which verb is a preference call, not something this doc should default.
  `binds.kdl` carries a **commented-out** pair for the two sidebar verbs as a
  starting point.

- It does NOT bind the keyboard-backlight keys (`XF86KbdBrightnessUp/Down`).
  Those typically don't have a sysfs uniformity story; add them by hand if
  your hardware exposes them and you want them.
- It does NOT handle the airplane-mode key (`XF86RFKill`). That's a
  rfkill / NetworkManager concern, not media.
- It does NOT ship a complete niri `config.kdl`. Only the `binds { }`
  fragment relevant to media keys lives here; the rest of niri configuration
  (layout, output, input) is the user's call.

## The two sidebars (#1158/#1160)

`toggle-sidebar` flips the **left** sidebar (calendar, tasks, and the
`SidebarLead` / `SidebarTop` / `SidebarBottom` plugin regions). It also has a
bar chip, so the keybind is a convenience.

`toggle-sidebar-right` flips the **right** one — the mirror added in #1158,
anchored `Right + Top + Bottom` and holding nothing but the three
`SidebarRight*` plugin regions. It has **no** bar chip, so this verb (or `Esc`
once the surface has keyboard focus) is the only way to reach it:

```sh
busctl --user call mov.vibec0re.trollshell /mov/vibec0re/trollshell \
    org.gtk.Actions Activate 'sava{sv}' toggle-sidebar-right 0 0
```

`binds.kdl` ships both as commented-out `Mod+A` / `Mod+Shift+A` lines; pick your
own chords and uncomment. Two things are worth knowing before you bind it:

- The right sidebar is **hidden entirely while empty**. Until a plugin is
  launched with `HYTTE_PLUGIN_MOUNT=SidebarRightLead` (or `…RightTop` /
  `…RightBottom` — #1161 turns that into a checked
  `programs.trollshell.plugins.<id>.mount` option), its layer surface is never
  mapped at all, and `toggle-sidebar-right` does nothing but write one `debug!`
  line. That is the design, not a broken bind — check with
  `RUST_LOG=trollshell=debug`.
- Both verbs target **niri's focused output**, so on a multi-monitor setup the
  chord opens the sidebar on the screen you are looking at and leaves the
  others alone.

Both surfaces take their own layer-shell namespace, so a niri `layer-rule` can
address one without the other: `hytte-sidebar-<connector>` for the left and
`hytte-sidebar-right-<connector>` for the right.

## Every agent's window at once (#1306)

The agents card's grid button — and the commented-out `Mod+Alt+A` bind in
`binds.kdl` — both run one command:

```sh
trollshell-agent-window --open-all
```

It asks the hive which agents are **running** (only those: a stopped, failed
or paused agent has no live terminal to show), asks niri for the empty
unnamed workspace at the bottom of the focused output, focuses it, and opens
one companion window per agent there. niri's scrolling layout tiles them as
columns, and trollshell's own Workspaces page shows the result as an
**ephemeral** card for as long as the windows are up — nothing here names the
workspace, writes a window rule or saves a stack.

Three things worth knowing before you bind it:

- **Press it again and nothing doubles — and no new workspace is taken.**
  Each window is its own `GApplication` id
  (`mov.vibec0re.trollshell.AgentWindow.<agent>`), and the run reads that id
  back off `niri msg -j windows` to see which agents already have one. With
  every running agent's window open there is nothing to place, so it picks
  **no** workspace and sends **no** focus: each launch is simply a present of
  the window that exists, _where it is_. (Without that rule a second press
  would focus the trailing spare — the now-empty workspace _below_ the one
  holding your windows — before presenting anything.) What it does _not_ do
  is gather: a window you had already moved elsewhere is presented where it
  is, not dragged onto the new workspace.
- **A mixed press places only what is missing.** Start one agent after the
  first press and the next press focuses a fresh workspace and opens the new
  window there, leaving the windows that were already open alone — presenting
  one of those mid-run would move the focus out from under the launch that
  follows, which is the scatter the whole "focus first, then launch" order
  exists to prevent.
- **No hive, no windows.** With `host.sock` unreachable it says so
  (`journalctl --user -t trollshell-agent-window`, or the terminal you ran it
  from — the log lines go to stdout, only the usage line is on stderr) and
  exits non-zero. Nothing running at all is _not_ an error — one line,
  exit 0.
- **niri is optional to the launch.** If `$NIRI_SOCKET` cannot be reached, or
  the focused output has no empty workspace to take, the windows still open —
  on whatever workspace is current — with one warning saying which of the two
  happened.

The windows it starts are transient `systemd-run --user` units named
`trollshell-launch-agent-window-<agent>-…` inside `trollshell-launch.slice`,
the same slice a pill click's window lands in, so
`systemctl --user stop trollshell-launch.slice` still closes everything
trollshell has launched on your behalf.

## Frame struts

trollshell's frame overlay (added in 2026-05-06) draws a dark gradient
border around the workspace and rounds the inner corners. For the
border to align with niri's tiling area, niri needs matching struts on
the left, right, and bottom — top is already reserved by the bar's
exclusive zone.

The snippet at `etc/niri/frame.kdl` defines those struts. niri does
**not** support `include`, so the snippet has to be merged into your
config by hand. Two cases:

### You don't have a `layout { }` block yet

Open `~/.config/niri/config.kdl` and paste the entire `layout { … }`
block from `etc/niri/frame.kdl` near the top of the file (or anywhere
at the top level). Reload niri (it picks up config changes
automatically; otherwise `niri msg action reload-config`).

### You already have a `layout { }` block

Copy only the `struts { … }` sub-block into your existing `layout { }`.
If you already have a `struts { }` block of your own, merge values: any
existing inset on left / right / bottom should be the larger of the two,
or 8 to match the frame.

### Verification

1. Restart trollshell (or wait for auto-reload). The bar should be a
   flush full-width strip at top, with an 8px dark border on the left,
   right, and bottom of the workspace and rounded corners on all four
   sides of the cutout.
2. Open a window and snap it into a corner. The window's edge should
   stop 8px inside the screen edge (struts working) and the visible
   corner should appear rounded (frame overlay working).
3. If the window touches the screen edge, the strut isn't in effect —
   re-check the merged `layout { }` block.

### Tuning

Both numbers (frame thickness in trollshell, struts in niri) MUST match.
If you change one, change the other:

- niri: `etc/niri/frame.kdl` → `struts { left N; right N; bottom N }`
- trollshell: `trollshell/src/overlays/frame.rs::FRAME_THICKNESS`
