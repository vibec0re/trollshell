//! Internal data types shared across the `audio_native` submodules.
//!
//! All items here are `pub(super)` — only visible inside `audio_native`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use pipewire as pw;

use super::super::pipewire::{PipewireHandles, PlaybackStream, RecordStream, Sink, Source, Volume};

/// Coarse classification of a `PipeWire` Node by its `media.class` property.
///
/// `PipeWire` nodes can be many things (cameras, MIDI, ALSA cards, virtual
/// devices, application streams). For volume-control purposes only four
/// kinds matter; everything else is filtered out at registry-walk time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AudioRole {
    /// `media.class = Audio/Sink` — output device (speakers, headphones).
    Sink,
    /// `media.class = Audio/Source` — input device (microphone, line-in).
    /// Excludes `.monitor` sources, which are filtered by node.name suffix.
    Source,
    /// `media.class = Stream/Output/Audio` — playback stream from an app
    /// (Firefox tab, Spotify, etc.) producing audio that gets linked to
    /// an Audio/Sink.
    OutputStream,
    /// `media.class = Stream/Input/Audio` — recording stream from an app
    /// (browser mic, conference call) consuming from an Audio/Source.
    InputStream,
}

impl AudioRole {
    pub(super) fn from_media_class(class: &str) -> Option<Self> {
        match class {
            "Audio/Sink" => Some(Self::Sink),
            "Audio/Source" => Some(Self::Source),
            "Stream/Output/Audio" => Some(Self::OutputStream),
            "Stream/Input/Audio" => Some(Self::InputStream),
            _ => None,
        }
    }
}

/// Cached identity + volume state of a single audio Node.
#[derive(Clone, Debug)]
pub(super) struct NodeEntry {
    pub(super) role: AudioRole,
    /// `node.name` — the canonical id pactl uses and the one that survives
    /// across reconnects. Used to mark `is_default` against the Metadata
    /// `default.audio.sink` value, and as the argument to `set_default_sink`.
    pub(super) name: String,
    /// `node.description` — human-readable; falls back to `name`.
    pub(super) description: String,
    /// For streams: best-effort app name. `None` for Audio/Sink, Audio/Source.
    pub(super) app_name: Option<String>,
    /// Per-channel linear gain, populated from `SPA_PROP_channelVolumes`.
    /// Empty until the first Props event carrying a channel layout arrives.
    /// `PipeWire`'s channelVolumes is already in linear-gain space
    /// (1.0 = 100%), matching the `Sink` public API field — no cube transform
    /// needed. Empty is also how the rest of the backend reads "no volume
    /// heard yet": see [`volume_known`](Self::volume_known).
    pub(super) channel_volumes: Vec<f32>,
    /// `SPA_PROP_mute`. Defaults to `false` until the first Props event.
    pub(super) mute: bool,
}

impl NodeEntry {
    /// A node as the registry announces it: who it is, with its volume and
    /// mute not heard yet (an empty channel cache, unmuted). The registry
    /// walker builds every entry here, and the tests build theirs here too,
    /// so a test starts from exactly the state the walker inserts.
    pub(super) fn announced(
        role: AudioRole,
        name: String,
        description: String,
        app_name: Option<String>,
    ) -> Self {
        Self {
            role,
            name,
            description,
            app_name,
            channel_volumes: Vec::new(),
            mute: false,
        }
    }

    /// Fold one decoded `Props` pod into the entry. Returns whether anything
    /// the snapshots publish changed.
    ///
    /// The first pod with a channel layout always counts as a change, even
    /// one at 0 %: no layout can equal the empty cache an announced node
    /// starts with. That is what keeps a first reading that happens to equal
    /// the `0.0` placeholder from going unpublished.
    pub(super) fn apply_props(
        &mut self,
        channel_volumes: Option<Vec<f32>>,
        mute: Option<bool>,
    ) -> bool {
        let mut changed = false;
        if let Some(cv) = channel_volumes
            && cv != self.channel_volumes
        {
            self.channel_volumes = cv;
            changed = true;
        }
        if let Some(m) = mute
            && m != self.mute
        {
            self.mute = m;
            changed = true;
        }
        changed
    }

