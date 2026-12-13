// `lib.rs` re-declares a subset of this module tree (assets, components,
// modal, overlays, panels, plugins, scale, widgets) as a `[lib]` target so
// `tests/*.rs` has something to link against (#674/#732). Adding, removing,
// or renaming a module here — or widening one of the mirrored modules'
// transitive `crate::` closure — can silently drift out of sync with that
// list; see `lib.rs`'s module doc for what it covers and why (#738).
mod assets;
mod commands;
mod companion;
mod components;
mod config;
mod control;
mod fullscreen;
mod launch;
mod modal;
mod overlays;
mod panels;
mod plugin_launcher;
mod plugins;
mod revision;
mod scale;
mod secrets;
#[cfg(test)]
mod test_support;
mod widgets;
mod workspace_stacks;

use std::cell::RefCell;

use clap::{CommandFactory as _, Parser, Subcommand};
use clap_complete::{Shell, generate};
use components::visible_while_occupied::show_while_a_child_is;
use hytte::futures_signals::map_ref;
use hytte::futures_signals::signal::SignalExt;
use hytte::gtk;
use hytte::gtk::{gdk, gio, glib, prelude::*};
use hytte::prelude::*;
use hytte::services::{
    app_usage, bluetooth, bluetooth_audio, brightness, calendar, clipboard, clock, departures,
    display_config, displays, dnd, fullscreen_inhibit, geoclue, idle_notify, mpris, netconn,
    networkd, nightlight, niri, notifications, notifications_mute, pipewire, places,
    power_profiles, recorder, resolved, screensaver, sensors, systemd, tasks, tray, upower, vpn,
    wallpaper, weather, wifi, wifiscan,
};

