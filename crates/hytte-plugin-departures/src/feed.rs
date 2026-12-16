//! The departures feed: the visibility-gated poll task, the HAFAS
//! (`v6.<backend>.transport.rest`, BVG by default — #1124 made the backend a
//! `places.toml` setting) client, and the `places.toml` station config.
//!
//! Ported from `hytte-services::departures` (the HTTP client + wire format +
//! filter) and `hytte-services::places` (the config file). HAFAS is plain
//! HTTPS, so — unlike the native service — this needs no D-Bus: the same
//! blocking `ureq` + `spawn_blocking` idiom as the pet's brain and the native
//! fetcher (confirmed on #290's thread).
//!
//! # The gate
//!
//! [`poll_task`] is the I/O side of the visibility gate, driven by the
//! reducer's [`crate::Cmd::SetVisible`]. While hidden it parks (no ticks, no
//! HTTP); on a hidden→visible edge it fires an immediate refresh — the native
//! board's open-edge poll — then re-polls every [`REFRESH_WHILE_OPEN`]. Since
//! #1168 the loop is the SDK's [`hytte_plugin::poll::gated`] rather than a
//! copy of it: this file, `usage` and `agents` had each written the same
//! dozen lines, and the helper's docs are where the reasoning now lives.
//!
//! # Station config
//!
//! [`load_station_config`] reads the **first `[[place]]`** of the *merged*
//! `places.toml` — `hytte_config::places::load_layered`, which folds the
//! built-in default, every `$XDG_CONFIG_DIRS/trollshell/places.toml` nix wrote
//! and the operator's own overlay. Re-read on every fetch, so an edit saved
//! while the board is open is picked up on the next poll — the live-reload the
//! native service does via mtime polling. Without D-Bus this plugin can't run
//! the native Wi-Fi/`GeoClue` place *resolution*, so it always shows that first
//! place (home) — matching the provisional-home the native resolver falls back
//! to before its first sensor fix.
//!
//! It goes through that crate rather than porting the schema (#1338 review,
//! H3, on the `hytte-plugin-agents` precedent: a GTK-free leaf library, #640's
//! argument). The port it replaced resolved `$HOME/.config/trollshell/places.toml`
//! alone, and `programs.trollshell.config.places` (#1227 item 2) deliberately
//! writes no such file — so the flagship "put your places in nix" case left
//! this board with no station and an instruction the merge refuses. There are
//! **three** readers of this file, not two, and they have to agree.

use std::time::Duration;

use hytte_config::places::{self, Place};
use hytte_plugin::CmdReceiver;
use hytte_plugin::poll::{Gate, Wake};
use serde::Deserialize;
use tokio::sync::mpsc;

use crate::{BoardMsg, Cmd};

// ── Tunables ─────────────────────────────────────────────────────────────────

/// While the mount surface is visible, re-poll on this cadence. Mirrors the
/// native sidebar's `REFRESH_WHILE_OPEN` (`overlays/sidebar.rs`, 30 s); while
/// hidden the poller parks entirely (the shell's own poller is likewise a
/// no-op while closed).
pub(crate) const REFRESH_WHILE_OPEN: Duration = Duration::from_secs(30);

// Also duplicated in `hytte-plugin-caw/src/ingredients.rs` (differs on
// purpose: 20 / 5s / 15s). Two independent implementations of the same BVG
// fetch (the native `hytte-services` one was retired in #1709). Duplicated
// rather than shared because this crate is `[[bin]]`-only: it has no library
// target for caw to depend on. #826

/// How many departures to request. Larger than the display count so a
/// direction/line filter still has enough rows to fill the list. (Was the
/// retired native service's `FETCH_COUNT`.)
const FETCH_COUNT: usize = 30;
/// How many departures to display after filtering. (Was the retired native
/// service's `DISPLAY_COUNT`.)
const DISPLAY_COUNT: usize = 8;

const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// The **overlay** layer's path relative to `$HOME` — the one file the
/// operator edits, and the only one this names in a message. The layers
/// themselves are resolved by `hytte_config::places`; this constant survives
/// only as the fallback spelling for [`config_hint`] when `$HOME` is unset.
const CONFIG_REL_PATH: &str = ".config/trollshell/places.toml";

// ── Row model ────────────────────────────────────────────────────────────────

/// One upcoming S-Bahn departure, ready to render. The GTK-free, unix-seconds
/// analogue of the native `Departure`: `actual_unix` for the relative/leave-by
/// math, `hhmm` pre-formatted from the departure's own RFC 3339 offset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    /// Line label, e.g. `"S9"`.
    pub line: String,
    /// Destination string, e.g. `"Spandau"`.
    pub direction: String,
    /// Local `HH:MM` of the actual departure (its own offset, not the machine's).
    pub hhmm: String,
    /// Actual departure as unix seconds — the reference for the leave-by math.
    pub actual_unix: i64,
    /// Lateness in minutes; `0` on time, negative if early.
    pub delay_minutes: i64,
    /// `true` for explicitly cancelled rows.
    pub cancelled: bool,
    /// HAFAS trip id, stable across refreshes for a given run. Kept for #236's
    /// arm-a-train, which anchors an armed trip on it.
    pub trip_id: String,
    /// Walk budget (minutes) to the platform, stamped from config. `0` = plain
    /// departs-in label; positive turns the row into a leave-by countdown.
    pub walk_minutes: u32,
}

// ── Filter ───────────────────────────────────────────────────────────────────