    /// Whether the node has reported its volume: whether its channel cache is
    /// non-empty. What a sink publishes as `Sink::volume_known` (#1552) and a
    /// source as `Source::volume_known` (#1700).
    ///
    /// The one definition of "reported" in this backend, and the one it
    /// already used: `send_volume` drops a volume step on an empty cache
    /// because no `Props` has supplied the layout yet
    /// ([`Command::SetSinkVolume`], [`Command::SetSourceVolume`]), so the
    /// backend never publishes a sink or a source as known while it would
    /// drop a volume step to it for want of a layout.
    /// A mute alone is no reading, and neither is `PipeWire`'s
    /// `{mute: false, channelVolumes: []}`, which an adapter node posts before
    /// it is configured (a Bluetooth sink, until the session manager
    /// configures its ports). If a node ever posts an empty layout again, this
    /// follows it back to `false`.
    pub(super) fn volume_known(&self) -> bool {
        !self.channel_volumes.is_empty()
    }
}

/// Per-node proxy + listener pair. Both must stay alive until the node
/// global is removed, otherwise the C-side closure is dropped and the
/// param events stop arriving.
pub(super) struct NodeProxy {
    #[allow(dead_code)] // kept alive solely for its Drop side-effects
    pub(super) proxy: pw::node::Node,
    #[allow(dead_code)]
    pub(super) listener: pw::node::NodeListener,
}

/// Proxy + listener for the single `default` Metadata global. Pipewire
/// emits multiple Metadata instances (e.g. per-device route metadata); we
/// bind only the one named `default`. Like `NodeProxy`, both must stay
/// alive together — dropping either ends property events.
pub(super) struct MetadataProxy {
    /// The **registry global id** this proxy was bound to — what the
    /// registry's `global_remove` names when the object goes away.
    ///
    /// Kept because nothing on the proxy carries it: `Proxy::id()` is
    /// `pw_proxy_get_id`, the proxy's *client-local* id, a separate number
    /// space. Comparing that against a removed global's id (which the removal
    /// path used to do) missed the real removal on a `WirePlumber` restart,
    /// and matched whatever unrelated global — a link, a node, a short-lived
    /// client such as a keybind's `wpctl` — happened to carry the same number,
    /// clearing both defaults and dropping this listener for the rest of the
    /// session while the `default` metadata was still alive.
    pub(super) global_id: u32,
    #[allow(dead_code)]
    pub(super) proxy: pw::metadata::Metadata,
    #[allow(dead_code)]
    pub(super) listener: pw::metadata::MetadataListener,
}

/// One edge of the `PipeWire` graph — used to resolve stream→sink (or
/// stream→source) routing without binding the Link proxy. The values are
/// the node ids on each side; the Link's own id is the [`AudioState::links`]
/// map key.
#[derive(Clone, Copy, Debug)]
pub(super) struct LinkEdge {
    pub(super) output_node: u32,
    pub(super) input_node: u32,
}

/// The audio spectrum capture tap (#405): a `PipeWire` input stream connected to
/// the default sink's monitor plus its listener. Both must stay alive together —
/// dropping either stops capture.
///
/// Held `Option`ally in [`AudioState`] because the tap is built **lazily** (#581):
/// [`Command::SetSpectrumActive`] constructs and connects it on the 0→1 demand
/// edge and drops it on 1→0, so the `trollshell-spectrum` node only exists in the
/// graph while something is actually looking at the spectrum. `None` means no such
/// node exists — not merely a paused one.
pub(super) struct SpectrumCapture {
    // Field order is the drop order: the listener must drop **before** the
    // stream, because unregistering a listener (`spa_hook_remove`) walks the
    // stream's still-live listener list. Dropping the stream first would free
    // that list out from under it.
    #[allow(dead_code)] // kept alive solely so its callbacks keep firing
    pub(super) listener: pw::stream::StreamListener<super::spectrum::SpectrumUserData>,
    pub(super) stream: pw::stream::StreamRc,
}

