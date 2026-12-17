//! Raw `extern "C"` declarations for the libecal / libedataserver /
//! libical-glib subset we drive. Everything in here is `unsafe` to call;
//! the safe surface lives in `lib.rs`.
//!
//! All four libraries are linked via `build.rs` (pkg-config). Type
//! aliases use opaque `c_void` for GObject pointers — we don't need
//! field access, only pointer identity + the methods listed here.

use std::ffi::{CStr, c_char, c_int, c_short, c_uint, c_ulong, c_void};

/// `time_t` — POSIX calendar seconds since the Unix epoch. On every target
/// we build for (Linux x86_64/aarch64, glibc/musl) this is a signed 64-bit
/// integer; we model it as `i64` to match. Used by libical's
/// [`i_cal_time_as_timet_with_zone`] / [`i_cal_time_new_from_timet_with_zone`].
pub type TimeT = i64;

/// `gboolean` — GLib's C-int boolean (`0` = FALSE, non-zero = TRUE). Used
/// for the recurrence callback's return value.
pub type GBoolean = c_int;

/// `gulong` — the handler id [`g_signal_connect_data`] returns. GLib defines
/// `gulong` as the C `unsigned long`; on every target we build for (LP64
/// Linux) that is 64-bit, modelled here as [`c_ulong`].
pub type GULong = c_ulong;

/// `GCallback` — the generic, signature-erased function pointer GLib's signal
/// machinery stores. [`g_signal_connect_data`] takes a `GCallback`; the real
/// per-signal trampoline is cast to this at the call site. Modelled as an
/// `extern "C"` fn so transmuting a concrete trampoline into it is sound.
pub type GCallback = unsafe extern "C" fn();

/// `GClosureNotify` — invoked by GLib when the closure backing a connected
/// handler is finalised (i.e. once the handler is disconnected / the emitting
/// object is destroyed). We use it to drop the boxed Rust callback that backed
/// the trampoline's `user_data`, so the closure owns its callback for exactly
/// its lifetime. `closure` is opaque to us.
pub type GClosureNotify = unsafe extern "C" fn(data: *mut c_void, closure: *mut GClosure);

// ── Opaque GObject types ─────────────────────────────────────────────────────

/// `ESourceRegistry *` — central source lookup. Created via
/// [`e_source_registry_new_sync`]; release with [`g_object_unref`].
pub type ESourceRegistry = c_void;

/// `ESource *` — handle to one configured account/source. Returned by
/// [`e_source_registry_list_sources`] and [`e_source_registry_ref_source`];
/// release each with [`g_object_unref`].
pub type ESource = c_void;

/// `ESourceExtension *` — base class of the per-purpose key groups an
/// [`ESource`] carries (`[Calendar]`, `[Task List]`, `[Authentication]`, …),
/// one per group present in the `.source` keyfile.
/// [`e_source_get_extension`] returns a **borrow**: the `ESource` owns the
/// extension for its own lifetime, so it is never unref'd here.
pub type ESourceExtension = c_void;

/// `ESourceSelectable *` — the [`ESourceExtension`] subclass the `[Calendar]`
/// and `[Task List]` groups instantiate. It carries the `Color=` / `Selected=`
/// keys; [`e_source_selectable_dup_color`] reads the first. Borrowed exactly
/// like its base class — never unref one (the *string* that accessor hands
/// back is owned, though; see its own note).
pub type ESourceSelectable = c_void;

/// `EClient *` / `ECalClient *` — calendar/task/memo client. Connect
/// via [`e_cal_client_connect_sync`]; release with [`g_object_unref`].
pub type ECalClient = c_void;

/// `ICalComponent *` — parsed iCalendar component (VCALENDAR, VTODO,
/// VEVENT…). Some accessors return borrows, others must be unref'd via
/// [`g_object_unref`] — see each function's note.
pub type ICalComponent = c_void;

/// `ICalTime *` — a libical broken-down time value: a component's DTSTART /
/// DTEND, or one occurrence from the recurrence iterator. Released with
/// [`g_object_unref`] for the ones the accessors/iterator hand us (they
/// return new refs).
pub type ICalTime = c_void;

/// `ICalTimezone *` — a libical timezone. Two of these reach us: the
/// process-wide UTC singleton ([`i_cal_timezone_get_utc_timezone`]), the
/// *source zone* argument to [`i_cal_time_as_timet_with_zone`] for a DATE or
/// a UTC value, and the zone an [`ICalTime`] itself carries
/// ([`i_cal_time_get_timezone`]) for a resolved `TZID`. That one was the
/// source zone too from #522 until #1590; it is now read only through its
/// UTC → offset map ([`i_cal_timezone_get_utc_offset_of_utc_time`]), and
/// passed as a source zone only as a fallback. See `lib.rs`'s
/// `ical_time_to_unix` for the split. Both zones are owned by libical and must
/// never be unref'd.
pub type ICalTimezone = c_void;

/// `ICalProperty *` — one property of a component (e.g. an RRULE). Returned
/// borrowed-or-owned per accessor; we `g_object_unref` the ones we own.
pub type ICalProperty = c_void;

/// `ICalParameter *` — one parameter of a property (e.g. the `RANGE=` on a
/// `RECURRENCE-ID`). [`i_cal_property_get_first_parameter`] returns a new
/// wrapper ref (owned — unref) whose native parameter stays owned by the
/// property, so releasing the wrapper never frees the property's data.
pub type ICalParameter = c_void;

/// `ICalRecurrence *` — a parsed RRULE value. Released with [`g_object_unref`].
pub type ICalRecurrence = c_void;