/// Which departures to keep. An empty axis allows everything on it; a departure
/// must pass both axes. Ported verbatim from the native `Filter`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Filter {
    /// Allowed line names, matched case-insensitively. Empty = allow every line.
    lines: Vec<String>,
    /// Allowed destination substrings, matched case-insensitively. Empty = all.
    directions: Vec<String>,
}

impl Filter {
    /// Line match is exact (case-insensitive); direction match is a
    /// case-insensitive substring so `"Spandau"` matches `"S+U Spandau Bhf"`.
    fn matches(&self, r: &Row) -> bool {
        let line_ok =
            self.lines.is_empty() || self.lines.iter().any(|l| l.eq_ignore_ascii_case(&r.line));
        let dir_ok = self.directions.is_empty() || {
            let dir = r.direction.to_lowercase();
            self.directions
                .iter()
                .any(|want| dir.contains(&want.to_lowercase()))
        };
        line_ok && dir_ok
    }
}

// ── Wire format ──────────────────────────────────────────────────────────────

#[derive(Deserialize, Debug)]
struct ApiResponse {
    #[serde(default)]
    departures: Vec<ApiDeparture>,
}

#[derive(Deserialize, Debug)]
struct ApiDeparture {
    #[serde(default, rename = "tripId")]
    trip_id: String,
    #[serde(default)]
    when: Option<String>,
    #[serde(default, rename = "plannedWhen")]
    planned_when: Option<String>,
    #[serde(default)]
    delay: Option<i64>,
    #[serde(default)]
    cancelled: bool,
    #[serde(default)]
    direction: Option<String>,
    #[serde(default)]
    line: Option<ApiLine>,
}

#[derive(Deserialize, Debug)]
struct ApiLine {
    #[serde(default)]
    name: String,
    #[serde(default)]
    product: String,
}

/// Whole unix seconds, floored (chrono's `timestamp()`): a fraction before
/// 1970 must not round toward 0.
pub(crate) fn floor_second(t: jiff::Timestamp) -> i64 {
    t.as_second() - i64::from(t.subsec_nanosecond() < 0)
}

/// Convert one wire row into a [`Row`], dropping rows we can't render: non-
/// suburban products, rows already departed (> 60 s past, grace for skew), and
/// rows whose timestamps fail to parse. Ports the native `into_departure`;
/// `walk_minutes` is stamped later from config. `now_unix` is the fetch instant.
fn into_row(row: ApiDeparture, now_unix: i64) -> Option<Row> {
    let line = row.line?;
    if line.product != "suburban" {
        return None;
    }
    let line_name = line.name;
    if line_name.is_empty() {
        return None;
    }

    let planned_raw = row.planned_when.as_deref()?;
    // Require a parseable plannedWhen: a row whose timestamp does not parse
    // cannot be placed on the board (the retired native filter did the same).
    if planned_raw.parse::<jiff::Timestamp>().is_err() {
        return None;
    }
    let actual_raw = row.when.as_deref().unwrap_or(planned_raw);
    let actual_unix = floor_second(actual_raw.parse::<jiff::Timestamp>().ok()?);
    // The departure's *own* offset, as written: the wall clock the feed
    // printed, not the machine's. (A bare `Timestamp` would lose it.)
    let hhmm = jiff::fmt::temporal::Pieces::parse(actual_raw)
        .ok()?
        .time()?
        .strftime("%H:%M")
        .to_string();

    // Drop departures more than 60 s in the past.
    if actual_unix < now_unix - 60 {
        return None;
    }

    // Integer division truncates toward zero; sub-minute precision isn't shown.
    let delay_minutes = row.delay.unwrap_or(0) / 60;

    let direction = row.direction.unwrap_or_default();
    // HAFAS normally supplies a stable `tripId`; an empty one would make every
    // such row share the `arm:` node id (arming one arms all). Synthesise a
    // stable id from the row's own identity rather than drop a real train.
    let trip_id = if row.trip_id.is_empty() {
        synthetic_trip_id(&line_name, &direction, planned_raw)
    } else {
        row.trip_id
    };

    Some(Row {
        line: line_name,
        direction,
        hhmm,
        actual_unix,
        delay_minutes,
        cancelled: row.cancelled,
        trip_id,
        walk_minutes: 0,
    })
}

/// A stable stand-in `trip_id` for a wire row that has none: line, direction and
/// planned time identify a train across refreshes (the same row re-derives the
/// same id, so an armed train survives a refresh) and differ between the rows
/// of one board.
fn synthetic_trip_id(line: &str, direction: &str, planned: &str) -> String {
    format!("synth:{line}|{direction}|{planned}")
}

/// Parse a raw response body into rows, filtering as [`into_row`] describes.
fn parse_response(body: &str, now_unix: i64) -> Result<Vec<Row>, String> {
    let api: ApiResponse = serde_json::from_str(body).map_err(|e| format!("decode: {e}"))?;
    Ok(api
        .departures
        .into_iter()
        .filter_map(|r| into_row(r, now_unix))
        .collect())
}

// ── Departures endpoint (#1124) ──────────────────────────────────────────────
//
// A single, whole-shell `[departures].endpoint` key — not per-place, since
// which transport.rest backend answers is a property of which transit network
// you live in. Mirrors `hytte_config::places::DEPARTURES_ENDPOINT_NAMES` /
// `resolve_departures_endpoint`. The mapping is kept as a local copy rather
// than called through `hytte-config` (which this crate does link, for the
// `[[place]]` schema): it is one string literal per name, easy to keep in sync
// by eye.