/// trollshell's argv, driven by `clap` (#1116): `--scan-aps` (the one-shot
/// Wi-Fi-AP dump below) plus a hidden `completions <shell>` subcommand nix's
/// `installShellCompletion` invokes at build time (`nix/package.nix`). Every
/// other invocation — in particular the bare `trollshell` a niri session
/// actually runs (`etc/systemd/user/trollshell.service`'s `ExecStart` takes
/// no arguments) — is unaffected: `Cli::try_parse_from` on an empty argv
/// produces `scan_aps: false, command: None`.
#[derive(Parser, Debug)]
#[command(name = "trollshell", version)]
struct Cli {
    /// One-shot dump of visible Wi-Fi networks as a paste-ready
    /// `ssids = [...]` block for ~/.config/trollshell/places.toml, then exit
    #[arg(long)]
    scan_aps: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Print a shell completion script (invoked by nix's
    /// `installShellCompletion`, not meant for a human to type)
    #[command(hide = true)]
    Completions {
        /// Which shell's script to print
        shell: Shell,
    },
}

/// Render one shell's completion script for [`Cli`]'s `Command` tree. Split
/// from printing so a test can inspect the bytes without capturing stdout.
fn render_completions(shell: Shell) -> String {
    let mut cmd = Cli::command();
    let name = cmd.get_name().to_owned();
    let mut buf: Vec<u8> = Vec::new();
    generate(shell, &mut cmd, name, &mut buf);
    String::from_utf8(buf).expect("clap_complete's generated script is always valid UTF-8")
}

/// clap's own exit code for a usage error is 2; there was no prior CLI error
/// contract for this binary to preserve (any unrecognized flag used to be
/// silently ignored), but the other two binaries this issue touches
/// (`hytte-infobroker`, `hytte-plugin-niri-layouts`) both map misuse to exit
/// 1, so this does too for one consistent convention across the workspace's
/// three argv-parsing binaries. `--help`/`--version` (clap's "display" error
/// kinds) keep their 0.
fn exit_for_parse_error(e: &clap::Error) -> ! {
    let _ = e.print();
    std::process::exit(i32::from(e.exit_code() != 0));
}

/// Default `tracing` level when `RUST_LOG` is unset (#746).
///
/// `tracing_subscriber::fmt::init()`'s own env-unset fallback
/// (`EnvFilter::from_default_env`) is hard-coded to `ERROR`, and no
/// deployment path sets `RUST_LOG` (no `Environment=` line in
/// `etc/systemd/user/trollshell.service`, none injected by `nix/`), so a
/// bare `fmt::init()` silently discards every `warn!`/`info!` in the
/// workspace on every real install — including `config_file::write`'s
/// entire error-reporting strategy, which *is* a `warn!`. `INFO` was chosen
/// over `WARN` after auditing every `info!` call site for hot-path spam:
/// the clock tick, the audio/spectrum push, and the plugin clock pump have
/// zero `tracing::*` calls at any level; the sensors poller
/// (`crates/hytte-services/src/sensors/mod.rs`) logs only at `warn!`, never
/// `info!`, so it needed no `info!` demotion either — nothing in the `info!`
/// set needed demoting to `debug!` to make `INFO` safe.
///
/// That audit covered `info!` only. Raising the floor from `ERROR` to
/// `INFO` also un-mutes `WARN`, which was not swept with the same rigor —
/// worth naming honestly rather than leaving implicit. `sensors/mod.rs`
/// runs an unconditional `loop { … sleep(1s) }`, and several of its
/// per-tick `/proc`-read failure branches (`apply_cpu_load`,
/// `apply_memory`, `apply_network`, the panicked-blocking-task arm) each
/// `warn!` uncapped when this floor was raised (#746) — unlike
/// `hytte_bus::own::log_give_up`, which deliberately rate-caps the same class
/// of repeating-failure signal to one line per 5-minute cooldown. A persistent
/// `/proc` read failure would have logged multiple lines per second,
/// indefinitely. That was fixed separately in `hytte-services` rather than
/// here (#770, #774): the four per-tick `warn!` sites are now rate-capped.
const DEFAULT_LOG_LEVEL: tracing_subscriber::filter::LevelFilter =
    tracing_subscriber::filter::LevelFilter::INFO;

/// Builds the `EnvFilter` that gates the global `tracing` subscriber.
///
/// `rust_log`, when `Some`, is parsed directly as the filter's directive
/// string instead of reading the process's real `RUST_LOG` — this is what
/// lets a test exercise the default-directive and override paths in
/// isolation, without mutating process env (which `unsafe_code = "forbid"`
/// rules out here anyway: `std::env::set_var`/`remove_var` are `unsafe` fns).
/// `main` always passes `None`, so `RUST_LOG` still overrides
/// [`DEFAULT_LOG_LEVEL`] exactly as before — `EnvFilter::Builder::from_env_lossy`
/// is `parse_lossy(env::var("RUST_LOG").unwrap_or_default())` under the hood,
/// so passing the same string through `parse_lossy` directly runs the
/// identical code path for a given `RUST_LOG` value.
fn build_env_filter(rust_log: Option<&str>) -> tracing_subscriber::EnvFilter {
    let builder =
        tracing_subscriber::EnvFilter::builder().with_default_directive(DEFAULT_LOG_LEVEL.into());
    match rust_log {
        Some(dirs) => builder.parse_lossy(dirs),
        None => builder.from_env_lossy(),
    }
}

// The service-registration builder chain + body closure make `main` one long
// flat sequence; registering the control service (#390) tips it past the
// 100-line pedantic limit. Splitting it would only obscure the linear wiring.
#[allow(clippy::too_many_lines)]
fn main() -> hytte::ui::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(e) => exit_for_parse_error(&e),
    };

    // `trollshell completions <shell>`: nix's `installShellCompletion`
    // (`nix/package.nix`) invokes this against the unwrapped workspace
    // binary at build time — never a runtime concern for a real session.
    if let Some(Command::Completions { shell }) = cli.command {
        print!("{}", render_completions(shell));
        return Ok(());
    }

    // `trollshell --scan-aps`: one-shot dump of visible Wi-Fi networks as a
    // paste-ready `ssids = [...]` block for ~/.config/trollshell/places.toml,
    // then exit. Runs before the App, so it needs no Wayland session.
    if cli.scan_aps {
        let aps = wifiscan::scan_aps_blocking();
        if aps.is_empty() {
            // Distinguish "scan failed / NM down" from "genuinely nothing" —
            // a hint to stderr keeps stdout paste-clean.
            eprintln!(
                "trollshell --scan-aps: no Wi-Fi APs visible — is NetworkManager running and Wi-Fi on? (a scan may also just need a retry)"
            );
        }
        print!("{}", wifiscan::format_scan_block(&aps));
        return Ok(());
    }

    tracing_subscriber::fmt()
        .with_env_filter(build_env_filter(None))
        .init();

    // Route panics through `tracing` too, so a crash in a GTK callback or an
    // un-supervised task lands in the journal as a structured record next to
    // the log lines that led to it, instead of as a bare stderr line (#654).
    // Must come *after* the subscriber above — an event emitted before one
    // exists goes nowhere — and it belongs here rather than in the library:
    // the panic hook is process-global, so installing it is the binary's call.
    // It chains to the previous hook, so the default backtrace still prints.
    hytte::reactive::install_panic_hook();

    // The plugin host remembers a plugin's settings form only while
    // `plugins.json` declares it or it is connected; the launcher is what
    // reads that file, and it lives here in the binary rather than in the
    // library the host is also compiled into. Before `App::new`, so the
    // reader is in place before the first plugin can register.
    plugins::settings::read_declared_with(|| Box::pin(plugin_launcher::declared_ids()));

    App::new("mov.vibec0re.trollshell")
        // The config-file layering's first live subsystem (#869, phase 1 of
        // #866): `core-leds.toml` dresses the Stats drawer's per-core LED
        // panel, layered nix-base → overlay → documented default. The four
        // `TROLLSHELL_CORE_LEDS_*` variables that used to carry these knobs
        // are gone (#1041 step 3) — a still-set one now warns once and does
        // nothing. Polls its layers' mtimes, so an edit re-skins the panel
        // with the shell up.
        .with(config::core_leds::service())
        // The workspace stacks (#1071 phase 2): `workspaces.toml` layered the
        // same way, polled the same way, and republished into the Workspaces
        // drawer page — which is also how the page picks up its own Save.
        .with(config::workspaces::service())
        .with(clock::service())
        .with(wifiscan::service())
        // wifiscan + geoclue feed `places` (the location resolver); `places`
        // must precede departures + weather, which read its shared handles in
        // their start() to wire re-fetch-on-place-change.
        .with(geoclue::service())
        .with(places::service())
        .with(departures::service())
        .with(weather::service())
        .with(niri::service())
        // Screen recording (#403): drives an external wf-recorder, exposes
        // idle/recording state + saved-file signal. Sibling of the screenshot
        // flow (niri) and the cast indicator.
        .with(recorder::service())
        .with(upower::service())
        .with(vpn::service())
        .with(pipewire::service())
        .with(networkd::service())
        .with(resolved::service())
        .with(tray::service())
        .with(notifications::service())
        .with(notifications_mute::service())
        .with(dnd::service())
        .with(mpris::service())
        .with(netconn::service())
        .with(bluetooth::service())
        .with(bluetooth_audio::service())
        .with(brightness::service())
        .with(sensors::service())
        .with(app_usage::service())
        .with(wifi::service())
        .with(power_profiles::service())
        .with(screensaver::service())
        // Native ext-idle-notify-v1 idle manager (#204): owns the idle timeline
        // in-process — dim@240 / lock@300 / suspend@600 + before-sleep relock,
        // each gated on logind inhibitors. Replaces swayidle.
        .with(idle_notify::service())
        // Fullscreen auto-inhibit (#404): holds a logind idle inhibitor while a
        // window is genuinely fullscreen (movie/game/presentation), so the idle
        // manager above skips dim/lock/suspend. Fed the per-output fullscreen
        // signal by `fullscreen::install` in the monitors loop below; policy
        // toggle ("Keep awake when fullscreen") lives in the Power panel.
        .with(fullscreen_inhibit::service())
        .with(systemd::service())
        .with(wallpaper::service())
        // Night-light (color temperature): toggles a zero-state wlsunset user
        // unit — sits by wallpaper as an appearance concern (Appearance panel).
        .with(nightlight::service())
        .with(displays::service())
        // Serve `org.gnome.Mutter.DisplayConfig` over niri-ipc (#393) so
        // gnome-control-center's own Display panel drives niri outputs
        // unmodified ("compatmaxx", decided on #381). Owns the well-known name
        // on the session bus; reads/writes output state via niri-ipc — see
        // display_config.rs.
        .with(display_config::service())
        .with(clipboard::service())
        .with(calendar::service())
        .with(tasks::service())
        // Out-of-process widget-plugin host transport (#35 PR 2). Listens on a
        // per-user socket; plugins dial in as systemd user units. The GTK-side
        // halves (clock pump, effect broker) are wired via `plugins::install()`
        // below; the sidebar reconciler slots mount in `build_card`.
        .with(plugins::service())
        // External control-center transport (#390): owns the dedicated
        // `mov.vibec0re.trollshell.Control` name + Ping/Version interface — see
        // control.rs (companion app: trollshell-control-center).
        .with(control::service())
        .with_user_style(assets::path("style.css"))
        .run(|app| {
            // GSettings schemas often aren't visible to `cargo run` from the
            // devShell (Nix puts them under share/gsettings-schemas/<pkg>/...,
            // not share/glib-2.0/schemas/). Without the schemas GTK can't
            // read `org.gnome.desktop.interface icon-theme` and falls back
            // to a hicolor-only scan — most Adwaita symbolics render as
            // image-missing because only the subset libadwaita bundles as
            // a gresource is found. Force the theme name so GTK scans
            // adwaita-icon-theme's filesystem Adwaita/ directory directly.
            if let Some(s) = gtk::Settings::default() {
                s.set_gtk_icon_theme_name(Some("Adwaita"));
            }

            // …and teach that theme where the shell's *own* bundled icons live,
            // so they resolve by name and not only by file path (#957). The
            // native chips load theirs with `Image::from_file`; a widget plugin
            // can't — `Node::Icon` names an icon, it never ships pixels — so
            // this is what lets the claude-bridge chip paint `claude-symbolic`.
            // Appended after the theme, so a bundled name can't shadow Adwaita.
            assets::install_icon_search_path();

            // Inject the CSS base `font-size` from Rust so every CSS `em`
            // rides the same scale factor as `scale::scale()` — one knob
            // rescales the whole shell, CSS text and Rust-set sizes together
            // (#135 part 2). Must run after GTK is initialized (a display +
            // gtk::Settings exist here).
            install_scaled_base_font();

            // Register the command surface (GActions on the app's already-owned
            // bus name) so niri keybinds can drive the drawer / power menu /
            // sidebar over org.gtk.Actions — see commands.rs and #219.
            commands::install(app);

            // Spawn a task on the GTK main loop that owns the live set of
            // bars AND every per-monitor overlay. Each emission of
            // monitors_changed (initial + every hot-plug) tears down the old
            // surfaces and rebuilds for the current monitor set. Dropping a
            // BarHandle closes its window; the overlays are re-keyed by
            // connector via their `close_all` + `install` pair. Folding the
            // frame/toast/OSD/prompt overlays in here (rather than installing
            // them once at startup) is what makes a hot-plugged output get
            // toasts/OSD/frame and a vanished boot-time output stop swallowing
            // them into a dead surface (#225).
            let monitors_signal = app.monitors_changed();
            glib::MainContext::default().spawn_local(async move {
                let bars: RefCell<Vec<BarHandle>> = RefCell::new(Vec::new());
                monitors_signal
                    .for_each(move |monitors| {
                        // #1368: name the rebuild so a hot-plug outage (frame
                        // gone, sidebar dead, everything else fine) is
                        // diagnosable from the journal instead of a restart —
                        // this trigger had zero `tracing` calls before.
                        tracing::info!(
                            count = monitors.len(),
                            connectors = ?monitors.iter().map(Monitor::connector).collect::<Vec<_>>(),
                            "monitors changed; rebuilding per-monitor surfaces"
                        );

                        // Tear down every per-monitor surface before rebuilding.
                        // Order mirrors install: bars/drawers/sidebar first, then
                        // the overlays. Each `close_all` drains its per-connector
                        // map (and aborts the raw per-monitor subscriptions the
                        // frame/OSD spawn), so nothing lingers when an output
                        // vanishes and the re-install below re-keys cleanly.
                        modal::close_all();
                        overlays::sidebar::close_all();
                        overlays::frame::close_all();
                        overlays::notifications::close_all();
                        overlays::osd::close_all();
                        overlays::prompt::close_all();
                        overlays::consent::close_all();
                        overlays::dialog::close_all();
                        overlays::bluetooth_prompt::close_all();
                        // Abort the per-monitor fullscreen watchers (they pin
                        // their Monitor, so they can't self-terminate) before
                        // re-keying below (#404).
                        fullscreen::close_all();

                        *bars.borrow_mut() = monitors.iter().map(build_bar).collect();

                        // Notifications + OSD + frame mount on every monitor;
                        // routing picks niri's focused output each emission.
                        // Zipped with `bars` (built one-per-monitor, same order,
                        // just above) so `frame::install` gets that monitor's own
                        // bar window to read its live height from (#441) — see
                        // `overlays::frame::bar_height`.
                        for (monitor, bar) in monitors.iter().zip(bars.borrow().iter()) {
                            overlays::frame::install(monitor, bar);
                            overlays::notifications::install(monitor);
                            overlays::osd::install(monitor);
                            // Consent prompts (#487) route to the focused output,
                            // same per-monitor mount + focus-tracking as the OSD.
                            overlays::consent::install(monitor);
                            // The plugin dialog (#1010) keeps the same kind of
                            // connector map for the same reason: one window,
                            // built on whichever output is focused when a
                            // sidebar card opens its page.
                            overlays::dialog::install(monitor);
                            // A pending Bluetooth prompt toasts while no
                            // output's drawer shows the Bluetooth page (#1608).
                            overlays::bluetooth_prompt::install(monitor);
                        }

                        // Fullscreen auto-inhibit (#404): one watcher per
                        // monitor forwarding its active-workspace fullscreen
                        // state into `fullscreen_inhibit`, then drop the bits
                        // for outputs that just vanished so a gone-but-was-
                        // fullscreen output can't pin the inhibitor. Same
                        // close_all → install → retain shape as the overlays.
                        for monitor in &monitors {
                            fullscreen::install(monitor);
                        }
                        let connectors: Vec<String> =
                            monitors.iter().filter_map(Monitor::connector).collect();
                        fullscreen_inhibit::retain_outputs(&connectors);
                        // Stats drawer scroll-target stash (#1177): unlike the
                        // overlays above, it has no close_all/install pair to
                        // re-key it on hot-plug, so it never got pruned at all.
                        panels::stats::prune_pending_scroll(&connectors);

                        // Password prompt overlay on the current primary output.
                        // Guard the zero-monitor / dead-first-output case — never
                        // index `.first()` unguarded. `wifi::active_prompt()`
                        // replays its current value on subscribe, so a prompt that
                        // was live when the previous primary vanished re-presents
                        // on the new one.
                        if let Some(primary) = monitors.first() {
                            overlays::prompt::install(primary);
                        }

                        std::future::ready(())
                    })
                    .await;
            });

            // Spawn the bluetooth-audio auto-switch reactor on the GTK main
            // loop. Must run after services are registered so it can pull
            // bluetooth + pipewire signals out of the registry.
            bluetooth_audio::init();

            // Wire the GTK-thread halves of the plugin host transport: the
            // clock→wire state pump and the (global) effect broker. Must run
            // after services are registered — it pulls the plugins + clock
            // handles out of the registry. The per-monitor reconciler slots
            // mount separately in `overlays::sidebar::build_card`.
            plugins::install();

            // Launch the *declared* plugins (#419): read the nix-written
            // `plugins.json` state and spawn each enabled plugin as a transient
            // user unit via `systemd-run --user`, then keep watching the file
            // and reconcile when it changes (#1399). Runs on the tokio side and
            // is idempotent across shell restarts (systemd owns the units, so a
            // plugin already running its declared spec is left alone); guarded
            // internally against a re-fired activate.
            plugin_launcher::launch_at_startup();

            // The second half of a workspace stack's Active/Inactive
            // derivation (#1071 §3.3): which `trollshell-ws-*.slice`s hold a
            // running unit. One `ListUnitsByPatterns` on a timer, for every
            // stack at once — systemd has no cheaper signal for "the last unit
            // in this slice went away", and the window half of the derivation
            // is event-driven and covers everything but that.
            workspace_stacks::spawn_pollers();

            // Autostart the stacks that ask for it (#1071 §3.5), once, as soon
            // as niri has reported an output. Not here-and-now: the niri
            // service's event stream publishes an empty workspace list before
            // it has connected, and a stack's monitor cannot be checked against
            // a screen list nobody has sent yet — so the driver waits for the
            // first snapshot that names one and then latches.
            //
            // On the GTK main context rather than the runtime because both of
            // the things it reaches for live on this thread: the config handle
            // is in the thread-local registry, and the launch marks the
            // `Starting` handle the page binds to. The transaction it starts
            // runs on the runtime, sequentially, one stack after another.
            glib::MainContext::default().spawn_local(workspace_stacks::autostart_driver(
                niri::workspaces(),
                config::workspaces::current,
                workspace_stacks::spawn_autostart,
            ));

            // Gate netconn's always-on `ss -tunpH` poller on drawer
            // visibility (#50): it only feeds the Connections/Network drawer
            // pages, so park it whenever none of those is on-screen. The modal
            // signal is global (true iff a netconn-backed page is visible on
            // *any* monitor) and survives bar rebuilds, so a single
            // subscription on the main loop suffices — no per-monitor wiring.
            glib::MainContext::default().spawn_local(modal::netconn_visible_signal().for_each(
                |visible| {
                    netconn::set_active(visible);
                    std::future::ready(())
                },
            ));

            // Gate app_usage's always-on `/proc` walk on Stats-drawer
            // visibility (#50, item 5 of #42): it only feeds the Stats panel's
            // most-expensive-apps lists, so park it whenever that page isn't
            // on-screen. Same global-signal / single-subscription shape as the
            // netconn gate above.
            glib::MainContext::default().spawn_local(modal::stats_visible_signal().for_each(
                |visible| {
                    app_usage::set_active(visible);
                    std::future::ready(())
                },
            ));

            // Read UPower's battery history only while the Power drawer, whose
            // charge and discharge graphs are its one consumer, is on screen
            // (#1662). Same shape as the gates above; an open reads at once.
            glib::MainContext::default().spawn_local(modal::power_visible_signal().for_each(
                |visible| {
                    upower::set_history_active(visible);
                    std::future::ready(())
                },
            ));

            // Gate mpris's per-player 250ms `Position` pollers on the union of
            // its consumers (#228, widened by #840). Same global-signal /
            // single-subscription shape as the netconn/app_usage gates above,
            // but two sources rather than one:
            //
            //   - the Media drawer page's seek bar (#228), and
            //   - an open sidebar, where the audio widget plugin renders the
            //     position off the `NowPlaying` digest (#840).
            //
            // **OR, folded here rather than two subscriptions.** `set_active`
            // takes a plain bool, so two independent subscriptions would each
            // publish its own answer and the loser would clobber the winner —
            // closing the drawer while the sidebar is open would park a poller
            // the sidebar still needs. `map_ref!` makes the rule one value with
            // one writer: **poll iff any consumer is on screen**, park only once
            // every consumer is gone (sidebar closed *and* drawer away). Adding
            // a third consumer means another arm here, never another
            // subscription.
            glib::MainContext::default().spawn_local(
                map_ref! {
                    let media = modal::media_visible_signal(),
                    let sidebar = plugins::slot_visible_signal() =>
                    *media || *sidebar
                }
                .dedupe()
                .for_each(|active| {
                    mpris::set_active(active);
                    std::future::ready(())
                }),
            );

            // Post a plain "Screenshot saved" toast whenever niri reports a
            // completed capture. Single global subscription — see
            // `install_screenshot_toast` for why.
            install_screenshot_toast();

            // Post a "Recording saved" toast (Open / Copy path) whenever a
            // screen recording stops with a file on disk (#403). Same single
            // global subscription shape as the screenshot toast.
            install_recording_toast();

            // The frame / notifications / OSD / prompt overlays are installed
            // (and re-installed on hot-plug) inside the monitors_changed loop
            // above, alongside the bars — see #225.
        })
}