/// `ICalDatetimeperiod *` — the value of an RDATE property: either a plain
/// date-time (extract via [`i_cal_datetimeperiod_get_time`]) or a period
/// (extract via [`i_cal_datetimeperiod_get_period`]). Released with
/// [`g_object_unref`].
pub type ICalDatetimeperiod = c_void;

/// `ICalPeriod *` — a time period (start + end/duration), the period form an
/// RDATE may take. We only read its start. Released with [`g_object_unref`].
pub type ICalPeriod = c_void;

/// `ICalRecurIterator *` — libical's core recurrence iterator. Created via
/// [`i_cal_recur_iterator_new`]; released with [`g_object_unref`], like every
/// other libical-glib wrapper here.
///
/// **Not** with `i_cal_recur_iterator_free`, which this module deliberately
/// does not bind. In libical-glib 3.0 an `ICalRecurIterator` is an
/// `ICalObject` (a GObject) wrapping the native `icalrecur_iterator`, built by
/// `i_cal_object_construct(…, native, icalrecur_iterator_free, FALSE, NULL)`
/// — so the wrapper's own finalizer frees the native iterator.
/// `i_cal_recur_iterator_free` is a generated `kind="destructor"` stub
/// (`api/i-cal-recur-iterator.xml`, `annotation="skip"`) whose whole body is
/// `icalrecur_iterator_free(i_cal_object_get_native(iter))`: it frees the
/// native iterator, never drops the GObject's ref and never clears the
/// native pointer. Calling it leaks the wrapper; calling it *and then*
/// unref'ing would double-free the native iterator. EDS itself releases these
/// with `g_clear_object` (`e-cal-recur.c`, `e-cal-util.c`).
pub type ICalRecurIterator = c_void;

/// `ECalClientView *` — a live, push-based query result. Created via
/// [`e_cal_client_get_view_sync`]; emits the `objects-added` /
/// `objects-modified` / `objects-removed` GObject signals as the backend
/// changes. Release with [`g_object_unref`].
pub type ECalClientView = c_void;

/// `GMainContext *` — a GLib event-loop context. We create a private one per
/// EDS worker thread, push it thread-default, and iterate it so the view's
/// signals dispatch on that thread. Released with [`g_main_context_unref`].
pub type GMainContext = c_void;

/// `GClosure *` — opaque; only ever received (never read) by a
/// [`GClosureNotify`] callback. We never touch its fields.
pub type GClosure = c_void;

/// `ICAL_RRULE_PROPERTY` — the `ICalPropertyKind` discriminant for an RRULE
/// property (value 73 in `icalderivedproperty.h`). Passed to
/// [`i_cal_component_get_first_property`].
pub const I_CAL_RRULE_PROPERTY: c_int = 73;

/// `ICAL_EXDATE_PROPERTY` — the `ICalPropertyKind` discriminant for an EXDATE
/// property (value 35 in `icalderivedproperty.h`). A component may carry
/// several EXDATE properties — libical splits a comma-separated EXDATE value
/// into one property per date-time — so we iterate them via
/// [`i_cal_component_get_first_property`] / [`i_cal_component_get_next_property`].
pub const I_CAL_EXDATE_PROPERTY: c_int = 35;

/// `ICAL_RDATE_PROPERTY` — the `ICalPropertyKind` discriminant for an RDATE
/// property (value 62 in `icalderivedproperty.h`). As with EXDATE, libical
/// surfaces one property per RDATE value, iterated the same way.
pub const I_CAL_RDATE_PROPERTY: c_int = 62;

/// `ICAL_RECURRENCEID_PROPERTY` — the `ICalPropertyKind` discriminant for a
/// `RECURRENCE-ID` property (value 66 in `icalderivedproperty.h`). Its presence
/// is what makes a component a *detached* instance of a recurring series
/// rather than the series' master (RFC 5545 §3.8.4.4).
pub const I_CAL_RECURRENCEID_PROPERTY: c_int = 66;

/// `ICAL_RANGE_PARAMETER` — the `ICalParameterKind` discriminant for the
/// `RANGE=` parameter (value 21 in `icalderivedparameter.h`), which only a
/// `RECURRENCE-ID` may carry. Passed to [`i_cal_property_get_first_parameter`].
pub const I_CAL_RANGE_PARAMETER: c_int = 21;

/// `ICAL_RANGE_THISANDFUTURE` — the `ICalParameterRange` value of a
/// `RANGE=THISANDFUTURE` parameter (20702 in `icalderivedparameter.h`; its
/// siblings are `ICAL_RANGE_X` 20700, the deprecated `THISANDPRIOR` 20701 and
/// `ICAL_RANGE_NONE` 20799). Compared against [`i_cal_parameter_get_range`]'s
/// return.
pub const I_CAL_RANGE_THISANDFUTURE: c_int = 20_702;

/// `ICalRecurrenceFrequency` discriminants for the three sub-day frequencies
/// (`icalrecurrencetype_frequency` in `icalrecur.h`, mirrored 1:1 as
/// `ICalRecurrenceFrequency` in `i-cal-recurrence.h`: `SECONDLY = 0`,
/// `MINUTELY = 1`, `HOURLY = 2`, then `DAILY`/`WEEKLY`/`MONTHLY`/`YEARLY`/
/// `NO_RECURRENCE` up to 7 — these enums index an array, so libical documents
/// the order as fixed). [`i_cal_recurrence_get_freq`]'s return compares
/// against these to decide whether an `INTERVAL > 1` skip is safe (#1206
/// HIGH-1): libical recovers the post-skip phase for these three from a
/// single calendar field (`istart.hour`/`minute`/`second` — `icalrecur.c`'s
/// `__iterator_set_start`), which is only correct when `INTERVAL == 1`.
pub const I_CAL_SECONDLY_RECURRENCE: c_int = 0;
pub const I_CAL_MINUTELY_RECURRENCE: c_int = 1;
pub const I_CAL_HOURLY_RECURRENCE: c_int = 2;