/// Short names transport.rest answers for out of the box.
const ENDPOINT_NAMES: [&str; 3] = ["bvg", "vbb", "db"];

/// Resolve a configured `[departures].endpoint` into `(base_url,
/// display_label)`. The label feeds the "can't reach `<label>`" reachability
/// text a fetch failure renders.
///
/// * `None`, or blank — the key absent, or present but empty — → BVG's URL.
/// * A name in [`ENDPOINT_NAMES`] → that name's `v6.<name>.transport.rest`
///   base, upper-cased as the label.
/// * Anything starting `http://`/`https://` → used verbatim (trailing slash
///   trimmed), the URL itself as the label.
/// * Anything else → an error naming the three short names.
fn resolve_endpoint(raw: Option<&str>) -> Result<(String, String), String> {
    let Some(value) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(("https://v6.bvg.transport.rest".to_owned(), "BVG".to_owned()));
    };
    if value.starts_with("http://") || value.starts_with("https://") {
        let base = value.trim_end_matches('/').to_owned();
        return Ok((base.clone(), base));
    }
    if ENDPOINT_NAMES.contains(&value) {
        return Ok((
            format!("https://v6.{value}.transport.rest"),
            value.to_uppercase(),
        ));
    }
    Err(format!(
        "unknown departures endpoint {value:?} — use {} or a full http(s):// base URL",
        ENDPOINT_NAMES.join(", ")
    ))
}

// ── Station config (ported subset of places.toml) ────────────────────────────

/// The station the board fetches for, plus its filter, walk budget and
/// resolved departures backend.
#[derive(Debug)]
struct StationConfig {
    station: String,
    walk_minutes: u32,
    filter: Filter,
    /// The transport.rest base URL to fetch from, resolved from
    /// `[departures].endpoint` (#1124).
    base_url: String,
    /// Human-readable name of [`Self::base_url`]'s backend, for the "can't
    /// reach `<label>`" reachability text.
    backend_label: String,
}

// The `[[place]]` schema port that used to live here — `ConfigFile`,
// `PlaceCfg`, `DeparturesCfg` and `nonblank` — is gone (#1338 review, H3).
// `hytte_config::places` is the schema now, and the same crate's layered
// reader is how this board finds the file: `programs.trollshell.config.places`
// puts the list on the `XDG_CONFIG_DIRS` base layer and writes no overlay, so
// a port that resolved `$HOME/.config/trollshell/places.toml` by hand saw
// nothing at all there.
//
// The port was deliberately *more tolerant* than the file's real schema — it
// defaulted `name`/`lat`/`lon` away, which `hytte_config`'s reader requires.
// That tolerance was a disagreement, not a feature: a `[[place]]` with no
// coordinates makes the shell discard the whole file and fall back to its
// built-in default, so the board was boarding a station the shell was not at.
// Two readers of one file now answer identically, which is the point.

/// The first place's station config, plus the whole-shell departures endpoint.
/// Pure over an already-read set, so the schema is unit-testable and the
/// layered loader below has nothing of its own to get wrong.
///
/// `Ok(None)` = no place, or the first place has no (non-blank) `station` —
/// checked *after* the endpoint resolves, so a bad `[departures].endpoint` is
/// reported even before a station exists to fetch.
fn station_config_from(
    places: Vec<Place>,
    endpoint: Option<&str>,
) -> Result<Option<StationConfig>, String> {
    let (base_url, backend_label) = resolve_endpoint(endpoint)?;
    let Some(first) = places.into_iter().next() else {
        return Ok(None);
    };
    let Some(station) = first.station.filter(|s| !s.trim().is_empty()) else {
        return Ok(None);
    };
    // `lines`/`directions` are already blank-filtered by `parse_places`, which
    // is where `nonblank` lives now.
    Ok(Some(StationConfig {
        station,
        walk_minutes: first.walk_minutes,
        filter: Filter {
            lines: first.lines,
            directions: first.directions,
        },
        base_url,
        backend_label,
    }))
}

/// [`station_config_from`] over one `places.toml` body — the single-file
/// reading, kept for the schema tests and for nothing else, hence
/// `#[cfg(test)]`. The board itself goes through [`load_station_config`],
/// which reads every layer; a production caller that resolved one file by hand
/// is exactly the defect #1338's review found (H3).
#[cfg(test)]
fn parse_station_config(toml_text: &str) -> Result<Option<StationConfig>, String> {
    let places = places::parse_places(toml_text)?;
    let endpoint = places::parse_departures_endpoint(toml_text)?;
    station_config_from(places, endpoint.as_deref())
}

/// Load the station config through the **layered** reader (#1338 review, H3).
///
/// `hytte_config::places::load_layered` folds the built-in default, every
/// `$XDG_CONFIG_DIRS/trollshell/places.toml` nix wrote, and the operator's own
/// overlay — the same answer the shell resolves, which is the property that
/// makes a board and a shell able to disagree impossible rather than merely
/// unlikely. Before it, this read `$HOME/.config/trollshell/places.toml`
/// directly, and `programs.trollshell.config.places` deliberately creates no
/// such file.
///
/// `Err` carries an actionable, prefix-free message (rendered plainly, not
/// under "can't reach &lt;backend&gt;") when there is no place/station or the
/// configured endpoint is invalid. It names **where to go**, and that depends
/// on the layering: with the list pinned by nix, `~/.config/trollshell/places.toml`
/// is the one place editing it does nothing — the merge refuses an overlay
/// array and both editors refuse to write one — so saying so would be an
/// instruction the operator cannot follow.
fn load_station_config() -> Result<StationConfig, String> {
    let loaded = places::load_layered();
    let locked = loaded.places_are_locked();
    match station_config_from(loaded.places, loaded.endpoint.as_deref())? {
        Some(cfg) => Ok(cfg),
        None => Err(format!(
            "no departures station configured — set `station` on the first [[place]] in {} \
             (outside Berlin, also set [departures].endpoint)",
            config_hint(locked)
        )),
    }
}