fn build_bar(monitor: &Monitor) -> BarHandle {
    // The bar's edge + its margin on that edge. Plumbed into the modal so the
    // drawer anchors to the bar's actual edge with a perpendicular margin
    // derived from the bar's real offset + measured thickness (replacing the
    // old hardcoded top/59). Keep `BAR_EDGE`/`BAR_EDGE_OFFSET` in sync with
    // the `Bar::new(...)` builder below.
    const BAR_EDGE: Edge = Edge::Top;
    const BAR_EDGE_OFFSET: i32 = 0;

    overlays::sidebar::install(monitor);
    // The right sidebar (#1158/#1160): the same surface mirrored onto the right
    // edge, holding the three `SidebarRight*` plugin regions and nothing else.
    // Installed here, before the bar, for the same z-order reason as the left
    // one — but it does not *map* until a plugin card shows on this connector,
    // so a shell with nothing mounted right never puts a surface on screen.
    overlays::sidebar::install_right(monitor);
    // Plugin bar-chip regions (#349): one per bar group (left/center/right),
    // built like the sidebar's plugin regions but laid out horizontally. Each is
    // a reconciler-backed container that stays empty (and hidden) until a
    // `Bar*`-mounted plugin dials in, then shows its `view()` tree as a
    // `.ts-plugin-chip` pill. Parallel to `sidebar::build_card`'s sidebar slots.
    let bar = Bar::new(monitor)
        .edge(BAR_EDGE)
        .exclusive(true)
        .keyboard_interactivity(KeyboardMode::OnDemand)
        .left([
            widgets::sidebar_toggle::widget(monitor),
            widgets::workspaces::widget(monitor),
            widgets::window_list::widget(monitor),
            plugins::bar_left_slot(monitor),
        ])
        .center([
            widgets::mpris::widget(monitor),
            plugins::bar_center_slot(monitor),
        ])
        .right([
            plugins::bar_right_slot(monitor),
            group([widgets::tray::widget(monitor)]),
            group([
                widgets::bluetooth::widget(monitor),
                widgets::network::widget(monitor),
                widgets::vpn::widget(monitor),
            ]),
            group([
                widgets::volume::widget(monitor),
                widgets::microphone::widget(monitor),
                widgets::brightness::widget(monitor),
            ]),
            group([widgets::battery::widget(monitor)]),
            group([
                widgets::cpu::widget(monitor),
                widgets::memory::widget(monitor),
                widgets::gpu::widget(monitor),
                widgets::disk::widget(monitor),
                widgets::services::widget(monitor),
            ]),
            group([widgets::clock::widget(monitor)]),
            group([
                widgets::notif_indicator::widget(monitor),
                widgets::screenshot::widget(monitor),
                widgets::screenrecord::widget(monitor),
                widgets::keep_awake::widget(monitor),
                widgets::settings_chip::widget(monitor),
                widgets::power_chip::widget(monitor),
            ]),
            // Privacy indicator, kept in its own group so it doesn't shift
            // when other chips hide/show — see #221.
            group([widgets::screencast::widget(monitor)]),
        ])
        .show();

    // Install the drawer *after* the bar so its window exists to be measured
    // for the perpendicular (bar-thickness) margin at open time.
    modal::install(monitor, &bar, BAR_EDGE, BAR_EDGE_OFFSET);

    bar
}