/// `GError *` — out-param for fallible operations. We always init it to
/// `null` and free it via [`g_error_free`] if a call sets it.
#[repr(C)]
pub struct GError {
    pub domain: u32,
    pub code: c_int,
    pub message: *mut c_char,
}

/// Doubly-linked `GList` node. Modelled as `#[repr(C)]` (matching glib's
/// `struct _GList { gpointer data; GList *next; GList *prev; }`) so we can
/// walk `node.next` once per element — O(n) — instead of repeatedly
/// re-walking from the head via `g_list_nth_data` (which is O(n²)).
/// `g_list_next` is a C macro, not an exported symbol, so it can't be
/// bound directly; the node struct is the supported alternative.
///
/// We only ever read `data`/`next` and never construct one ourselves, so
/// the `prev` field is faithfully mirrored for layout but otherwise unused.
#[repr(C)]
pub struct GList {
    pub data: *mut c_void,
    pub next: *mut GList,
    pub prev: *mut GList,
}

/// Singly-linked `GSList` node. Mirror of glib's
/// `struct _GSList { gpointer data; GSList *next; }` — same O(n) walk
/// rationale as [`GList`].
#[repr(C)]
pub struct GSList {
    pub data: *mut c_void,
    pub next: *mut GSList,
}

/// `GCancellable *` — pass null for "uncancellable". We don't expose
/// cancellation yet.
pub type GCancellable = c_void;

// ── Enum mirrors ─────────────────────────────────────────────────────────────

/// Mirror of `ECalClientSourceType` from `e-cal-enums.h`. Repr is C-int
/// because the C enum has no explicit `: type` annotation.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ECalClientSourceType {
    Events = 0,
    Tasks = 1,
    Memos = 2,
}

/// Mirror of `ECalObjModType`. Bitflags-ish but we only ever pass
/// `OnlyThis` for the simple non-recurring task case.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ECalObjModType {
    All = 0x07,
}

/// Mirror of `ECalOperationFlags`. We only use NONE.
pub const E_CAL_OPERATION_FLAG_NONE: c_uint = 0;

// ── libedataserver: ESourceRegistry + ESource ────────────────────────────────

/// Mirror of `E_SOURCE_EXTENSION_CALENDAR` (`e-source-calendar.h`), whose C
/// definition is the literal string `"Calendar"` — the `.source` keyfile group
/// an *events* source carries, and the [`ESourceSelectable`] that holds its
/// `Color=`. Kept as a `&CStr` so it can be handed straight to
/// [`e_source_has_extension`] / [`e_source_get_extension`] (and to
/// [`e_source_registry_list_sources`]) with no `CString` round-trip.
pub const E_SOURCE_EXTENSION_CALENDAR: &CStr = c"Calendar";

#[link(name = "edataserver-1.2")]
unsafe extern "C" {
    pub fn e_source_registry_new_sync(
        cancellable: *mut GCancellable,
        error: *mut *mut GError,
    ) -> *mut ESourceRegistry;

    pub fn e_source_registry_list_sources(
        registry: *mut ESourceRegistry,
        extension_name: *const c_char,
    ) -> *mut GList;

    pub fn e_source_registry_ref_source(
        registry: *mut ESourceRegistry,
        uid: *const c_char,
    ) -> *mut ESource;

    pub fn e_source_get_uid(source: *mut ESource) -> *const c_char;
    pub fn e_source_get_display_name(source: *mut ESource) -> *const c_char;
    pub fn e_source_has_extension(source: *mut ESource, extension_name: *const c_char) -> c_int;

    /// The named extension of `source` (e.g.
    /// [`E_SOURCE_EXTENSION_CALENDAR`]). C signature returns `gpointer`;
    /// modelled as [`ESourceExtension`] since every caller here knows which
    /// subclass it asked for. The result is a **borrow** owned by `source` and
    /// valid for its lifetime — never unref it.
    ///
    /// **This is not a query, and its return is not nullable.** EDS's GIR is
    /// explicit: "if no such instance exists within @source, one will be
    /// created … if you just want to test for the existence of an extension
    /// within @source without creating it, use `e_source_has_extension()`".
    /// So calling this on a source that carries no such group *grows* one in
    /// memory rather than answering `NULL` — a task list asked for
    /// `Calendar` comes back with a freshly instantiated `ESourceCalendar`.
    /// Every caller here must gate on [`e_source_has_extension`] first.
    ///
    /// The one way it does answer `NULL` is an extension *name* that no
    /// `ESourceExtension` subclass ever registered, which libedataserver
    /// reports with a `g_critical` on the way out. Every caller here passes an
    /// `E_SOURCE_EXTENSION_*` constant libedataserver itself defines, so that
    /// arm is unreachable and a null check on the result is defensive only.
    pub fn e_source_get_extension(
        source: *mut ESource,
        extension_name: *const c_char,
    ) -> *mut ESourceExtension;

    /// The `Color=` key of an [`ESourceSelectable`] — the colour Evolution /
    /// GNOME Calendar store for a calendar or task list, in whatever spelling
    /// GTK's colour parser accepted (`#rrggbb` in practice). Returns a
    /// **newly allocated** `gchar*` transferred to us (`NULL` when the key is
    /// unset), to release with [`g_free`] exactly once.
    ///
    /// Deliberately the `_dup_` twin rather than `e_source_selectable_get_color`:
    /// EDS's own GIR calls this "the thread-safe variation of
    /// `e_source_selectable_get_color()`. Use this function when accessing
    /// @extension from multiple threads." `_get_` hands back the extension's
    /// internal `color` pointer with no lock held, and
    /// `e_source_selectable_set_color` — which EDS's own worker runs when a
    /// user recolours the calendar, the very change #1223 re-reads per scan to
    /// notice — takes the property lock and `g_free`s that exact buffer. A
    /// borrowed read from our thread therefore has a real use-after-free
    /// window; this one copies under that lock.
    pub fn e_source_selectable_dup_color(selectable: *mut ESourceSelectable) -> *mut c_char;
}

