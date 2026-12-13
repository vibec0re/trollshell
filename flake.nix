{
  description = "trollshell — hytte-based Wayland desktop shell";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
    # Only used by the flake checks (hm-module) to evaluate homeModules.default
    # against a real home-manager module set; not a runtime dependency.
    home-manager = {
      url = "github:nix-community/home-manager";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      treefmt-nix,
      crane,
      home-manager,
      ...
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      # The bundled widget plugins (#558), by crate = binary = flake-output
      # name. Each is packaged by nix/plugin.nix, which since #572 is a plain
      # `cp` of one already-compiled binary out of the single whole-workspace
      # compile (`trollshell.passthru.workspace`) — no cargo, no crane. Shared
      # between the `packages` output (per-plugin flake outputs, so
      # `programs.trollshell.plugins.<id>.package` has something in THIS flake to
      # point at) and the `checks` output (build coverage, #449), so the list
      # lives once — and since #1400 in its own file, because the modules read
      # it too (`programs.trollshell.availablePlugins` defaults to every id in
      # it); see nix/bundled-plugins.nix for what is in it and why.
      bundledPluginNames = import ./nix/bundled-plugins.nix;
      # The source revision this build came from (#601), threaded into the
      # *wrapped* binaries' runtime environment as `TROLLSHELL_REV` so a running
      # shell can answer "which commit am I?" — the question that has now cost
      # two rounds of investigating already-fixed behaviour (#375, #566).
      #
      # `self.shortRev` exists only on a CLEAN git tree; a dirty working tree
      # instead carries `self.dirtyShortRev` (e.g. "34e3d96-dirty"), and a
      # non-git source (a `path:` flake, a tarball) has neither — hence the
      # literal fallback. Verified against nix 2.34: the two attributes are
      # mutually exclusive, never both present.
      #
      # Deliberately NOT a compile-time env on the `workspace` derivation: that
      # would change the one expensive crane compile's hash on every commit and
      # invalidate the artifact every package output slices from (see
      # nix/package.nix). It is injected only by the cheap wrapper slices
      # (nix/package.nix's `preFixup`, nix/control-center.nix), which are a `cp`
      # plus a makeWrapper call. The Rust side (trollshell/src/revision.rs)
      # reads it at runtime and falls back to "dev" when unset, which is exactly
      # what a plain `cargo run` gets.
      revision = self.shortRev or (self.dirtyShortRev or "unknown");
      forAllSystems =
        fn:
        nixpkgs.lib.genAttrs systems (
          system:
          fn rec {
            pkgs = import nixpkgs { inherit system; };
            # crane drives the build on nixpkgs' own rust toolchain.
            craneLib = crane.mkLib pkgs;
            treefmt-eval = treefmt-nix.lib.evalModule pkgs ./nix/treefmt.nix;
          }
        );
    in
    {
      packages = forAllSystems (
        { pkgs, craneLib, ... }:
        let
          trollshell = pkgs.callPackage ./nix/package.nix { inherit craneLib revision; };
          # The single whole-workspace compile (#572). EVERY package output
          # below is a slice of this one derivation — a `cp` of one binary out
          # of its `$out/bin`, optionally wrapped — so there is exactly one
          # cargo invocation on the package path and nothing that can miss a
          # cross-derivation artifact cache. See nix/package.nix.
          workspace = trollshell.passthru.workspace;

          # The control-center companion app (#399): the workspace binary, GApps-
          # wrapped, plus a .desktop launcher. No cargo (#572).
          trollshell-control-center = pkgs.callPackage ./nix/control-center.nix {
            inherit workspace revision;
          };

          # The per-agent companion window (#950, P2 of the agentic desktop):
          # hyperhive's own agent page in a WebKitGTK view inside our chrome.
          # Same slice-and-wrap shape as the control center — it is a windowed
          # GTK app, and WebKit needs the GApplication env — but with no
          # .desktop item, since it is meaningless without `--agent <name>`
          # (nix/agent-window.nix says why). `programs.trollshell.agentWindow`
          # installs it; the agents plugin launches it off `PATH`.
          trollshell-agent-window = pkgs.callPackage ./nix/agent-window.nix {
            inherit workspace revision;
          };

          # Per-plugin flake packages (#558): `packages.hytte-plugin-<id>` for
          # each bundled plugin. Generated from `bundledPluginNames`
          # (one attr each) rather than hand-written. Since #572 each is a `cp`
          # of one already-compiled binary out of `workspace` — no cargo, no
          # crane, no recompile.
          bundledPlugins = pkgs.lib.genAttrs bundledPluginNames (
            name:
            pkgs.callPackage ./nix/plugin.nix (
              {
                inherit workspace name;
              }
              # `hytte-plugin-niri-layouts` is the one bundled plugin with a
              # standalone-CLI hat (`apply <layout>`, #1019) and so the one
              # with a `completions <shell>` subcommand to build (#1116); every
              # other bundled plugin is driven entirely by the wire protocol
              # and has no argv to complete.
              // pkgs.lib.optionalAttrs (name == "hytte-plugin-niri-layouts") {
                hasCompletions = true;
              }
            )
          );

          # The `hytte-infobroker` CLI (#562): the #487 consent-gated broker's
          # second `[[bin]]` (crates/hytte-plugin-infobroker/Cargo.toml — a tool,
          # not a widget plugin), used by the etc/skills/infobroker agent-bridge
          # skill. Packaged via the same nix/plugin.nix derivation as the bundled
          # plugins above, but deliberately kept OUT of `bundledPluginNames` —
          # nothing in `programs.trollshell.plugins` should point at it; install
          # it with a plain `home.packages` entry instead (see the skill docs).
          hytte-infobroker = pkgs.callPackage ./nix/plugin.nix {
            inherit workspace;
            name = "hytte-infobroker";
            description = "trollshell consent-gated agent-bridge broker CLI (#487)";
            # The CLI's own `completions <shell>` subcommand (#1116).
            hasCompletions = true;
          };

          # The `hytte-claude-bridge` daemon (#584): a keyless same-uid-socket shim
          # putting an OpenAI-compatible face on headless Claude Code. Since #866
          # it speaks the plugin protocol too (a status chip) and IS driven by
          # `programs.trollshell.plugins` — `nix/hm-module.nix` renders the
          # `claude-bridge` entry from `claudeBridge.*`, so nobody points
          # `plugins.<id>.package` at this by hand. It still stays out of
          # `bundledPluginNames`, which is a mechanical `hytte-plugin-<id>` →
          # package map and this binary is not named that way. GTK-free, so
          # nix/plugin.nix's unwrapped `cp` is exactly right; no wrapGAppsHook4
          # needed.
          hytte-claude-bridge = pkgs.callPackage ./nix/plugin.nix {
            inherit workspace;
            name = "hytte-claude-bridge";
            description = "trollshell keyless same-uid-socket OpenAI-compatible bridge to headless Claude Code (#584, #993)";
          };

          # Autogenerated `programs.trollshell.*` options reference (#533) +
          # the plugin env-knob reference (#573/#614), both rendered onto one
          # docs site. Its own file (nix/options-doc.nix) — see there for the
          # full rationale — so the `checks` output below can build it too
          # (#614) via the same `pkgs.callPackage` call rather than
          # duplicating the derivation body. Build + read with:
          #   nix build .#options-doc
          #   $BROWSER result/share/doc/trollshell/index.html
          options-doc = pkgs.callPackage ./nix/options-doc.nix { inherit self pkgs; };
        in
        {
          inherit
            trollshell
            trollshell-control-center
            trollshell-agent-window
            options-doc
            hytte-infobroker
            hytte-claude-bridge
            ;
          default = trollshell;
        }
        // bundledPlugins
      );

      devShells = forAllSystems (
        { pkgs, ... }:
        {
          default = import ./nix/devshell.nix {
            inherit pkgs;
            trollshell = self.packages.${pkgs.stdenv.hostPlatform.system}.trollshell;
          };
        }
      );

      formatter = forAllSystems ({ treefmt-eval, ... }: treefmt-eval.config.build.wrapper);

      checks = forAllSystems (
        {
          pkgs,
          treefmt-eval,
          craneLib,
          ...
        }:
        let
          system = pkgs.stdenv.hostPlatform.system;
          trollshell = pkgs.callPackage ./nix/package.nix { inherit craneLib revision; };
          # The single whole-workspace compile (#572), mirroring the `packages`
          # output above.
          workspace = trollshell.passthru.workspace;
          # The checks-universe probe-examples compile (#1257) — see
          # nix/package.nix's `probes` binding. `probe`/`wifiProbe` below take
          # BOTH this and `workspace`: the binary from here, the GApps wrap's
          # `buildInputs` from `workspace.passthru.devInputs`.
          probes = trollshell.passthru.probes;

          # The control-center companion app (#411), mirroring the `packages`
          # output above — a slice of `workspace`, no cargo of its own (#572).
          trollshell-control-center = pkgs.callPackage ./nix/control-center.nix {
            inherit workspace revision;
          };

          # The #950 companion window, mirroring the `packages` output. Wired
          # in here — the I1 gap the #1130 review measured — now that #1127 has
          # landed and this region is stable: it is the one output whose
          # **wrapper** derivation (nix/agent-window.nix) nothing else builds,
          # and the wrapper is exactly where M1's closure bug lived.
          trollshell-agent-window = pkgs.callPackage ./nix/agent-window.nix {
            inherit workspace revision;
          };

          # The per-plugin packages (#558), mirroring the `packages` output.
          # Merged into `checks` below so `nix flake check` actually *builds*
          # each one — the same reason #449 wired the two existing packages into
          # checks: flake check only builds what's listed here, so without this a
          # broken plugin package could stay green until someone ran `nix build
          # .#hytte-plugin-<id>`. Genuinely near-free since #572: each is a `cp`
          # out of the one `workspace` output every other check already forces.
          bundledPlugins = pkgs.lib.genAttrs bundledPluginNames (
            name:
            pkgs.callPackage ./nix/plugin.nix (
              {
                inherit workspace name;
              }
              # `hytte-plugin-niri-layouts` is the one bundled plugin with a
              # standalone-CLI hat (`apply <layout>`, #1019) and so the one
              # with a `completions <shell>` subcommand to build (#1116); every
              # other bundled plugin is driven entirely by the wire protocol
              # and has no argv to complete.
              // pkgs.lib.optionalAttrs (name == "hytte-plugin-niri-layouts") {
                hasCompletions = true;
              }
            )
          );

          # The `hytte-infobroker` CLI package (#562), mirroring the `packages`
          # output above. Wired into `checks` below for the same #449 reason as
          # `bundledPlugins`: without it, `nix flake check` could stay green
          # while `nix build .#hytte-infobroker` was actually broken.
          hytte-infobroker = pkgs.callPackage ./nix/plugin.nix {
            inherit workspace;
            name = "hytte-infobroker";
            description = "trollshell consent-gated agent-bridge broker CLI (#487)";
            # The CLI's own `completions <shell>` subcommand (#1116).
            hasCompletions = true;
          };

          # The `hytte-claude-bridge` daemon package (#584), mirroring the
          # `packages` output above and wired into `checks` below for the same
          # #449 reason: without it, `nix flake check` could stay green while
          # `nix build .#hytte-claude-bridge` was broken. Until #757 it was also
          # the one place crane's *git*-dependency vendoring got exercised in CI:
          # `hive-claude` was a rev pin that `builtins.fetchGit` resolved at
          # eval, which a sandboxed build phase could not have done. It comes
          # from crates.io now, so nothing in this flake reaches a third-party
          # forge to evaluate any more (#671).
          hytte-claude-bridge = pkgs.callPackage ./nix/plugin.nix {
            inherit workspace;
            name = "hytte-claude-bridge";
            description = "trollshell keyless same-uid-socket OpenAI-compatible bridge to headless Claude Code (#584, #993)";
          };

          # A cheap stand-in for the real trollshell package so the module-eval
          # checks don't force a full Rust crate build just to type-check the
          # config bodies. It carries meta.mainProgram so `lib.getExe cfg.package`
          # (used by the systemd ExecStart) still resolves.
          stubPackage = pkgs.writeShellScriptBin "trollshell" "";

          # Stand-in plugin binary for the programs.trollshell.plugins
          # coverage in the two module-eval checks below (#350/#355).
          stubPlugin = pkgs.writeShellScriptBin "hytte-plugin-demo" "";

          # The one `programs.trollshell.config.places` example both fixture
          # checks render (#1227 item 2). Shared rather than written twice
          # precisely because the two checks exist to prove the NixOS and
          # home-manager renders are byte-identical — two copies of the input
          # would let that claim be about two different inputs.
          #
          # Chosen to exercise the whole schema in one document: both locked
          # keys, every optional per-place field on the first entry and none of
          # them on the second (which is what `prune` descending through a list
          # has to produce), a float that keeps its `.0` (`radius_km`), a string
          # needing no quoting drama and one with a `!` in it, and an inline
          # array of each of the two list-valued fields.
          placesExample = {
            departures.endpoint = "vbb";
            place = [
              {
                name = "Schöneweide";
                lat = 52.4556;
                lon = 13.5085;
                station = "900192001";
                walk_minutes = 10;
                ssids = [
                  "Kabelsalat"
                  "FRITZ!Box 7590 XV"
                ];
                match_min = 2;
                radius_km = 12.0;
              }
              {
                name = "Werkstatt";
                lat = 52.5163;
                lon = 13.4549;
                lines = [
                  "S8"
                  "S9"
                ];
              }
            ];
          };

          # Stand-ins for the two LLM backend daemons (#694), so the hm-module
          # check below can turn both units on and force their bodies without
          # pulling a full workspace compile (hytte-claude-bridge) or llama-cpp
          # into the check's closure. Named after the binary each unit actually
          # invokes, so `lib.getExe` (bridge, via meta.mainProgram) and
          # `lib.getExe' … "llama-server"` (pet brain, by name) both resolve.
          stubClaudeBridge = pkgs.writeShellScriptBin "hytte-claude-bridge" "";
          stubLlamaCpp = pkgs.writeShellScriptBin "llama-server" "";

          # The hytte-ecal `probe` example binary + fixture sources (a
          # task-list and two calendars, one coloured and one not), for the
          # eds-nixos-test below. Since #588
          # this is a slice — a `cp` + a GApps wrap, no cargo and no crane —
          # exactly like the plugin packages above; since #1257 the binary it
          # copies is `probes`' (the checks-universe compile), not
          # `workspace`'s. Before #588 it was its own `buildDepsOnly` +
          # `buildPackage` pair with its own `src` filter, i.e. a second full
          # dependency compile per cold flake check.
          probe = pkgs.callPackage ./nix/probe.nix { inherit workspace probes; };
          # The hytte-services `wifi_probe` example binary, for the
          # wifi-nm-nixos-test below. Same slice treatment (#588/#1257) — it
          # was the third full dependency compile.
          wifiProbe = pkgs.callPackage ./nix/wifi-probe.nix { inherit workspace probes; };
          taskSource = pkgs.writeText "test-tasks.source" ''
            [Data Source]
            DisplayName=Test Tasks
            Enabled=true

            [Task List]
            BackendName=local
          '';
          # A writable local calendar the probe seeds FREQ=DAILY;COUNT=5
          # VEVENTs into, then expands via generate_instances — exercising the
          # RRULE-expansion path (#29) and the EXDATE recurrence-set modifier
          # (the #29 follow-up: one series cancels a day via EXDATE).
          calSource = pkgs.writeText "test-calendar.source" ''
            [Data Source]
            DisplayName=Test Calendar
            Enabled=true

            [Calendar]
            BackendName=local
            Color=#ff8800
          '';
          # The colourless twin (#1223 item 1 review, MED-5). With only the
          # coloured fixture seeded, the VM's `color=#ff8800` assertion is
          # satisfied by a `Source::color` that ignores the FFI read and returns
          # that literal — measured: that mutation keeps all 44 hermetic tests
          # AND the VM regex green. A second calendar that sets **no** `Color=`
          # makes the pair discriminating: the same run must print `color=(none)`
          # for this one, which no constant can do.
          #
          # `Uncoloured Calendar` sorts after `Test Calendar`, and the two
          # assertions key off the distinct display names rather than off
          # position, so neither the registry's ordering nor which calendar the
          # recurrence probe picks to write into can flip them.
          calSourceNoColor = pkgs.writeText "test-calendar-no-color.source" ''
            [Data Source]
            DisplayName=Uncoloured Calendar
            Enabled=true

            [Calendar]
            BackendName=local
          '';
        in
        {
          formatting = treefmt-eval.config.build.check self;

          # `options-doc` (#533/#614): pure eval plus one tiny C binary
          # (cmark-gfm) — no crane, nothing expensive — so there's no cost
          # excuse for `options-doc.yml`'s actual render+copy pipeline to go
          # unbuilt on every PR. Mirrors the `packages` output's binding (its
          # own `let`, hence the separate `pkgs.callPackage` call rather than
          # an `inherit` — same reason `trollshell` etc. below are
          # recomputed here too instead of reused across outputs).
          options-doc = pkgs.callPackage ./nix/options-doc.nix { inherit self pkgs; };

          # `nix flake check` only *builds* the derivations listed in `checks`
          # — it does not build `packages` just because they're evaluable.
          # Without these entries, CI (which runs flake check, not
          # `nix build`) can stay green while `nix build .#trollshell` or
          # `.#trollshell-control-center` is actually broken — the release
          # profile, `nix/package.nix`'s src filter, the assets derivation,
          # and the wrapper derivations are never exercised. See #449. Same
          # argument extends to `options-doc` (#614, bound above — already
          # in this attrset, so it isn't repeated in this `inherit`): without
          # it here, a build break in it (a bad cmark-gfm flag, a quoting
          # bug) stays green and first shows up as a red Pages deploy after
          # merge.
          inherit
            trollshell
            trollshell-control-center
            trollshell-agent-window
            hytte-infobroker
            hytte-claude-bridge
            ;

          # The shell's runtime closure must carry no WebKitGTK 6.0 (#1130 M1).
          # A `runCommand` over `exportReferencesGraph` — no compile, so it is
          # red in seconds, and it reads nix's own answer about the closure
          # rather than re-deriving one. See nix/checks/ for the whole story,
          # including why it names the ABI.
          shell-has-no-web-engine = pkgs.callPackage ./nix/checks/shell-has-no-web-engine.nix {
            inherit trollshell trollshell-control-center;
          };

          # The two nixosTest probe examples (`probe`, `wifi_probe`) must
          # never creep back into the `workspace` compile every package
          # output slices from (#1257) — see nix/checks/workspace-ships-no-
          # probes.nix for the full mechanism and how to falsify it.
          workspace-ships-no-probes = pkgs.callPackage ./nix/checks/workspace-ships-no-probes.nix {
            inherit workspace;
          };

          # Lint the entire workspace with pedantic-clean Clippy. Reuses
          # cargoArtifacts from the package build so dependencies aren't
          # recompiled from scratch. Must stay green because the workspace
          # denies clippy::all + clippy::pedantic and forbids unsafe.
          #
          # `--features system-tests` pulls the whole-file-gated integration
          # tests (crates/hytte-{bus,reactive,ui}/tests/*.rs) and the gated
          # `mod` blocks (hytte-ui's widget_tests/gtk_tests) into the lint
          # pass too — without it they're invisible to clippy, the same gap
          # #232 found for `cargo test` itself. Verified clean locally
          # (`cargo clippy --workspace --all-targets --features system-tests
          # -- -D warnings`) before wiring this in.
          clippy = craneLib.cargoClippy (
            trollshell.passthru.commonArgs
            // {
              cargoArtifacts = trollshell.passthru.cargoArtifacts;
              # `commonArgs.cargoExtraArgs` already carries `--workspace
              # --locked` (#572), so only the lint-specific flags go here; the
              # effective command is unchanged.
              #
              # Two passes in this one derivation, on the same cargoArtifacts
              # and target dir (#1542, #1563): with the feature, then without.
              # A `#[cfg(feature = "system-tests")]` item can be the only user
              # of a helper, so the feature-off build hits a dead-code error CI
              # never saw (#1541, #1486). crane's cargoClippy builds one
              # command line from `cargoClippyExtraArgs`, so pass 2 is a
              # `postBuild` command of its own rather than a second check name
              # (the workflow's layout guard diffs check names against jobs).
              # Not chained with `&&`: stdenv runs phases under `set -e`, which
              # ignores a failure on the left of `&&`, so a failing pass 1 would
              # go green. `commonArgs` sets no `postBuild`, so nothing is
              # clobbered.
              cargoClippyExtraArgs = "--all-targets --features system-tests -- -D warnings";
              postBuild = ''
                cargoWithProfile clippy ${trollshell.passthru.commonArgs.cargoExtraArgs} --all-targets -- -D warnings
              '';
              # This is a leaf/terminal check — nothing chains off its target
              # dir as `cargoArtifacts` — so don't pack it. crane defaults
              # `doInstallCargoArtifacts = true`, which would tar the whole
              # (multi-GiB) target dir into $out for no consumer, burning build
              # time and disk. Same fix + reason as system-tests below.
              doInstallCargoArtifacts = false;
            }
          );

          # The static counterpart to `clippy`, for a defect clippy cannot see
          # (#831): a `bind*` call site that discards the closure's own widget
          # parameter and uses a captured strong clone of the same widget
          # instead, pinning it for the binding's lifetime and defeating the
          # `WeakRef` contract in crates/hytte-reactive/src/bind.rs:16-22
          # (#224).
          #
          # This exists because the defect has already recurred once by the
          # only other means available: #772 fixed four sites and closed on a
          # hand-read inventory of four; #831 re-derived the list and found
          # twelve, so two thirds of it had been missed. #834 fixed all twelve
          # with the scanner this check now runs. A unit test can only cover one
          # site at a time and only where the widget is constructible without a
          # registered `Registry` — ten of the twelve are not — whereas the bug
          # is purely *syntactic*, which is exactly what a scanner sees.
          #
          # Deliberately not a crane derivation: it needs no compile, no
          # cargoArtifacts and no target dir, so it goes red in seconds on a
          # cold checkout instead of behind a full workspace build.
          #
          # `cd ${self}` rather than staging the three scanned trees into a
          # sandbox: it keeps the scanned-root list in one place (the script's
          # `DEFAULT_ROOTS`), makes every reported `file:line` a path a
          # developer can open as-is, and costs nothing extra — `formatting`
          # already realises `self` on every flake check. A root that goes
          # missing (a renamed tree) exits 2 rather than passing vacuously, as
          # does a scan that sees implausibly few call sites.
          bind-pins = pkgs.runCommand "trollshell-bind-pin-check" { nativeBuildInputs = [ pkgs.python3 ]; } ''
            cd ${self}
            python3 nix/lint-bind-pins.py
            touch $out
          '';

          # The root `[workspace.lints]` table and the two `unsafe` islands'
          # hand-mirrored copies (`crates/hytte-ecal/Cargo.toml`,
          # `crates/hytte-gl/Cargo.toml`) must agree on every lint except the
          # one `unsafe_code` line — Cargo's workspace-lints inheritance is
          # all-or-nothing, which is why the copies exist at all. Nothing
          # enforced that: deleting `pedantic` from an island leaves `cargo
          # clippy --workspace --all-targets -- -D warnings` and the whole of
          # `nix flake check` green, and one of the two crates where `unsafe`
          # is legal quietly stops being pedantic-checked (#1179, from the
          # #1162 sweep). Same posture as `bind-pins` above: a source-level
          # defect no compile in this flake can see, so a script rather than a
          # test, with no cargoArtifacts so it goes red in seconds. It also
          # asserts the other direction — every *non*-island member inherits
          # with `[lints] workspace = true` — so a third island cannot appear
          # unnoticed. `nix/lint-lints-tables.py`'s own header has the full
          # story, including why the five documented FFI-only `allow`s in
          # `hytte-ecal` are declared in the script rather than waved through.
          lints-tables =
            pkgs.runCommand "trollshell-lints-tables-check" { nativeBuildInputs = [ pkgs.python3 ]; }
              ''
                cd ${self}
                python3 nix/lint-lints-tables.py
                touch $out
              '';

          # `programs.trollshell.config.core-leds`'s nix-side vocabulary
          # (`style`/`fill` enums, `rows`'s cap) hand-mirrors Rust's
          # `DisplayStyle`/`parse_core_leds_fill`/`MAX_ROWS` (#1041, #1081
          # review M6) with nothing failing if the two drift — and this
          # option is explicitly the template nine more subsystem families
          # copy. Same posture as `bind-pins` above: a source-level defect no
          # compile in this flake can see, so a script rather than a test,
          # with no cargoArtifacts so it goes red in seconds.
          #
          # Deliberately NOT a `cargo test`: a first version of this lived in
          # `trollshell/src/config/core_leds.rs` reading
          # `nix/module-common.nix` off disk via `CARGO_MANIFEST_DIR`, and it
          # passed locally while failing in CI — `nix/package.nix`'s crane
          # source filter keeps only `.rs`/`.toml`/lockfile/CSS/shader files,
          # so the sandboxed `workspace` compile `cargo test --workspace`
          # runs inside has no `.nix` files at all (the same `include_str!`
          # trap CLAUDE.md documents for `assets/`, reached by
          # `std::fs::read_to_string` instead). Widening the crane filter to
          # keep `*.nix` was rejected — every `.nix` edit would then
          # invalidate `workspace`'s source hash and force a full recompile.
          # `nix/lint-config-vocab.py`'s own header has the full story: since
          # #1375 it parses the FOUR `hytte-config` `Subsystem` families' own
          # `SCHEMA` consts (`core-leds`, `workspaces`, `agents`, `stats`)
          # and compares the two of them with a
          # `programs.trollshell.config.<family>` block today (`core-leds`,
          # `agents`) — the leaf set both directions, bounds/enums/type
          # shape, and each nix `description`'s first sentence against the
          # schema's own `doc` — retiring the parser-function scrape
          # (`fill_parser_vocab`, `agents_option_levels`, `DisplayStyle::ALL`,
          # …) the script read before. `workspaces`/`stats` are parsed and
          # leaf-counted but have no nix surface yet (#1374 is the standing
          # proposal to give them one); the retained `places`/
          # `plugins.<id>.mount` mirrors (#1339 item 2, #1161) are untouched.
          config-vocab =
            pkgs.runCommand "trollshell-config-vocab-check" { nativeBuildInputs = [ pkgs.python3 ]; }
              ''
                cd ${self}
                python3 nix/lint-config-vocab.py
                touch $out
              '';

          # `programs.trollshell.claudeBridge.baseUrl` (`nix/module-common.nix`)
          # is a plain nix string literal naming the same socket
          # `crates/hytte-ai-providers/src/unix.rs`'s `BRIDGE_SOCKET_DIR`/
          # `BRIDGE_SOCKET_FILE`/`BRIDGE_BASE_URL` constants define, and both
          # that crate's and `crates/hytte-claude-bridge/src/main.rs`'s module
          # docs restate in prose (#1099 review M1, #1100; hardened against a
          # #1103 adversarial review's M1/M2/L1/L2 on the nix-to-Rust seam and
          # the doc-prose scan). The Rust constants are already pinned against
          # raw literals by plain `cargo test`
          # (`bridge_url_resolves_to_the_bridge_socket_path`,
          # `the_socket_path_is_the_one_the_client_dials`); nothing compiles
          # the nix literal or either crate's doc prose against them — #1099's
          # review measured that a rename of the Rust file name left
          # `cargo test`, `cargo clippy` and every module-eval check green,
          # because the daemon binds a path only a live session would notice
          # went stale. Same posture as `bind-pins` above: a source-level
          # defect no compile in this flake can see, so a script rather than a
          # test, with no cargoArtifacts so it goes red in seconds.
          # `nix/lint-bridge-socket.py`'s own header has the full story,
          # including why this is not a `cargo test` (the `config-vocab`
          # crane-filter reasoning applies unchanged).
          bridge-socket =
            pkgs.runCommand "trollshell-bridge-socket-check" { nativeBuildInputs = [ pkgs.python3 ]; }
              ''
                cd ${self}
                python3 nix/lint-bridge-socket.py
                touch $out
              '';

          # The preem GL renderer's shaders, compiled in the dialect the shell
          # compiles them in (#893 stage B). Same posture and same reasons as
          # `bind-pins` above: a source-level defect no compile in this flake
          # can see, checked by a script rather than a test, with no
          # cargoArtifacts so it goes red in seconds.
          #
          # Nothing else looks inside those files. They are `include_str!`'d
          # `&'static str`s until a *driver* compiles them, and no check here
          # does — `system-tests` gained a software GL driver (llvmpipe, via
          # `mesa`, #1036) so its own GL-context tests now run for real, but
          # those tests exercise only inline dummy shaders defined in the test
          # module, never these actual `preem_gl`/shader-widget source files.
          # So without this a typo'd identifier ships green and surfaces as a
          # blank chip on glass.
          #
          # The design spec's CI table named **naga** for this row. Measured, it
          # cannot do the job: naga 26's GLSL frontend rejects the entire ES
          # profile — `#version 300/310/320 es` each come back
          # `InvalidVersion(N)` + `InvalidProfile("es")`, so the spec's own
          # fallback (decision 6, "drop to 310 es") does not reach either — and
          # at `#version 450` it stops on `NotImplemented("variable
          # qualifier")` for the `flat in` / `precision` declarations these
          # shaders are written with. The spec preferred naga because glslang is
          # C++ FFI that would have to live in the `hytte-gl` unsafe island: a
          # real objection to *linking* a validator in for #893's untrusted
          # plugin shaders, and none at all to running the binary at build time.
          # So this is glslang, it validates the real `#version 320 es`, and it
          # adds zero `Cargo.lock` entries.
          glsl =
            pkgs.runCommand "trollshell-glsl-check"
              {
                nativeBuildInputs = [
                  pkgs.python3
                  pkgs.glslang
                ];
              }
              ''
                cd ${self}
                python3 nix/lint-glsl.py --self-test
                python3 nix/lint-glsl.py
                touch $out
              '';

          # `crates/trollshell-control-center/src/plugins_tab.rs`'s
          # `manifest_id_of_exec` is a hand transcription of this file's own
          # `inferManifestId` above — the rule that turns a plugin's `exec`
          # basename into the id it registers under, which the control-center
          # reads back off a plugin to decide which settings-form family (if
          # any) that plugin owns. Nothing checked the two agreed (#1372, from
          # the #1365 adversarial review's L5): a plugin whose family lookup
          # depends on the id (e.g. `stats`) could silently stop mounting a
          # form if either side drifted, with no error — "no family" is a
          # legitimate answer. Same posture as `bind-pins` above: a
          # source-level defect no compile in this flake can see, so a script
          # rather than a test, with no cargoArtifacts so it goes red in
          # seconds; the Rust side is graded separately, by
          # `checks.workspace-tests`'
          # `manifest_id_of_exec_matches_the_shared_table` test — both read
          # the SAME table, `nix/manifest-id-cases.txt`, whose own header has
          # that table's provenance. `nix/lint-manifest-id.py`'s own header
          # has the full story, including why this re-parses the nix rule's
          # literals out of source on every run (so a changed literal is
          # caught as real per-row drift) rather than shelling out to `nix
          # eval` from inside the sandbox (recursive Nix, not enabled here).
          lint-manifest-id =
            pkgs.runCommand "trollshell-lint-manifest-id-check" { nativeBuildInputs = [ pkgs.python3 ]; }
              ''
                cd ${self}
                python3 nix/lint-manifest-id.py
                touch $out
              '';

          # Run the hermetic internals suite (#1115): `cargo test --workspace`
          # WITHOUT `--features system-tests` — the same command
          # `nix/package.nix`'s `workspace` derivation ran under its own
          # `doCheck = true` before #1115 turned that off so a consumer's
          # `nix build` doesn't pay for it (and so the deps stage feeding it,
          # `cargoArtifactsBinOnly`, doesn't have to compile the
          # dev-dependency graph for every consumer either — see that file's
          # `cargoArtifacts`/`cargoArtifactsBinOnly` split). Same tests, same
          # gate, only moved to where the gate lives: `nix flake check`
          # already builds the package (#449) and already runs
          # `system-tests` as its own check below; the hermetic suite had no
          # check of its own and rode the package instead.
          #
          # Shape matches hyperhive's own split for the identical problem
          # (Mara, #1115): `hyperhive/nix/rust.nix:43-94` two named
          # `buildDepsOnly` caches, one per audience;
          # `hyperhive/nix/packages/default.nix:61-68` the deploy path takes
          # the no-test-graph one; `hyperhive/nix/checks.nix:58-73` the check
          # takes the one WITH the test graph via a plain `craneLib.cargoTest`
          # rather than `mkCargoDerivation`. Same trade here: `cargoTest`
          # hardcodes `checkPhaseCargoCommand` to `cargoWithProfile test
          # ${cargoExtraArgs} ${cargoTestExtraArgs}`, which is fine for a
          # plain hermetic run — `system-tests` below needs `mkCargoDerivation`
          # directly only because it wraps that command in `xvfb-run` for a
          # display, which this check doesn't need.
          #
          # `trollshell.passthru.commonArgs` already carries `cargoExtraArgs =
          # "--workspace --locked"` (#572, one cargo scope for every stage),
          # so — unlike hyperhive's own `cargo-test`, which has no such shared
          # scope and spells `cargoTestExtraArgs = "--workspace";` itself —
          # nothing further is needed here to get `--workspace`; leaving
          # `cargoTestExtraArgs` at `cargoTest`'s own default (`""`) matches
          # how `clippy` above already reuses the same `cargoExtraArgs` and
          # only adds its own check-specific flags.
          #
          # `cargoArtifacts = trollshell.passthru.cargoArtifacts`, NOT
          # `cargoArtifactsBinOnly`: since #1115 the former is the one built
          # with `buildDepsOnly`'s own default `doCheck = true` (dev-deps +
          # test harnesses compiled and cached), same cache `clippy` above
          # already reuses — the latter has no dev-dependency graph for a
          # `cargo test` run to build against.
          workspace-tests = craneLib.cargoTest (
            trollshell.passthru.commonArgs
            // {
              cargoArtifacts = trollshell.passthru.cargoArtifacts;
              # The same icon-theme gate `nix/package.nix`'s `preCheck` carried
              # before #1115 — see
              # `every_icon_name_exists_in_the_adwaita_theme_on_the_search_path`
              # (crates/hytte-plugin-niri-layouts/src/plugin.rs). nixpkgs puts
              # no icon theme on a build's `XDG_DATA_DIRS` of its own accord,
              # so without this the test silently *skips* instead of gating
              # anything; `TROLLSHELL_REQUIRE_ICON_THEME=1` turns a missing
              # theme into a failure instead, so it can never rot back into
              # a silent no-op. `system-tests` below carries its own copy for
              # the same reason (#1053 review) and this check inherits
              # neither.
              preCheck = ''
                export XDG_DATA_DIRS="${pkgs.adwaita-icon-theme}/share''${XDG_DATA_DIRS:+:$XDG_DATA_DIRS}"
                export TROLLSHELL_REQUIRE_ICON_THEME=1
                # #1595: a build sandbox has no system zoneinfo, so a test that
                # needs libical's builtin zones (`/freeassociation.sourceforge.net/<IANA>`)
                # or a named zone through the real `Local` skips here and only
                # ever ran on a dev machine. `TZDIR` points libical and glibc at
                # nixpkgs' `tzdata`; `TROLLSHELL_REQUIRE_TZDATA=1` is the
                # fail-instead-of-skip switch on the `REQUIRE_ICON_THEME`
                # precedent above (read by a tzdata-needing test's skip helper,
                # if it has one). `system-tests` carries its own copy.
                export TZDIR="${pkgs.tzdata}/share/zoneinfo"
                export TROLLSHELL_REQUIRE_TZDATA=1
                # #1643, same switch shape: hytte-sensors' RLIMIT_NPROC
                # spawn-failure test passes without checking anything where the
                # limit does not bind (real root), and a passing test's
                # `skipped:` line never reaches the log. The sandbox's build user
                # is unprivileged, so the limit binds here and a skip can only
                # mean the test went vacuous: fail it instead.
                export TROLLSHELL_REQUIRE_NPROC=1
              '';
              # Leaf/terminal check: nothing consumes its target dir. Same
              # `doInstallCargoArtifacts = false` reasoning as `system-tests`
              # below — crane's default packs the whole (multi-GiB) target
              # dir into `$out`, which is pure waste for a check nothing
              # chains off of.
              doInstallCargoArtifacts = false;
            }
          );

          # Gate rustdoc warnings on the workspace's docs (#1328): a
          # `private_intra_doc_links` or `broken_intra_doc_links` warning is a
          # broken link on a **published** API page — the one place a plugin
          # author reads the SDK — and nothing caught it before this: `cargo
          # doc` was not part of `nix flake check`, so PR #1322 shipped ten
          # `private_intra_doc_links` warnings on `hytte-plugin`'s public
          # `effective_mount`/`effective_mount_from` docs unnoticed. Own leaf
          # row, on the `workspace-tests` precedent above — not folded into
          # it, since a doc build is its own failure mode and `glsl`/
          # `bind-pins`/`lints-tables` already establish that a leaf check
          # gets its own row rather than riding an existing one. Shares
          # `cargoArtifacts` with the checks above instead of compiling its
          # own dependency graph.
          #
          # `craneLib.cargoDoc` defaults `cargoDocExtraArgs` to `--no-deps`
          # (only this workspace's own docs, not every dependency's) and
          # `cargoExtraArgs` to `--locked`; `commonArgs.cargoExtraArgs`
          # already carries `--workspace --locked` (#572), so its own call
          # would run exactly `cargo doc --workspace --locked --no-deps`,
          # matching the `cargo doc --workspace --no-deps` in the issue and
          # CLAUDE.md — but `cargo doc` documents only a package's **lib**
          # target, and only its `pub` items, so no private item anywhere in
          # this workspace was ever rustdoc'd, and no module that lives only
          # in a same-named **bin** target's own tree (`trollshell/src/
          # main.rs`'s, `plugin_launcher.rs` among it) was reachable at all
          # (#1403). Measuring `cargo rustdoc -p trollshell --bin trollshell
          # -- --document-private-items` against `origin/main` gives 73
          # warnings — 70 of them in modules `lib.rs` also compiles (missed
          # only because the lib pass never turns on private items), and just
          # 3 truly bin-only (`commands.rs:71`, `plugin_launcher.rs:150`,
          # `:1477`) — #1403's own framing ("everything that lives only in
          # `main.rs`'s tree went unchecked") named the smaller half; #1406's
          # review measured the real one.
          #
          # `craneLib.cargoDoc` cannot host that second command: `lib/
          # cargoDoc.nix` hardcodes `buildPhaseCargoCommand` to its one
          # `cargo doc` call and silently drops any override, the same reason
          # `system-tests` above reaches for `mkCargoDerivation` directly
          # instead of `cargoTest`. `cargo rustdoc` also refuses `--workspace`
          # outright (it only ever checks one target), so every per-package
          # invocation below names `-p <pkg> --bin <pkg>` directly rather than
          # reading `cargoExtraArgs`. `--document-private-items` is already
          # what cargo passes a bin's own rustdoc invocation by default
          # (`cargo rustdoc -v -p trollshell --bin trollshell` shows it on
          # the `--crate-type bin` line with no flag at all) — spelled out
          # anyway because it is the one thing this whole second command is
          # *for*, and a reader should not have to know cargo's default to
          # see that. `RUSTDOCFLAGS="-D warnings"` is what turns a warning
          # into a build failure for **every** command here — `cargo doc`/
          # `cargo rustdoc` alone exit 0 on one — since it is one env var the
          # whole derivation shares, not a per-command flag.
          #
          # #1403 shipped checking only `trollshell` itself; #1406's review
          # found the same gap open on four more packages — every package
          # whose **bin** target shares its **lib** target's crate name is
          # the exact condition `cargo doc` silently skips (rust-lang/
          # cargo#6313's "output filename collision"), and that is not just
          # `trollshell`. `same_name_bins` below asks `cargo metadata` for
          # that condition directly rather than hand-listing the packages it
          # is currently true for (`hytte-plugin-agents`, `hytte-plugin-
          # stats`, `trollshell-agent-window` and `hytte-plugin-infobroker`,
          # at the time of writing — `ls crates/hytte-plugin-*` rots, a nix
          # attribute list would too), so a new package of this shape is
          # covered the day it lands rather than the day someone remembers to
          # add a line. Target names are normalized (hyphens to underscores)
          # before comparing: a lib target's name is always its package name
          # with hyphens replaced (crate identifiers cannot contain them), a
          # bin target's keeps the package's own spelling, and `trollshell`'s
          # own crate name happens to have no hyphens at all, which is why
          # the original single-package line here never needed this step.
          # The `grep -qx trollshell` guard is the "a static list needs a
          # completeness check" rule turned around: rather than asserting a
          # hand-kept list is complete, it asserts the *derivation* is —
          # `trollshell` is the one package #1403 already proved belongs in
          # this set, so its absence means the metadata/jq query broke, not
          # that the workspace shrank.
          #
          # Every one of the four added packages writes into the exact same
          # per-crate `target/doc/<crate>/` directory its own lib pass (in
          # the workspace `cargo doc` above) already populated — the same
          # collision `trollshell` has always had, just once per package
          # instead of once. Left alone, each per-package `cargo rustdoc`
          # call below would silently replace that package's lib pages with
          # its bin pages, and the install phase would ship whichever ran
          # last. Nothing in the tree **consumes** `$out/share/doc` (this
          # check only builds it), so nothing was actually broken by that —
          # but an earlier revision of this comment claimed "one move
          # captures both invocations' output", which was not quite true (a
          # #1406 review finding: the bin's pages really do replace the lib's
          # for the one package that collides). The install phase below keeps
          # both instead of asserting it doesn't need to: the workspace
          # pass's output is copied aside into `workspace-doc/` before any
          # bin pass can touch `target/doc`, and each bin pass's own
          # `target/doc/<crate>/` subtree is copied into `bin-doc/<pkg>/`
          # right after it runs, before the next package's pass reuses
          # `target/doc` again. `installPhaseCommand` moves those two saved
          # copies to `$out/share/doc` (every lib crate, `--no-deps` —
          # unaffected by any of this) and `$out/share/doc-bins/<pkg>/
          # <crate>/` (that one package's bin pages, private items included)
          # rather than `lib/cargoDoc.nix`'s own single `mv`.
          #
          # This is not free: `-p <pkg>` resolves a narrower feature union
          # than `--workspace` did (the #587 trap: `tokio` without `signal`,
          # `glib` without `v2_68`/`v2_70`, `ureq` without `json`, for
          # `-p trollshell` alone), so cargo re-checks a chunk of the
          # dependency graph under every package's own feature set instead of
          # reusing `cargoArtifacts` untouched — the PR that added the four
          # extra packages measured and reported per-package numbers rather
          # than fixing this here; `resolver.feature-unification =
          # "workspace"` would, but this toolchain's cargo still answers
          # `warning: ignoring resolver.feature-unification without
          # -Zfeature-unification`. Affordable on this check's own runner, so
          # left as a known, growing cost rather than a reason to check only
          # one package.
          #
          # #1429: neither pass above ever checks a **lib** target's own
          # private items. The workspace `cargo doc --no-deps` pass documents
          # every lib crate but only its `pub` surface; `same_name_bins`'s
          # `--document-private-items` pass documents a **bin** target's own
          # private tree, but a bin target compiles its same-named lib as an
          # ordinary external dependency — only the lib's `pub` items are
          # visible to it, same as any other consumer — so a package whose
          # `main.rs` is a thin wrapper around its own lib
          # (`hytte-plugin-stats`, `hytte-plugin-agents`, …) had its lib's
          # private items checked nowhere at all, and neither did a lib-only
          # crate with no bin (`hytte-bus`, `hytte-preem`, …), which
          # `same_name_bins` never reaches in the first place. Measured: 81
          # warnings across the 19 workspace members that carry a `lib`
          # target, none of them caught by either pass above (#1429/#1430).
          #
          # `lib_pkgs` below asks `cargo metadata` for that condition directly
          # (`.targets[] | .kind | index("lib")`) instead of a hand-kept list,
          # on `same_name_bins`'s own precedent just above — a new lib crate
          # is covered the day it lands. The `grep -qx hytte` guard is the
          # same "assert the derivation, not a hand list" check
          # `same_name_bins` already makes, against a *different*
          # always-true member on purpose: `hytte` carries no bin target at
          # all, so its presence proves this query is finding lib crates and
          # not silently reusing `same_name_bins`'s own list. Each pass writes
          # into the same `docRoot/<crate>/` the workspace and bin passes
          # already used, so — same reasoning as the bin loop above — the
          # install phase below saves each package's output aside into
          # `lib-doc/<pkg>/<crate>/` right after its own `cargo rustdoc` call,
          # before the next package's call reuses `target/doc` again.
          rustdoc = craneLib.mkCargoDerivation (
            trollshell.passthru.commonArgs
            // {
              pnameSuffix = "-doc";
              cargoArtifacts = trollshell.passthru.cargoArtifacts;
              nativeBuildInputs = trollshell.passthru.commonArgs.nativeBuildInputs ++ [ pkgs.jq ];
              RUSTDOCFLAGS = "-D warnings";
              buildPhaseCargoCommand = ''
                cargoWithProfile doc --workspace --locked --no-deps

                docRoot="''${CARGO_TARGET_DIR:-target}/''${CARGO_BUILD_TARGET:-}/doc"
                if ! [ -d "$docRoot" ]; then
                  docRoot="''${CARGO_TARGET_DIR:-target}/doc"
                fi
                mkdir -p workspace-doc
                cp -r "$docRoot"/. workspace-doc/

                same_name_bins=$(cargo metadata --offline --no-deps --format-version 1 | jq -r '
                  .packages[] as $p
                  | ($p.targets | map(select(.kind | index("lib")) | .name | gsub("-"; "_"))) as $libs
                  | ($p.targets | map(select(.kind | index("bin")) | .name | gsub("-"; "_"))) as $bins
                  | select(any($libs[]; . as $l | $bins | index($l) != null))
                  | $p.name
                ')
                if ! grep -qx trollshell <<< "$same_name_bins"; then
                  echo "checks.rustdoc: same-name-bin derivation did not include trollshell (cargo metadata/jq query broken)" >&2
                  exit 1
                fi

                mkdir -p bin-doc
                for pkg in $same_name_bins; do
                  cargoWithProfile rustdoc -p "$pkg" --locked --bin "$pkg" -- --document-private-items
                  crate="$(printf '%s' "$pkg" | tr '-' '_')"
                  mkdir -p "bin-doc/$pkg"
                  cp -r "$docRoot/$crate" "bin-doc/$pkg/$crate"
                done

                lib_pkgs=$(cargo metadata --offline --no-deps --format-version 1 | jq -r '
                  .packages[] | select(.targets[] | .kind | index("lib")) | .name
                ')
                if ! grep -qx hytte <<< "$lib_pkgs"; then
                  echo "checks.rustdoc: lib-package derivation did not include hytte (cargo metadata/jq query broken)" >&2
                  exit 1
                fi

                mkdir -p lib-doc
                for pkg in $lib_pkgs; do
                  cargoWithProfile rustdoc -p "$pkg" --locked --lib -- --document-private-items
                  crate="$(printf '%s' "$pkg" | tr '-' '_')"
                  mkdir -p "lib-doc/$pkg"
                  cp -r "$docRoot/$crate" "lib-doc/$pkg/$crate"
                done
              '';
              # Leaf/terminal check: nothing consumes its target dir (this
              # already matches `cargoDoc`'s own default, spelled out here
              # for the same reason `workspace-tests` above does).
              doInstallCargoArtifacts = false;
              # See the long comment above `rustdoc` for why this installs
              # three trees rather than `lib/cargoDoc.nix`'s single `mv`:
              # `$out/share/doc` is the workspace pass's own output (every
              # lib crate, `--no-deps`), saved aside before any bin or lib
              # private-items pass could overwrite it; `$out/share/doc-bins/
              # <pkg>/<crate>/` is one same-name-bin package's bin-only pages;
              # `$out/share/doc-libs/<pkg>/<crate>/` is one lib package's own
              # private-items pages (#1429) — both saved right after their own
              # `cargo rustdoc` call and before the next package's call reuses
              # `target/doc`.
              installPhaseCommand = ''
                mkdir -p $out/share
                mv workspace-doc $out/share/doc
                mv bin-doc $out/share/doc-bins
                mv lib-doc $out/share/doc-libs
              '';
            }
          );

          # Run the `system-tests` cargo-feature bucket (#232): the
          # whole-file-`#![cfg(feature = "system-tests")]` integration tests
          # in hytte-bus/hytte-reactive/hytte-ui, plus the `#[cfg(all(test,
          # feature = "system-tests"))]` GTK unit-test modules in hytte-ui,
          # PLUS the #893 stage B CPU/GL parity harness. Split out to
          # nix/checks/system-tests.nix (#1102), mirroring how `packages`
          # already lives under `nix/*.nix` — see that file for the full
          # rationale (why mkCargoDerivation, the llvmpipe/systemd preCheck,
          # the parity gate). This call passes exactly what the block used
          # to close over here: `craneLib` and the two
          # `trollshell.passthru.*` values it read off the package
          # derivation (`pkgs` is auto-supplied by `callPackage`) — plus,
          # since #1413, the package's `assets` derivation, whose
          # `share/trollshell` the check exports as `TROLLSHELL_DATA_DIR`.
          system-tests = pkgs.callPackage ./nix/checks/system-tests.nix {
            inherit craneLib;
            commonArgs = trollshell.passthru.commonArgs;
            cargoArtifacts = trollshell.passthru.cargoArtifacts;
            assets = trollshell.passthru.assets;
          };

          # Evaluate homeModules.default against a real home-manager module set so
          # the config bodies (systemd user units, session vars, the swaybg gate,
          # the awww assertion) are actually forced — not just parsed. Builds a
          # trivial derivation that deepSeq's the config attrs that hold those
          # bodies, so a broken body fails the check rather than silently lurking.
          hm-module =
            let
              hm = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                modules = [
                  self.homeModules.default
                  {
                    home = {
                      username = "alice";
                      homeDirectory = "/home/alice";
                      stateVersion = "24.11";
                      # `nixpkgs.follows = "nixpkgs"` means HM and nixpkgs ride
                      # the same unstable channel but report different release
                      # numbers; the check is module-eval coverage, not a
                      # release-matched deployment, so silence the warning.
                      enableNixpkgsReleaseCheck = false;
                    };
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      enableSessionExtras = true;
                      weather.fallbackCity = "Berlin";
                      systemd.target = "niri-session.target";
                      # The two LLM backend units (#694). Both on, so their unit
                      # bodies are forced rather than left behind an unevaluated
                      # `lib.mkIf false`, and so the bridge's timeout-ordering
                      # assertion is *constructed* (it lives inside the
                      # claudeBridge mkIf, which the note on the nixos-module
                      # check below explains would otherwise be invisible).
                      claudeBridge = {
                        enable = true;
                        package = stubClaudeBridge;
                        model = "claude-haiku-4-5";
                        # 15 < the pet's 20 below: the ordering invariant the
                        # module asserts, exercised with a raised client budget
                        # rather than the compiled 10s fallback.
                        timeoutSeconds = 15;
                      };
                      petBrain = {
                        enable = true;
                        package = stubLlamaCpp;
                        model = "/var/empty/brain.gguf";
                        # A `%` and a `$` in an argument: systemd expands both inside
                        # single quotes, so they must reach ExecStart doubled (and the
                        # arg double-quoted) or llama-server gets a rewritten argv.
                        extraArgs = [
                          "--ctx-size"
                          "1024"
                          "--alias"
                          "100%$x y"
                        ];
                      };
                      # plugins (#350/#355, attrsOf keyed by id): `demo` is
                      # declared enabled; `off` must render declared-but-off.
                      # `demo` spells `enable = true` since #1400 flipped the
                      # default to off (that makes it a pin, too).
                      plugins = {
                        demo = {
                          package = stubPlugin;
                          enable = true;
                          env.DEMO_TOKEN = "hunter2";
                        };
                        off = {
                          package = stubPlugin;
                          enable = false;
                        };
                        # The client half of the bridge's timeout invariant
                        # (#694): a `pet` whose PET_LLM_URL is the bridge's
                        # `baseUrl` is what switches that assertion from
                        # vacuously true to a real comparison (#1400 review,
                        # finding 2), and PET_LLM_TIMEOUT_SECS is the string
                        # the module has to parse the way the plugin does
                        # (#699/#711).
                        pet = {
                          package = stubPlugin;
                          env = {
                            # The #993 shape: a same-uid socket, not a port.
                            # Spelled out rather than referenced through
                            # `config` (this fixture module takes no arguments)
                            # — the probe below asserts it equals the read-only
                            # `claudeBridge.baseUrl` a real config would use.
                            PET_LLM_URL = "unix://$XDG_RUNTIME_DIR/trollshell/claude-bridge.sock";
                            PET_LLM_TIMEOUT_SECS = "20";
                          };
                        };
                      };
                    };
                  }
                  # A second module contributing to the *same* plugin key —
                  # attrsOf submodules must merge per-field across modules
                  # (the point of #355), not conflict or drop an entry.
                  { programs.trollshell.plugins.demo.env.DEMO_EXTRA = "1"; }
                ];
              };
              cfg = hm.config;
              # Force the module's config bodies: the systemd user units (incl.
              # the swaybg unit the extras bundle starts under the default
              # backend), the session vars, and every assertion's *predicate* (so
              # the awww-channel assertion in hm-module.nix actually runs). Only
              # the predicates, not the messages — a message is the lazy
              # explanation shown when an assertion fails, so forcing it would be
              # both pointless and prone to evaluating intentionally-deferred text.
              units = cfg.systemd.user.services;
              # The declarative plugin launch state (#419): the module renders
              # the plugins option to trollshell/plugins.json — read back here
              # from the generated file's text — instead of emitting units.
              # fromJSON forbids string context (the exec store path), and this
              # probe only inspects the eval, so discarding it is sound here.
              pluginsState = builtins.fromJSON (
                builtins.unsafeDiscardStringContext cfg.xdg.configFile."trollshell/plugins.json".text
              );
              probe =
                # #1542: the extras bundle starts the swaybg unit under the
                # default backend (the NixOS side is pinned in `nixos-module`).
                assert units ? swaybg;
                # plugins (#419): entries render to the launch-state file, not
                # static units; enable = false is *declared disabled* (listed,
                # not auto-launched) rather than filtered out; and the demo
                # entry's env still merges per-field across the two modules
                # above (#355).
                assert !(units ? trollshell-plugin-demo);
                assert !(units ? trollshell-plugin-off);
                assert pluginsState.plugins.demo.exec == pkgs.lib.getExe stubPlugin;
                assert pluginsState.plugins.demo.enabled;
                assert pluginsState.plugins.demo.env.DEMO_TOKEN == "hunter2";
                assert pluginsState.plugins.demo.env.DEMO_EXTRA == "1";
                assert !pluginsState.plugins.off.enabled;
                # #813 item 2: the fixture above sets systemd.target =
                # "niri-session.target", so the rendered launch state must carry
                # that same value as its top-level "target" key (#707) — the
                # plugin units and the shell's own unit have to bind to the
                # same session target, or teardown comes apart again. The
                # complementary "absent when left at the default" half of this
                # invariant needs its own fixture (this one already forces a
                # non-default target for the LLM-unit assertions below) — see
                # hm-module-plugin-target-default.
                assert pluginsState.target == "niri-session.target";
                # The claude bridge (#866) is a PLUGIN now, not a unit: enabling
                # it must render `plugins.claude-bridge` into the launch state
                # and declare no `trollshell-claude-bridge` unit at all. The
                # negative is the load-bearing half — a stray unit alongside the
                # plugin entry would run the bridge twice and the second copy
                # would find the socket already live and refuse to start.
                assert !(units ? trollshell-claude-bridge);
                assert
                  let
                    b = pluginsState.plugins.claude-bridge;
                  in
                  b.exec == pkgs.lib.getExe stubClaudeBridge
                  && b.enabled
                  # #993: no port is rendered at all, because the bridge
                  # listens on a same-uid socket whose path is not
                  # configurable. The negative is the load-bearing half — a
                  # CLAUDE_BRIDGE_PORT back in this env would mean somebody
                  # restored a listener every local uid can reach.
                  && !(b.env ? CLAUDE_BRIDGE_PORT)
                  && b.env.CLAUDE_BRIDGE_MODEL == "claude-haiku-4-5"
                  && b.env.CLAUDE_BRIDGE_TIMEOUT_SECS == "15"
                  # The default mode, i.e. one that spawns `claude`…
                  && b.env.CLAUDE_BRIDGE_MODE == "subscription"
                  # …so the `anthropic` slot must NOT be declared: an injected
                  # ANTHROPIC_API_KEY is a startup refusal there, not a
                  # credential (#752). The `api` half of this invariant has its
                  # own fixture, hm-module-claude-bridge-api below.
                  && b.secrets == [ ]
                  # THE BILLING/REDIRECT SCRUB (#866, extended #994). The
                  # retired unit's `UnsetEnvironment=` is re-expressed as EMPTY
                  # env values, which is what stops an inherited
                  # ANTHROPIC_API_KEY — or a stray ANTHROPIC_BASE_URL — from
                  # restart-looping the bridge, or silently redirecting it, in
                  # the default mode. Losing any of these is a silent
                  # regression that only bites the users who happen to export
                  # one, so each is asserted by content.
                  && b.env.ANTHROPIC_API_KEY == ""
                  && b.env.ANTHROPIC_AUTH_TOKEN == ""
                  && b.env.CLAUDE_CODE_OAUTH_TOKEN == ""
                  && b.env.CLAUDE_CODE_USE_BEDROCK == ""
                  && b.env.CLAUDE_CODE_USE_VERTEX == ""
                  && b.env.CLAUDE_CODE_USE_FOUNDRY == ""
                  && b.env.ANTHROPIC_BASE_URL == ""
                  && b.env.ANTHROPIC_BEDROCK_BASE_URL == ""
                  && b.env.ANTHROPIC_VERTEX_BASE_URL == ""
                  && b.env.ANTHROPIC_FOUNDRY_BASE_URL == ""
                  && b.env.ANTHROPIC_FOUNDRY_RESOURCE == ""
                  && b.env.ANTHROPIC_FOUNDRY_AUTH_TOKEN == ""
                  && b.env.ANTHROPIC_FOUNDRY_API_KEY == ""
                  && b.env.ANTHROPIC_CUSTOM_HEADERS == "";
                # #993, the client half: `claudeBridge.baseUrl` is read-only and
                # is exactly what a plugin's `*_LLM_URL` has to carry — the
                # replacement for the two-things-must-agree-on-one-number job
                # `claudeBridge.port` used to do. `$XDG_RUNTIME_DIR` is left
                # unexpanded on purpose; logind mints it at login, so nix
                # cannot know it and `hytte-ai-providers` resolves it in the
                # consuming plugin's own process.
                assert pluginsState.plugins.pet.env.PET_LLM_URL == cfg.programs.trollshell.claudeBridge.baseUrl;
                assert pkgs.lib.hasPrefix "unix://" cfg.programs.trollshell.claudeBridge.baseUrl;
                assert units ? trollshell-pet-brain;
                # `builtins.toString` because home-manager's unitOption merge
                # hands some of these back list-wrapped (ExecStart below is
                # `[ "…" ]`, not `"…"`) — toString is identity on a plain string
                # and space-joins the one-element list, so the assertions hold
                # whichever shape the merge produces.
                # petBrain.model is a runtime path, so it gates the unit rather
                # than entering the closure, and lands in llama-server's argv.
                # #1542: the shell unit never hits systemd's default start limit
                # (5 starts in 10 s), so back-to-back restarts cannot leave no bar.
                assert units.trollshell.Unit.StartLimitIntervalSec == 0;
                assert
                  builtins.toString units.trollshell-pet-brain.Unit.ConditionPathExists == "/var/empty/brain.gguf";
                assert
                  let
                    exec = builtins.toString units.trollshell-pet-brain.Service.ExecStart;
                  in
                  pkgs.lib.hasInfix "--model \"/var/empty/brain.gguf\"" exec
                  && pkgs.lib.hasInfix "--port 8080" exec
                  && pkgs.lib.hasSuffix "\"--ctx-size\" \"1024\" \"--alias\" \"100%%$$x y\"" exec;
                builtins.deepSeq {
                  userUnits = units;
                  sessionVars = cfg.home.sessionVariables;
                  assertionPredicates = map (a: a.assertion) cfg.assertions;
                } "ok";
            in
            pkgs.runCommand "trollshell-hm-module-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # #813 item 2's other half: a *separate* homeManagerConfiguration
          # evaluation, deliberately not folded into the hm-module fixture
          # above. That fixture always sets systemd.target =
          # "niri-session.target" (needed to exercise the LLM-backend-unit
          # assertions), so it can only prove the "target" key is emitted
          # when set — never that it's OMITTED when left at the default. The
          # omission is the half that actually protects the #707 fingerprint
          # invariant: a default-configured session's rendered plugins.json
          # must stay byte-identical to the pre-#707 file, so upgrading
          # recycles no already-running plugin (see the pluginsState comment
          # in nix/hm-module.nix). It is also the half a later refactor
          # breaks silently — the plugins would keep launching, just bound to
          # the wrong target, which is the original #707 defect returning by
          # the back door. This check exists solely to give that invariant a
          # fixture, the same idiom nixos-module-nightlight below uses for a
          # different conditional.
          hm-module-plugin-target-default =
            let
              hm = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                modules = [
                  self.homeModules.default
                  {
                    home = {
                      username = "alice";
                      homeDirectory = "/home/alice";
                      stateVersion = "24.11";
                      enableNixpkgsReleaseCheck = false;
                    };
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      # systemd.target deliberately left unset (defaults to
                      # graphical-session.target) — the one thing this fixture
                      # exists to cover.
                      plugins.demo.package = stubPlugin;
                    };
                  }
                ];
              };
              cfg = hm.config;
              pluginsState = builtins.fromJSON (
                builtins.unsafeDiscardStringContext cfg.xdg.configFile."trollshell/plugins.json".text
              );
              probe =
                assert !(pluginsState ? target);
                builtins.deepSeq { inherit pluginsState; } "ok";
            in
            pkgs.runCommand "trollshell-hm-module-plugin-target-default-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # #866's mode-conditional secret slot, which the hm-module fixture
          # above can only ever prove one side of (it runs the default
          # `subscription` mode, where the slot must be ABSENT). This is the
          # other side: with `claudeBridge.mode = "api"` the rendered plugin
          # entry must declare the `anthropic` slot, so the launcher injects the
          # keyring's key as ANTHROPIC_API_KEY at spawn — the whole point of
          # moving the bridge onto the launcher, and the one path by which an
          # `api`-mode bridge gets a key without a file.
          #
          # The pair is genuinely two-sided and neither half is decorative:
          # declaring the slot in a `claude` mode stops the bridge starting at
          # all (envguard's #752 refusal), and not declaring it in `api` mode
          # leaves the key file as the only source. A refactor that dropped the
          # `cb.mode == "api"` guard would keep this check green and break the
          # other; dropping the slot entirely would do the reverse.
          hm-module-claude-bridge-api =
            let
              hm = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                modules = [
                  self.homeModules.default
                  {
                    home = {
                      username = "alice";
                      homeDirectory = "/home/alice";
                      stateVersion = "24.11";
                      enableNixpkgsReleaseCheck = false;
                    };
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      claudeBridge = {
                        enable = true;
                        package = stubClaudeBridge;
                        mode = "api";
                      };
                    };
                  }
                ];
              };
              cfg = hm.config;
              pluginsState = builtins.fromJSON (
                builtins.unsafeDiscardStringContext cfg.xdg.configFile."trollshell/plugins.json".text
              );
              probe =
                assert !(cfg.systemd.user.services ? trollshell-claude-bridge);
                assert
                  let
                    b = pluginsState.plugins.claude-bridge;
                  in
                  b.env.CLAUDE_BRIDGE_MODE == "api"
                  && b.secrets == [ "anthropic" ]
                  # The scrub is unconditional — the same four empty values in
                  # api mode. That is not a contradiction with the slot above:
                  # the launcher appends injected secrets AFTER the declared env
                  # and systemd lets the later assignment win, so the empty value
                  # is the floor a keyring key overrides (and the key file's
                  # fallback when there is none).
                  && b.env.ANTHROPIC_API_KEY == "";
                builtins.deepSeq { inherit pluginsState; } "ok";
            in
            pkgs.runCommand "trollshell-hm-module-claude-bridge-api-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # #1400 review, finding 2: the bridge's timeout-ordering assertion
          # (`nix/hm-module.nix`, #694) compares against the pet's budget only
          # when that pet talks to this bridge. Its old guard was "a `pet` is
          # declared", and `availablePlugins` declares `pet` on every config
          # since #1400, so a bridge with `timeoutSeconds` raised past the
          # compiled 10 s default and no pet anywhere failed
          # `home-manager switch` with a message about a pet the user never
          # configured. This fixture is that config. home-manager throws on a
          # failed assertion when a config value is forced, so forcing the
          # rendered `plugins.json` is the whole probe. The `hm-module`
          # fixture above is the positive arm: its pet points at the bridge,
          # so the comparison still runs there.
          hm-module-claude-bridge-without-pet =
            let
              hm = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                modules = [
                  self.homeModules.default
                  {
                    home = {
                      username = "alice";
                      homeDirectory = "/home/alice";
                      stateVersion = "24.11";
                      enableNixpkgsReleaseCheck = false;
                    };
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      claudeBridge = {
                        enable = true;
                        package = stubClaudeBridge;
                        timeoutSeconds = 12;
                      };
                    };
                  }
                ];
              };
              probe = builtins.deepSeq hm.config.xdg.configFile."trollshell/plugins.json".text "ok";
            in
            pkgs.runCommand "trollshell-hm-module-claude-bridge-without-pet-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # #1161: `programs.trollshell.plugins.<id>.mount` must be strictly
          # additive — a plugin that never sets it renders the exact same
          # `plugins.json` entry as before this option existed. Two plugins,
          # one covering each half: `right` sets `mount` and must carry
          # `HYTTE_PLUGIN_MOUNT` in its rendered `env`; `demo` doesn't, and
          # its ENTIRE rendered entry is asserted against `expectedDemo` —
          # every field `nix/hm-module.nix`'s `pluginsState` puts on a
          # plugin, spelled out here rather than sourced from a captured
          # historical eval (a rename or a stray extra key fails this the
          # same way an accidental `HYTTE_PLUGIN_MOUNT` leak would). Named
          # `demo` rather than `left` (its name before #1284) so its
          # attribute agrees with `stubPlugin`'s own inferred manifest id
          # ("demo", from `writeShellScriptBin "hytte-plugin-demo"`) and
          # stays free of a `HYTTE_PLUGIN_ID` override too — this check is
          # about `mount` alone; `hm-module-plugin-id` below covers the
          # other knob with the same fixture shape. Nix attrset equality
          # after `fromJSON` is used rather than a raw `diff` — unlike
          # `hm-module-agents-fixture` above, there is no TOML formatting to
          # pin here, and comparing parsed values catches a real regression
          # the way a byte diff would while staying insensitive to JSON key
          # order (`builtins.toJSON` already sorts keys, so the two coincide
          # in practice, but the parsed comparison is the one that says what
          # it means).
          hm-module-plugin-mount =
            let
              hm = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                modules = [
                  self.homeModules.default
                  {
                    home = {
                      username = "alice";
                      homeDirectory = "/home/alice";
                      stateVersion = "24.11";
                      enableNixpkgsReleaseCheck = false;
                    };
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      plugins = {
                        demo.package = stubPlugin;
                        right = {
                          package = stubPlugin;
                          mount = "SidebarRightTop";
                        };
                        # #1260 review F5: `mount` and `env.HYTTE_PLUGIN_MOUNT`
                        # are one knob and `mount` wins, which
                        # `nix/module-common.nix` now asserts on rather than
                        # discarding the hand-set value silently. This is the
                        # *agreeing* half — redundant, not a conflict — and it
                        # must still evaluate, with every predicate true. The
                        # disagreeing half is `hm-module-plugin-mount-conflict`
                        # below, which pins that the assertion actually fires.
                        agreeing = {
                          package = stubPlugin;
                          mount = "BarRight";
                          env.HYTTE_PLUGIN_MOUNT = "BarRight";
                        };
                      };
                    };
                  }
                ];
              };
              cfg = hm.config;
              pluginsState = builtins.fromJSON (
                builtins.unsafeDiscardStringContext cfg.xdg.configFile."trollshell/plugins.json".text
              );
              expectedDemo = {
                exec = pkgs.lib.getExe stubPlugin;
                env = { };
                secrets = [ ];
                # #1400: off by default, and an unset `enable` pins nothing, so
                # full equality also proves no `_locked` key is rendered.
                enabled = false;
              };
              assertionPredicates = map (a: a.assertion) cfg.assertions;
              probe =
                assert pluginsState.plugins.right.env.HYTTE_PLUGIN_MOUNT == "SidebarRightTop";
                assert pluginsState.plugins.demo == expectedDemo;
                assert pluginsState.plugins.agreeing.env.HYTTE_PLUGIN_MOUNT == "BarRight";
                assert builtins.all (p: p) assertionPredicates;
                builtins.deepSeq { inherit pluginsState assertionPredicates; } "ok";
            in
            pkgs.runCommand "trollshell-hm-module-plugin-mount-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # #1284: `programs.trollshell.plugins.<id>` renders `HYTTE_PLUGIN_ID`
          # from the attribute name whenever it disagrees with the package's
          # own manifest id — the same shape `hm-module-plugin-mount` above
          # pins for `mount` → `HYTTE_PLUGIN_MOUNT` (#1161), on the #1260
          # review F5 precedent. `demo` (attribute name == manifest id, both
          # "demo" — `stubPlugin` is `writeShellScriptBin "hytte-plugin-demo"`,
          # so stripping the `hytte-plugin-` prefix off its binary name gives
          # "demo") renders nothing: its ENTIRE rendered entry is asserted
          # against `expectedDemo`, spelling out every field
          # `nix/hm-module.nix`'s `pluginsState` puts on a plugin, so a stray
          # `HYTTE_PLUGIN_ID` leak fails this the same way a missing field
          # would. `demo-side` (attribute name != manifest id) carries
          # `HYTTE_PLUGIN_ID = "demo-side"`. `agreeing` sets
          # `env.HYTTE_PLUGIN_ID` by hand to the SAME value the override would
          # render — the redundant, not-a-conflict half of #1284's precedence
          # assertion in `nix/module-common.nix`, which must keep evaluating
          # with every predicate true. The disagreeing half is
          # `nixos-module-plugin-id-conflict` below (home-manager evaluates
          # `config.assertions` eagerly and throws rather than handing back an
          # inspectable false predicate — the same reason
          # `nixos-module-plugin-mount-conflict` is NixOS-side only); the
          # disagreeing-AND-attribute-name-already-agrees-with-the-manifest-id
          # hole that opened is `hm-module-plugin-id-conflict-unconditional`
          # just below (#1284 fix round, review MED 1).
          #
          # `claude-bridge` (over `stubClaudeBridge`, `writeShellScriptBin
          # "hytte-claude-bridge"`) pins the OTHER prefix shape — the bare
          # `hytte-` fallback `inferManifestId` falls through to for the
          # standalone-hat binaries — against the REAL deployment shape
          # `nix/hm-module.nix:847`'s own `claudeBridge.*` rendering uses
          # (attr `claude-bridge` over `pkgs.hytte-claude-bridge`): its entire
          # rendered entry must equal `expectedClaudeBridge`, `env = { }`
          # included, the same full-equality shape `demo` gets rather than a
          # single-field assertion an extra `HYTTE_PLUGIN_ID` key could slide
          # past (#1284 fix round, review MED 2 — the `left` → `demo` rename
          # in `hm-module-plugin-mount` below had deleted the only fixture
          # that incidentally caught this). The two `inferManifestId` asserts
          # tie this check to the SHARED heuristic directly
          # (`hm._module.args.inferManifestId`, off `nix/module-common.nix` —
          # #1284 fix round, review LOW 3), not just to its rendered effect.
          hm-module-plugin-id =
            let
              hm = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                modules = [
                  self.homeModules.default
                  {
                    home = {
                      username = "alice";
                      homeDirectory = "/home/alice";
                      stateVersion = "24.11";
                      enableNixpkgsReleaseCheck = false;
                    };
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      plugins = {
                        demo.package = stubPlugin;
                        demo-side.package = stubPlugin;
                        agreeing = {
                          package = stubPlugin;
                          env.HYTTE_PLUGIN_ID = "agreeing";
                        };
                        claude-bridge.package = stubClaudeBridge;
                      };
                    };
                  }
                ];
              };
              cfg = hm.config;
              pluginsState = builtins.fromJSON (
                builtins.unsafeDiscardStringContext cfg.xdg.configFile."trollshell/plugins.json".text
              );
              expectedDemo = {
                exec = pkgs.lib.getExe stubPlugin;
                env = { };
                secrets = [ ];
                # #1400: off by default, unpinned (no `_locked`).
                enabled = false;
              };
              expectedClaudeBridge = {
                exec = pkgs.lib.getExe stubClaudeBridge;
                env = { };
                secrets = [ ];
                enabled = false;
              };
              assertionPredicates = map (a: a.assertion) cfg.assertions;
              probe =
                # `_module.args` is exposed as a sibling of `config` on the
                # `evalModules` result (`hm`), not folded into `config`
                # itself (`lib/modules.nix` explicitly strips it back out of
                # `config` and re-attaches it at the top level) — hence `hm.`
                # here and not `cfg.`.
                assert hm._module.args.inferManifestId stubPlugin == "demo";
                assert hm._module.args.inferManifestId stubClaudeBridge == "claude-bridge";
                assert pluginsState.plugins.demo == expectedDemo;
                assert pluginsState.plugins.demo-side.env.HYTTE_PLUGIN_ID == "demo-side";
                assert pluginsState.plugins.agreeing.env.HYTTE_PLUGIN_ID == "agreeing";
                assert pluginsState.plugins.claude-bridge == expectedClaudeBridge;
                assert builtins.all (p: p) assertionPredicates;
                builtins.deepSeq { inherit pluginsState assertionPredicates; } "ok";
            in
            pkgs.runCommand "trollshell-hm-module-plugin-id-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # #1284 fix round, review MED 1's regression pin: the conflict
          # guard above used to be SKIPPED exactly where the attribute name
          # already agrees with the inferred manifest id — `demo` (attribute
          # name == manifest id, so nothing renders) with an explicit,
          # disagreeing `env.HYTTE_PLUGIN_ID` evaluated clean on both
          # platforms, silently shipping a launch whose systemd unit name
          # and `Register` id disagreed (exactly what this option exists to
          # remove; `nix/module-common.nix` states the invariant
          # unconditionally: "The attribute name IS the plugin's launch-time
          # id"). The guard is now UNCONDITIONAL — see that file's own
          # comment on the assertion — so this must now fail to evaluate.
          # The fixture is `hm-module-plugin-id`'s own `demo` entry (package
          # `stubPlugin`, inferred id "demo") with
          # `env.HYTTE_PLUGIN_ID = "something-else"` instead of nothing.
          # home-manager evaluates `config.assertions` eagerly while
          # building `hm.config` and throws rather than handing back an
          # inspectable false predicate (the same reason
          # `nixos-module-plugin-mount-conflict` is NixOS-side only), so this
          # can only report success/failure, via `tryEval`. #1081 review
          # M4's control-arm shape: `tryEval` alone can't distinguish "the
          # conflict assertion rejected it" from "some unrelated attribute
          # stopped existing", so the control below — the identical fixture
          # with no `env.HYTTE_PLUGIN_ID` at all — has to keep succeeding.
          # The NixOS twin, which CAN inspect the false predicate directly,
          # is `nixos-module-plugin-id-conflict-unconditional` below.
          hm-module-plugin-id-conflict-unconditional =
            let
              fixture =
                pluginId:
                let
                  hm = home-manager.lib.homeManagerConfiguration {
                    inherit pkgs;
                    modules = [
                      self.homeModules.default
                      {
                        home = {
                          username = "alice";
                          homeDirectory = "/home/alice";
                          stateVersion = "24.11";
                          enableNixpkgsReleaseCheck = false;
                        };
                        programs.trollshell = {
                          enable = true;
                          package = stubPackage;
                          plugins.demo = {
                            package = stubPlugin;
                          }
                          // pkgs.lib.optionalAttrs (pluginId != null) { env.HYTTE_PLUGIN_ID = pluginId; };
                        };
                      }
                    ];
                  };
                in
                builtins.unsafeDiscardStringContext hm.config.xdg.configFile."trollshell/plugins.json".text;
              result = builtins.tryEval (builtins.deepSeq (fixture "something-else") "ok");
              control = builtins.tryEval (builtins.deepSeq (fixture null) "ok");
              probe =
                assert !result.success;
                assert control.success;
                builtins.deepSeq { inherit result control; } "ok";
            in
            pkgs.runCommand "trollshell-hm-module-plugin-id-conflict-unconditional-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # Evaluate nixosModules.default the same way. Forces the module's own
          # config contributions — the swaybg/polkit user units, the session
          # vars, and the assertions — rather than system.build.toplevel, to keep
          # it light. A blanket `deepSeq` over the whole NixOS config blows the
          # call stack (systemPackages/systemd recurse through the full package
          # closure), so we force only the trollshell-relevant slices: attrNames
          # of the service sets (which still forces every mkIf/mkMerge branch to
          # decide membership) plus the swaybg unit's ExecStart string (the actual
          # body logic) and the assertions.
          #
          # Note (#681): this only covers assertions the fixture below actually
          # triggers. An assertion behind `lib.mkIf <someOption>` (like the
          # night-light one in nix/nixos-module.nix) only enters `cfg.assertions`
          # once the fixture sets that option — otherwise it's never even
          # constructed, so this check would stay green whether it were correct,
          # inverted, or deleted. See nixos-module-nightlight below, which exists
          # solely to give that conditional assertion a fixture that sets the
          # option it depends on. A new conditional assertion needs the same
          # treatment to be covered at all — don't assume this check already
          # sees it.
          nixos-module =
            let
              nixos = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      # The swaybg unit exists only with the extras group on (#1542).
                      enableSessionExtras = true;
                      weather.fallbackCity = "Berlin";
                      # plugins (#350/#355, attrsOf keyed by id): `demo` is
                      # declared enabled; `off` must render declared-but-off.
                      # `demo` spells `enable = true` since #1400 flipped the
                      # default to off (that makes it a pin, too).
                      plugins = {
                        demo = {
                          package = stubPlugin;
                          enable = true;
                          env.DEMO_TOKEN = "hunter2";
                        };
                        off = {
                          package = stubPlugin;
                          enable = false;
                        };
                      };
                    };
                    # Minimal stubs so the NixOS module set evaluates without a
                    # real machine: a bootloader, a root filesystem, and a state
                    # version. nixpkgs.hostPlatform is set via nixosSystem above.
                    boot.loader.grub.enable = false;
                    fileSystems."/" = {
                      device = "/dev/sda1";
                      fsType = "ext4";
                    };
                    system.stateVersion = "24.11";
                  }
                  # A second module contributing to the *same* plugin key —
                  # attrsOf submodules must merge per-field across modules
                  # (the point of #355), not conflict or drop an entry.
                  { programs.trollshell.plugins.demo.env.DEMO_EXTRA = "1"; }
                ];
              };
              cfg = nixos.config;
              # Force the trollshell module's own outputs without descending into
              # package store closures: the unit/var/package key sets, the swaybg
              # ExecStart body, the session vars, the dbus policy package count,
              # and every assertion's boolean. We force only the assertion
              # *predicates*, not their messages — NixOS ships assertions whose
              # `message` is lazy and only well-defined when the assertion fails
              # (e.g. the fileSystems topological-sort error), so deepSeq'ing all
              # messages would trip an unrelated internal assertion's message.
              units = cfg.systemd.user.services;
              # The declarative plugin launch state (#419): the NixOS module
              # renders the plugins option to /etc/xdg/trollshell/plugins.json
              # (the $XDG_CONFIG_DIRS fallback the shell's launcher reads).
              # fromJSON forbids string context (the exec store path), and this
              # probe only inspects the eval, so discarding it is sound here.
              pluginsState = builtins.fromJSON (
                builtins.unsafeDiscardStringContext cfg.environment.etc."xdg/trollshell/plugins.json".text
              );
              # Whether a NixOS config with `extra` merged in gets the swaybg
              # unit (#1542). Each call is a full module eval, so only the
              # cases that pin a branch of nix/nixos-module.nix's gating are
              # listed in the probe below.
              swaybgFor =
                extra:
                (nixpkgs.lib.nixosSystem {
                  inherit system;
                  modules = [
                    self.nixosModules.default
                    {
                      programs.trollshell = {
                        enable = true;
                        package = stubPackage;
                      };
                      boot.loader.grub.enable = false;
                      fileSystems."/" = {
                        device = "/dev/sda1";
                        fsType = "ext4";
                      };
                      system.stateVersion = "24.11";
                    }
                    { programs.trollshell = extra; }
                  ];
                }).config.systemd.user.services
                  ? swaybg;
              probe =
                # plugins (#419): entries render to the launch-state file, not
                # static units; enable = false is *declared disabled* (listed,
                # not auto-launched) rather than filtered out; and the demo
                # entry's env still merges per-field across the two modules
                # above (#355).
                assert !(units ? trollshell-plugin-demo);
                assert !(units ? trollshell-plugin-off);
                assert pluginsState.plugins.demo.exec == pkgs.lib.getExe stubPlugin;
                assert pluginsState.plugins.demo.enabled;
                assert pluginsState.plugins.demo.env.DEMO_TOKEN == "hunter2";
                assert pluginsState.plugins.demo.env.DEMO_EXTRA == "1";
                assert !pluginsState.plugins.off.enabled;
                # #1542: swaybg follows enableSessionExtras and swaybg.enable.
                # This fixture has the extras on.
                assert units ? swaybg;
                # swaybg.enable alone runs the unit without the bundle.
                assert swaybgFor { swaybg.enable = true; };
                # Extras with another daemon (awww, or a hand-set
                # reloadCommand) must not start swaybg next to it.
                assert
                  !(swaybgFor {
                    enableSessionExtras = true;
                    wallpaper.backend = "awww";
                  });
                assert
                  !(swaybgFor {
                    enableSessionExtras = true;
                    wallpaper.reloadCommand = "x {}";
                  });
                # An explicit swaybg.enable = false beats the extras' mkDefault.
                assert
                  !(swaybgFor {
                    enableSessionExtras = true;
                    swaybg.enable = false;
                  });
                builtins.deepSeq {
                  userUnits = builtins.attrNames units;
                  swaybgExec = units.swaybg.serviceConfig.ExecStart;
                  sessionVars = cfg.environment.sessionVariables;
                  systemPackageCount = builtins.length cfg.environment.systemPackages;
                  dbusPackageCount = builtins.length cfg.services.dbus.packages;
                  assertionPredicates = map (a: a.assertion) cfg.assertions;
                } "ok";
            in
            pkgs.runCommand "trollshell-nixos-module-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # #681: a *separate* nixosModules.default evaluation, deliberately
          # not folded into the fixture above. The check above asserts every
          # predicate is true, which is a useful invariant on its own; this one
          # exists to assert the opposite — that setting a home-manager-only
          # nightlight.* option makes exactly one predicate false — and
          # weakening the first fixture to also cover that would lose the
          # all-true guarantee. This is nix/nixos-module.nix's `nlConfigured`
          # assertion (#657/#680), committed here as the fixture case its
          # author validated by hand with a standalone `nix-instantiate`
          # probe that had nowhere in the repo to live.
          nixos-module-nightlight =
            let
              nixos = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      weather.fallbackCity = "Berlin";
                      # The one thing this fixture exists to set (#657/#680):
                      # nightlight.* is home-manager-only, so configuring it
                      # through the NixOS module must trip
                      # nix/nixos-module.nix's `nlConfigured` assertion.
                      nightlight.latitude = 52.52;
                    };
                    # Same minimal stubs as the nixos-module fixture above, so
                    # this evaluates without a real machine.
                    boot.loader.grub.enable = false;
                    fileSystems."/" = {
                      device = "/dev/sda1";
                      fsType = "ext4";
                    };
                    system.stateVersion = "24.11";
                  }
                ];
              };
              cfg = nixos.config;
              # Same forcing idiom as the check above — predicates only, not
              # every message (see that check's comment on lazily-invalid
              # messages) — but the shape of what we assert is the mirror
              # image: exactly one predicate must be false here, not all of
              # them true. Deliberately not asserting on the total predicate
              # count (~1385 unconfigured, by hand-count while writing this):
              # that number drifts with every nixpkgs bump and would turn this
              # into a maintenance trap unrelated to what it's meant to guard.
              # Asserting on *what* is false — that it's the night-light one,
              # by message content — is both narrower and more stable.
              units = cfg.systemd.user.services;
              falsePredicates = builtins.filter (a: !a.assertion) cfg.assertions;
              probe =
                # #1542: enableSessionExtras is off here, so no swaybg unit.
                assert !(units ? swaybg);
                assert builtins.length falsePredicates == 1;
                assert pkgs.lib.hasInfix "nightlight" (builtins.head falsePredicates).message;
                assert pkgs.lib.hasInfix "home-manager" (builtins.head falsePredicates).message;
                builtins.deepSeq { inherit falsePredicates; } "ok";
            in
            pkgs.runCommand "trollshell-nixos-module-nightlight-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # Unit-text escaping on the home-manager side, on #1508's shape: the
          # rendered unit strings are the assertion. A `"`, backslash and `%`
          # in an option value must reach the `Environment=` line escaped (and
          # `$` must NOT be doubled — `Environment=` expands no variables), a
          # `%` in `petBrain.model` must be doubled in `ConditionPathExists=`
          # as it already was in `ExecStart=`, and a nightlight coordinate
          # string that is not a decimal number must fail evaluation (it is
          # spliced into an `sh -c`), while a float and a numeric string keep
          # working.
          hm-module-unit-escaping =
            let
              fixture =
                extra:
                (home-manager.lib.homeManagerConfiguration {
                  inherit pkgs;
                  modules = [
                    self.homeModules.default
                    {
                      home = {
                        username = "alice";
                        homeDirectory = "/home/alice";
                        stateVersion = "24.11";
                        enableNixpkgsReleaseCheck = false;
                      };
                      programs.trollshell = {
                        enable = true;
                        package = stubPackage;
                      }
                      // extra;
                    }
                  ];
                }).config;
              cfg = fixture {
                ownerName = "100% \\o/ $HOME";
                wallpaper.reloadCommand = ''sh -c "awww img {} --transition-type fade"'';
                petBrain = {
                  enable = true;
                  package = stubLlamaCpp;
                  model = "/data/100%/brain.gguf";
                };
                nightlight = {
                  latitude = 52.52;
                  longitude = "-13.405";
                };
              };
              units = cfg.systemd.user.services;
              env = builtins.toString units.trollshell.Service.Environment;
              has = pkgs.lib.hasInfix;
              nlExec = builtins.toString units.wlsunset.Service.ExecStart;
              bad =
                lat:
                builtins.tryEval (
                  builtins.deepSeq
                    (fixture {
                      nightlight = {
                        latitude = lat;
                        longitude = "1";
                      };
                    }).systemd.user.services.wlsunset.Service.ExecStart
                    "ok"
                );
              probe =
                assert has ''"TROLLSHELL_OWNER=100%% \\o/ $HOME"'' env;
                assert has ''"TROLLSHELL_WALLPAPER_RELOAD_CMD=sh -c \"awww img {} --transition-type fade\""'' env;
                assert
                  builtins.toString units.trollshell-pet-brain.Unit.ConditionPathExists == "/data/100%%/brain.gguf";
                assert has "set -- -l 52.520000 -L -13.405;" nlExec;
                assert !(bad "1; touch /tmp/pwned").success;
                assert !(bad "$(id)").success;
                assert (bad "12.5").success;
                assert (bad "+52.5").success;
                assert (bad ".5").success;
                assert (bad "52.").success;
                assert !(bad "1e5").success;
                assert !(bad "1,5").success;
                "ok";
            in
            pkgs.runCommand "trollshell-hm-module-unit-escaping-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # The launcher silently drops a plugin id, secret slot or env key
          # that breaks its Rust validity rules (`sanitize` in
          # plugin_launcher.rs); `nix/module-common.nix` mirrors them as
          # assertions. One bad entry of each kind must trip exactly one
          # predicate apiece, each message naming the offending attribute, and
          # the edge-valid control (64-char id, slot with `-`/`_`/digits, env
          # key with odd characters other than `=`) must trip none.
          nixos-module-plugin-validation =
            let
              mk =
                plugins:
                (nixpkgs.lib.nixosSystem {
                  inherit system;
                  modules = [
                    self.nixosModules.default
                    {
                      programs.trollshell = {
                        enable = true;
                        package = stubPackage;
                        weather.fallbackCity = "Berlin";
                        inherit plugins;
                      };
                      boot.loader.grub.enable = false;
                      fileSystems."/" = {
                        device = "/dev/sda1";
                        fsType = "ext4";
                      };
                      system.stateVersion = "24.11";
                    }
                  ];
                }).config;
              falseOf = cfg: builtins.filter (a: !a.assertion) cfg.assertions;
              has = pkgs.lib.hasInfix;
              bad = falseOf (mk {
                "bad.id" = {
                  package = stubPlugin;
                };
                good = {
                  package = stubPlugin;
                  secrets = [
                    "OpenRouter"
                    "9live"
                    "fine-slot_2"
                  ];
                  env = {
                    "A=B" = "x";
                    OK_KEY = "y";
                  };
                };
              });
              msgs = map (a: a.message) bad;
              all = builtins.concatStringsSep "\n" msgs;
              control = falseOf (mk {
                "${pkgs.lib.concatStrings (builtins.genList (_: "a") 64)}" = {
                  package = stubPlugin;
                  secrets = [
                    "a"
                    "a-b_c9"
                  ];
                  env."ODD key.1" = "v";
                };
              });
              tooLong = falseOf (mk {
                "${pkgs.lib.concatStrings (builtins.genList (_: "a") 65)}" = {
                  package = stubPlugin;
                };
              });
              probe =
                assert builtins.length bad == 3;
                assert has "programs.trollshell.plugins.\"bad.id\"" all;
                assert has "programs.trollshell.plugins.good.secrets: \"OpenRouter\"" all;
                assert has "programs.trollshell.plugins.good.secrets: \"9live\"" all;
                assert !(has "fine-slot_2" all);
                assert has "programs.trollshell.plugins.good.env.\"A=B\"" all;
                assert !(has "OK_KEY" all);
                assert control == [ ];
                assert builtins.length tooLong == 1;
                "ok";
            in
            pkgs.runCommand "trollshell-nixos-module-plugin-validation-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # geoclue2's `appConfig.trollshell` is set by the module as
          # `mkDefault` like the rest of the recommended-services block, so a
          # user's explicit `isAllowed = false` must evaluate (a plain
          # definition on the module's side made it a "conflicting definition
          # values" error) and win.
          nixos-module-geoclue-override =
            let
              nixos = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      weather.fallbackCity = "Berlin";
                    };
                    services.geoclue2.appConfig.trollshell = {
                      isAllowed = false;
                      isSystem = true;
                    };
                    boot.loader.grub.enable = false;
                    fileSystems."/" = {
                      device = "/dev/sda1";
                      fsType = "ext4";
                    };
                    system.stateVersion = "24.11";
                  }
                ];
              };
              app = nixos.config.services.geoclue2.appConfig.trollshell;
              probe =
                assert nixos.config.services.geoclue2.enable;
                assert !app.isAllowed;
                assert app.isSystem;
                "ok";
            in
            pkgs.runCommand "trollshell-nixos-module-geoclue-override-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # #1200: hytte-plugin-usage was deleted (#320's Claude usage-limits
          # monitor — a Grafana public-dashboard poll that never had a real
          # dashboard URL, so it only ever rendered its own empty state). The
          # `plugins` option is an `attrsOf` submodule keyed by an arbitrary
          # id string, so "usage" was never a declared option path and
          # `lib.mkRemovedOptionModule` has nothing to attach to —
          # `nix/module-common.nix` asserts on the merged `plugins` set
          # instead (unconditionally, so both platforms' default-config
          # fixtures above see it too, staying part of the "every predicate
          # true" guarantee those checks make). This fixture is the same
          # shape as `nixos-module-nightlight` above: set the one thing that
          # should trip exactly one predicate, and check it's the right one
          # by message content, not by count.
          nixos-module-plugin-removed-1200 =
            let
              nixos = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      weather.fallbackCity = "Berlin";
                      # The one thing this fixture exists to set: a config
                      # that still names the removed `usage` plugin id must
                      # trip nix/module-common.nix's assertion rather than
                      # silently rendering a launch-state entry for a
                      # `package` nobody built.
                      plugins.usage.package = stubPlugin;
                    };
                    boot.loader.grub.enable = false;
                    fileSystems."/" = {
                      device = "/dev/sda1";
                      fsType = "ext4";
                    };
                    system.stateVersion = "24.11";
                  }
                ];
              };
              cfg = nixos.config;
              falsePredicates = builtins.filter (a: !a.assertion) cfg.assertions;
              probe =
                assert builtins.length falsePredicates == 1;
                assert pkgs.lib.hasInfix "plugins.usage" (builtins.head falsePredicates).message;
                assert pkgs.lib.hasInfix "1200" (builtins.head falsePredicates).message;
                builtins.deepSeq { inherit falsePredicates; } "ok";
            in
            pkgs.runCommand "trollshell-nixos-module-plugin-removed-1200-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # The NixOS twin of `hm-module-plugin-mount` above (#1161) — same
          # fixture shape, read back through `environment.etc` instead of
          # `xdg.configFile` (see `nixos-module` above for why). `mount` is
          # declared once, in the shared `plugins` submodule
          # (`nix/module-common.nix`), so setting it under THIS module has to
          # render too, or the option would silently do nothing on a
          # NixOS-only install — this is what would catch that. Named `demo`
          # rather than `left` (its name before #1284) for the same reason
          # as the home-manager twin: agreeing with `stubPlugin`'s own
          # inferred manifest id keeps this fixture free of an incidental
          # `HYTTE_PLUGIN_ID`, which is `nixos-module-plugin-id` below's job.
          nixos-module-plugin-mount =
            let
              nixos = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      weather.fallbackCity = "Berlin";
                      plugins = {
                        demo.package = stubPlugin;
                        right = {
                          package = stubPlugin;
                          mount = "SidebarRightTop";
                        };
                        # See the home-manager twin: the agreeing half of
                        # #1260 review F5's precedence assertion, which must
                        # keep evaluating.
                        agreeing = {
                          package = stubPlugin;
                          mount = "BarRight";
                          env.HYTTE_PLUGIN_MOUNT = "BarRight";
                        };
                      };
                    };
                    boot.loader.grub.enable = false;
                    fileSystems."/" = {
                      device = "/dev/sda1";
                      fsType = "ext4";
                    };
                    system.stateVersion = "24.11";
                  }
                ];
              };
              cfg = nixos.config;
              pluginsState = builtins.fromJSON (
                builtins.unsafeDiscardStringContext cfg.environment.etc."xdg/trollshell/plugins.json".text
              );
              expectedDemo = {
                exec = pkgs.lib.getExe stubPlugin;
                env = { };
                secrets = [ ];
                # #1400: off by default, and an unset `enable` pins nothing, so
                # full equality also proves no `_locked` key is rendered.
                enabled = false;
              };
              # The `plugins.<id>.mount` precedence assertion lives in the
              # shared `nix/module-common.nix`, so it has to hold on this
              # platform too — and this is what proves the agreeing fixture
              # above does not trip it. Predicates only, never `.message`:
              # NixOS ships assertions whose message is lazy and only
              # well-defined when the assertion fails, so filtering or
              # deepSeq'ing by message content would trip an unrelated
              # internal one (see `nixos-module`'s own comment).
              assertionPredicates = map (a: a.assertion) cfg.assertions;
              probe =
                assert pluginsState.plugins.right.env.HYTTE_PLUGIN_MOUNT == "SidebarRightTop";
                assert pluginsState.plugins.demo == expectedDemo;
                assert pluginsState.plugins.agreeing.env.HYTTE_PLUGIN_MOUNT == "BarRight";
                assert builtins.all (p: p) assertionPredicates;
                builtins.deepSeq { inherit pluginsState assertionPredicates; } "ok";
            in
            pkgs.runCommand "trollshell-nixos-module-plugin-mount-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # The other half of #1260 review F5: `mount` and
          # `env.HYTTE_PLUGIN_MOUNT` set to **different** values must be
          # refused, not silently resolved — both platform modules render
          # `plugin.env // (optionalAttrs … { HYTTE_PLUGIN_MOUNT = …; })`, so
          # `mount` wins with no warning and the hand-written string is
          # discarded.
          #
          # Mirror image of `nixos-module-plugin-mount` above, and the same
          # `falsePredicates` idiom `nixos-module-nightlight` uses: exactly
          # one predicate must be false, and it must be *this* one (matched
          # by message content, which is narrower and far more stable than a
          # count of NixOS's own ~1400 predicates). The assertion itself is
          # declared once, in the shared `nix/module-common.nix`, so pinning
          # it here pins it for the home-manager module too — and it is
          # deliberately pinned on THIS platform because home-manager
          # evaluates `config.assertions` eagerly while building `hm.config`,
          # which throws rather than handing back an inspectable false
          # predicate (measured while writing this check).
          nixos-module-plugin-mount-conflict =
            let
              nixos = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      weather.fallbackCity = "Berlin";
                      plugins.conflicting = {
                        package = stubPlugin;
                        mount = "SidebarRightTop";
                        env.HYTTE_PLUGIN_MOUNT = "BarLeft";
                      };
                    };
                    boot.loader.grub.enable = false;
                    fileSystems."/" = {
                      device = "/dev/sda1";
                      fsType = "ext4";
                    };
                    system.stateVersion = "24.11";
                  }
                ];
              };
              cfg = nixos.config;
              falsePredicates = builtins.filter (a: !a.assertion) cfg.assertions;
              probe =
                assert builtins.length falsePredicates == 1;
                assert pkgs.lib.hasInfix "HYTTE_PLUGIN_MOUNT" (builtins.head falsePredicates).message;
                builtins.deepSeq { inherit falsePredicates; } "ok";
            in
            pkgs.runCommand "trollshell-nixos-module-plugin-mount-conflict-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # The NixOS twin of `hm-module-plugin-id` above (#1284) — same
          # fixture shape (including the `claude-bridge` bare-`hytte-`-prefix
          # pin and the `inferManifestId` ties — see that check's own comment
          # for both), read back through `environment.etc` instead of
          # `xdg.configFile` (see `nixos-module` above for why). `HYTTE_PLUGIN_ID`
          # has no typed option of its own to declare once in the shared
          # `nix/module-common.nix` — the override IS the attribute name — so
          # setting up a plugin under a second id has to render on THIS
          # platform too, or the behaviour would silently differ between the
          # two modules that both build `pluginsState` off the same shared
          # `plugins` submodule.
          nixos-module-plugin-id =
            let
              nixos = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      weather.fallbackCity = "Berlin";
                      plugins = {
                        demo.package = stubPlugin;
                        demo-side.package = stubPlugin;
                        # See the home-manager twin: the agreeing half of
                        # #1284's precedence assertion, which must keep
                        # evaluating.
                        agreeing = {
                          package = stubPlugin;
                          env.HYTTE_PLUGIN_ID = "agreeing";
                        };
                        claude-bridge.package = stubClaudeBridge;
                      };
                    };
                    boot.loader.grub.enable = false;
                    fileSystems."/" = {
                      device = "/dev/sda1";
                      fsType = "ext4";
                    };
                    system.stateVersion = "24.11";
                  }
                ];
              };
              cfg = nixos.config;
              pluginsState = builtins.fromJSON (
                builtins.unsafeDiscardStringContext cfg.environment.etc."xdg/trollshell/plugins.json".text
              );
              expectedDemo = {
                exec = pkgs.lib.getExe stubPlugin;
                env = { };
                secrets = [ ];
                # #1400: off by default, unpinned (no `_locked`).
                enabled = false;
              };
              expectedClaudeBridge = {
                exec = pkgs.lib.getExe stubClaudeBridge;
                env = { };
                secrets = [ ];
                enabled = false;
              };
              # The `plugins.<id>` id precedence assertion lives in the shared
              # `nix/module-common.nix`, so it has to hold on this platform
              # too — and this is what proves the agreeing fixture above does
              # not trip it. Predicates only, never `.message`: see
              # `nixos-module-plugin-mount`'s own comment for why.
              assertionPredicates = map (a: a.assertion) cfg.assertions;
              probe =
                # See `hm-module-plugin-id`'s own comment: `_module.args` is
                # a sibling of `config` on the `evalModules` result
                # (`nixos`), never folded into `config` itself.
                assert nixos._module.args.inferManifestId stubPlugin == "demo";
                assert nixos._module.args.inferManifestId stubClaudeBridge == "claude-bridge";
                assert pluginsState.plugins.demo == expectedDemo;
                assert pluginsState.plugins.demo-side.env.HYTTE_PLUGIN_ID == "demo-side";
                assert pluginsState.plugins.agreeing.env.HYTTE_PLUGIN_ID == "agreeing";
                assert pluginsState.plugins.claude-bridge == expectedClaudeBridge;
                assert builtins.all (p: p) assertionPredicates;
                builtins.deepSeq { inherit pluginsState assertionPredicates; } "ok";
            in
            pkgs.runCommand "trollshell-nixos-module-plugin-id-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # The other half of #1284: an attribute name that disagrees with
          # the package's manifest id (so a `HYTTE_PLUGIN_ID` override is
          # active) AND an explicit `env.HYTTE_PLUGIN_ID` set to a
          # **different** value must be refused, not silently resolved — both
          # platform modules merge the attribute name's override over `env`
          # on the right of `//`, so it would win with no warning and the
          # hand-written string would be discarded.
          #
          # Mirror image of `nixos-module-plugin-id` above, and the same
          # `falsePredicates` idiom `nixos-module-plugin-mount-conflict` uses:
          # exactly one predicate must be false, and it must be *this* one
          # (matched by message content). The assertion itself is declared
          # once, in the shared `nix/module-common.nix`, so pinning it here
          # pins it for the home-manager module too — and it is deliberately
          # pinned on THIS platform because home-manager evaluates
          # `config.assertions` eagerly while building `hm.config`, which
          # throws rather than handing back an inspectable false predicate
          # (the same reason `nixos-module-plugin-mount-conflict` is
          # NixOS-side only).
          nixos-module-plugin-id-conflict =
            let
              nixos = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      weather.fallbackCity = "Berlin";
                      plugins.conflicting = {
                        package = stubPlugin;
                        env.HYTTE_PLUGIN_ID = "something-else";
                      };
                    };
                    boot.loader.grub.enable = false;
                    fileSystems."/" = {
                      device = "/dev/sda1";
                      fsType = "ext4";
                    };
                    system.stateVersion = "24.11";
                  }
                ];
              };
              cfg = nixos.config;
              falsePredicates = builtins.filter (a: !a.assertion) cfg.assertions;
              probe =
                assert builtins.length falsePredicates == 1;
                assert pkgs.lib.hasInfix "HYTTE_PLUGIN_ID" (builtins.head falsePredicates).message;
                builtins.deepSeq { inherit falsePredicates; } "ok";
            in
            pkgs.runCommand "trollshell-nixos-module-plugin-id-conflict-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # The NixOS twin of `hm-module-plugin-id-conflict-unconditional`
          # above (#1284 fix round, review MED 1) — same `falsePredicates`
          # idiom `nixos-module-plugin-id-conflict` above uses, but the
          # fixture is the HOLE that check does not cover: attribute name
          # "demo" already agrees with `stubPlugin`'s inferred manifest id
          # ("demo"), which is exactly the case the guard used to skip
          # entirely because nothing would have rendered an override. The
          # guard is now unconditional (`nix/module-common.nix`'s own
          # comment on the assertion), so an explicit, disagreeing
          # `env.HYTTE_PLUGIN_ID` here must still trip exactly one false
          # predicate naming `HYTTE_PLUGIN_ID`.
          nixos-module-plugin-id-conflict-unconditional =
            let
              nixos = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      weather.fallbackCity = "Berlin";
                      plugins.demo = {
                        package = stubPlugin;
                        env.HYTTE_PLUGIN_ID = "something-else";
                      };
                    };
                    boot.loader.grub.enable = false;
                    fileSystems."/" = {
                      device = "/dev/sda1";
                      fsType = "ext4";
                    };
                    system.stateVersion = "24.11";
                  }
                ];
              };
              cfg = nixos.config;
              falsePredicates = builtins.filter (a: !a.assertion) cfg.assertions;
              probe =
                assert builtins.length falsePredicates == 1;
                assert pkgs.lib.hasInfix "HYTTE_PLUGIN_ID" (builtins.head falsePredicates).message;
                builtins.deepSeq { inherit falsePredicates; } "ok";
            in
            pkgs.runCommand "trollshell-nixos-module-plugin-id-conflict-unconditional-check" { inherit probe; }
              ''
                echo "$probe" >/dev/null
                touch $out
              '';

          # #1400, NixOS side: what a module with (almost) no plugin
          # configuration renders into /etc/xdg/trollshell/plugins.json, and
          # how `enable`'s nix PRIORITY decides whether the Plugins tab's
          # switch may override it. One evaluation per arm, each against the
          # real bundled packages (`self.packages`), since those are the
          # defaults under test:
          #
          #   default   `programs.trollshell.enable = true;` alone: exactly
          #             the thirteen bundled ids, each entry EQUAL to
          #             `{ exec = <bundled>; env = { }; secrets = [ ];
          #             enabled = false; }` — off, unpinned (no `_locked`),
          #             and no HYTTE_PLUGIN_ID (every bundled id is its own
          #             manifest id). Red if `enable` defaults on again, if
          #             `availablePlugins` stops declaring them, or if the
          #             bundled `package` default goes missing.
          #   opt-out   `availablePlugins = [ ]`: no plugins.json at all.
          #
          # The agent window stays off in every arm here, `defaults` included
          # although it declares `agents`: since #1400's review (finding 3)
          # it follows whether this machine runs hyperhive, which
          # `modules-agent-window-follows-hyperhive` covers.
          #   pins      `enable = true` / `lib.mkForce false` render
          #             `_locked = [ "enabled" ]`; `lib.mkDefault true`
          #             renders enabled and NOT locked. Red if the priority
          #             threshold moves (`< 1000` → `<= 1000` locks the
          #             mkDefault arm).
          #   instance  a second `stats` instance with its own `package` and
          #             `mount`: rendered off, with its mount and its id.
          #   missing   a non-bundled id with no `package`: the one false
          #             assertion names `programs.trollshell.plugins.<id>.package`,
          #             and the entry is left out of plugins.json rather than
          #             rendered broken.
          #
          # `hm-module-plugins-available` below is the home-manager twin; the
          # two render through the same `renderPluginEntries`.
          nixos-module-plugins-available =
            let
              bundledIds = map (pkgs.lib.removePrefix "hytte-plugin-") bundledPluginNames;
              bundledExe = id: pkgs.lib.getExe self.packages.${system}."hytte-plugin-${id}";
              nixosConfig =
                extra:
                (nixpkgs.lib.nixosSystem {
                  inherit system;
                  modules = [
                    self.nixosModules.default
                    {
                      programs.trollshell = {
                        enable = true;
                        package = stubPackage;
                        weather.fallbackCity = "Berlin";
                      };
                      boot.loader.grub.enable = false;
                      fileSystems."/" = {
                        device = "/dev/sda1";
                        fsType = "ext4";
                      };
                      system.stateVersion = "24.11";
                    }
                    extra
                  ];
                }).config;
              rendered =
                cfg:
                builtins.fromJSON (
                  builtins.unsafeDiscardStringContext cfg.environment.etc."xdg/trollshell/plugins.json".text
                );
              defaults = nixosConfig { };
              defaultState = rendered defaults;
              expectedDefault = pkgs.lib.genAttrs bundledIds (id: {
                exec = bundledExe id;
                env = { };
                secrets = [ ];
                enabled = false;
              });
              optOut = nixosConfig { programs.trollshell.availablePlugins = [ ]; };
              pinsState = rendered (
                nixosConfig (
                  { lib, ... }:
                  {
                    programs.trollshell.plugins = {
                      niri-layouts.enable = true;
                      pet.enable = lib.mkForce false;
                      stats.enable = lib.mkDefault true;
                      stats-bar = {
                        package = self.packages.${system}.hytte-plugin-stats;
                        mount = "BarRight";
                      };
                    };
                  }
                )
              );
              missing = nixosConfig { programs.trollshell.plugins.vibectl.env.X = "1"; };
              missingFalse = builtins.filter (a: !a.assertion) missing.assertions;
              probe =
                assert defaultState.plugins == expectedDefault;
                assert defaults.programs.trollshell.availablePlugins == bundledIds;
                assert builtins.length bundledIds == 13;
                assert !defaults.programs.trollshell.agentWindow.enable;
                assert !(optOut.environment.etc ? "xdg/trollshell/plugins.json");
                assert !optOut.programs.trollshell.agentWindow.enable;
                assert
                  pinsState.plugins.niri-layouts == {
                    exec = bundledExe "niri-layouts";
                    env = { };
                    secrets = [ ];
                    enabled = true;
                    _locked = [ "enabled" ];
                  };
                assert
                  pinsState.plugins.pet == {
                    exec = bundledExe "pet";
                    env = { };
                    secrets = [ ];
                    enabled = false;
                    _locked = [ "enabled" ];
                  };
                assert
                  pinsState.plugins.stats == {
                    exec = bundledExe "stats";
                    env = { };
                    secrets = [ ];
                    enabled = true;
                  };
                assert
                  pinsState.plugins.stats-bar == {
                    exec = bundledExe "stats";
                    env = {
                      HYTTE_PLUGIN_MOUNT = "BarRight";
                      HYTTE_PLUGIN_ID = "stats-bar";
                    };
                    secrets = [ ];
                    enabled = false;
                  };
                assert pinsState.plugins.timer == expectedDefault.timer;
                assert builtins.length missingFalse == 1;
                assert pkgs.lib.hasInfix "programs.trollshell.plugins.vibectl.package"
                  (builtins.head missingFalse).message;
                assert !((rendered missing).plugins ? vibectl);
                builtins.deepSeq {
                  inherit defaultState pinsState;
                  missingMessage = (builtins.head missingFalse).message;
                } "ok";
            in
            pkgs.runCommand "trollshell-nixos-module-plugins-available-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # #1400, home-manager side: `nixos-module-plugins-available`'s
          # arms against `$XDG_CONFIG_HOME/trollshell/plugins.json`, plus the
          # one thing only this module has — the activation-time
          # `ReloadPlugins` poke, installed exactly when the file is (so an
          # opted-out config grows neither). home-manager throws on a failed
          # assertion instead of handing back a predicate, so the `missing`
          # arm is a `tryEval` with a control beside it (the same fixture
          # WITH a `package` must evaluate), on
          # `hm-module-plugin-id-conflict-unconditional`'s shape; the NixOS
          # twin is where the message itself is checked.
          hm-module-plugins-available =
            let
              bundledIds = map (pkgs.lib.removePrefix "hytte-plugin-") bundledPluginNames;
              bundledExe = id: pkgs.lib.getExe self.packages.${system}."hytte-plugin-${id}";
              hmConfig =
                extra:
                (home-manager.lib.homeManagerConfiguration {
                  inherit pkgs;
                  modules = [
                    self.homeModules.default
                    {
                      home = {
                        username = "alice";
                        homeDirectory = "/home/alice";
                        stateVersion = "24.11";
                        enableNixpkgsReleaseCheck = false;
                      };
                      programs.trollshell = {
                        enable = true;
                        package = stubPackage;
                      };
                    }
                    extra
                  ];
                }).config;
              rendered =
                cfg:
                builtins.fromJSON (
                  builtins.unsafeDiscardStringContext cfg.xdg.configFile."trollshell/plugins.json".text
                );
              defaults = hmConfig { };
              expectedDefault = pkgs.lib.genAttrs bundledIds (id: {
                exec = bundledExe id;
                env = { };
                secrets = [ ];
                enabled = false;
              });
              optOut = hmConfig { programs.trollshell.availablePlugins = [ ]; };
              pinsState = rendered (
                hmConfig (
                  { lib, ... }:
                  {
                    programs.trollshell.plugins = {
                      niri-layouts.enable = true;
                      stats.enable = lib.mkDefault true;
                    };
                  }
                )
              );
              missingPlugins =
                plugin:
                builtins.tryEval (
                  builtins.deepSeq (rendered (hmConfig {
                    programs.trollshell.plugins.vibectl = plugin;
                  })) "ok"
                );
              missing = missingPlugins { env.X = "1"; };
              control = missingPlugins { package = stubPlugin; };
              probe =
                assert (rendered defaults).plugins == expectedDefault;
                assert !defaults.programs.trollshell.agentWindow.enable;
                assert defaults.home.activation ? trollshellReloadPlugins;
                assert !(optOut.xdg.configFile ? "trollshell/plugins.json");
                assert !(optOut.home.activation ? trollshellReloadPlugins);
                assert pinsState.plugins.niri-layouts.enabled;
                assert pinsState.plugins.niri-layouts._locked == [ "enabled" ];
                assert pinsState.plugins.stats.enabled;
                assert !(pinsState.plugins.stats ? _locked);
                assert !missing.success;
                assert control.success;
                builtins.deepSeq { inherit pinsState missing control; } "ok";
            in
            pkgs.runCommand "trollshell-hm-module-plugins-available-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # #1400 review, finding 1: the NixOS module and home-manager's, both
          # on. The NixOS module registers the home-manager one for every user
          # (`home-manager.sharedModules`), so a user who enables trollshell in
          # home-manager with no `plugins` of their own must not get a
          # `~/.config/trollshell/plugins.json`: that file shadows the
          # `/etc/xdg` one whole, and a default-`availablePlugins` one would
          # list the thirteen bundled plugins and none of the NixOS-level ones,
          # so the shell would stop `demo` below (pinned on, launcher-stamped)
          # as an orphan. Two arms:
          #
          #   bare     home-manager enables the shell and declares nothing:
          #            no home-manager file, its `availablePlugins` is `[ ]`,
          #            and the system file still declares `demo` enabled.
          #   declared home-manager declares a plugin of its own: it still
          #            gets a file, holding that plugin and no bundled one.
          #            That file shadows the system one, which is the
          #            documented "declare in one module" rule, unchanged.
          nixos-module-with-hm-keeps-etc-plugins =
            let
              nixosWithHm =
                hmExtra:
                (nixpkgs.lib.nixosSystem {
                  inherit system;
                  modules = [
                    home-manager.nixosModules.home-manager
                    self.nixosModules.default
                    {
                      programs.trollshell = {
                        enable = true;
                        package = stubPackage;
                        weather.fallbackCity = "Berlin";
                        plugins.demo = {
                          package = stubPlugin;
                          enable = true;
                        };
                      };
                      users.users.alice.isNormalUser = true;
                      home-manager.users.alice = {
                        imports = [ hmExtra ];
                        home.stateVersion = "24.11";
                        programs.trollshell = {
                          enable = true;
                          package = stubPackage;
                        };
                      };
                      boot.loader.grub.enable = false;
                      fileSystems."/" = {
                        device = "/dev/sda1";
                        fsType = "ext4";
                      };
                      system.stateVersion = "24.11";
                    }
                  ];
                }).config;
              bare = nixosWithHm { };
              declared = nixosWithHm {
                programs.trollshell.plugins.hmonly = {
                  package = stubPlugin;
                  enable = true;
                };
              };
              etc = builtins.fromJSON (
                builtins.unsafeDiscardStringContext bare.environment.etc."xdg/trollshell/plugins.json".text
              );
              hmFile =
                cfg:
                builtins.fromJSON (
                  builtins.unsafeDiscardStringContext
                    cfg.home-manager.users.alice.xdg.configFile."trollshell/plugins.json".text
                );
              probe =
                assert !(bare.home-manager.users.alice.xdg.configFile ? "trollshell/plugins.json");
                assert bare.home-manager.users.alice.programs.trollshell.availablePlugins == [ ];
                assert etc.plugins.demo.enabled;
                assert etc.plugins.demo._locked == [ "enabled" ];
                assert etc.plugins ? timer;
                assert builtins.attrNames (hmFile declared).plugins == [ "hmonly" ];
                assert (hmFile declared).plugins.hmonly.enabled;
                builtins.deepSeq {
                  inherit etc;
                  declared = hmFile declared;
                } "ok";
            in
            pkgs.runCommand "trollshell-nixos-module-with-hm-keeps-etc-plugins-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # #1400 review, finding 3 (option C): `agentWindow.enable` defaults
          # to "this machine runs hyperhive". It used to follow whether
          # `plugins.agents` was declared, and `availablePlugins` declares
          # `agents` on every config since #1400, which would have installed
          # WebKitGTK (~167 MiB) everywhere. The window, and the TLS directory
          # its trust path reads, now follow `services.hyperhive`: read from
          # the NixOS config directly, and through `osConfig` under
          # home-manager run as a NixOS module. There is no hyperhive module
          # in this flake's inputs, so `stubHive` declares the two options
          # the modules read, under hyperhive's current names (it renamed
          # `services.hyperhive.enable` to `deploy.hive-controller.enable`).
          #
          #   nixos    no hive: off, no TLS dir; a hive: on, TLS dir is the
          #            hive's `tls.stateDir`.
          #   hm       standalone: off (no NixOS tree, `osConfig` is null);
          #            inside NixOS with no hive: off; inside NixOS with a
          #            hive: on, and the same TLS dir.
          #   explicit `enable = true` still installs it with no hive (the
          #            remote-hive case), and `false` keeps it off a hive host.
          modules-agent-window-follows-hyperhive =
            let
              stubHive =
                { lib, ... }:
                {
                  options.services.hyperhive = {
                    deploy.hive-controller.enable = lib.mkEnableOption "a stand-in for hyperhive's hive controller";
                    deploy.hive-controller.tls.stateDir = lib.mkOption {
                      type = lib.types.str;
                      default = "/var/lib/hive-tls-stub";
                    };
                  };
                };
              nixos =
                extra:
                (nixpkgs.lib.nixosSystem {
                  inherit system;
                  modules = [
                    home-manager.nixosModules.home-manager
                    self.nixosModules.default
                    stubHive
                    {
                      programs.trollshell = {
                        enable = true;
                        package = stubPackage;
                        weather.fallbackCity = "Berlin";
                      };
                      users.users.alice.isNormalUser = true;
                      home-manager.users.alice = {
                        home.stateVersion = "24.11";
                        programs.trollshell = {
                          enable = true;
                          package = stubPackage;
                        };
                      };
                      boot.loader.grub.enable = false;
                      fileSystems."/" = {
                        device = "/dev/sda1";
                        fsType = "ext4";
                      };
                      system.stateVersion = "24.11";
                    }
                    extra
                  ];
                }).config;
              standalone =
                (home-manager.lib.homeManagerConfiguration {
                  inherit pkgs;
                  modules = [
                    self.homeModules.default
                    {
                      home = {
                        username = "alice";
                        homeDirectory = "/home/alice";
                        stateVersion = "24.11";
                        enableNixpkgsReleaseCheck = false;
                      };
                      programs.trollshell = {
                        enable = true;
                        package = stubPackage;
                      };
                    }
                  ];
                }).config;
              window = cfg: cfg.programs.trollshell.agentWindow;
              hmWindow = cfg: window cfg.home-manager.users.alice;
              noHive = nixos { };
              hive = nixos { services.hyperhive.deploy.hive-controller.enable = true; };
              remote = nixos { programs.trollshell.agentWindow.enable = true; };
              hiveOff = nixos {
                services.hyperhive.deploy.hive-controller.enable = true;
                programs.trollshell.agentWindow.enable = false;
              };
              probe =
                # `agents` is declared in every arm (availablePlugins' default):
                # the window must not follow it any more.
                assert noHive.programs.trollshell.plugins ? agents;
                assert !(window noHive).enable;
                assert (window noHive).hiveTlsStateDir == null;
                assert (window hive).enable;
                assert (window hive).hiveTlsStateDir == "/var/lib/hive-tls-stub";
                assert !(window standalone).enable;
                assert (window standalone).hiveTlsStateDir == null;
                assert !(hmWindow noHive).enable;
                assert (hmWindow hive).enable;
                assert (hmWindow hive).hiveTlsStateDir == "/var/lib/hive-tls-stub";
                assert (window remote).enable;
                assert !(window hiveOff).enable;
                "ok";
            in
            pkgs.runCommand "trollshell-modules-agent-window-follows-hyperhive-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # #1041: `programs.trollshell.config.core-leds` renders a base-layer
          # `core-leds.toml` spliced onto the trollshell unit's own
          # `XDG_CONFIG_DIRS` (`nix/hm-module.nix`'s `configBase` +
          # `configDirsUnitEnvironment`) — NOT under
          # `xdg.configFile`/`$XDG_CONFIG_HOME`, which is the OVERLAY
          # `crates/hytte-config/src/xdg.rs` reserves for a hand edit. This
          # check forces the module eval, resolves the rendered store path out
          # of the trollshell **unit**'s own `Service.Environment` — not the
          # login-shell `home.sessionVariables` surface, which #1081 review
          # M1 found gave `nix build` a green check while the unit itself had
          # gone dark (mutation N1: drop `XDG_CONFIG_DIRS` from
          # `Service.Environment` alone, leaving `home.sessionVariables`
          # untouched — `#568`'s exact lesson, applied to this variable
          # instead of a `TROLLSHELL_*` one) — and TOML round-trips its bytes
          # against the values set. The positive half of the #1041
          # module-eval coverage; the negative half (an unknown key) is
          # nixos-module-core-leds-unknown-key below, since the submodule type
          # is declared once in module-common.nix and shared by both modules.
          # `hm-module-core-leds-composes-with-xdg-systemdirs` below covers
          # the *other* half of H1 — that this doesn't collide with a user's
          # own `xdg.systemDirs.config`.
          hm-module-core-leds =
            let
              hm = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                modules = [
                  self.homeModules.default
                  {
                    home = {
                      username = "alice";
                      homeDirectory = "/home/alice";
                      stateVersion = "24.11";
                      enableNixpkgsReleaseCheck = false;
                    };
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      config.core-leds = {
                        style = "lcd";
                        rows = "rect";
                      };
                    };
                  }
                ];
              };
              cfg = hm.config;
              # Each entry of `Service.Environment` is a NIX string carrying
              # its own literal `"…"` quoting (`nix/hm-module.nix`'s
              # `"\"${name}=${value}\""`, for systemd's own list-of-quoted-
              # strings syntax) — find the `XDG_CONFIG_DIRS=` one and strip
              # both the embedded quotes and the key.
              environment = cfg.systemd.user.services.trollshell.Service.Environment;
              xdgEntry = pkgs.lib.findFirst (e: pkgs.lib.hasPrefix "\"XDG_CONFIG_DIRS=" e) null environment;
              # `assert` lives on `xdgValue` itself, the first thing that would
              # otherwise try (and fail, less legibly) to coerce a `null`
              # `xdgEntry` to a string — not on a separate `probe` binding
              # nobody downstream forces. The build script below interpolates
              # `${renderedFile}` directly, which is derived from `xdgValue`,
              # so this assert sits on the actual path evaluation takes; a
              # `probe`-shaped wrapper that nothing references is dead (a
              # mutation dropping `configDirsUnitEnvironment` still reds, just
              # via Nix's own "cannot coerce null to a string" instead of this
              # message — measured in review).
              xdgValue =
                assert xdgEntry != null;
                pkgs.lib.removeSuffix "\"" (pkgs.lib.removePrefix "\"XDG_CONFIG_DIRS=" xdgEntry);
              # The leading entry is `configBase` (nix/hm-module.nix): a
              # store path is never a mid-list entry, so splitting on ":" and
              # taking the head is exactly what the shell's own
              # `xdg::config_dirs` parse does.
              base = builtins.head (pkgs.lib.splitString ":" xdgValue);
              renderedFile = "${base}/trollshell/core-leds.toml";
            in
            pkgs.runCommand "trollshell-hm-module-core-leds-check" { nativeBuildInputs = [ pkgs.python3 ]; } ''
              python3 -c '
              import tomllib
              with open("${renderedFile}", "rb") as f:
                  data = tomllib.load(f)
              # `_locked` (#1227) is the dotted leaf path of EXACTLY the keys
              # set above, beside the values — `crates/hytte-config/src/merge.rs`
              # keeps the nix value for those whatever the overlay says. Pinned
              # as an equality on the whole dict, so a renderer that emitted
              # `_locked = []` (or every schema key rather than every SET one)
              # reds here rather than shipping a lock that pins nothing.
              assert data == {"style": "lcd", "rows": "rect", "_locked": ["rows", "style"]}, data
              '
              touch $out
            '';

          # #1081 review H1, other half: `xdg.systemDirs.config` is a shared
          # home-manager option — a user (or another module) setting it
          # themselves must compose with `nix/hm-module.nix`'s own entry
          # (list concatenation), not conflict with it. A bare
          # `home.sessionVariables.XDG_CONFIG_DIRS = "…";` here — what routing
          # through `trollshellSessionEnv`/`home.sessionVariables` directly
          # would have produced — throws "conflicting definition values" the
          # moment anything else defines that same option, which this fixture
          # reproduces (`/opt/example/etc/xdg`, the exact path the review
          # measured against). Both entries present is the positive half;
          # a clean eval (no `mkForce`, no throw) is the half that used to
          # fail outright.
          hm-module-core-leds-composes-with-xdg-systemdirs =
            let
              hm = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                modules = [
                  self.homeModules.default
                  {
                    home = {
                      username = "alice";
                      homeDirectory = "/home/alice";
                      stateVersion = "24.11";
                      enableNixpkgsReleaseCheck = false;
                    };
                    xdg.systemDirs.config = [ "/opt/example/etc/xdg" ];
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      config.core-leds.style = "crt";
                    };
                  }
                ];
              };
              cfg = hm.config;
              dirs = cfg.xdg.systemDirs.config;
              probe =
                assert builtins.elem "/opt/example/etc/xdg" dirs;
                assert pkgs.lib.any (e: pkgs.lib.hasInfix "trollshell-config-base" e) dirs;
                builtins.deepSeq { inherit dirs; } "ok";
            in
            pkgs.runCommand "trollshell-hm-module-core-leds-composes-with-xdg-systemdirs-check"
              {
                inherit probe;
              }
              ''
                echo "$probe" >/dev/null
                touch $out
              '';

          # The NixOS-module half of the same rendering (#1041): writes
          # straight into /etc/xdg (nix/nixos-module.nix), the default
          # $XDG_CONFIG_DIRS base entry, so no session variable to resolve —
          # `cfg.environment.etc` names the store path directly.
          nixos-module-core-leds =
            let
              nixos = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      weather.fallbackCity = "Berlin";
                      config.core-leds = {
                        style = "lcd";
                        rows = "rect";
                      };
                    };
                    boot.loader.grub.enable = false;
                    fileSystems."/" = {
                      device = "/dev/sda1";
                      fsType = "ext4";
                    };
                    system.stateVersion = "24.11";
                  }
                ];
              };
              cfg = nixos.config;
              renderedFile = cfg.environment.etc."xdg/trollshell/core-leds.toml".source;
            in
            pkgs.runCommand "trollshell-nixos-module-core-leds-check" { nativeBuildInputs = [ pkgs.python3 ]; }
              ''
                python3 -c '
                import tomllib
                with open("${renderedFile}", "rb") as f:
                    data = tomllib.load(f)
                # The `_locked` half (#1227) — see hm-module-core-leds above.
                assert data == {"style": "lcd", "rows": "rect", "_locked": ["rows", "style"]}, data
                '
                touch $out
              '';

          # The negative half of #1041's module-eval coverage: an unrecognised
          # key under `config.core-leds` must fail at module EVAL, not at
          # runtime when the shell tries to load a nix-store file it cannot
          # parse. `programs.trollshell.config.core-leds` is a typed
          # submodule with no `freeformType` (module-common.nix), so this is
          # really proving the module system's own "does not exist" behaviour
          # applies here — worth pinning anyway, since a later change to a
          # `freeformType`/`extraConfig` escape hatch would silently lose it.
          #
          # Forcing an unrelated top-level attribute (`config.system.
          # stateVersion`) is NOT enough to trigger this, measured: a
          # submodule-typed option's own unmatched-definition check is
          # scoped to that option's nested `evalModules`, run lazily when
          # THAT option's value is actually forced — unlike a genuinely
          # top-level typo (`networking.hostNam`), which the outer
          # `evalModules`' own check catches on almost any access. So this
          # forces `config.programs.trollshell.config.core-leds` itself
          # (`deepSeq`, not just WHNF, since a shallow force can stop short
          # of the bad key).
          #
          # #1081 review M4: `builtins.tryEval` reports only success/failure,
          # never the thrown message — verified, there is no way to recover
          # "The option `…` does not exist"'s text from it — so on its own
          # this check cannot tell "`bogus` is unmatched inside a real
          # `core-leds` option" from "`core-leds` itself doesn't exist any
          # more" (mutation N3: rename the option at
          # `nix/module-common.nix`'s declaration — this check stayed green
          # for the wrong reason). The fix is the **control arm** below:
          # the identical fixture minus `bogus` must come back `success =
          # true`. Only a genuine per-key rejection makes both hold at once —
          # renaming the option away fails the control too.
          nixos-module-core-leds-unknown-key =
            let
              fixture =
                coreLeds:
                (nixpkgs.lib.nixosSystem {
                  inherit system;
                  modules = [
                    self.nixosModules.default
                    {
                      programs.trollshell = {
                        enable = true;
                        package = stubPackage;
                        config.core-leds = coreLeds;
                      };
                      boot.loader.grub.enable = false;
                      fileSystems."/" = {
                        device = "/dev/sda1";
                        fsType = "ext4";
                      };
                      system.stateVersion = "24.11";
                    }
                  ];
                }).config.programs.trollshell.config.core-leds;
              result = builtins.tryEval (builtins.deepSeq (fixture { bogus = "nope"; }) "ok");
              control = builtins.tryEval (builtins.deepSeq (fixture { style = "lcd"; }) "ok");
              probe =
                assert !result.success;
                assert control.success;
                builtins.deepSeq { inherit result control; } "ok";
            in
            pkgs.runCommand "trollshell-nixos-module-core-leds-unknown-key-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # #1227 item 1: `programs.trollshell.config.agents` renders
          # `agents.toml` the same way `core-leds` does — this uses the
          # NixOS module (straight into `/etc/xdg`, same as
          # `nixos-module-core-leds` above) rather than home-manager's
          # `XDG_CONFIG_DIRS`-splicing path, since there is nothing
          # `agents`-specific about *which* platform module renders it.
          #
          # Unlike the two `core-leds` checks above, which parse the
          # rendered TOML back with `tomllib` and compare the resulting
          # dict (order- and formatting-insensitive), this asserts the
          # rendered file's BYTES against a checked-in fixture
          # (`crates/hytte-plugin-agents/tests/fixtures/agents-nix-rendered.toml`).
          # That fixture is also fed straight through `AgentsFile`'s real
          # `Subsystem` reader by a Rust test in the same crate
          # (`config.rs`'s
          # `nix_rendered_fixture_round_trips_through_the_real_reader`), so
          # a renderer change and a fixture change must land in the same
          # commit, or one of the two checks goes red.
          nixos-module-agents-fixture =
            let
              nixos = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      weather.fallbackCity = "Berlin";
                      config.agents = {
                        socket = "/run/hyperhive/host.sock";
                        poll_seconds = 5;
                        display."trollshell-choom" = {
                          label = "choom";
                          project = "viberoot";
                        };
                        display.argus.icon = "starred-symbolic";
                      };
                    };
                    boot.loader.grub.enable = false;
                    fileSystems."/" = {
                      device = "/dev/sda1";
                      fsType = "ext4";
                    };
                    system.stateVersion = "24.11";
                  }
                ];
              };
              cfg = nixos.config;
              renderedFile = cfg.environment.etc."xdg/trollshell/agents.toml".source;
              fixture = ./crates/hytte-plugin-agents/tests/fixtures/agents-nix-rendered.toml;
            in
            pkgs.runCommand "trollshell-nixos-module-agents-fixture-check" { } ''
              if ! diff -u ${fixture} ${renderedFile}; then
                echo "rendered agents.toml drifted from the checked-in fixture (${fixture})" >&2
                exit 1
              fi
              touch $out
            '';

          # The home-manager twin of the check above (#1237 review LOW-5).
          # `configFiles` is hand-mirrored in BOTH platform modules —
          # `nix/nixos-module.nix` says so in as many words ("Mirrors
          # `nix/hm-module.nix`'s `configFiles` exactly — keep the two in
          # sync") — and #1227 item 1 changed the inner filter in both, yet
          # only the NixOS render was pinned. Same example, same checked-in
          # fixture, resolved through `configBase` on the trollshell unit's
          # own `XDG_CONFIG_DIRS` (the #1081 review M1 surface) instead of
          # `/etc/xdg`. The two renders are byte-identical today — measured —
          # and that is precisely the property that has to keep holding:
          # without this, a `prune`/`configFiles` edit applied to one module
          # and fumbled in the other ships a home-manager base layer nothing
          # in `checks` ever reads.
          hm-module-agents-fixture =
            let
              hm = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                modules = [
                  self.homeModules.default
                  {
                    home = {
                      username = "alice";
                      homeDirectory = "/home/alice";
                      stateVersion = "24.11";
                      enableNixpkgsReleaseCheck = false;
                    };
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      config.agents = {
                        socket = "/run/hyperhive/host.sock";
                        poll_seconds = 5;
                        display."trollshell-choom" = {
                          label = "choom";
                          project = "viberoot";
                        };
                        display.argus.icon = "starred-symbolic";
                      };
                    };
                  }
                ];
              };
              cfg = hm.config;
              # Same unwrapping as `hm-module-core-leds` above — see there for
              # why the trollshell UNIT's own `Service.Environment` is the
              # surface to read rather than `home.sessionVariables`.
              environment = cfg.systemd.user.services.trollshell.Service.Environment;
              xdgEntry = pkgs.lib.findFirst (e: pkgs.lib.hasPrefix "\"XDG_CONFIG_DIRS=" e) null environment;
              xdgValue =
                assert xdgEntry != null;
                pkgs.lib.removeSuffix "\"" (pkgs.lib.removePrefix "\"XDG_CONFIG_DIRS=" xdgEntry);
              base = builtins.head (pkgs.lib.splitString ":" xdgValue);
              renderedFile = "${base}/trollshell/agents.toml";
              fixture = ./crates/hytte-plugin-agents/tests/fixtures/agents-nix-rendered.toml;
            in
            pkgs.runCommand "trollshell-hm-module-agents-fixture-check" { } ''
              if ! diff -u ${fixture} ${renderedFile}; then
                echo "home-manager's rendered agents.toml drifted from the checked-in fixture (${fixture}) — it must stay byte-identical to the NixOS module's render, see nixos-module-agents-fixture" >&2
                exit 1
              fi
              touch $out
            '';

          # `programs.trollshell.config.places` (#1227 item 2), the third
          # family — the `agents` fixture pair above, one family over, and for
          # the same reason: the checked-in recording
          # (`crates/hytte-config/tests/fixtures/places-nix-rendered.toml`) is
          # also read back through the real layered reader by a Rust test
          # (`crates/hytte-config/tests/places_nix_base.rs`), so a renderer
          # change and a reader change must land in the same commit or one of
          # the three goes red.
          #
          # This family is the one that finally exercises `prune` **through a
          # list**: `place` is a `listOf submodule` whose entries have seven
          # nullable fields apiece, and the second entry in the example sets
          # none of them. Before the `pruneValue` split in both platform
          # modules, that entry reached `pkgs.formats.toml`'s `generate` as
          # `station = null` and the whole eval failed ("Cannot convert data to
          # TOML"). The fixture's second `[[place]]` block is therefore the
          # assertion, not decoration: it has to carry exactly `lat`, `lines`,
          # `lon` and `name`.
          nixos-module-places-fixture =
            let
              nixos = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      weather.fallbackCity = "Berlin";
                      config.places = placesExample;
                    };
                    boot.loader.grub.enable = false;
                    fileSystems."/" = {
                      device = "/dev/sda1";
                      fsType = "ext4";
                    };
                    system.stateVersion = "24.11";
                  }
                ];
              };
              cfg = nixos.config;
              renderedFile = cfg.environment.etc."xdg/trollshell/places.toml".source;
              fixture = ./crates/hytte-config/tests/fixtures/places-nix-rendered.toml;
            in
            pkgs.runCommand "trollshell-nixos-module-places-fixture-check" { } ''
              if ! diff -u ${fixture} ${renderedFile}; then
                echo "rendered places.toml drifted from the checked-in fixture (${fixture}) — it is also read back by crates/hytte-config/tests/places_nix_base.rs, so update both" >&2
                exit 1
              fi
              touch $out
            '';

          # The home-manager twin, exactly as `hm-module-agents-fixture` is the
          # NixOS one's: `configFiles` and `prune` are hand-mirrored in both
          # platform modules, and #1227 item 2 changed `prune` in both.
          hm-module-places-fixture =
            let
              hm = home-manager.lib.homeManagerConfiguration {
                inherit pkgs;
                modules = [
                  self.homeModules.default
                  {
                    home = {
                      username = "alice";
                      homeDirectory = "/home/alice";
                      stateVersion = "24.11";
                      enableNixpkgsReleaseCheck = false;
                    };
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      config.places = placesExample;
                    };
                  }
                ];
              };
              cfg = hm.config;
              # Same unwrapping as `hm-module-core-leds` above — see there for
              # why the trollshell UNIT's own `Service.Environment` is the
              # surface to read rather than `home.sessionVariables`.
              environment = cfg.systemd.user.services.trollshell.Service.Environment;
              xdgEntry = pkgs.lib.findFirst (e: pkgs.lib.hasPrefix "\"XDG_CONFIG_DIRS=" e) null environment;
              xdgValue =
                assert xdgEntry != null;
                pkgs.lib.removeSuffix "\"" (pkgs.lib.removePrefix "\"XDG_CONFIG_DIRS=" xdgEntry);
              base = builtins.head (pkgs.lib.splitString ":" xdgValue);
              renderedFile = "${base}/trollshell/places.toml";
              fixture = ./crates/hytte-config/tests/fixtures/places-nix-rendered.toml;
            in
            pkgs.runCommand "trollshell-hm-module-places-fixture-check" { } ''
              if ! diff -u ${fixture} ${renderedFile}; then
                echo "home-manager's rendered places.toml drifted from the checked-in fixture (${fixture}) — it must stay byte-identical to the NixOS module's render, see nixos-module-places-fixture" >&2
                exit 1
              fi
              touch $out
            '';

          # "nix configuration options can be optional" (Annika, #866) for the
          # family where the phrase does the most work: `places` has TWO halves
          # that lock independently, so the thing to pin is that setting one
          # neither renders nor locks the other.
          #
          # Three arms, each a different way the invariant can break:
          #
          #   1. `config.places` untouched renders no file at all — the
          #      `filtered == { }` guard, which `departures`' own
          #      `default = { }` would defeat exactly the way `agents`' `display`
          #      did (#1237 review MEDIUM-1) if `prune` stopped being bottom-up.
          #   2. `departures.endpoint` alone renders the endpoint and locks
          #      exactly `["departures.endpoint"]` — no `[[place]]`, no
          #      `"place"` in the marker. This is the arm that keeps the Places
          #      tab editable for someone who only wanted to pin the backend.
          #   3. `place` alone locks exactly `["place"]` — one leaf for the
          #      whole array, because rule 3 replaces arrays whole.
          modules-places-absent-when-unset =
            let
              rendered =
                extra:
                (nixpkgs.lib.nixosSystem {
                  inherit system;
                  modules = [
                    self.nixosModules.default
                    {
                      programs.trollshell = {
                        enable = true;
                        package = stubPackage;
                        weather.fallbackCity = "Berlin";
                      };
                      boot.loader.grub.enable = false;
                      fileSystems."/" = {
                        device = "/dev/sda1";
                        fsType = "ext4";
                      };
                      system.stateVersion = "24.11";
                    }
                    extra
                  ];
                }).config.environment.etc;
              untouched = rendered { };
              endpointOnly = rendered {
                programs.trollshell.config.places.departures.endpoint = "vbb";
              };
              placeOnly = rendered {
                programs.trollshell.config.places.place = [
                  {
                    name = "Werkstatt";
                    lat = 52.5163;
                    lon = 13.4549;
                  }
                ];
              };
              probe = pkgs.runCommand "trollshell-places-optional-probe" { } ''
                mkdir -p $out
                ${
                  if untouched ? "xdg/trollshell/places.toml" then
                    ''echo "config.places unset still rendered a places.toml" >&2; exit 1''
                  else
                    "true"
                }
                cp ${endpointOnly."xdg/trollshell/places.toml".source} $out/endpoint-only.toml
                cp ${placeOnly."xdg/trollshell/places.toml".source} $out/place-only.toml
              '';
            in
            pkgs.runCommand "trollshell-modules-places-absent-when-unset-check" { inherit probe; } ''
              endpoint="$probe/endpoint-only.toml"
              place="$probe/place-only.toml"

              want='_locked = ["departures.endpoint"]'
              got=$(head -n1 "$endpoint")
              if [ "$got" != "$want" ]; then
                echo "a departures-only config.places did not lock exactly the one key it set (#1227):" >&2
                cat "$endpoint" >&2
                exit 1
              fi
              if grep -q '\[\[place\]\]' "$endpoint"; then
                echo "a departures-only config.places rendered a [[place]] block" >&2
                cat "$endpoint" >&2
                exit 1
              fi

              want='_locked = ["place"]'
              got=$(head -n1 "$place")
              if [ "$got" != "$want" ]; then
                echo "a place-only config.places did not lock exactly the one key it set (#1227):" >&2
                cat "$place" >&2
                exit 1
              fi
              if grep -q 'departures' "$place"; then
                echo "a place-only config.places rendered a [departures] table" >&2
                cat "$place" >&2
                exit 1
              fi
              # `prune` through the list: the one entry sets three fields and
              # seven nullable ones it did not, and none of the seven may show
              # up (as `null` or otherwise).
              if grep -qE '^(station|ssids|match_min|walk_minutes|lines|directions|radius_km) =' "$place"; then
                echo "an unset per-place field survived prune (#1227 item 2 — nix/{hm,nixos}-module.nix's pruneValue)" >&2
                cat "$place" >&2
                exit 1
              fi
              touch $out
            '';

          # #1237 review MEDIUM-1: "one store-path file per subsystem that
          # declares at least one non-null field" is the invariant BOTH
          # platform modules state above their `configFiles` — and `agents`
          # broke it, because `display`'s own `default` is `{ }` rather than
          # `null` and `{ }` is not `null`, so the `filtered == { } -> null`
          # guard could never fire again for that subsystem. Measured before
          # the fix: `programs.trollshell.enable = true` with NO `config.agents`
          # at all shipped `/etc/xdg/trollshell/agents.toml` containing a bare
          # `[display]`, on every install. `nix/{hm,nixos}-module.nix`'s
          # `prune` (bottom-up, unlike `lib.filterAttrsRecursive`) is the fix.
          #
          # Deliberately ONE derivation across BOTH modules rather than the
          # `nixos-module-*` / `hm-module-*` pair the names above suggest: the
          # defect lives in the block those two hand-mirror, so pinning it on
          # one platform only is the same gap LOW-5 filed against the fixture
          # check. Each arm carries its own control (the same fixture WITH a
          # field set must still render), so a mutation that simply stopped
          # rendering anything cannot pass.
          modules-agents-absent-when-unset =
            let
              nixosEtc =
                extra:
                (nixpkgs.lib.nixosSystem {
                  inherit system;
                  modules = [
                    self.nixosModules.default
                    {
                      programs.trollshell = {
                        enable = true;
                        package = stubPackage;
                        weather.fallbackCity = "Berlin";
                      };
                      boot.loader.grub.enable = false;
                      fileSystems."/" = {
                        device = "/dev/sda1";
                        fsType = "ext4";
                      };
                      system.stateVersion = "24.11";
                    }
                    extra
                  ];
                }).config.environment.etc;
              hmDirs =
                extra:
                (home-manager.lib.homeManagerConfiguration {
                  inherit pkgs;
                  modules = [
                    self.homeModules.default
                    {
                      home = {
                        username = "alice";
                        homeDirectory = "/home/alice";
                        stateVersion = "24.11";
                        enableNixpkgsReleaseCheck = false;
                      };
                      programs.trollshell = {
                        enable = true;
                        package = stubPackage;
                      };
                    }
                    extra
                  ];
                }).config.xdg.systemDirs.config;

              untouchedEtc = nixosEtc { };
              socketOnlyEtc = nixosEtc { programs.trollshell.config.agents.socket = "/x/y.sock"; };
              socketOnlyFile = socketOnlyEtc."xdg/trollshell/agents.toml".source;

              probe =
                # The defect itself: nothing set, nothing rendered.
                assert !(untouchedEtc ? "xdg/trollshell/agents.toml");
                # `core-leds` was always correct here (every field `null`) and
                # must stay so — the control that says this is about `agents`'
                # `{ }`-defaulted attrset and not about the guard as a whole.
                assert !(untouchedEtc ? "xdg/trollshell/core-leds.toml");
                # …and the file still appears the moment one field is set, so
                # "render nothing, ever" cannot pass this check.
                assert socketOnlyEtc ? "xdg/trollshell/agents.toml";
                # The home-manager arm reads the same `configFiles != { }`
                # gate through `xdg.systemDirs.config` (`nix/hm-module.nix`),
                # so an unpruned `{ display = { }; }` there splices a whole
                # `configBase` onto the session's XDG search path for nothing.
                assert (hmDirs { }) == [ ];
                assert (hmDirs { programs.trollshell.config.agents.socket = "/x/y.sock"; }) != [ ];
                # No `builtins.deepSeq` wrapper here, unlike the sibling
                # checks above: these two bindings are whole `environment.etc`
                # attrsets, and forcing one deeply overflows the evaluator's
                # call stack (measured). The asserts above already force every
                # value this check reads, and `inherit probe` in the
                # derivation's env forces the chain itself.
                "ok";
            in
            pkgs.runCommand "trollshell-modules-agents-absent-when-unset-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              # The other half of MEDIUM-1: a rendered file must not carry a
              # `[display]` heading it was never given entries for. `prune`
              # drops the emptied attrset, so a `socket`-only config renders
              # exactly one line.
              if ! grep -q 'socket = "/x/y.sock"' ${socketOnlyFile}; then
                echo "a socket-only config.agents did not render its socket:" >&2
                cat ${socketOnlyFile} >&2
                exit 1
              fi
              if grep -q 'display' ${socketOnlyFile}; then
                echo "a socket-only config.agents rendered a [display] heading (see #1237 review MEDIUM-1):" >&2
                cat ${socketOnlyFile} >&2
                exit 1
              fi
              # #1227, the same invariant one line over: the `_locked` list is
              # computed from the PRUNED value, so it names exactly the keys
              # the operator actually set — one, here. This is the "nix
              # configuration options can be optional" half of Annika's word on
              # #866 (2026-09-15) pinned from the other side: the arms above
              # say nothing is rendered when nothing is set, and this says
              # nothing extra is locked when one thing is. A renderer that
              # emitted every schema key (or a constant `[]`) reds here.
              if ! grep -qx '_locked = \["socket"\]' ${socketOnlyFile}; then
                echo "a socket-only config.agents did not lock exactly the one key it set (#1227):" >&2
                cat ${socketOnlyFile} >&2
                exit 1
              fi
              touch $out
            '';

          # #1237 review MEDIUM-2: a relative `socket` set from nix is
          # rejected on the Rust side and falls back to the plugin's BUILT-IN
          # path, not to the value nix set — so the rows would quietly ask a
          # different hive. (Until #1451 it was a WHOLE-FILE rule and reverted
          # `poll_seconds` and every `[display.*]` entry too; since then
          # `AgentsFile::parsed` costs only the key.) `nix/module-common.nix`
          # therefore types it `strMatching "^/.+"` rather than an open `str`,
          # and this is the pin.
          #
          # Same tryEval-plus-control shape as
          # `nixos-module-core-leds-unknown-key` above, and for the same
          # reason (#1081 review M4): `builtins.tryEval` reports only
          # success/failure, never the message, so on its own the failing arm
          # cannot tell "`socket` rejected a relative path" from "`socket` no
          # longer exists". Only the control arm — the identical fixture with
          # an absolute path, which must succeed — makes both hold at once.
          nixos-module-agents-relative-socket =
            let
              fixture =
                socket:
                (nixpkgs.lib.nixosSystem {
                  inherit system;
                  modules = [
                    self.nixosModules.default
                    {
                      programs.trollshell = {
                        enable = true;
                        package = stubPackage;
                        weather.fallbackCity = "Berlin";
                        config.agents.socket = socket;
                      };
                      boot.loader.grub.enable = false;
                      fileSystems."/" = {
                        device = "/dev/sda1";
                        fsType = "ext4";
                      };
                      system.stateVersion = "24.11";
                    }
                  ];
                }).config.programs.trollshell.config.agents.socket;
              result = builtins.tryEval (builtins.deepSeq (fixture "run/hyperhive/host.sock") "ok");
              control = builtins.tryEval (builtins.deepSeq (fixture "/run/hyperhive/host.sock") "ok");
              probe =
                assert !result.success;
                assert control.success;
                builtins.deepSeq { inherit result control; } "ok";
            in
            pkgs.runCommand "trollshell-nixos-module-agents-relative-socket-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # #1333 item 2, a residue #1331's own review flagged and left
          # latent: `config.agents.display` is an `attrsOf` with no name
          # validation of its own, so `display."a.b".icon = …` used to
          # render `_locked = ["display.a.b.icon"]` — a path
          # `crates/hytte-config/src/merge.rs`'s `collect_locks` reads by
          # splitting on `.` with no escaping, so it becomes the FOUR-segment
          # walk `display → a → b → icon` rather than the three-segment name
          # the operator meant. `nix/module-common.nix`'s new `assertions`
          # entry refuses a dotted display name at eval instead of letting it
          # render an ambiguous lock. Same shape as
          # `nixos-module-plugin-removed-1200` above: set the one thing that
          # should trip exactly one predicate, and check it's the right one
          # by message content, not by count.
          nixos-module-agents-display-dotted-name =
            let
              nixos = nixpkgs.lib.nixosSystem {
                inherit system;
                modules = [
                  self.nixosModules.default
                  {
                    programs.trollshell = {
                      enable = true;
                      package = stubPackage;
                      weather.fallbackCity = "Berlin";
                      # The one thing this fixture exists to set: a dotted
                      # display name must trip the new assertion rather than
                      # silently render an ambiguous `_locked` path.
                      config.agents.display."a.b".icon = "x";
                    };
                    boot.loader.grub.enable = false;
                    fileSystems."/" = {
                      device = "/dev/sda1";
                      fsType = "ext4";
                    };
                    system.stateVersion = "24.11";
                  }
                ];
              };
              cfg = nixos.config;
              falsePredicates = builtins.filter (a: !a.assertion) cfg.assertions;
              probe =
                assert builtins.length falsePredicates == 1;
                assert pkgs.lib.hasInfix "agents.display" (builtins.head falsePredicates).message;
                assert pkgs.lib.hasInfix "a.b" (builtins.head falsePredicates).message;
                builtins.deepSeq { inherit falsePredicates; } "ok";
            in
            pkgs.runCommand "trollshell-nixos-module-agents-display-dotted-name-check" { inherit probe; } ''
              echo "$probe" >/dev/null
              touch $out
            '';

          # The "lean heavy on nix" counterpart to the Rust ephemeral-EDS
          # harness (#49). Split out to nix/checks/eds-nixos-test.nix
          # (#1102), mirroring how `packages` already lives under
          # `nix/*.nix` — see that file for the full rationale and the test
          # script. This call passes the module fixtures the block used to
          # close over here (`pkgs` is auto-supplied by `callPackage`).
          eds-nixos-test = pkgs.callPackage ./nix/checks/eds-nixos-test.nix {
            inherit
              probe
              taskSource
              calSource
              calSourceNoColor
              ;
          };

          # The "lean heavy on nix" harness for the NetworkManager Wi-Fi
          # backend (#96). Split out to nix/checks/wifi-nm-nixos-test.nix
          # (#1102), mirroring how `packages` already lives under
          # `nix/*.nix` — see that file for the full rationale and the test
          # script. This call passes the one module fixture the block used
          # to close over here (`pkgs` is auto-supplied by `callPackage`).
          wifi-nm-nixos-test = pkgs.callPackage ./nix/checks/wifi-nm-nixos-test.nix {
            inherit wifiProbe;
          };
        }
        // bundledPlugins
      );

      # `import … self` (not a bare path) because the module's `package` option
      # defaults to self.packages.<system>.trollshell. A bare-path module would
      # instead build via `pkgs.callPackage ./package.nix`, which needs crane
      # (craneLib) wired into the consumer's nixpkgs; threading `self` reuses the
      # package we already built here rather than pushing that onto consumers.
      nixosModules.default = import ./nix/nixos-module.nix self;

      # Curried the same way and for the same reason as the NixOS module above.
      homeModules.default = import ./nix/hm-module.nix self;
      homeManagerModules.default = self.homeModules.default;
    };
}