/// Install the shell's base `font-size` on `*`, computed in Rust as
/// `scale::css_base_font_px()` (`13px * scale::scale_factor()`).
///
/// This is the single source of truth for the CSS `em` base (#135 part 2): the
/// static `* { font-size: 13px }` was removed from `style.css` in favour of
/// this so the base rides the *same* factor `scale::scale()` uses. At the
/// default font the factor is `1.0` → an exact `13px`, so **1× is
/// pixel-identical**; as the GTK font / GNOME text-scaling (carried via
/// `gtk-xft-dpi`) grows, CSS text and Rust-set sizes grow together with no
/// drift.
///
/// Added at `STYLE_PROVIDER_PRIORITY_USER` — the authority the user stylesheet
/// held when it carried the base rule — and *after* that provider is installed,
/// so it wins ties over the user sheet and, by priority, over the library
/// default's `.hytte-bar` font-size. Re-applied on `gtk-xft-dpi` /
/// `gtk-font-name` changes so a live text-scaling change rescales the shell
/// without a restart.
fn install_scaled_base_font() {
    let Some(display) = gtk::gdk::Display::default() else {
        return;
    };
    let provider = gtk::CssProvider::new();
    apply_scaled_base_font(&provider);
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_USER,
    );

    // Live text-scaling: re-derive the base when the effective font changes.
    // `gtk-font-name` covers a point-size change; `gtk-xft-dpi` carries the
    // text-scaling-factor / DPI. The display keeps its own ref to the provider,
    // so loading fresh CSS into it here updates the whole shell in place.
    if let Some(settings) = gtk::Settings::default() {
        let p = provider.clone();
        settings.connect_gtk_xft_dpi_notify(move |_| apply_scaled_base_font(&p));
        settings.connect_gtk_font_name_notify(move |_| apply_scaled_base_font(&provider));
    }
}