// ── libecal: ECalClient ─────────────────────────────────────────────────────

#[link(name = "ecal-2.0")]
unsafe extern "C" {
    pub fn e_cal_client_connect_sync(
        source: *mut ESource,
        source_type: ECalClientSourceType,
        wait_for_connected_seconds: u32,
        cancellable: *mut GCancellable,
        error: *mut *mut GError,
    ) -> *mut ECalClient;

    pub fn e_cal_client_create_object_sync(
        client: *mut ECalClient,
        icalcomp: *mut ICalComponent,
        opflags: c_uint,
        out_uid: *mut *mut c_char,
        cancellable: *mut GCancellable,
        error: *mut *mut GError,
    ) -> c_int;

    pub fn e_cal_client_modify_object_sync(
        client: *mut ECalClient,
        icalcomp: *mut ICalComponent,
        mod_type: ECalObjModType,
        opflags: c_uint,
        cancellable: *mut GCancellable,
        error: *mut *mut GError,
    ) -> c_int;

    pub fn e_cal_client_remove_object_sync(
        client: *mut ECalClient,
        uid: *const c_char,
        rid: *const c_char,
        mod_type: ECalObjModType,
        opflags: c_uint,
        cancellable: *mut GCancellable,
        error: *mut *mut GError,
    ) -> c_int;

    pub fn e_cal_client_get_object_list_sync(
        client: *mut ECalClient,
        sexp: *const c_char,
        out_objects: *mut *mut GSList,
        cancellable: *mut GCancellable,
        error: *mut *mut GError,
    ) -> c_int;

    pub fn e_cal_client_get_object_sync(
        client: *mut ECalClient,
        uid: *const c_char,
        rid: *const c_char,
        out_icalcomp: *mut *mut ICalComponent,
        cancellable: *mut GCancellable,
        error: *mut *mut GError,
    ) -> c_int;

    /// Synchronously create a live [`ECalClientView`] for the S-expression
    /// `sexp` (e.g. `"#t"` for "everything"). The view is created in the
    /// stopped state; call [`e_cal_client_view_start`] to begin receiving the
    /// `objects-added`/`-modified`/`-removed` signals. The signals are
    /// delivered on the thread-default [`GMainContext`] in effect *at the time
    /// of this call*, so we push a private context thread-default first. On
    /// success the out-param holds a new ref (release with [`g_object_unref`]).
    pub fn e_cal_client_get_view_sync(
        client: *mut ECalClient,
        sexp: *const c_char,
        out_view: *mut *mut ECalClientView,
        cancellable: *mut GCancellable,
        error: *mut *mut GError,
    ) -> c_int;

    /// Start delivering change notifications on a view returned (stopped) by
    /// [`e_cal_client_get_view_sync`]. Also triggers the initial population:
    /// `objects-added` fires once with every object currently matching the
    /// query.
    pub fn e_cal_client_view_start(view: *mut ECalClientView, error: *mut *mut GError);

    /// Stop delivering notifications on a view. Best-effort on teardown — we
    /// call it before unref'ing the view so EDS drops its D-Bus-side proxy
    /// promptly.
    pub fn e_cal_client_view_stop(view: *mut ECalClientView, error: *mut *mut GError);
}

// ── libical-glib: ICalComponent + parser ─────────────────────────────────────

/// Component-kind enum values from `icalenums.h`. Listed in source order
/// so the numeric values match the C definitions — DO NOT reorder. We
/// only carry the kinds we actually use.
///
/// This enum is only ever **passed into** libical (e.g.
/// [`i_cal_component_get_first_component`]) with values we construct
/// ourselves, so the `#[repr(C)]` enum is sound there. It must NOT be
/// used to *receive* a kind from libical: `i_cal_component_isa` can
/// return any of ~28 libical kinds, and materialising an out-of-range
/// value as this 8-variant enum is undefined behaviour. For that path,
/// [`i_cal_component_isa`] returns a raw `c_int` matched against the
/// `I_CAL_*_COMPONENT` constants below.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ICalComponentKind {
    No = 0,
    Any = 1,
    XRoot = 2,
    XAttach = 3,
    Vevent = 4,
    Vtodo = 5,
    Vjournal = 6,
    Vcalendar = 7,
}

/// `ICAL_VEVENT_COMPONENT` — the integer discriminant `i_cal_component_isa`
/// returns for a VEVENT. Kept in sync with [`ICalComponentKind::Vevent`].
pub const I_CAL_VEVENT_COMPONENT: c_int = 4;