/// Where to go and set a station: the nix option when the list is nix's, the
/// operator's own overlay otherwise.
fn config_hint(locked: bool) -> String {
    if locked {
        return "programs.trollshell.config.places.place (your places are set in nix, so \
                editing places.toml by hand cannot change them)"
            .to_owned();
    }
    places::config_path().map_or_else(
        || format!("~/{CONFIG_REL_PATH}"),
        |p| p.display().to_string(),
    )
}

// ── Fetch ────────────────────────────────────────────────────────────────────

fn http_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_connect(Some(HTTP_CONNECT_TIMEOUT))
        .timeout_global(Some(HTTP_READ_TIMEOUT))
        .build();
    config.into()
}

/// Build the departures request URL from the configured `base_url` (#1124;
/// `https://v6.bvg.transport.rest` by default) and `station`. Pure, so the
/// one string this whole issue is about is unit-testable without a live
/// fetch.
fn departures_url(base_url: &str, station: &str) -> String {
    format!(
        "{base_url}/stops/{station}/departures\
         ?results={FETCH_COUNT}&suburban=true&subway=false&bus=false&tram=false\
         &regional=false&express=false&ferry=false&tariff=false&language=de"
    )
}

/// One blocking HTTP fetch + parse of the suburban departures at `station`,
/// against `base_url`.
fn fetch_departures(
    agent: &ureq::Agent,
    base_url: &str,
    station: &str,
) -> Result<Vec<Row>, String> {
    let url = departures_url(base_url, station);
    let mut resp = agent.get(&url).call().map_err(|e| format!("http: {e}"))?;
    let body = resp
        .body_mut()
        .with_config()
        .limit(4 * 1024 * 1024)
        .read_to_string()
        .map_err(|e| format!("body: {e}"))?;
    parse_response(&body, jiff::Timestamp::now().as_second())
}

/// One full refresh: (re)load config, fetch, filter, stamp the walk budget, and
/// cap to the display count. Blocking — runs on a `spawn_blocking` thread.
/// Re-reading config here is the live-reload seam.
///
/// A fetch failure is wrapped with the configured backend's display label
/// here (`"can't reach <label>: …"`, #1124) rather than left for the view
/// layer to guess at — this is the one place that knows which backend was
/// actually dialled.
///
/// Returns the resolved backend label alongside the result (`None` when the
/// config itself failed to load) so the board's empty-state text can name the
/// backend actually configured.
fn fetch_once() -> (Option<String>, Result<Vec<Row>, String>) {
    match load_station_config() {
        Ok(cfg) => (Some(cfg.backend_label.clone()), fetch_with(&cfg)),
        Err(e) => (None, Err(e)),
    }
}

/// The fetch half of [`fetch_once`], against an already-resolved config.
fn fetch_with(cfg: &StationConfig) -> Result<Vec<Row>, String> {
    let agent = http_agent();
    let all = fetch_departures(&agent, &cfg.base_url, &cfg.station)
        .map_err(|e| format!("can't reach {}: {e}", cfg.backend_label))?;
    let walk = cfg.walk_minutes;
    Ok(all
        .into_iter()
        .filter(|r| cfg.filter.matches(r))
        .take(DISPLAY_COUNT)
        .map(|r| Row {
            walk_minutes: walk,
            ..r
        })
        .collect())
}

// ── The visibility-gated poll task ───────────────────────────────────────────

/// Run a `spawn_blocking` fetch and forward the result as a [`BoardMsg`].
async fn fetch_and_send(msg_tx: &mpsc::UnboundedSender<BoardMsg>) {
    let (label, result) = tokio::task::spawn_blocking(fetch_once)
        .await
        .unwrap_or_else(|e| (None, Err(format!("join: {e}"))));
    if let Some(label) = label {
        let _ = msg_tx.send(BoardMsg::Backend(label));
    }
    if let Err(ref e) = result {
        eprintln!("[departures] fetch failed: {e}");
    }
    let _ = msg_tx.send(BoardMsg::Fetched(result));
}