/// Load `* { font-size: <css_base_font_px>px }` into `provider`. Shared by the
/// initial install and the settings-change handlers in
/// [`install_scaled_base_font`].
fn apply_scaled_base_font(provider: &gtk::CssProvider) {
    provider.load_from_string(&format!(
        "* {{ font-size: {:.4}px; }}",
        scale::css_base_font_px()
    ));
}

/// Post a "Screenshot saved" toast whenever niri reports a completed capture
/// (`Event::ScreenshotCaptured` → `niri::screenshot_captured()`), with
/// **Open** / **Copy** action buttons when a file path came back.
///
/// A single global subscription — not one per monitor/bar — so an
/// N-monitor setup doesn't fire N toasts for one screenshot; mirrors the
/// `netconn`/`app_usage` single-subscription shape in [`main`].
///
/// Actions dispatch locally via [`notifications::post_local_with_actions`]
/// (#220's local-dispatch half, shipped in #283 — see that function and `invoke_action`'s "Local
/// dispatch" doc for the mechanism): clicking Open/Copy never touches
/// D-Bus, it runs [`open_screenshot`]/[`copy_screenshot`] directly on the
/// GTK main thread, same as the click that invoked it.
///
/// `shot.path` is `None` when niri only copied the capture to the
/// clipboard (no `write_to_disk`, or non-UTF-8 path) — there's no file to
/// Open or re-Copy in that case, so the toast carries no actions.
fn install_screenshot_toast() {
    glib::MainContext::default().spawn_local(niri::screenshot_captured().for_each(|shot| {
        if let Some(shot) = shot {
            match shot.path {
                Some(path) => {
                    let open_path = path.clone();
                    let copy_path = path.clone();
                    notifications::post_local_with_actions(
                        "Screenshot",
                        "Screenshot saved",
                        &path,
                        notifications::Urgency::Normal,
                        vec![
                            notifications::LocalAction::new("open", "Open", move || {
                                open_screenshot(&open_path);
                            }),
                            notifications::LocalAction::new("copy", "Copy", move || {
                                copy_screenshot(&copy_path);
                            }),
                        ],
                    );
                }
                None => {
                    notifications::post_local(
                        "Screenshot",
                        "Screenshot saved",
                        "clipboard only",
                        notifications::Urgency::Normal,
                    );
                }
            }
        }
        std::future::ready(())
    }));
}