/// `ICAL_VTODO_COMPONENT` — the integer discriminant for a VTODO. Kept in
/// sync with [`ICalComponentKind::Vtodo`].
pub const I_CAL_VTODO_COMPONENT: c_int = 5;

#[link(name = "ical-glib")]
unsafe extern "C" {
    pub fn i_cal_parser_parse_string(s: *const c_char) -> *mut ICalComponent;
    pub fn i_cal_component_as_ical_string(comp: *mut ICalComponent) -> *mut c_char;
    pub fn i_cal_component_get_uid(comp: *mut ICalComponent) -> *const c_char;
    pub fn i_cal_component_get_first_component(
        parent: *mut ICalComponent,
        kind: ICalComponentKind,
    ) -> *mut ICalComponent;
    /// Next child of `kind`, continuing the walk
    /// [`i_cal_component_get_first_component`] began on `parent`. A new
    /// wrapper ref (owned — unref) whose native component stays owned by
    /// `parent` (the wrapper holds a ref on it), or null once exhausted.
    pub fn i_cal_component_get_next_component(
        parent: *mut ICalComponent,
        kind: ICalComponentKind,
    ) -> *mut ICalComponent;
    /// Returns the component's kind as a raw `ICalComponentKind` C enum
    /// value. Declared as `c_int` (not the [`ICalComponentKind`] Rust
    /// enum) because libical may return any of ~28 kinds — only a subset
    /// of which we model — and reading an unlisted value as a too-small
    /// `#[repr(C)]` enum is undefined behaviour. Callers match the int
    /// against [`I_CAL_VEVENT_COMPONENT`] / [`I_CAL_VTODO_COMPONENT`].
    pub fn i_cal_component_isa(comp: *mut ICalComponent) -> c_int;

    /// Convert a broken-down [`ICalTime`] to POSIX `time_t` (UTC seconds),
    /// interpreting the value as being in `zone`. Passed the UTC singleton
    /// for a DATE or a UTC (`…Z`) value. A resolved `TZID` time no longer
    /// goes through it except as a fallback (#1590): on a DST transition
    /// libical's local → UTC step (`icaltimezone_get_utc_offset`) takes the
    /// post-gap offset in a gap and, in a fold, the change flagged standard
    /// time, against RFC 5545 §3.3.5. In most zones that is the later
    /// instant; in a negative-DST zone such as `Europe/Dublin` (winter
    /// flagged daylight) it is the earlier one. See `lib.rs`'s
    /// `ical_time_to_unix`. Borrows `tt`/`zone`. With a zone other than UTC it
    /// may extend libical's own per-zone change cache, under libical's lock;
    /// it allocates nothing the caller owns.
    pub fn i_cal_time_as_timet_with_zone(tt: *const ICalTime, zone: *const ICalTimezone) -> TimeT;

    /// True iff the [`ICalTime`] is a DATE (no time-of-day) — i.e. the
    /// instance is all-day. Returns a [`GBoolean`].
    pub fn i_cal_time_is_date(tt: *const ICalTime) -> GBoolean;

    /// True iff the [`ICalTime`] is the libical "null time" sentinel — a
    /// guard before trusting the start/end the callback hands us.
    pub fn i_cal_time_is_null_time(tt: *const ICalTime) -> GBoolean;

    /// True iff the [`ICalTime`] is expressed in UTC (a `…Z` value). Such a
    /// time already knows its absolute offset, so the zone passed to
    /// [`i_cal_time_as_timet_with_zone`] is ignored for it. Returns a
    /// [`GBoolean`]. Used to tell a genuinely floating (zone-less) time apart
    /// from an absolute one — see #388.
    pub fn i_cal_time_is_utc(tt: *const ICalTime) -> GBoolean;

    /// The [`ICalTimezone`] a resolved-`TZID` time carries, or `NULL` for a
    /// floating (zone-less) or DATE value. The returned pointer is a **borrow**
    /// (owned by the `ICalTime` / libical's builtin table) — never unref it.
    /// A non-null result means the time names an absolute instant in that
    /// zone; `lib.rs` reads it through the zone's UTC → offset map
    /// ([`i_cal_timezone_get_utc_offset_of_utc_time`], #1590).
    pub fn i_cal_time_get_timezone(tt: *const ICalTime) -> *mut ICalTimezone;

    /// The broken-down wall-clock fields of an [`ICalTime`] (`gint` each).
    /// Read as-is (no zone conversion), so for a floating value they are the
    /// literal `DTSTART` digits — which `lib.rs` reads in the viewer's zone (a
    /// jiff `TimeZone`, by `wall_clock_to_unix`'s rule) rather than assuming
    /// UTC (#388). Borrow `tt`; allocate nothing.
    pub fn i_cal_time_get_year(tt: *const ICalTime) -> c_int;
    pub fn i_cal_time_get_month(tt: *const ICalTime) -> c_int;
    pub fn i_cal_time_get_day(tt: *const ICalTime) -> c_int;
    pub fn i_cal_time_get_hour(tt: *const ICalTime) -> c_int;
    pub fn i_cal_time_get_minute(tt: *const ICalTime) -> c_int;
    pub fn i_cal_time_get_second(tt: *const ICalTime) -> c_int;

    /// Construct a new [`ICalTime`] from POSIX `time_t` (UTC seconds) in
    /// `zone`. `is_date` non-zero makes it a DATE (no time-of-day). The
    /// returned object is owned by the caller — release with
    /// [`g_object_unref`].
    pub fn i_cal_time_new_from_timet_with_zone(
        v: TimeT,
        is_date: c_int,
        zone: *mut ICalTimezone,
    ) -> *mut ICalTime;

    /// The component's DTSTART as a new [`ICalTime`] (owned — unref). For a
    /// recurring master this is the series origin; we feed it to the
    /// recurrence iterator.
    pub fn i_cal_component_get_dtstart(comp: *mut ICalComponent) -> *mut ICalTime;

    /// The component's DTEND as a new [`ICalTime`] (owned — unref), or a
    /// null-time if absent. Used to derive per-occurrence duration.
    pub fn i_cal_component_get_dtend(comp: *mut ICalComponent) -> *mut ICalTime;

    /// First property of `kind` on the component (e.g.
    /// [`I_CAL_RRULE_PROPERTY`]) as a new [`ICalProperty`] (owned — unref),
    /// or null if the component has none.
    pub fn i_cal_component_get_first_property(
        comp: *mut ICalComponent,
        kind: c_int,
    ) -> *mut ICalProperty;

    /// Next property of `kind` on the component, continuing the iteration
    /// begun by [`i_cal_component_get_first_property`]. New ref (owned —
    /// unref), or null once exhausted. Used to walk the multiple
    /// EXDATE/RDATE properties libical splits a comma-separated value into.
    pub fn i_cal_component_get_next_property(
        comp: *mut ICalComponent,
        kind: c_int,
    ) -> *mut ICalProperty;

    /// The RRULE value of an RRULE [`ICalProperty`] as a new
    /// [`ICalRecurrence`] (owned — unref).
    pub fn i_cal_property_get_rrule(prop: *mut ICalProperty) -> *mut ICalRecurrence;

    /// A DATE or DATE-TIME property's value as a new [`ICalTime`] (owned —
    /// unref), with its `TZID` resolved the way [`i_cal_component_get_dtstart`]
    /// resolves DTSTART's: against the `VTIMEZONE`s of `comp` and its parents,
    /// then libical's builtin zones (`icalproperty_get_datetime_with_component`
    /// — `icalcomponent_get_dtstart` is exactly this call on the DTSTART
    /// property). That is why a `RECURRENCE-ID` is read through it rather than
    /// through `i_cal_component_get_recurrenceid`, which hands a `TZID`'d value
    /// back with no zone attached (so it would read as floating) and could not
    /// be compared with the occurrences of a zoned master. Borrows both.
    pub fn i_cal_property_get_datetime_with_component(
        prop: *mut ICalProperty,
        comp: *mut ICalComponent,
    ) -> *mut ICalTime;

    /// First parameter of `kind` (an `ICalParameterKind` discriminant such as
    /// [`I_CAL_RANGE_PARAMETER`]) on `prop`, as a new [`ICalParameter`] wrapper
    /// (owned — unref; the native parameter stays the property's), or null
    /// if `prop` has none. Borrows `prop`.
    pub fn i_cal_property_get_first_parameter(
        prop: *mut ICalProperty,
        kind: c_int,
    ) -> *mut ICalParameter;

    /// The value of a `RANGE=` [`ICalParameter`] as a raw `ICalParameterRange`
    /// (`c_int`, compared against [`I_CAL_RANGE_THISANDFUTURE`] — never
    /// transmuted into an enum). Borrows `param`; allocates nothing.
    pub fn i_cal_parameter_get_range(param: *const ICalParameter) -> c_int;

    /// The RRULE's `FREQ` as an `ICalRecurrenceFrequency` (`gint`-sized C
    /// enum — see the [`I_CAL_HOURLY_RECURRENCE`] family). Borrows `recur`;
    /// allocates nothing (#1206 HIGH-1).
    pub fn i_cal_recurrence_get_freq(recur: *mut ICalRecurrence) -> c_int;

    /// The RRULE's `INTERVAL` (`gshort`; libical's own default is `1` for an
    /// RRULE that omits it — never `0`). Borrows `recur`; allocates nothing
    /// (#1206 HIGH-1).
    pub fn i_cal_recurrence_get_interval(recur: *mut ICalRecurrence) -> c_short;

    /// The EXDATE value of an EXDATE [`ICalProperty`] as a new [`ICalTime`]
    /// (owned — unref). DATE vs DATE-TIME is reflected by
    /// [`i_cal_time_is_date`] on the result, matching the component's
    /// DTSTART form for a well-formed event.
    pub fn i_cal_property_get_exdate(prop: *mut ICalProperty) -> *mut ICalTime;

    /// The RDATE value of an RDATE [`ICalProperty`] as a new
    /// [`ICalDatetimeperiod`] (owned — unref). It carries either a plain
    /// date-time ([`i_cal_datetimeperiod_get_time`]) or a period
    /// ([`i_cal_datetimeperiod_get_period`], whose start we take).
    pub fn i_cal_property_get_rdate(prop: *mut ICalProperty) -> *mut ICalDatetimeperiod;

    /// The date-time of an [`ICalDatetimeperiod`] as a new [`ICalTime`]
    /// (owned — unref). Returns a null-time when the value is a period
    /// rather than a bare date-time.
    pub fn i_cal_datetimeperiod_get_time(dtp: *mut ICalDatetimeperiod) -> *mut ICalTime;

    /// The period of an [`ICalDatetimeperiod`] as a new [`ICalPeriod`]
    /// (owned — unref). Valid when [`i_cal_datetimeperiod_get_time`] is a
    /// null-time.
    pub fn i_cal_datetimeperiod_get_period(dtp: *mut ICalDatetimeperiod) -> *mut ICalPeriod;

    /// The start of an [`ICalPeriod`] as a new [`ICalTime`] (owned — unref).
    pub fn i_cal_period_get_start(period: *mut ICalPeriod) -> *mut ICalTime;

    /// Create a libical recurrence iterator for `rule` anchored at
    /// `dtstart`. Owned — release with [`g_object_unref`] (see
    /// [`ICalRecurIterator`] for why not `i_cal_recur_iterator_free`).
    /// Borrows `rule`/`dtstart`.
    pub fn i_cal_recur_iterator_new(
        rule: *mut ICalRecurrence,
        dtstart: *mut ICalTime,
    ) -> *mut ICalRecurIterator;

    /// Advance the iterator and return the next occurrence as a new
    /// [`ICalTime`] (owned — unref). Returns a null-time
    /// ([`i_cal_time_is_null_time`]) when the series is exhausted.
    pub fn i_cal_recur_iterator_next(iter: *mut ICalRecurIterator) -> *mut ICalTime;

    /// Re-anchor a freshly-created iterator so its next step yields the first
    /// occurrence at or after `start`, without emitting the ones before it
    /// (#1195). This is how an hourly series whose `DTSTART` is years in the
    /// past is expanded over a 43-day window in ~1 000 steps instead of
    /// ~100 000.
    ///
    /// Borrows both arguments (the iterator keeps no reference to `start`, so
    /// the caller may release it straight after). **Returns zero on failure.**
    /// libical's own doc string names one case ("1 if succeeded, 0 if failed,
    /// like when the recurrence type is unsupported") but leaves the rest
    /// open-ended; reading `icalrecur.c` directly, three things return zero:
    /// an RRULE carrying `COUNT` (skipping would change which occurrences the
    /// count selects — the only one of the three that returns *before*
    /// touching the iterator's internal state); a `FREQ=YEARLY` rule whose
    /// day-of-year expansion errors (an unsupported `BY*` combination); and a
    /// first re-anchored instance whose year exceeds libical's compiled
    /// `MAX_TIME_T_YEAR`. The latter two mutate the iterator's internal state
    /// (`istart`, `occurrence_no`, the Gregorian fields `set_datetime`
    /// writes) before answering zero, so "zero ⇒ iterate from `DTSTART` as
    /// before" is not literally true of the iterator libical hands back for
    /// them (#1206 MEDIUM-2) — `lib.rs`'s `skip_iterator_to_window` rebuilds a
    /// fresh iterator on any zero return rather than trust the one it was
    /// given.
    ///
    /// Separately: for the three sub-day frequencies (HOURLY/MINUTELY/
    /// SECONDLY), a **non-zero** return is not safe to trust either once
    /// `INTERVAL > 1` — libical recovers the post-skip phase from a single
    /// calendar field (`istart.hour`/`minute`/`second` modulo `INTERVAL`)
    /// rather than the elapsed interval count, which re-anchors the series
    /// onto the wrong grid (#1206 HIGH-1). `skip_iterator_to_window` declines
    /// to call this function at all in that case — see
    /// [`i_cal_recurrence_get_freq`] / [`i_cal_recurrence_get_interval`].
    ///
    /// libical spells `start` as "a value between DTSTART and UNTIL"; a value
    /// before `DTSTART` is outside that contract, so the caller checks.
    pub fn i_cal_recur_iterator_set_start(
        iter: *mut ICalRecurIterator,
        start: *mut ICalTime,
    ) -> c_int;
}