/// State owned by the pipewire-loop thread. Wrapped in `Rc<RefCell<_>>` so
/// registry-event callbacks (each its own `FnMut`-bound closure) share access.
pub(super) struct AudioState {
    /// Node identity + volume cache, keyed by `PipeWire` global id.
    pub(super) nodes: HashMap<u32, NodeEntry>,
    /// Live proxies for every bound Node. Dropping the entry destroys the
    /// proxy and detaches its listener, ending param events.
    pub(super) proxies: HashMap<u32, NodeProxy>,
    /// Live proxy for the `default` Metadata global (one per session).
    /// Populated lazily when the registry walker first sees a Metadata
    /// global with `metadata.name = "default"`.
    pub(super) metadata_default: Option<MetadataProxy>,
    /// Default picks made while `metadata_default` was `None`, written out
    /// when it binds.
    pub(super) pending_defaults: PendingDefaults,
    /// `default.audio.sink` value — the `node.name` of the current default
    /// sink, as the session manager resolved it ([`DefaultKind`]'s effective
    /// key; a pick is written to the configured one). Compared against each
    /// Sink's name in `emit_snapshots` to flip `is_default`. `None` until the
    /// first property event fires.
    pub(super) default_sink_name: Option<String>,
    /// Same as `default_sink_name` for the default source.
    pub(super) default_source_name: Option<String>,
    /// Graph-edge cache, keyed by Link global id. Built from registry
    /// add events (the props dict carries `link.{output,input}.node`).
    /// Stream→sink routing is derived from this in `emit_snapshots` by
    /// finding the link whose `output_node` matches the stream id.
    pub(super) links: HashMap<u32, LinkEdge>,
    /// The audio spectrum capture tap (#405), created once the core connects.
    /// `None` until built (or if creation failed — e.g. no monitor available).
    pub(super) spectrum_capture: Option<SpectrumCapture>,
    /// Output Mutables — fresh snapshots are pushed here after every state
    /// change. Cloning a `Mutable` clones the `Arc` inside, so this struct
    /// shares ownership with whatever the `Service::start` caller holds.
    pub(super) handles: PipewireHandles,
    /// Last snapshot pushed to each Mutable, used to skip redundant
    /// `set()` calls that would tear down subscribers' diff state for a
    /// no-op. The Mutables already dedup by `PartialEq`, but doing the
    /// comparison here saves the Vec clone on a hot path.
    pub(super) last_sink_volume: Volume,
    pub(super) last_sinks: Vec<Sink>,
    pub(super) last_sources: Vec<Source>,
    pub(super) last_streams: Vec<PlaybackStream>,
    pub(super) last_record_streams: Vec<RecordStream>,
}

impl AudioState {
    pub(super) fn new(handles: PipewireHandles) -> Self {
        Self {
            nodes: HashMap::new(),
            proxies: HashMap::new(),
            metadata_default: None,
            pending_defaults: PendingDefaults::default(),
            default_sink_name: None,
            default_source_name: None,
            links: HashMap::new(),
            spectrum_capture: None,
            handles,
            last_sink_volume: Volume::default(),
            last_sinks: Vec::new(),
            last_sources: Vec::new(),
            last_streams: Vec::new(),
            last_record_streams: Vec::new(),
        }
    }
}