/// Open a saved screenshot with the desktop's default handler for its file
/// type (typically an image viewer). Runs on the GTK main thread — see
/// [`notifications::LocalActionCallback`]'s thread contract; this is the
/// Open action's callback in [`install_screenshot_toast`].
///
/// `gio::AppInfo::launch_default_for_uri` over shelling out to `xdg-open`:
/// same desktop-portal-backed resolution, no subprocess. Failure (no
/// handler registered, launch error) is logged at warn — mirrors
/// `clipboard::paste_entry`'s fire-and-forget-with-warn idiom.
fn open_screenshot(path: &str) {
    let uri = gio::File::for_path(path).uri();
    if let Err(e) = gio::AppInfo::launch_default_for_uri(&uri, gio::AppLaunchContext::NONE) {
        tracing::warn!(error = %e, path, "screenshot: failed to open with default handler");
    }
}

/// Copy a saved screenshot's image *contents* (not its path) to the
/// clipboard via `GdkClipboard::set_texture` — the same native-GTK
/// mechanism `overlays::notifications::build_image` uses to decode a
/// notification thumbnail, so no `wl-copy` subprocess is needed. Runs on
/// the GTK main thread; this is the Copy action's callback in
/// [`install_screenshot_toast`].
///
/// Niri may already have copied this same image to the clipboard as part
/// of the capture itself (screen/window screenshots do this by default);
/// re-copying identical image bytes here is a harmless no-op in that case,
/// unlike the path-string copy the #220 triage flagged as a potential
/// clobber — this copies the same content, not a different representation
/// of it.
fn copy_screenshot(path: &str) {
    let Some(display) = gdk::Display::default() else {
        tracing::warn!(
            path,
            "screenshot: no default GdkDisplay, cannot copy to clipboard"
        );
        return;
    };
    match gdk::Texture::from_filename(path) {
        Ok(texture) => display.clipboard().set_texture(&texture),
        Err(e) => {
            tracing::warn!(error = %e, path, "screenshot: failed to load image for clipboard copy");
        }
    }
}

/// Post a "Recording saved" toast whenever a screen recording stops with a
/// file on disk (`recorder::saved()` fires a `Some`), with **Open** / **Copy
/// path** action buttons — the #403 sibling of [`install_screenshot_toast`].
///
/// Single global subscription (not per-monitor) so an N-monitor setup doesn't
/// fire N toasts for one recording. Actions dispatch locally via
/// [`notifications::post_local_with_actions`], same as the screenshot toast.
fn install_recording_toast() {
    glib::MainContext::default().spawn_local(recorder::saved().for_each(|rec| {
        if let Some(rec) = rec {
            let open_path = rec.path.clone();
            let copy_path = rec.path.clone();
            notifications::post_local_with_actions(
                "Screen recording",
                "Recording saved",
                &rec.path,
                notifications::Urgency::Normal,
                vec![
                    notifications::LocalAction::new("open", "Open", move || {
                        open_recording(&open_path);
                    }),
                    notifications::LocalAction::new("copy", "Copy path", move || {
                        copy_recording_path(&copy_path);
                    }),
                ],
            );
        }
        std::future::ready(())
    }));
}

/// Open a saved recording with the desktop's default handler (typically a
/// video player). Runs on the GTK main thread — the Open action's callback in
/// [`install_recording_toast`]. Same `launch_default_for_uri` path as
/// [`open_screenshot`].
fn open_recording(path: &str) {
    let uri = gio::File::for_path(path).uri();
    if let Err(e) = gio::AppInfo::launch_default_for_uri(&uri, gio::AppLaunchContext::NONE) {
        tracing::warn!(error = %e, path, "recorder: failed to open with default handler");
    }
}

/// Copy a saved recording's *path* (not its multi-megabyte contents) to the
/// clipboard. Unlike [`copy_screenshot`], which copies image bytes, a video's
/// useful clipboard representation is its path — the Copy-path action's
/// callback in [`install_recording_toast`]. Runs on the GTK main thread.
fn copy_recording_path(path: &str) {
    let Some(display) = gdk::Display::default() else {
        tracing::warn!(
            path,
            "recorder: no default GdkDisplay, cannot copy path to clipboard"
        );
        return;
    };
    display.clipboard().set_text(path);
}