#[link(name = "ical-glib")]
unsafe extern "C" {
    /// The process-wide UTC [`ICalTimezone`] singleton. Owned by libical —
    /// never unref it. Passed to [`i_cal_time_as_timet_with_zone`].
    pub fn i_cal_timezone_get_utc_timezone() -> *mut ICalTimezone;

    /// The UTC offset `zone` has at the **UTC** instant `tt` names, in
    /// seconds east of UTC (`icaltimezone_get_utc_offset_of_utc_time`).
    /// `tt`'s fields are read as UTC whatever zone it carries, so build it
    /// with [`i_cal_time_new_from_timet_with_zone`] and the UTC singleton.
    /// Every instant has exactly one offset, so unlike the local-time
    /// direction this answer is never a choice (#1590). `is_daylight` is an
    /// optional out-param: pass null. A null `zone` answers 0. Borrows `zone`
    /// and `tt`. It may extend libical's own per-zone change cache
    /// (`icaltimezone_ensure_coverage` for `tt`'s year, which can also load
    /// a builtin zone lazily), under libical's lock; it allocates nothing the
    /// caller owns.
    pub fn i_cal_timezone_get_utc_offset_of_utc_time(
        zone: *mut ICalTimezone,
        tt: *mut ICalTime,
        is_daylight: *mut c_int,
    ) -> c_int;
}

