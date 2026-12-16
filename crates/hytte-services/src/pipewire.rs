//! Audio device + stream state.
//!
//! Facade module: all I/O lives in [`super::audio_native`], which talks
//! the native `PipeWire` protocol via the `pipewire` crate. This file owns
//! only the public data types, the runtime-registered [`PipewireHandles`]
//! and the read-side `Signal` accessors. The eight mutation functions
//! (`set_*` / `toggle_*`) and the service constructor are re-exported
//! from [`super::audio_native`] so existing callers keep using the
//! historical `services::pipewire::` path unchanged.
//!
//! # Historical note
//!
//! Earlier revisions shelled out to `pactl` / `wpctl` for everything
//! (subscribe, list, set). That backend stopped working on hosts without
//! the pulseaudio compatibility binaries installed (e.g. NixOS with
//! `services.pipewire.enable = true` but no `pulseaudio` package). The
//! v0.2 rewrite to a native client lives in `audio_native` and is the
//! single source of truth for everything in this module.

use futures_signals::signal::{Mutable, Signal};
use hytte_reactive::registry;

pub use super::audio_native::{
    PipewireService, service, set_default_sink, set_default_source, set_sink_mute, set_sink_volume,
    set_source_mute, set_source_volume, set_spectrum_active, set_stream_mute, set_stream_volume,
    set_volume, toggle_mute,
};

/// Number of frequency bands in an [`AudioSpectrum`] frame — a fixed low→high
/// split of the default sink's monitor (#405). Matches the plugin proto's
/// `SPECTRUM_BINS` so the host maps one onto the other 1:1.
pub const SPECTRUM_BINS: usize = 16;

/// One audio-reactive frame off the **default sink's monitor** (#405): a peak
/// level plus a [`SPECTRUM_BINS`]-band split, low→high frequency. Both fields are
/// **perceptual dBFS levels** in `0.0..=1.0` (#504) — `1.0` at full scale,
/// dropping to `0.0` ~48 dB below it — so a consumer maps them straight onto a
/// bar that fills its height. Produced ~20 Hz by the capture tap in
/// [`super::audio_native`] (see `spectrum::linear_to_level`) and surfaced through
/// [`audio_spectrum`]. GTK- and wire-free: the plugin host projects it onto the
/// plugin proto's own `AudioSpectrum` before pushing it to subscribing plugins.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioSpectrum {
    /// Peak window level on a perceptual dBFS scale, `0.0..=1.0` (#504) — the
    /// max-abs sample amplitude mapped through the shared dB curve.
    pub peak: f32,
    /// Per-band level on the same perceptual dBFS scale, index `0` = lowest
    /// frequency, each `0.0..=1.0`. Exactly [`SPECTRUM_BINS`] long.
    pub bins: [f32; SPECTRUM_BINS],
}

/// Default-sink volume snapshot, surfaced to the bar chip.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Volume {
    /// Linear gain, `0.0..=1.0` (may exceed 1.0 if user boosts above 100%).
    /// `0.0` is the default until the audio backend reports the real value.
    pub linear: f64,
    pub muted: bool,
}

/// One audio output device.
#[derive(Clone, Debug, PartialEq)]
pub struct Sink {
    /// `PipeWire` global id of the sink Node.
    pub id: u32,
    /// `node.name` — canonical identifier across sessions, used by every
    /// mutation function in this module.
    pub name: String,
    /// `node.description` — human-readable, falls back to `name` if unset.
    pub description: String,
    /// Linear gain in `0.0..=1.0+`, averaged across channels.
    pub volume: f64,
    pub muted: bool,
    /// `true` if this sink matches the current `default.audio.sink`
    /// metadata.
    pub is_default: bool,
    /// Whether the sink has reported its volume yet: a `Props` from `PipeWire`
    /// carrying its channel layout (a non-empty `channelVolumes`). The
    /// registry announces a node before the node reports, so a new sink is
    /// listed with this `false` and `volume` at the placeholder `0.0`, which
    /// is not a reading.
    ///
    /// A mute alone does not make it `true`, so `muted` can already be real
    /// while this is `false`. Neither does the empty layout an adapter node
    /// posts before the session manager configures it (a Bluetooth sink
    /// does); the backend drops a volume step to such a sink too, for want
    /// of a layout. It is `true` from the first layout on, and `false` again
    /// only if the node ever posts an empty one. A node re-created under a
    /// new id is a new sink and starts at `false`.
    ///
    /// Only a consumer that diffs readings needs it. The shell's volume OSD
    /// reads a default sink with this `false` as no reading, so a hot-plugged
    /// sink that becomes the default before it reports seeds the OSD
    /// silently instead of popping it at its real volume (#1552).
    pub volume_known: bool,
}

/// One audio input device. Same shape as [`Sink`]; `PipeWire` treats the
/// graph symmetrically and so do we. Monitor sources (loopback from sinks)
/// are filtered out at the backend.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    pub id: u32,
    pub name: String,
    pub description: String,
    pub volume: f64,
    pub muted: bool,
    pub is_default: bool,
    /// Whether the source has reported its volume yet, by the rule
    /// [`Sink::volume_known`] states: `true` only once a `Props` from
    /// `PipeWire` has carried a non-empty `channelVolumes`. Until then a
    /// source is listed with `volume` at the placeholder `0.0`, which is not a
    /// reading. A mute alone does not make it `true`, and neither does the
    /// empty layout an unconfigured adapter node posts; the backend drops a
    /// volume step to such a source too, for want of a layout.
    ///
    /// The shell's microphone OSD reads a default source with this `false` as
    /// no reading, so a hot-plugged mic that becomes the default before it
    /// reports seeds the OSD silently instead of popping it at its 0 %
    /// placeholder and again at its first real reading (#1700).
    pub volume_known: bool,
}