/// Wrap a set of related bar chips in a dark-pill subgroup. Rainbow from
/// the outer `.hytte-bar-group-right` pill shows through the gap between
/// adjacent groups.
///
/// The group is visible exactly while at least one of its chips is (#1607).
/// The bar's cluster spaces its children 6 px apart, and a box spaces every
/// **visible** child, even one with nothing visible inside it, so a group
/// whose chips have all hidden themselves (the battery on a desktop, the
/// screencast indicator with no cast running, a tray with no icon) would
/// still leave a 6 px gap in the bar. The group works its visibility out
/// once here, from the chips as built, and again on each chip's
/// `notify::visible`. A chip's binding applies its first value on the main
/// loop after the bar is built, which is that second path. A hot-plug
/// rebuild calls this again with fresh chips, and the same two paths cover
/// them.
///
/// Each chip's handler holds the group through a `WeakRef`: the group owns
/// its chips, so a strong clone in their handlers would be a cycle that keeps
/// a torn-down bar's groups and chips alive (#224). Nothing sets a chip's
/// visibility from its group's, so the sync cannot feed back into itself.
/// The chips are fixed for the group's life; nothing removes one, which is
/// the one change this sync would not see.
fn group<const N: usize>(widgets: [gtk::Widget; N]) -> gtk::Widget {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    b.add_css_class("ts-bar-group");
    for w in widgets {
        b.append(&w);
        let group = b.downgrade();
        w.connect_visible_notify(move |_| {
            if let Some(group) = group.upgrade() {
                show_while_a_child_is(&group);
            }
        });
    }
    show_while_a_child_is(&b);
    b.upcast()
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory as _, Parser as _};
    use clap_complete::Shell;
    use tracing_subscriber::filter::LevelFilter;

    use super::{Cli, Command, DEFAULT_LOG_LEVEL, build_env_filter, render_completions};

    fn parse(argv: &[&str]) -> Result<Cli, clap::Error> {
        let mut full = vec!["trollshell"];
        full.extend_from_slice(argv);
        Cli::try_parse_from(full)
    }

    #[test]
    fn bare_invocation_sets_no_flag() {
        let cli = parse(&[]).expect("bare invocation parses");
        assert!(!cli.scan_aps);
        assert!(cli.command.is_none());
    }

    #[test]
    fn scan_aps_sets_the_flag() {
        let cli = parse(&["--scan-aps"]).expect("--scan-aps parses");
        assert!(cli.scan_aps);
    }

    #[test]
    fn help_and_version_exit_zero() {
        for flag in ["--help", "-h", "--version"] {
            let err = parse(&[flag]).expect_err("a display kind is still an Err from try_parse");
            assert_eq!(err.exit_code(), 0, "{flag} should be a zero-exit display");
        }
    }

    #[test]
    fn an_unknown_flag_is_refused() {
        assert!(parse(&["--this-is-not-a-flag"]).is_err());
    }

    #[test]
    fn completions_parses_every_shell_but_stays_hidden() {
        for shell in [
            Shell::Bash,
            Shell::Zsh,
            Shell::Fish,
            Shell::PowerShell,
            Shell::Elvish,
        ] {
            let cli = parse(&["completions", &shell.to_string()])
                .unwrap_or_else(|e| panic!("completions {shell}: {e}"));
            assert!(matches!(cli.command, Some(Command::Completions { .. })));
        }
        // Checked against the `Command` tree's own hidden flag, not against
        // rendered `--help` text: the top-level `about` prose is free to
        // *mention* the word "completions" (as this file's module doc does)
        // without that meaning the subcommand itself is listed.
        let cmd = Cli::command();
        let completions = cmd
            .get_subcommands()
            .find(|s| s.get_name() == "completions")
            .expect("a completions subcommand exists");
        assert!(
            completions.is_hide_set(),
            "completions subcommand must be hidden from --help"
        );
    }

    /// Falsifies a broken `--scan-aps` wiring: if the flag stopped being
    /// named `scan_aps` (or clap stopped kebab-casing it to `--scan-aps`),
    /// this would fail to parse.
    #[test]
    fn bash_completions_name_the_binary_and_scan_aps() {
        let script = render_completions(Shell::Bash);
        assert!(script.contains("trollshell"), "{script}");
        assert!(
            script.contains("scan-aps") || script.contains("scan_aps"),
            "bash completions missing '--scan-aps':\n{script}"
        );
    }

    // Known gap: both tests below drive `build_env_filter` through its
    // `Some(_)` arm; `build_env_filter(None)` — the arm `main` actually
    // calls — is never exercised directly. The equivalence this file's docs
    // lean on (`from_env_lossy()` ==
    // `parse_lossy(env::var("RUST_LOG").unwrap_or_default())`,
    // `tracing-subscriber-0.3.23/src/filter/env/builder.rs:188-191`) is
    // verified against the vendored source, so `Some("")` is a faithful
    // mirror of an unset `RUST_LOG` today — but it is a mirror, not the real
    // arm, and an edit to the `None` arm alone (e.g. reverting it to
    // `EnvFilter::from_default_env()`) would reintroduce #746 with both
    // tests below still green. Closing this gap for real needs a subprocess
    // with a controlled environment (`std::process::Command::env` on a
    // child, since mutating *this* process's env needs `std::env::set_var`/
    // `remove_var`, both `unsafe` fns that `unsafe_code = "forbid"` blocks)
    // — judged not worth the added machinery here; left as an acknowledged
    // gap rather than silently assumed away.
    //
    // #746: with `RUST_LOG` unset, the effective filter must default to
    // `DEFAULT_LOG_LEVEL` (currently `INFO`), not `tracing-subscriber`'s own
    // hard-coded `ERROR` fallback (what a bare `fmt::init()` /
    // `EnvFilter::from_default_env()` produces). `Some("")` mirrors what
    // `from_env_lossy()` does with an *unset* `RUST_LOG` — its own source is
    // `parse_lossy(env::var("RUST_LOG").unwrap_or_default())`, so an unset
    // var and an explicit empty string take the identical fallback branch —
    // which keeps this test hermetic against ambient env instead of
    // mutating process env (unavailable anyway: `unsafe_code = "forbid"`
    // blocks `std::env::set_var`/`remove_var`, both `unsafe` fns).
    //
    // Falsified against the pre-#746 code path: swapping this test's
    // `build_env_filter(Some(""))` for
    // `tracing_subscriber::EnvFilter::from_default_env()` (the exact
    // expression `fmt::init()` runs internally) reports
    // `max_level_hint() == Some(LevelFilter::ERROR)`, failing both
    // assertions below and confirming the test distinguishes the two paths.
    #[test]
    fn default_log_level_is_not_error() {
        let filter = build_env_filter(Some(""));
        assert_eq!(filter.max_level_hint(), Some(DEFAULT_LOG_LEVEL));
        assert_ne!(filter.max_level_hint(), Some(LevelFilter::ERROR));
    }

    // `RUST_LOG` must still win over the default when set — the documented
    // dev workflow (`RUST_LOG=hytte_services=debug,trollshell=debug cargo
    // run`) depends on it. A directive naming this crate at `trace` should
    // raise the hint above `DEFAULT_LOG_LEVEL` (`INFO`).
    #[test]
    fn rust_log_override_still_wins() {
        let filter = build_env_filter(Some("trollshell=trace"));
        assert_eq!(filter.max_level_hint(), Some(LevelFilter::TRACE));
    }
}

/// The bar's groups (#1607). Gated like every GTK test in this crate: they
/// need a display server (`xvfb-run -a`).
#[cfg(all(test, feature = "system-tests"))]
mod group_tests {
    use super::group;
    use crate::widgets::tray;
    use hytte::bus::OwnState;
    use hytte::futures_signals::signal::Mutable;
    use hytte::gtk::{self, prelude::*};
    use hytte::prelude::*;

    /// Minimum width of `widget`, the room a box gives it.
    fn width(widget: &impl IsA<gtk::Widget>) -> i32 {
        widget.measure(gtk::Orientation::Horizontal, -1).0
    }

    /// A box with a fixed minimum width of `px`, standing in for a chip.
    fn sized(px: i32) -> gtk::Box {
        let b = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        b.set_size_request(px, 10);
        b
    }

    /// A 10 px chip that is hidden, as one is after hiding itself.
    fn hidden_chip() -> gtk::Widget {
        let chip = sized(10);
        chip.set_visible(false);
        chip.upcast()
    }