// ── glib / gobject ──────────────────────────────────────────────────────────

#[link(name = "gobject-2.0")]
unsafe extern "C" {
    pub fn g_object_unref(obj: *mut c_void);

    /// `g_object_add_weak_pointer` — make GLib write `NULL` to
    /// `*weak_pointer_location` when `object` is finalized. Only the tests use
    /// it: it is how they prove a release really finalized a libical-glib
    /// wrapper rather than leaking it (see [`ICalRecurIterator`]). The location
    /// must outlive the object or be unregistered with
    /// [`g_object_remove_weak_pointer`] first.
    pub fn g_object_add_weak_pointer(object: *mut c_void, weak_pointer_location: *mut *mut c_void);

    /// `g_object_remove_weak_pointer` — undo [`g_object_add_weak_pointer`]
    /// for an object that is still alive.
    pub fn g_object_remove_weak_pointer(
        object: *mut c_void,
        weak_pointer_location: *mut *mut c_void,
    );

    /// `g_signal_connect_data` — connect `c_handler` to the named signal on
    /// `instance`, threading `data` (our boxed Rust callback) through to every
    /// invocation and to `destroy_data` (called once, when the closure is
    /// finalised, so we can free `data`). Returns the handler id (a
    /// [`GULong`]); `0` means the connection failed. `connect_flags` of `0`
    /// (`G_CONNECT_DEFAULT`) is the "call before the default handler, no swap"
    /// behaviour we want. The real per-signal handler is cast to the
    /// signature-erased [`GCallback`] at the call site.
    pub fn g_signal_connect_data(
        instance: *mut c_void,
        detailed_signal: *const c_char,
        c_handler: GCallback,
        data: *mut c_void,
        destroy_data: GClosureNotify,
        connect_flags: c_uint,
    ) -> GULong;

    /// `g_signal_handler_disconnect` — drop the handler `handler_id` names on
    /// `instance`, so it can never be invoked again. This is what makes the
    /// Rust callback behind a handler's `user_data` safe to free (#1179):
    /// `g_object_unref` alone only disconnects handlers if *our* ref was the
    /// last one, which we cannot prove — libecal or an in-flight emission may
    /// hold another. GLib emits a critical warning (it does not abort) if
    /// `handler_id` is not a live handler of `instance`, so only ever pass an
    /// id [`g_signal_connect_data`] returned non-zero for, exactly once.
    pub fn g_signal_handler_disconnect(instance: *mut c_void, handler_id: GULong);
}