/// Cross-thread command sent from tokio callers (UI gestures, keybindings)
/// to the pipewire-loop thread. Decoded inside the loop's attached
/// [`pw::channel::Receiver`] and dispatched to the matching node's
/// `set_param`.
///
/// All variants take owned strings rather than borrowing because the loop
/// receives messages asynchronously and may process them after the caller's
/// stack has unwound.
#[derive(Clone, Debug)]
// `Set*` prefix on every variant is intentional — this is a command enum.
#[allow(clippy::enum_variant_names)]
pub(super) enum Command {
    /// Set channelVolumes on a sink, identified by `node.name`. `linear` is
    /// the overall level — the channel average every surface shows — and each
    /// channel currently in the cache is scaled to it
    /// (`pod::scaled_channel_volumes`), so the sink keeps both its channel
    /// count and its balance. It used to write `linear` to every channel,
    /// which kept a stereo sink two channels wide but flattened L = 1.0,
    /// R = 0.5 to 0.80/0.80 on the first scroll notch. If the cache is empty
    /// (no Props event received yet) the command is dropped — we'd otherwise
    /// publish a mono channelVolumes array and clobber the sink's layout.
    SetSinkVolume {
        name: String,
        linear: f64,
    },
    /// Set channelVolumes on a source (microphone, line-in), scaled the same
    /// way as [`Command::SetSinkVolume`].
    SetSourceVolume {
        name: String,
        linear: f64,
    },
    /// Set channelVolumes on a playback stream, identified by pipewire
    /// global id (streams have no stable `node.name`), scaled the same way as
    /// [`Command::SetSinkVolume`].
    SetStreamVolume {
        id: u32,
        linear: f64,
    },
    /// Set `SPA_PROP_mute` on a sink.
    SetSinkMute {
        name: String,
        mute: bool,
    },
    SetSourceMute {
        name: String,
        mute: bool,
    },
    SetStreamMute {
        id: u32,
        mute: bool,
    },
    /// Make a sink the user's default: written to the `default` Metadata as
    /// [`DefaultKind::Sink`]'s **configured** key, the one the session manager
    /// reads a user's choice from — see [`DefaultKind`] for why that is not
    /// the key the default is read back from.
    SetDefaultSink {
        name: String,
    },
    /// [`Command::SetDefaultSink`] for a source, on [`DefaultKind::Source`]'s
    /// configured key.
    SetDefaultSource {
        name: String,
    },
    /// Build or tear down the audio spectrum capture tap (#405/#581). The plugin
    /// host sends `true` on the 0→1 subscriber edge and `false` on 1→0, so the
    /// `trollshell-spectrum` node is **constructed** when something starts looking
    /// at the spectrum and **destroyed** when nothing is — an idle desktop does no
    /// analysis *and* shows no capture client in any mixer. `true` degrades to a
    /// log line if the stream fails to build this session.
    SetSpectrumActive {
        active: bool,
    },
}

/// Which default a `default` Metadata key is about, and the **two** keys each
/// one has.
///
/// The session manager keeps a pair per kind, and they are not
/// interchangeable:
///
/// * the **configured** key (`default.configured.audio.sink`) is the user's
///   choice. It is what `wpctl set-default` and `pactl set-default-sink`
///   write, what `WirePlumber` persists across restarts and logins
///   (`default-nodes/state-default-nodes.lua` stores only these), and the
///   only keys whose change triggers a re-evaluation (`default-nodes/rescan.lua`'s
///   `metadata-changed` interest names nothing else);
/// * the **effective** key (`default.audio.sink`) is the session manager's
///   *answer*: on every rescan `default-nodes/apply-default-node.lua` writes it
///   from the node `default-nodes/find-selected-default-node.lua` picked,
///   which is the configured one whenever that node is present.
///
/// So a pick is written to the configured key and the default is read back off
/// the effective one. Writing the effective key directly — what this backend
/// did until it was found — does flip the default for a moment (the linking
/// scripts follow the effective key), and the next rescan then writes the old
/// choice back over it: a device plugged or unplugged, a Bluetooth sink
/// connecting, a headphone jack's `Route` change. It also never reached the
/// state file, so it did not survive a `WirePlumber` restart or a re-login.
/// Checked against `WirePlumber` 0.5.14 (the installed scripts) and 0.5.15
/// (this flake's nixpkgs pin).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DefaultKind {
    Sink,
    Source,
}

impl DefaultKind {
    /// The key a user's pick is **written** to.
    pub(super) const fn configured_key(self) -> &'static str {
        match self {
            Self::Sink => "default.configured.audio.sink",
            Self::Source => "default.configured.audio.source",
        }
    }

    /// The key the session manager's resolved default is **read** from.
    pub(super) const fn effective_key(self) -> &'static str {
        match self {
            Self::Sink => "default.audio.sink",
            Self::Source => "default.audio.source",
        }
    }

    /// The kind whose [`effective_key`](Self::effective_key) is `key`, if any —
    /// the metadata listener's filter. A configured key answers `None`: the
    /// user's choice is not the default until the session manager says so.
    pub(super) fn from_effective_key(key: &str) -> Option<Self> {
        [Self::Sink, Self::Source]
            .into_iter()
            .find(|kind| kind.effective_key() == key)
    }
}