    /// A 10 px chip whose visibility a binding drives, the way the battery or
    /// screencast chip hides itself through `bind_visible`.
    fn bound_chip(shown: &Mutable<bool>) -> gtk::Widget {
        let chip: gtk::Widget = sized(10).upcast();
        bind_visible(shown.signal(), &chip);
        chip
    }

    /// `middle` between two 20 px neighbours in a box that spaces its
    /// children 6 px apart, as the bar's clusters do (`hytte-ui`'s
    /// `bar.rs`, `group_box`). With `middle` taking no room this measures
    /// 20 + 6 + 20 = 46 px.
    fn cluster(middle: &gtk::Widget) -> gtk::Box {
        let cluster = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        cluster.append(&sized(20));
        cluster.append(middle);
        cluster.append(&sized(20));
        cluster
    }

    /// Run the GTK main loop until it has nothing left to dispatch.
    fn pump() {
        while gtk::glib::MainContext::default().iteration(false) {}
    }

    /// A group whose chips are all hidden takes no room in the bar. A visible
    /// box with nothing visible in it still gets the cluster's 6 px between
    /// it and its neighbour (#1602's measurement: 52 px against 46), so the
    /// group has to hide.
    ///
    /// Falsified by dropping `group`'s closing `show_while_a_child_is(&b)`:
    /// the group starts visible and the bar measures 52.
    #[gtk::test]
    fn a_group_whose_chips_are_all_hidden_takes_no_room() {
        let plain = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        plain.append(&hidden_chip());
        assert_eq!(
            width(&cluster(plain.upcast_ref())),
            52,
            "the measurement sees the gap a visible empty box leaves"
        );

        let g = group([hidden_chip(), hidden_chip()]);
        assert!(!g.get_visible(), "hidden from the start");
        assert_eq!(width(&cluster(&g)), 46, "and no gap where it is");
    }

    /// Showing any one chip shows the group, and the group stays while any
    /// chip is shown; hiding the last one hides the group again.
    ///
    /// Falsified by dropping `group`'s `connect_visible_notify` (the group
    /// never comes back), or reading `is_visible` instead of `get_visible` in
    /// `show_while_a_child_is` (a hidden group's chips all read hidden, so it
    /// never comes back either).
    #[gtk::test]
    fn showing_one_chip_shows_the_group_and_hiding_it_hides_the_group_again() {
        let (a, b) = (hidden_chip(), hidden_chip());
        let g = group([a.clone(), b.clone()]);
        let bar = cluster(&g);
        assert_eq!(width(&bar), 46, "all hidden");

        a.set_visible(true);
        assert!(g.get_visible(), "one chip shown: the group shows");
        assert_eq!(width(&bar), 62, "20 + 6 + 10 + 6 + 20");

        b.set_visible(true);
        a.set_visible(false);
        assert!(g.get_visible(), "the second chip still shows");
        assert_eq!(width(&bar), 62);

        b.set_visible(false);
        assert!(!g.get_visible(), "all hidden again: the group goes");
        assert_eq!(width(&bar), 46, "and so does its gap");
    }

    /// The order a real bar runs in, through a monitor hot-plug. A chip's
    /// binding applies its first value on the main loop after the bar is
    /// built, and a rebuild builds fresh groups around fresh chips bound to
    /// the same state, then drops the old bar. The new group follows its own
    /// chip from the first value on, and the old group is freed, because its
    /// chip's handler holds it only weakly.
    ///
    /// Falsified by capturing a strong clone of the group in the chip's
    /// handler instead of the `WeakRef`: the old group and its chip form a
    /// cycle and outlive the rebuild.
    #[gtk::test]
    fn a_rebuilt_group_follows_its_fresh_chip_and_the_old_one_is_freed() {
        let present = Mutable::new(false);

        let old = group([bound_chip(&present)]);
        assert!(old.get_visible(), "shown until the chip's first value");
        pump();
        assert!(!old.get_visible(), "the chip hid itself, and the group too");
        let old_weak = old.downgrade();

        // The rebuild: fresh groups first, then the old bar goes.
        let new = group([bound_chip(&present)]);
        drop(old);
        pump();
        assert!(old_weak.upgrade().is_none(), "the old group is freed");
        assert!(!new.get_visible(), "the new group starts from its chip");

        present.set(true);
        pump();
        assert!(new.get_visible(), "and follows it");
        present.set(false);
        pump();
        assert!(!new.get_visible(), "both ways");
    }

    /// #747's glyph is the only thing that tells "no tray apps" from "another
    /// host owns the watcher name". With the name lost, no item ever arrives,
    /// so the tray the glyph sits in is otherwise empty and hidden. Losing
    /// the name must show the glyph, the tray and the tray's group; getting
    /// it back hides all three again. Carried over from #1602's review (LOW),
    /// now against the bar's own `group`.
    ///
    /// Falsified by deleting `bind_contention`'s `show_while_a_child_is` call:
    /// the glyph turns on inside a tray that stays hidden, so its group stays
    /// hidden too.
    #[gtk::test]
    fn the_contention_glyph_shows_an_otherwise_empty_tray_and_its_group() {
        let container = tray::tray_container();
        // A real size, so the glyph has a width the assertion below can tell
        // from an empty box.
        let glyph = gtk::Image::new();
        glyph.set_pixel_size(16);
        glyph.set_visible(false);
        container.append(&glyph);
        let g = group([container.clone().upcast()]);
        let bar = cluster(&g);
        let state = Mutable::new(OwnState::Owned);
        tray::bind_contention(&glyph, state.signal_cloned());
        pump();
        assert!(!g.get_visible(), "owned, no items: nothing shows");
        assert_eq!(width(&bar), 46);

        state.set(OwnState::PermanentlyTaken {
            current_owner: ":1.99".to_owned(),
        });
        pump();
        assert!(glyph.get_visible(), "the glyph is on");
        let glyph_width = width(&glyph);
        assert!(glyph_width > 0, "the glyph has a width of its own");
        assert!(g.get_visible(), "the tray's group shows");
        assert_eq!(
            width(&bar),
            46 + 6 + glyph_width,
            "the group takes exactly its glyph plus the gap, not a visible-but-empty box"
        );
        assert!(container.get_visible(), "because the tray shows");

        state.set(OwnState::Owned);
        pump();
        assert!(!glyph.get_visible(), "the glyph is off");
        assert!(!g.get_visible(), "and the empty tray's group goes again");
        assert_eq!(width(&bar), 46);
    }
}