#[link(name = "glib-2.0")]
unsafe extern "C" {
    pub fn g_error_free(err: *mut GError);
    pub fn g_free(mem: *mut c_void);

    // Iteration is done by walking `node.next` on the `#[repr(C)]`
    // [`GList`]/[`GSList`] structs (O(n)); only the spine-free helpers are
    // bound. `g_list_next`/`g_slist_next` are C macros, not symbols.
    pub fn g_list_free_full(list: *mut GList, free_func: unsafe extern "C" fn(*mut c_void));
    pub fn g_slist_free_full(list: *mut GSList, free_func: unsafe extern "C" fn(*mut c_void));

    /// Create a fresh, private [`GMainContext`]. Owned — release with
    /// [`g_main_context_unref`].
    pub fn g_main_context_new() -> *mut GMainContext;

    /// Take an additional ref on a [`GMainContext`]. Thread-safe — used by the
    /// `Send`-able waker so it can outlive the owning `MainContext`.
    pub fn g_main_context_ref(context: *mut GMainContext) -> *mut GMainContext;

    /// Drop a ref taken via [`g_main_context_new`] / [`g_main_context_ref`].
    pub fn g_main_context_unref(context: *mut GMainContext);

    /// Make `context` the thread-default for the calling thread, so GObject
    /// signal sources (like the EDS view's) attach to it rather than the
    /// global default. Balanced by [`g_main_context_pop_thread_default`].
    pub fn g_main_context_push_thread_default(context: *mut GMainContext);

    /// Undo a [`g_main_context_push_thread_default`].
    pub fn g_main_context_pop_thread_default(context: *mut GMainContext);

    /// Run a single iteration of `context`. With `may_block` non-zero this
    /// blocks until a source is ready (a view signal arrives) or
    /// [`g_main_context_wakeup`] is called from another thread. Returns
    /// non-zero if any source was dispatched.
    pub fn g_main_context_iteration(context: *mut GMainContext, may_block: GBoolean) -> GBoolean;

    /// Wake a [`g_main_context_iteration`] that is blocking on `context`.
    /// Thread-safe — this is the one GMainContext call we make from *other*
    /// threads (the public API senders) to break the worker out of its block.
    pub fn g_main_context_wakeup(context: *mut GMainContext);
}

#[link(name = "ecal-2.0")]
unsafe extern "C" {
    /// `e_cal_client_error_quark()` — the runtime `GQuark` identifying the
    /// `E_CAL_CLIENT_ERROR` GError domain. Compared against `GError.domain`
    /// (a `GQuark`, i.e. `guint32`) to classify errors by domain+code
    /// instead of i18n-fragile message substrings. `G_GNUC_CONST`: the
    /// returned quark is stable for the process lifetime.
    pub fn e_cal_client_error_quark() -> u32;
}

/// `E_CAL_CLIENT_ERROR_OBJECT_NOT_FOUND` — the `ECalClientError` code (in
/// the [`e_cal_client_error_quark`] domain) EDS sets when a requested
/// object UID doesn't exist. Second variant of the C enum, which starts
/// at 0, so the value is 1.
pub const E_CAL_CLIENT_ERROR_OBJECT_NOT_FOUND: c_int = 1;

/// Trampoline so we can pass `g_object_unref` as a `GDestroyNotify`
/// (which `g_list_free_full` expects). The signature `extern "C" fn(*mut
/// c_void)` matches what GLib wants.
///
/// # Safety
///
/// Caller (GLib) must pass either null or a valid GObject pointer with
/// a ref the trampoline owns; passing a non-GObject pointer is UB.
pub unsafe extern "C" fn g_object_unref_destroy_notify(obj: *mut c_void) {
    if obj.is_null() {
        return;
    }
    // SAFETY: `obj` is non-null (checked) and, by this function's own contract
    // above, a GObject pointer whose ref the caller (GLib, walking a list we
    // own) is handing over — so releasing it here is the transfer completing,
    // not a double-free.
    unsafe { g_object_unref(obj) }
}