/// The I/O side of the visibility gate (the `sources()` task): park while
/// hidden, refresh immediately on becoming visible, then re-poll every
/// [`REFRESH_WHILE_OPEN`] until hidden again. Returns when the lane closes
/// (the session is tearing down).
///
/// The loop itself is [`hytte_plugin::poll::gated`] since #1168 — it was
/// hand-written here, in `usage` and in `agents`, and the three copies agreed
/// down to the comments on the `biased;` and the `, if visible` guard. What
/// each of those buys is documented on the helper.
pub(crate) async fn poll_task(cmds: CmdReceiver<Cmd>, msg_tx: mpsc::UnboundedSender<BoardMsg>) {
    // Driven through `Gate` directly: the lane carries more than the
    // visibility flip. `Cmd::Refresh` is a datasource query waking one fetch
    // through this same machinery, even while parked (no second HTTP path).
    // The match is exhaustive on purpose: a new `Cmd` variant fails to compile
    // here rather than being silently read as a visibility flip.
    let mut gate = Gate::new(cmds, REFRESH_WHILE_OPEN, |cmd: &Cmd| match cmd {
        Cmd::SetVisible(visible) => Some(*visible),
        Cmd::Refresh => None,
    });
    while let Some(wake) = gate.next().await {
        match wake {
            Wake::Refresh | Wake::Cmd(Cmd::Refresh) => fetch_and_send(&msg_tx).await,
            // Unreachable: the classifier absorbs every `SetVisible`.
            Wake::Cmd(Cmd::SetVisible(_)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(rfc3339: &str) -> i64 {
        rfc3339
            .parse::<jiff::Timestamp>()
            .expect("valid rfc3339")
            .as_second()
    }

    /// Before every fixture row (all 16:42–16:50+01:00).
    fn now_before() -> i64 {
        ts("2030-01-01T16:00:00+01:00")
    }

    /// After every fixture row.
    fn now_after() -> i64 {
        ts("2030-01-01T18:00:00+01:00")
    }

    const FIXTURE: &str = include_str!("../tests/fixtures/departures-schoeneweide.json");

    fn nth_wire_row(n: usize) -> ApiDeparture {
        let api: ApiResponse = serde_json::from_str(FIXTURE).expect("fixture parses");
        api.departures.into_iter().nth(n).expect("row exists")
    }

    fn row(line: &str, direction: &str) -> Row {
        Row {
            line: line.to_owned(),
            direction: direction.to_owned(),
            hhmm: "16:00".to_owned(),
            actual_unix: now_before(),
            delay_minutes: 0,
            cancelled: false,
            trip_id: "t".to_owned(),
            walk_minutes: 0,
        }
    }

    // ── into_row (ported from the native into_departure tests) ────────────────

    #[test]
    fn into_row_keeps_normal_row() {
        let r = into_row(nth_wire_row(0), now_before()).expect("kept");
        assert_eq!(r.line, "S9");
        assert_eq!(r.direction, "Spandau");
        assert_eq!(r.delay_minutes, 0);
        assert!(!r.cancelled);
        assert_eq!(r.trip_id, "trip-1-ontime");
        assert_eq!(r.hhmm, "16:42");
        assert_eq!(r.actual_unix, ts("2030-01-01T16:42:00+01:00"));
    }

    /// `HH:MM` is the feed's own offset as written, never the host's zone: the
    /// same instant spelled in four offsets keeps four different clocks, with
    /// one `actual_unix`.
    #[test]
    fn hhmm_is_printed_in_the_feeds_own_offset_not_the_hosts() {
        let row_at = |when: &str| {
            let mut wire = nth_wire_row(0);
            wire.planned_when = Some(when.to_owned());
            wire.when = Some(when.to_owned());
            into_row(wire, now_before()).expect("kept")
        };
        // 2030-01-01T15:42:00Z in each spelling.
        let utc = row_at("2030-01-01T15:42:00Z");
        let berlin = row_at("2030-01-01T16:42:00+01:00");
        let east = row_at("2030-01-02T01:12:00+09:30");
        let west = row_at("2030-01-01T10:42:00-05:00");
        assert_eq!(utc.hhmm, "15:42");
        assert_eq!(berlin.hhmm, "16:42");
        assert_eq!(east.hhmm, "01:12");
        assert_eq!(west.hhmm, "10:42");
        for r in [&utc, &berlin, &east, &west] {
            assert_eq!(r.actual_unix, 1_893_512_520);
        }
    }

    #[test]
    fn a_pre_1970_fraction_floors_to_the_whole_second_below() {
        let mut wire = nth_wire_row(0);
        wire.planned_when = Some("1969-12-31T23:59:59.5Z".to_owned());
        wire.when = None;
        let r = into_row(wire, 0).expect("kept");
        assert_eq!((r.actual_unix, r.hhmm.as_str()), (-1, "23:59"));
    }

    #[test]
    fn into_row_keeps_delayed_row() {
        let r = into_row(nth_wire_row(1), now_before()).expect("kept");
        assert_eq!(r.line, "S46");
        assert_eq!(r.delay_minutes, 5);
        // `when` (16:49) is planned (16:44) + 5 min; hhmm follows `when`.
        assert_eq!(r.hhmm, "16:49");
        assert_eq!(r.actual_unix, ts("2030-01-01T16:49:00+01:00"));
    }

    #[test]
    fn into_row_keeps_cancelled_row_with_planned_time() {
        let r = into_row(nth_wire_row(2), now_before()).expect("kept");
        assert!(r.cancelled);
        // `when` is null on cancelled → fall back to plannedWhen (16:49).
        assert_eq!(r.hhmm, "16:49");
        assert_eq!(r.actual_unix, ts("2030-01-01T16:49:00+01:00"));
    }

    #[test]
    fn into_row_drops_non_suburban() {
        assert!(into_row(nth_wire_row(3), now_before()).is_none());
    }

    #[test]
    fn into_row_drops_already_departed() {
        assert!(into_row(nth_wire_row(0), now_after()).is_none());
    }

    /// A wire row for a suburban S9 whose only timestamp is `when`.
    fn row_planned(when: &str) -> ApiDeparture {
        let mut wire = nth_wire_row(0);
        wire.when = None;
        wire.planned_when = Some(when.to_owned());
        wire
    }

    /// The `plannedWhen` strings the board keeps, as unix seconds, and the ones
    /// it refuses. Ported from the retired native
    /// `parse_local_accepts_exactly_the_plugins_strings`: it is the only test
    /// pinning which feed timestamps `into_row` accepts.
    #[test]
    fn into_row_accepts_exactly_these_timestamp_strings() {
        let accepted = [
            ("2030-01-01T17:00:00+01:00", 1_893_513_600),
            ("2030-01-01T16:00:00Z", 1_893_513_600),
            ("2030-01-01T16:00:00z", 1_893_513_600),
            ("2030-01-01t16:00:00Z", 1_893_513_600),
            ("2030-01-01 16:00:00Z", 1_893_513_600),
            ("2030-01-01T16:00:00+00:00", 1_893_513_600),
            ("2030-01-01T16:00:00.123456789Z", 1_893_513_600),
            ("2030-01-01T16:00:00.5Z", 1_893_513_600),
            ("2030-01-01T16:00:00+0100", 1_893_513_600 - 3600),
            ("2030-01-01T16:00:00+01", 1_893_513_600 - 3600),
            ("2030-01-01T16:00:00-03:30", 1_893_513_600 + 12_600),
        ];
        let now = ts("2030-01-01T15:00:00Z");
        for (raw, unix) in accepted {
            let r = into_row(row_planned(raw), now)
                .unwrap_or_else(|| panic!("{raw} must be kept"));
            assert_eq!(r.actual_unix, unix, "{raw}");
        }
        for raw in [
            "",
            "2030-01-01T16:00:00",
            "2030-01-01T16:00:00\u{2212}03:30",
            "2030-01-01",
            "not a time",
        ] {
            assert!(
                into_row(row_planned(raw), now).is_none(),
                "{raw:?} must be dropped"
            );
        }
    }

    /// A space-separated `plannedWhen` is kept; a zoneless one is dropped
    /// (ported from the native `into_departure_keeps_a_space_separated_row…`).
    #[test]
    fn into_row_keeps_a_space_separated_row_and_drops_a_zoneless_one() {
        let now = ts("2030-01-01T15:00:00Z");
        assert!(into_row(row_planned("2030-01-01 17:00:00+01:00"), now).is_some());
        assert!(into_row(row_planned("2030-01-01T17:00:00"), now).is_none());
    }

    #[test]
    fn empty_trip_id_gets_a_stable_unique_synthetic_id() {
        let mut a = nth_wire_row(0);
        a.trip_id.clear();
        let mut b = nth_wire_row(1);
        b.trip_id.clear();
        let a2 = {
            let mut x = nth_wire_row(0);
            x.trip_id.clear();
            x
        };
        let ra = into_row(a, now_before()).expect("row");
        let rb = into_row(b, now_before()).expect("row");
        let ra2 = into_row(a2, now_before()).expect("row");
        assert!(!ra.trip_id.is_empty());
        assert_ne!(ra.trip_id, rb.trip_id, "distinct trains, distinct arm ids");
        assert_eq!(ra.trip_id, ra2.trip_id, "stable across refreshes");
    }

    #[test]
    fn a_real_trip_id_is_kept() {
        let r = into_row(nth_wire_row(0), now_before()).expect("row");
        assert_eq!(r.trip_id, "trip-1-ontime");
    }

    // ── parse_response ────────────────────────────────────────────────────────

    #[test]
    fn parse_response_drops_bus_keeps_three_suburban_in_order() {
        let parsed = parse_response(FIXTURE, now_before()).expect("parses");
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].line, "S9");
        assert_eq!(parsed[1].line, "S46");
        assert_eq!(parsed[2].line, "S8");
    }

    #[test]
    fn parse_response_empty_and_malformed() {
        assert!(
            parse_response(r#"{"departures": []}"#, now_before())
                .unwrap()
                .is_empty()
        );
        let err = parse_response("{not json", now_before()).unwrap_err();
        assert!(err.starts_with("decode:"), "got: {err}");
    }

    // ── Filter (ported from the native filter tests) ──────────────────────────

    #[test]
    fn filter_empty_allows_everything() {
        let f = Filter::default();
        assert!(f.matches(&row("S9", "Flughafen BER")));
        assert!(f.matches(&row("Bus 164", "Anywhere")));
    }

    #[test]
    fn filter_line_and_direction_are_anded() {
        let f = Filter {
            lines: vec!["S8".to_owned(), "S85".to_owned(), "S9".to_owned()],
            directions: vec!["Spandau".to_owned(), "Birkenwerder".to_owned()],
        };
        assert!(f.matches(&row("S9", "Spandau")));
        assert!(!f.matches(&row("S9", "Flughafen BER"))); // wrong direction
        assert!(!f.matches(&row("S46", "Spandau"))); // wrong line
    }

    #[test]
    fn filter_matches_case_insensitively_and_by_substring() {
        let f = Filter {
            lines: vec!["s8".to_owned()],
            directions: vec!["birkenwerder".to_owned()],
        };
        assert!(f.matches(&row("S8", "S+U Birkenwerder Bhf")));
    }

    #[test]
    fn filter_directions_only_ignores_line() {
        let f = Filter {
            lines: Vec::new(),
            directions: vec!["Spandau".to_owned()],
        };
        assert!(f.matches(&row("S9", "Spandau")));
        assert!(!f.matches(&row("S9", "Wildau")));
    }

    // ── Departures endpoint (#1124) ────────────────────────────────────────────

    #[test]
    fn resolve_endpoint_defaults_to_bvg_when_absent_or_blank() {
        assert_eq!(
            resolve_endpoint(None).unwrap(),
            ("https://v6.bvg.transport.rest".to_owned(), "BVG".to_owned())
        );
        assert_eq!(
            resolve_endpoint(Some("   ")).unwrap(),
            ("https://v6.bvg.transport.rest".to_owned(), "BVG".to_owned())
        );
    }

    #[test]
    fn resolve_endpoint_maps_known_short_names() {
        assert_eq!(
            resolve_endpoint(Some("bvg")).unwrap(),
            ("https://v6.bvg.transport.rest".to_owned(), "BVG".to_owned())
        );
        assert_eq!(
            resolve_endpoint(Some("vbb")).unwrap(),
            ("https://v6.vbb.transport.rest".to_owned(), "VBB".to_owned())
        );
        assert_eq!(
            resolve_endpoint(Some("db")).unwrap(),
            ("https://v6.db.transport.rest".to_owned(), "DB".to_owned())
        );
    }

    #[test]
    fn resolve_endpoint_accepts_a_full_url_verbatim() {
        let (url, label) = resolve_endpoint(Some("https://v6.hvv.transport.rest/")).unwrap();
        assert_eq!(
            url, "https://v6.hvv.transport.rest",
            "trailing slash trimmed"
        );
        assert_eq!(label, url, "a custom URL labels itself");
    }

    #[test]
    fn resolve_endpoint_rejects_an_unknown_name() {
        let err = resolve_endpoint(Some("hamburg")).unwrap_err();
        assert!(
            err.contains("bvg") && err.contains("vbb") && err.contains("db"),
            "hint should list the three names, got: {err}"
        );
    }

    #[test]
    fn departures_url_uses_the_configured_base_not_a_bvg_literal() {
        let url = departures_url("https://v6.vbb.transport.rest", "900180001");
        assert!(
            url.starts_with("https://v6.vbb.transport.rest/stops/900180001/departures?"),
            "got: {url}"
        );
        assert!(
            !url.contains("bvg"),
            "must not fall back to the bvg host: {url}"
        );
    }

    // ── Station config (ported subset of the native places schema) ────────────

    /// A realistic `places.toml` fragment in the native schema, including the
    /// resolver-only fields (`lat`/`lon`/`ssids`/…) this plugin ignores.
    const PLACES_TOML: &str = "\
        [[place]]\n\
        name = \"Schöneweide\"\n\
        lat = 52.4556\n\
        lon = 13.5085\n\
        ssids = []\n\
        match_min = 2\n\
        radius_km = 12.0\n\
        station = \"900180001\"\n\
        walk_minutes = 10\n\
        lines = [\"S8\", \"S85\", \"S9\"]\n\
        directions = [\"Spandau\", \"Birkenwerder\"]\n";

    #[test]
    fn config_reads_the_first_places_station_and_filter() {
        let cfg = parse_station_config(PLACES_TOML)
            .expect("parses")
            .expect("has a station");
        assert_eq!(cfg.station, "900180001");
        assert_eq!(cfg.walk_minutes, 10);
        assert_eq!(cfg.filter.lines, ["S8", "S85", "S9"]);
        assert_eq!(cfg.filter.directions, ["Spandau", "Birkenwerder"]);
        // No `[departures]` table → defaults to bvg (#1124).
        assert_eq!(cfg.base_url, "https://v6.bvg.transport.rest");
        assert_eq!(cfg.backend_label, "BVG");
    }

    #[test]
    fn config_reads_the_configured_departures_endpoint() {
        let toml = format!("{PLACES_TOML}\n[departures]\nendpoint = \"vbb\"\n");
        let cfg = parse_station_config(&toml).unwrap().unwrap();
        assert_eq!(cfg.base_url, "https://v6.vbb.transport.rest");
        assert_eq!(cfg.backend_label, "VBB");
    }

    #[test]
    fn config_rejects_an_unknown_departures_endpoint_even_with_no_station() {
        // Validated before a station is even looked at (#1124).
        let toml = "[departures]\nendpoint = \"hamburg\"\n";
        let err = parse_station_config(toml).unwrap_err();
        assert!(err.contains("hamburg"), "got: {err}");
    }

    #[test]
    fn config_uses_the_first_place_and_drops_blank_filter_entries() {
        // `lat`/`lon` are required — they were optional while this file
        // carried its own tolerant port of the schema (#1338 review, H3), and
        // that tolerance was a *disagreement* with the shell rather than a
        // feature: a `[[place]]` with no coordinates makes `hytte-config`
        // discard the whole file and fall back to its built-in default, so the
        // board was boarding a station the shell was not at.
        let toml = "\
            [[place]]\n\
            name = \"Home\"\n\
            lat = 1.0\n\
            lon = 2.0\n\
            station = \"111\"\n\
            lines = [\"S1\", \"\", \"  \"]\n\
            [[place]]\n\
            name = \"Office\"\n\
            lat = 3.0\n\
            lon = 4.0\n\
            station = \"999\"\n";
        let cfg = parse_station_config(toml).unwrap().unwrap();
        assert_eq!(cfg.station, "111", "the first place wins");
        assert_eq!(cfg.filter.lines, ["S1"], "blank filter entries dropped");
    }

    #[test]
    fn config_none_when_no_place_or_no_station() {
        assert!(parse_station_config("").unwrap().is_none());
        let no_station = "[[place]]\nname = \"Home\"\nlat = 1.0\nlon = 2.0\n";
        assert!(parse_station_config(no_station).unwrap().is_none());
        // A blank/whitespace station is treated as unset.
        let blank = "[[place]]\nname = \"Home\"\nlat = 1.0\nlon = 2.0\nstation = \"  \"\n";
        assert!(parse_station_config(blank).unwrap().is_none());
    }

    /// #1338 review, H3: `programs.trollshell.config.places` puts the list on
    /// the XDG base layer and deliberately writes **no** overlay, so a loader
    /// that only knew `$HOME/.config` saw no station at all and rendered
    /// *"add a `[[place]]` with a `station` to ~/.config/trollshell/places.toml"* —
    /// an instruction the merge then refuses.
    ///
    /// **Mutation:** point `load_station_config` back at
    /// `$HOME/.config/trollshell/places.toml` and this reds.
    #[test]
    fn a_nix_base_layer_supplies_the_station_when_there_is_no_overlay() {
        let root = tempfile::tempdir().expect("tempdir");
        let base = root.path().join("xdg/trollshell/places.toml");
        std::fs::create_dir_all(base.parent().expect("parent")).expect("mkdir");
        std::fs::write(
            &base,
            "_locked = [\"place\"]\n\
             [departures]\nendpoint = \"vbb\"\n\
             [[place]]\nname = \"Werkstatt\"\nlat = 52.5\nlon = 13.4\n\
             station = \"900192001\"\nwalk_minutes = 7\n",
        )
        .expect("write base layer");

        temp_env::with_vars(
            [
                ("HOME", Some(root.path().join("home").into_os_string())),
                ("XDG_CONFIG_HOME", None),
                (
                    "XDG_CONFIG_DIRS",
                    Some(root.path().join("xdg").into_os_string()),
                ),
            ],
            || {
                let cfg = load_station_config().expect("the nix base layer is a layer too");
                assert_eq!(cfg.station, "900192001");
                assert_eq!(cfg.walk_minutes, 7);
                assert_eq!(
                    cfg.base_url, "https://v6.vbb.transport.rest",
                    "…and the merged [departures].endpoint comes with it"
                );
            },
        );
    }

    /// The error text has to name somewhere the operator can actually act.
    /// With the list pinned by nix, `~/.config/trollshell/places.toml` is the
    /// one place editing does nothing — the merge refuses an overlay array and
    /// both editors refuse to write one.
    #[test]
    fn the_no_station_message_names_the_nix_option_when_the_list_is_locked() {
        let root = tempfile::tempdir().expect("tempdir");
        let base = root.path().join("xdg/trollshell/places.toml");
        std::fs::create_dir_all(base.parent().expect("parent")).expect("mkdir");
        // A nix-declared list with no `station` on the first place.
        std::fs::write(
            &base,
            "_locked = [\"place\"]\n[[place]]\nname = \"Werkstatt\"\nlat = 52.5\nlon = 13.4\n",
        )
        .expect("write base layer");

        temp_env::with_vars(
            [
                ("HOME", Some(root.path().join("home").into_os_string())),
                ("XDG_CONFIG_HOME", None),
                (
                    "XDG_CONFIG_DIRS",
                    Some(root.path().join("xdg").into_os_string()),
                ),
            ],
            || {
                let err = load_station_config().unwrap_err();
                assert!(
                    err.contains("programs.trollshell.config.places.place"),
                    "the message must point at the file that decides, got: {err}"
                );
                assert!(
                    !err.contains(".config/trollshell/places.toml"),
                    "…and must not send them to the one that cannot, got: {err}"
                );
            },
        );
    }

    /// The control: with no base layer the message is still the overlay's own
    /// path, so the fix above did not just reword every error.
    #[test]
    fn the_no_station_message_names_the_overlay_when_the_list_is_the_operators() {
        let root = tempfile::tempdir().expect("tempdir");
        let home = root.path().join("home");
        std::fs::create_dir_all(home.join(".config/trollshell")).expect("mkdir");
        std::fs::write(
            home.join(CONFIG_REL_PATH),
            "[[place]]\nname = \"Home\"\nlat = 1.0\nlon = 2.0\n",
        )
        .expect("overlay");

        temp_env::with_vars(
            [
                ("HOME", Some(home.clone().into_os_string())),
                ("XDG_CONFIG_HOME", None),
                (
                    "XDG_CONFIG_DIRS",
                    // A base directory that does not exist: an EMPTY value
                    // reads as unset per the XDG spec and falls back to
                    // /etc/xdg, which is the developer's real machine.
                    Some(root.path().join("no-base-layer").into_os_string()),
                ),
            ],
            || {
                let err = load_station_config().unwrap_err();
                assert!(err.contains(".config/trollshell/places.toml"), "got: {err}");
                assert!(!err.contains("programs.trollshell"), "got: {err}");
            },
        );
    }

    #[test]
    fn config_malformed_is_err() {
        let err = parse_station_config("[[place]]\nstation = ").unwrap_err();
        assert!(err.starts_with("config:"), "got: {err}");
    }

    // ── The visibility gate ───────────────────────────────────────────────────
    //
    // The gate's own transitions moved to the SDK with the loop (#1168): the
    // four assertions this file's `on_visibility_refreshes_only_on_the_hidden_
    // to_visible_edge` made are now
    // `hytte_plugin::poll`'s `only_the_hidden_to_visible_edge_refreshes`,
    // which drives them through the real `Gate` on a paused clock instead of
    // through a pure function — the same four transitions, one level closer
    // to the loop that has to honour them. Nothing about this plugin's gate is
    // left here to test: `poll_task` is now the SDK call plus the fetch.
}