/// Default picks that arrived while no `default` Metadata was bound, held
/// until one is: at most one per [`DefaultKind`], the **last** one, because a
/// later pick supersedes an earlier one exactly as it would have on the wire.
///
/// Before this a pick in that window was logged and dropped. Nothing promises
/// the window stays shut — the registry walk is not documented to deliver the
/// metadata global before the sink nodes, a `WirePlumber` restart leaves none
/// bound for a moment, and a failed bind leaves none at all — and the one
/// caller that acts on its own, `bluetooth_audio`'s reactor switching to a
/// Bluetooth sink, records the switch as done (`last_observed_bt_default`) the
/// moment it sends it and never retries, so a dropped write there was lost for
/// the whole Bluetooth episode. Now the write lands as soon as the metadata
/// binds, on the configured key like any other.
///
/// It lives in the session's [`AudioState`], so a mainloop restart drops it
/// along with the rest of the session's view of the graph.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct PendingDefaults {
    sink: Option<String>,
    source: Option<String>,
}

impl PendingDefaults {
    /// Hold `name` as the pick for `kind`, replacing an earlier one.
    pub(super) fn park(&mut self, kind: DefaultKind, name: String) {
        *match kind {
            DefaultKind::Sink => &mut self.sink,
            DefaultKind::Source => &mut self.source,
        } = Some(name);
    }

    /// Take every held pick, sink first, leaving nothing held.
    pub(super) fn drain(&mut self) -> Vec<(DefaultKind, String)> {
        [
            (DefaultKind::Sink, self.sink.take()),
            (DefaultKind::Source, self.source.take()),
        ]
        .into_iter()
        .filter_map(|(kind, name)| name.map(|name| (kind, name)))
        .collect()
    }
}

/// What a [`Command::SetSpectrumActive`] should actually do, given the requested
/// demand state and whether the capture stream currently exists (#581).
///
/// Split out as a pure decision so the truth table can be pinned by a hermetic
/// test — the effectful half (construct / connect / drop a `PipeWire` stream)
/// needs a live daemon and can only be checked by hand.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SpectrumAction {
    /// Demand went 0→1 and no stream exists: construct, connect, then activate.
    BuildAndActivate,
    /// Demand asserted while the stream already exists (a redundant `true`, or a
    /// re-assert): just make sure it is running. Never rebuilds — a second node
    /// would double-tap the monitor.
    Activate,
    /// Demand went 1→0: disconnect and drop, removing the node from the graph.
    /// Deliberately **not** a `set_active(false)` pause — a paused stream still
    /// shows up as a capture client in `wpctl status` / pavucontrol (#581).
    Teardown,
    /// Already dark, nothing to tear down. The common case for the `false` the
    /// host sends when a plugin that never built a tap disconnects.
    Nothing,
}

impl SpectrumAction {
    pub(super) fn decide(active: bool, built: bool) -> Self {
        match (active, built) {
            (true, false) => Self::BuildAndActivate,
            (true, true) => Self::Activate,
            (false, true) => Self::Teardown,
            (false, false) => Self::Nothing,
        }
    }
}

/// Clone a `PipewireHandles` for cross-thread sharing. Each `Mutable` is
/// internally an `Arc` so clones see the same backing storage.
pub(super) fn clone_handles(h: &PipewireHandles) -> PipewireHandles {
    PipewireHandles {
        sink: h.sink.clone(),
        sinks: h.sinks.clone(),
        sources: h.sources.clone(),
        streams: h.streams.clone(),
        record_streams: h.record_streams.clone(),
        spectrum: h.spectrum.clone(),
    }
}

/// Shared state reference type used throughout the module.
pub(super) type StateRef = Rc<RefCell<AudioState>>;