/// An application playback stream — Firefox tabs, Spotify, etc.
#[derive(Clone, Debug, PartialEq)]
pub struct PlaybackStream {
    pub id: u32,
    /// Best-effort app name. Falls back to `node.name` / `media.name` if
    /// the application doesn't set `application.name` (Spotify).
    pub app_name: String,
    /// `PipeWire` id of the sink this stream is currently routed to, or `0`
    /// when no link has been seen yet (brief transitional state).
    pub sink_id: u32,
    pub volume: f64,
    pub muted: bool,
}

/// An application record stream — browser mic capture, conference apps.
#[derive(Clone, Debug, PartialEq)]
pub struct RecordStream {
    pub id: u32,
    pub app_name: String,
    /// `PipeWire` id of the source this stream is currently reading from.
    pub source_id: u32,
    pub volume: f64,
    pub muted: bool,
}

/// Runtime-registered handle bag — every signal accessor in this module
/// reads its `Mutable` here. Populated by [`PipewireService::start`].
///
/// Crate-public fields so [`super::audio_native`] can write into them
/// from the pipewire-loop thread (the `Mutable` type is `Send + Sync`).
#[doc(hidden)]
pub struct PipewireHandles {
    pub(crate) sink: Mutable<Volume>,
    pub(crate) sinks: Mutable<Vec<Sink>>,
    pub(crate) sources: Mutable<Vec<Source>>,
    pub(crate) streams: Mutable<Vec<PlaybackStream>>,
    pub(crate) record_streams: Mutable<Vec<RecordStream>>,
    /// Latest audio-reactive frame off the default sink's monitor (#405), or
    /// `None` while the capture tap is inactive (no subscriber) or hasn't
    /// produced its first window yet. Written from the pipewire-loop thread's
    /// capture `process` callback; read by [`audio_spectrum`].
    pub(crate) spectrum: Mutable<Option<AudioSpectrum>>,
}

impl Default for PipewireHandles {
    fn default() -> Self {
        Self {
            sink: Mutable::new(Volume::default()),
            sinks: Mutable::new(Vec::new()),
            sources: Mutable::new(Vec::new()),
            streams: Mutable::new(Vec::new()),
            record_streams: Mutable::new(Vec::new()),
            spectrum: Mutable::new(None),
        }
    }
}

/// Default-sink volume + mute. The bar chip binds this for its icon.
///
/// Reads [`Volume::default()`] while no sink is the default — before the
/// backend's first report included — which is indistinguishable from a real
/// 0 % sink here. A consumer that must tell the two apart (the shell's OSD,
/// which must not take the first real reading for a change) derives the
/// default sink from [`sinks`] instead, where that state is an absent entry
/// (or a default sink whose [`Sink::volume_known`] is still `false`).
pub fn default_sink() -> impl Signal<Item = Volume> {
    registry::with(|r| {
        r.get::<PipewireHandles>()
            .expect("pipewire::service() not registered")
            .sink
            .signal_cloned()
    })
}

/// Every Audio/Sink the daemon knows about. Used by the audio modal.
pub fn sinks() -> impl Signal<Item = Vec<Sink>> {
    registry::with(|r| {
        r.get::<PipewireHandles>()
            .expect("pipewire::service() not registered")
            .sinks
            .signal_cloned()
    })
}

/// Every non-monitor Audio/Source. The microphone widget binds this.
pub fn sources() -> impl Signal<Item = Vec<Source>> {
    registry::with(|r| {
        r.get::<PipewireHandles>()
            .expect("pipewire::service() not registered")
            .sources
            .signal_cloned()
    })
}

/// Every Stream/Output/Audio (per-app playback). Shown in the audio modal.
pub fn playback_streams() -> impl Signal<Item = Vec<PlaybackStream>> {
    registry::with(|r| {
        r.get::<PipewireHandles>()
            .expect("pipewire::service() not registered")
            .streams
            .signal_cloned()
    })
}

/// Every Stream/Input/Audio (per-app record). Drives the mic-in-use chip.
pub fn record_streams() -> impl Signal<Item = Vec<RecordStream>> {
    registry::with(|r| {
        r.get::<PipewireHandles>()
            .expect("pipewire::service() not registered")
            .record_streams
            .signal_cloned()
    })
}

/// The latest audio-reactive spectrum off the default sink's monitor (#405), or
/// `None` while the capture is inactive. The plugin host binds this and forwards
/// each frame to plugins subscribing `StateKey::AudioSpectrum`. The capture only
/// runs while [`set_spectrum_active(true)`](set_spectrum_active) has been called
/// (i.e. a subscriber exists), so this stays `None` on an idle desktop.
pub fn audio_spectrum() -> impl Signal<Item = Option<AudioSpectrum>> {
    registry::with(|r| {
        r.get::<PipewireHandles>()
            .expect("pipewire::service() not registered")
            .spectrum
            .signal_cloned()
    })
}
