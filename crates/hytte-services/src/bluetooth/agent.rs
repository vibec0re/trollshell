//! `BlueZ` `Agent1` implementation for the Bluetooth pairing dialog.
//!
//! Implements `org.bluez.Agent1` so `BlueZ` can ask us to confirm pairings.
//! Without a registered agent `BlueZ` rejects most pair attempts that need any
//! user interaction (e.g. SSP numeric comparison). MVP scope:
//!   * `RequestConfirmation`: user confirms the displayed code matches.
//!   * `RequestAuthorization`: bare yes/no.
//!   * `AuthorizeService`: "Allow X to use Y?", yes/no. bluetoothd asks only
//!     for a device that is not `Trusted` ([`PairAgent::authorize_service_for`]).
//!   * PIN / Passkey entry methods: the banner takes the PIN or passkey.
//!   * Cancel: aborts the pending prompt.
//!
//! Every method answers only bluetoothd: the current owner of `org.bluez`
//! ([`PairAgent::admit`]). Anyone else gets `org.bluez.Error.Rejected`.
//!
//! The agent is registered under `bus::own_name` on the SYSTEM bus. `BlueZ`
//! records the system-bus unique name when we call `RegisterAgent`, then issues
//! `Agent1` callbacks on that same connection. This mirrors the polkit pattern:
//! agent + anchor name both on the system bus.

use super::shared_state;
use super::trust::{self, DeviceBus, Pairings};
use super::types::{AgentReply, PairPrompt, PromptKind};
use crate::handshake::RuleWatch;
use crate::retry;
use futures_signals::signal::Mutable;
use futures_util::{Stream, StreamExt};
use hytte_bus::{BusKind, SignalItem};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::oneshot;
use zbus::OwnedObjectPath;

pub(super) const AGENT_PATH: &str = "/com/trollshell/BluetoothAgent";
pub(super) const AGENT_ANCHOR_NAME: &str = "mov.vibec0re.trollshell.bluez-agent";

/// bluetoothd's well-known name. The agent answers only its current owner.
pub(super) const BLUEZ_BUS_NAME: &str = "org.bluez";

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
enum AgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Rejected(String),
    Canceled(String),
}

/// The `org.bluez.Agent1` object bluetoothd calls back on.
///
/// It raises each request's prompt on `banner` and waits for the user's
/// answer in `pending`: the service's own handles, which the UI and the
/// watcher's cleanup reach through [`shared_state`]. A test hands in its own.
#[derive(Clone)]
pub(super) struct PairAgent {
    /// Admits a call only from bluetoothd: the current owner of `org.bluez`,
    /// looked up on the call's own connection when it arrives.
    caller: hytte_bus::CallerCheck,
    pending: Arc<ReplySlot>,
    banner: Mutable<Option<PairPrompt>>,
    /// Where an accepted pairing's device is marked `Trusted` once it has
    /// paired ([`trust::accepted`]): the system bus in production, a
    /// recorder in the tests.
    devices: Arc<dyn DeviceBus>,
    /// The devices being paired, shared with `pair_device`. Their
    /// `AuthorizeService` requests are let through without a prompt.
    pairings: Pairings,
}

impl PairAgent {
    /// An agent answering only bluetoothd, raising its prompts on `banner`,
    /// waiting for answers in `pending`, tracking pairings in `pairings`, and
    /// trusting a paired device through `devices`.
    pub(super) fn new(
        pending: Arc<ReplySlot>,
        banner: Mutable<Option<PairPrompt>>,
        devices: Arc<dyn DeviceBus>,
        pairings: Pairings,
    ) -> Self {
        Self {
            caller: hytte_bus::caller_check(BLUEZ_BUS_NAME),
            pending,
            banner,
            devices,
            pairings,
        }
    }

    /// Answer a `method` call only if it came from bluetoothd.
    ///
    /// The agent is exported on our system connection, so any peer the bus
    /// policy lets through can call it, not only bluetoothd. Unchecked, such
    /// a peer could raise a pairing prompt for a device the user never chose,
    /// or `Cancel` a real one. Every method checks first and touches nothing
    /// (no banner, no reply slot) when the check refuses. `BlueZ`'s own policy
    /// file (`src/bluetooth.conf`) lets only root send to `org.bluez.Agent1`,
    /// so this stops a root process other than bluetoothd.
    ///
    /// The owner is looked up per call ([`hytte_bus::CallerCheck`]), on
    /// `conn`, the connection the call arrived on: a restarted bluetoothd
    /// comes back under a new unique name, and a cached owner would refuse
    /// it.
    async fn admit(
        &self,
        conn: &zbus::Connection,
        header: &zbus::message::Header<'_>,
        method: &str,
    ) -> Result<(), AgentError> {
        self.caller.check(conn, header).await.map_err(|refused| {
            tracing::warn!(
                method,
                %refused,
                "bluetooth agent: refused a call that did not come from bluetoothd",
            );
            AgentError::Rejected(format!(
                "only {} may call this agent: {refused}",
                self.caller.name()
            ))
        })
    }

    /// Raise `prompt` and wait for the user's answer ([`await_reply_in`]).
    async fn ask(&self, prompt: PairPrompt) -> AgentReply {
        await_reply_in(&self.pending, &self.banner, prompt).await
    }

    /// Pass a pairing prompt's `result` through, first putting `device` in
    /// progress if the user accepted ([`trust::accepted`]).
    ///
    /// It goes in before bluetoothd gets the reply: bluetoothd sends the
    /// service requests it queued during the pairing as soon as the pairing's
    /// services resolve, and those must find the device in progress. Nothing
    /// is set in bluetoothd until the device has paired. A rejected prompt
    /// never enters the set. An accepted one while the shell's own `Pair` of
    /// the device runs leaves that `Pair`'s entry as it is.
    fn in_progress_if_accepted<T>(
        &self,
        device: &OwnedObjectPath,
        result: Result<T, AgentError>,
    ) -> Result<T, AgentError> {
        if result.is_ok() {
            trust::accepted(&self.devices, &self.pairings, device.as_str());
        }
        result
    }

    /// `RequestPinCode` once the caller is admitted.
    async fn pin_code_for(&self, device: &OwnedObjectPath) -> Result<String, AgentError> {
        let reply = self
            .ask(new_prompt(device, None, PromptKind::EnterPinCode))
            .await;
        let result = match reply {
            AgentReply::Pin(s) => Ok(s),
            _ => Err(AgentError::Rejected("user did not provide PIN".into())),
        };
        self.in_progress_if_accepted(device, result)
    }

    /// `RequestPasskey` once the caller is admitted.
    async fn passkey_for(&self, device: &OwnedObjectPath) -> Result<u32, AgentError> {
        let reply = self
            .ask(new_prompt(device, None, PromptKind::EnterPasskey))
            .await;
        let result = match reply {
            AgentReply::Passkey(p) => Ok(p),
            _ => Err(AgentError::Rejected("user did not provide passkey".into())),
        };
        self.in_progress_if_accepted(device, result)
    }

    /// `RequestConfirmation` once the caller is admitted.
    async fn confirmation_for(
        &self,
        device: &OwnedObjectPath,
        passkey: u32,
    ) -> Result<(), AgentError> {
        let reply = self
            .ask(new_prompt(
                device,
                Some(passkey),
                PromptKind::ConfirmPasskey,
            ))
            .await;
        let result = allow_or_reject(&reply, "user rejected pairing");
        self.in_progress_if_accepted(device, result)
    }

    /// `RequestAuthorization` once the caller is admitted.
    async fn authorization_for(&self, device: &OwnedObjectPath) -> Result<(), AgentError> {
        let reply = self
            .ask(new_prompt(device, None, PromptKind::Authorize))
            .await;
        let result = allow_or_reject(&reply, "user rejected pairing");
        self.in_progress_if_accepted(device, result)
    }

    /// `AuthorizeService` once the caller is admitted: ask the user whether
    /// `device` may use the service `uuid` names, and answer bluetoothd.
    ///
    /// bluetoothd calls this only for a device that is **not** `Trusted`. Its
    /// authorization queue (`process_auth_queue` in `src/adapter.c`, `BlueZ`
    /// 5.87) accepts a trusted device's request itself and never reaches the
    /// agent. A device the user pairs, from either side, is made trusted once
    /// it has paired, and while it is being paired its requests are let
    /// through here without a prompt ([`trust`]). So what asks is a device
    /// someone deliberately left untrusted (or one never paired) wanting
    /// audio, input or networking. It used to be accepted without asking, on
    /// the reasoning that the requests come from trusted devices, which is
    /// exactly the case bluetoothd never sends.
    ///
    /// Allow answers `Ok`. Deny, a `Cancel` (including bluetoothd's own after
    /// its 60 s `REQUEST_TIMEOUT`, `src/agent.c`) and a second request while
    /// one is waiting are all `org.bluez.Error.Rejected`. Nothing is saved:
    /// the device is not made `Trusted`, so it asks again next time.
    ///
    /// Before it asks, it reads the device's `Trusted` from `bluetoothd`, the
    /// unique name of the bluetoothd that sent the request, and a device
    /// trusted by then is allowed without a prompt (#1611, LOW-2). bluetoothd
    /// decided to ask when it queued the request, and a pairing that has just
    /// succeeded can have trusted the device and left the set since: this
    /// check runs only after the caller check's round trip to the bus. A read
    /// that fails, or takes longer than a couple of seconds, asks.
    async fn authorize_service_for(
        &self,
        bluetoothd: &str,
        device: &OwnedObjectPath,
        uuid: &str,
    ) -> Result<(), AgentError> {
        if self.pairings.contains(device.as_str()) {
            tracing::info!(
                device = %device.as_str(),
                uuid,
                "bluetooth agent: a device being paired asks to use a service; allowed, \
                 since the user started or accepted its pairing"
            );
            return Ok(());
        }
        // Asked of the bluetoothd that sent this request, by the unique name
        // the caller check verified, never `org.bluez`: the bus never
        // activates a unique name, so a bluetoothd stopped since cannot be
        // started again by this read (#1614 review, LOW-1). The read fails
        // instead, and the user is asked.
        match self.devices.trusted(bluetoothd, device.as_str()).await {
            Ok(true) => {
                tracing::info!(
                    device = %device.as_str(),
                    uuid,
                    "bluetooth agent: a device trusted since bluetoothd asked wants to use a \
                     service; allowed"
                );
                return Ok(());
            }
            Ok(false) => {}
            Err(e) => {
                tracing::debug!(
                    device = %device.as_str(),
                    error = %e,
                    "bluetooth agent: could not read the device's Trusted; asking the user"
                );
            }
        }
        let prompt = PairPrompt {
            service: Some(service_label(uuid)),
            ..new_prompt(device, None, PromptKind::AuthorizeService)
        };
        tracing::info!(
            device = %device.as_str(),
            uuid,
            "bluetooth agent: an untrusted device asks to use a service; asking the user"
        );
        let reply = self.ask(prompt).await;
        allow_or_reject(&reply, "user did not allow the service")
    }
}

/// The Bluetooth Base UUID's fixed tail. Every 16-bit assigned number `xxxx`
/// stands for `0000xxxx-0000-1000-8000-00805f9b34fb` (Bluetooth Core
/// Specification, Vol 3, Part B, §2.5.1).
const BASE_UUID_TAIL: &str = "-0000-1000-8000-00805f9b34fb";

/// The 16-bit assigned number inside a 128-bit UUID string, if it is one
/// built on the Bluetooth Base UUID. Case-insensitive.
fn short_uuid(uuid: &str) -> Option<u16> {
    let lower = uuid.to_ascii_lowercase();
    let short = lower.strip_suffix(BASE_UUID_TAIL)?.strip_prefix("0000")?;
    if short.len() != 4 || !short.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u16::from_str_radix(short, 16).ok()
}

/// A readable name for the services an `AuthorizeService` prompt is most
/// likely to name, or `None` for anything else.
///
/// The numbers are the Bluetooth SIG's assigned numbers ("Service Class and
/// Profile UUIDs", plus the GATT "Human Interface Device" service for HID
/// over GATT), checked against `BlueZ` 5.87's `lib/bluetooth/uuid.h` and its
/// name table in `src/shared/util.c`. bluetoothd authorizes A2DP under
/// `ADVANCED_AUDIO_UUID` (`profiles/audio/a2dp.c`), AVRCP under
/// `AVRCP_REMOTE_UUID` (`profiles/audio/avctp.c`), PAN under `BNEP_SVC_UUID`
/// (`profiles/network/server.c`) and classic HID under `HID_UUID`
/// (`profiles/input/server.c`). HFP and HSP come from external profiles
/// (`PipeWire`, `oFono`), which bluetoothd authorizes under the profile's own
/// UUID (`src/profile.c`).
fn service_name(uuid: &str) -> Option<&'static str> {
    Some(match short_uuid(uuid)? {
        0x110a => "audio streaming (A2DP source)",
        0x110b => "audio streaming (A2DP sink)",
        0x110d => "audio streaming (A2DP)",
        0x110c | 0x110e | 0x110f => "media controls (AVRCP)",
        0x1108 | 0x1112 | 0x1131 => "headset audio (HSP)",
        0x111e | 0x111f => "hands-free calling (HFP)",
        0x1124 | 0x1812 => "keyboard and mouse input (HID)",
        0x000f | 0x1115 | 0x1116 | 0x1117 => "network sharing (PAN)",
        _ => return None,
    })
}

/// What the prompt calls the service `uuid` names: its readable name, or
/// the UUID itself when it is not one we name.
fn service_label(uuid: &str) -> String {
    service_name(uuid).map_or_else(|| uuid.to_owned(), str::to_owned)
}

/// Map a yes/no prompt's answer to the reply bluetoothd expects: `Confirm`
/// is `Ok`, anything else (a rejection, a cancel, a timeout, no prompt slot)
/// is `org.bluez.Error.Rejected` with `why`.
fn allow_or_reject(reply: &AgentReply, why: &str) -> Result<(), AgentError> {
    if matches!(reply, AgentReply::Confirm) {
        Ok(())
    } else {
        Err(AgentError::Rejected(why.into()))
    }
}

// Display-only handlers receive owned values they only acknowledge.
#[allow(clippy::needless_pass_by_value)]
#[zbus::interface(name = "org.bluez.Agent1")]
impl PairAgent {
    async fn release(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<(), AgentError> {
        self.admit(conn, &header, "Release").await?;
        tracing::debug!("agent released");
        Ok(())
    }

    async fn request_pin_code(
        &self,
        device: OwnedObjectPath,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<String, AgentError> {
        self.admit(conn, &header, "RequestPinCode").await?;
        self.pin_code_for(&device).await
    }

    async fn display_pin_code(
        &self,
        device: OwnedObjectPath,
        pincode: String,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<(), AgentError> {
        self.admit(conn, &header, "DisplayPinCode").await?;
        // Display-only acknowledgement — there is no return value to gate.
        // The user enters the PIN on the remote device. Nothing to do.
        let _ = (device, pincode);
        Ok(())
    }

    async fn request_passkey(
        &self,
        device: OwnedObjectPath,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<u32, AgentError> {
        self.admit(conn, &header, "RequestPasskey").await?;
        self.passkey_for(&device).await
    }

    async fn display_passkey(
        &self,
        device: OwnedObjectPath,
        passkey: u32,
        entered: u16,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<(), AgentError> {
        self.admit(conn, &header, "DisplayPasskey").await?;
        // Same as DisplayPinCode — no input from us.
        let _ = (device, passkey, entered);
        Ok(())
    }

    async fn request_confirmation(
        &self,
        device: OwnedObjectPath,
        passkey: u32,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<(), AgentError> {
        self.admit(conn, &header, "RequestConfirmation").await?;
        self.confirmation_for(&device, passkey).await
    }

    async fn request_authorization(
        &self,
        device: OwnedObjectPath,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<(), AgentError> {
        self.admit(conn, &header, "RequestAuthorization").await?;
        self.authorization_for(&device).await
    }

    async fn authorize_service(
        &self,
        device: OwnedObjectPath,
        uuid: String,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<(), AgentError> {
        self.admit(conn, &header, "AuthorizeService").await?;
        // The caller check refuses a call with no sender, so this is the
        // unique name of the bluetoothd it has just verified.
        let Some(bluetoothd) = header.sender() else {
            return Err(AgentError::Rejected("a call with no sender".into()));
        };
        self.authorize_service_for(bluetoothd.as_str(), &device, &uuid)
            .await
    }

    /// Reject whichever request is waiting. Its banner is taken down by that
    /// request itself, when it wakes ([`await_reply_in`]'s [`OwnBanner`]).
    /// This method does not take it down.
    ///
    /// It used to clear the banner here too, unconditionally. Between taking
    /// the sender and clearing the banner, the next request could already
    /// have raised its own banner, and that clear wiped it. The newer request
    /// would then wait out bluetoothd's minute with nothing on screen.
    ///
    /// Only bluetoothd may cancel: anyone else is refused and the waiting
    /// request keeps waiting.
    async fn cancel(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<(), AgentError> {
        self.admit(conn, &header, "Cancel").await?;
        tracing::debug!("agent cancel — aborting pending prompt");
        cancel_in(&self.pending).await;
        Ok(())
    }
}

/// The one agent request waiting on the user, keyed by the prompt it raised.
///
/// The key is what keeps an answer on the request it was given for (#1551).
/// The slot used to hold the bare sender, and an answer went to whatever
/// request held the slot when it landed. After a `Cancel` took request A's
/// sender, request B could install itself before a click on A's banner was
/// applied, and that click then answered B: a pairing confirmed for a code
/// the user never saw.
pub(crate) struct Waiting {
    /// [`PairPrompt::id`] of the prompt this request raised.
    id: u64,
    /// The sender this request's [`await_reply_in`] is waiting on.
    tx: oneshot::Sender<AgentReply>,
}

/// The reply slot: [`Waiting`] while a request waits on the user, `None`
/// otherwise.
pub(crate) type ReplySlot = AsyncMutex<Option<Waiting>>;

/// Deliver the user's `reply` to the request that raised prompt `id`, and to
/// no other.
///
/// A reply for a prompt that is no longer waiting (answered, cancelled, timed
/// out, or replaced by a newer request) is dropped with a debug line. It
/// decides nothing: the request in the slot, if any, keeps waiting on its own
/// prompt (the #1510 rule the agents plugin follows for consent cards).
pub(super) async fn answer_in(pending: &ReplySlot, id: u64, reply: AgentReply) {
    let mut slot = pending.lock().await;
    match slot.take() {
        Some(waiting) if waiting.id == id => {
            let _ = waiting.tx.send(reply);
        }
        other => {
            tracing::debug!(
                id,
                waiting = ?other.as_ref().map(|w| w.id),
                "bluetooth: a reply for a prompt that is no longer waiting; dropped"
            );
            *slot = other;
        }
    }
}

/// Reject whichever request is waiting, whatever its prompt. bluetoothd's
/// `Cancel` names no request (it has one outstanding at a time), and the
/// watcher's cleanup after bluetoothd went away rejects whatever the dead
/// daemon left waiting.
pub(super) async fn cancel_in(pending: &ReplySlot) {
    if let Some(waiting) = pending.lock().await.take() {
        let _ = waiting.tx.send(AgentReply::Reject);
    }
}

/// Source of [`PairPrompt::id`]. Starts at 1 and counts up for the life of
/// the process, so no two requests share an id.
static NEXT_PROMPT_ID: AtomicU64 = AtomicU64::new(1);

/// A fresh prompt for one agent request about `device`: its own id, plus the
/// device's label as the watcher currently knows it.
fn new_prompt(device: &OwnedObjectPath, passkey: Option<u32>, kind: PromptKind) -> PairPrompt {
    let device_path = device.as_str().to_string();
    PairPrompt {
        id: NEXT_PROMPT_ID.fetch_add(1, Ordering::Relaxed),
        alias: lookup_alias(&device_path),
        address: lookup_address(&device_path),
        device_path,
        passkey,
        kind,
        service: None,
    }
}

/// The device's Bluetooth address (`AA:BB:CC:DD:EE:FF`): the snapshot's,
/// else the one bluetoothd spells into the object path's last segment
/// (`…/dev_AA_BB_CC_DD_EE_FF`), else empty.
fn lookup_address(path: &str) -> String {
    shared_state()
        .and_then(|s| {
            let devs = s.devices.lock_ref();
            devs.iter()
                .find(|d| d.path == path && !d.address.is_empty())
                .map(|d| d.address.clone())
        })
        .or_else(|| address_from_path(path))
        .unwrap_or_default()
}

/// The address in a `BlueZ` device path, `…/dev_AA_BB_CC_DD_EE_FF` →
/// `AA:BB:CC:DD:EE:FF`, or `None` if the path does not end in one.
fn address_from_path(path: &str) -> Option<String> {
    let octets = path.rsplit('/').next()?.strip_prefix("dev_")?;
    let parts: Vec<&str> = octets.split('_').collect();
    let well_formed = parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()));
    well_formed.then(|| parts.join(":"))
}

/// Resolve a device path to a user-facing label. Prefers the `BlueZ` Alias,
/// falls through to the MAC address, and ultimately "Unknown device" so a
/// raw D-Bus object path never bleeds into UI copy.
fn lookup_alias(path: &str) -> String {
    shared_state()
        .and_then(|s| {
            let devs = s.devices.lock_ref();
            devs.iter().find(|d| d.path == path).map(|d| {
                if !d.alias.is_empty() {
                    d.alias.clone()
                } else if !d.address.is_empty() {
                    d.address.clone()
                } else {
                    "Unknown device".to_string()
                }
            })
        })
        .unwrap_or_else(|| "Unknown device".to_string())
}

/// Suspend the calling Agent1 method until the user responds via the UI.
/// Returns `AgentReply::Reject` if the channel is dropped or another pair is
/// already in flight — callers pattern-match on the returned variant to shape
/// their D-Bus return.
///
/// `pending` holds the sender the UI answers through. `banner` holds the
/// prompt the UI shows. This request puts its sender in `pending`, then
/// raises its prompt in `banner`. Once it wakes, it takes down that prompt
/// only if `banner` still shows it ([`OwnBanner`]). A wake can come late:
/// after a `Cancel` or an answer has taken the sender, the next request can
/// install itself and raise its own prompt before this task is scheduled
/// again. Before this check, that late wake cleared the newer prompt, and the
/// newer request waited out bluetoothd's minute with nothing on screen.
///
/// A request whose future is dropped before anyone answers it frees
/// `pending` too, and a sender nobody is waiting on any more never refuses
/// the next request (#1551). Until then the dropped request's sender stayed
/// in `pending`, and every later request saw it, took it for a pairing in
/// flight and answered `Reject`, until something took it out.
///
/// The sender goes into `pending` under this request's prompt id, so only an
/// answer given on this request's own prompt reaches it ([`answer_in`]).
async fn await_reply_in(
    pending: &ReplySlot,
    banner: &Mutable<Option<PairPrompt>>,
    prompt: PairPrompt,
) -> AgentReply {
    let (tx, rx) = oneshot::channel::<AgentReply>();
    {
        let mut guard = pending.lock().await;
        // A closed sender is a request that is gone: its receiver was dropped
        // without anyone answering it. [`OwnBanner`] frees the slot when that
        // happens, but only if it can take the lock right then, so this is
        // the backstop for when it could not.
        if guard
            .as_ref()
            .is_some_and(|waiting| !waiting.tx.is_closed())
        {
            // Another pairing already pending — refuse cleanly so BlueZ
            // doesn't pile up coincident prompts.
            return AgentReply::Reject;
        }
        *guard = Some(Waiting { id: prompt.id, tx });
    }

    // From here on the banner and the reply slot are this request's to clean
    // up, on every exit, including this future being dropped mid-await.
    let mut own = OwnBanner {
        banner: banner.clone(),
        pending,
        id: prompt.id,
        rx,
    };
    banner.set(Some(prompt));
    (&mut own.rx).await.unwrap_or(AgentReply::Reject)
}

/// One request's claim on the banner and on the reply slot, cleaned up when
/// the request ends, however it ends.
///
/// On drop it clears the banner only if the banner still shows request `id`,
/// so a newer request's prompt stays up. Then it frees `pending` if the
/// sender there can no longer reach anyone. The guard closes its own receiver
/// first, so if `pending` still holds this request's sender, that sender is
/// now closed. A newer request's sender is open, because its receiver is
/// waiting, so it is left alone. The only other closed sender `pending` could
/// hold is one left behind by an earlier dropped request, and freeing that is
/// right too. Once this request was answered, its sender had already been
/// taken out of `pending`, so there is nothing of its own left to clear.
///
/// `pending` is an async mutex and `drop` cannot wait for it, so the slot is
/// freed only if the lock is free right now. When it is not, the sender stays
/// until whoever holds the lock takes it, or until the next request finds it
/// closed and takes its place ([`await_reply_in`]).
struct OwnBanner<'a> {
    banner: Mutable<Option<PairPrompt>>,
    pending: &'a ReplySlot,
    id: u64,
    rx: oneshot::Receiver<AgentReply>,
}

impl Drop for OwnBanner<'_> {
    fn drop(&mut self) {
        clear_banner_if(&self.banner, self.id);
        self.rx.close();
        if let Ok(mut slot) = self.pending.try_lock()
            && slot.as_ref().is_some_and(|waiting| waiting.tx.is_closed())
        {
            *slot = None;
        }
    }
}

/// Clear `banner` if it shows request `id`; otherwise leave it alone.
///
/// The check and the clear happen under one `lock_mut`, so a newer prompt
/// cannot land between them. The lock only notifies subscribers when it is
/// written through, so the not-ours branch causes no UI rebuild. That matters:
/// a rebuild would throw away a PIN the user is halfway through typing.
fn clear_banner_if(banner: &Mutable<Option<PairPrompt>>, id: u64) {
    let mut current = banner.lock_mut();
    if current.as_ref().is_some_and(|p| p.id == id) {
        *current = None;
    }
}

/// Start the pairing-agent registration loop. Uses `bus::own_name` on the
/// SYSTEM bus (`BlueZ` is on system bus; it records the unique name of the
/// connection that called `RegisterAgent`). Mounting `PairAgent` at
/// `AGENT_PATH` via `.at_path()` ensures the object is visible before
/// `RequestName` succeeds, so `BlueZ` never races a missing object.
///
/// After the name is owned, we call `RegisterAgent` and
/// `RequestDefaultAgent` via `bus::call`, retrying a failure
/// ([`register_until_accepted`]), and register again on every [`AgentWake`]:
/// bluetoothd gaining a new owner, or a hole in the owner stream.
///
/// Every registration is sent `no_auto_start()` ([`register_agent_once`],
/// #1652), the start-up one included, so none of them starts a bluetoothd
/// that is not running. The registration that meets no owner ends, and
/// bluetoothd's own `NameOwnerChanged` registers once it starts.
///
/// The start-up registration goes out at once, without waiting for the owner
/// subscription's match rule (#1680); the one that went out before the rule
/// was in is made again once it is, and on a timer for as long as it is not
/// ([`agent_loop`], [`RULE_RECHECK`]). The same timer runs while a reconnect
/// of the shell's own connection has cost the rule and the bus refuses it on
/// the new one (#1710).
///
/// The `ownership` handle is passed in (created in `Service::start` and also
/// stored in `BluetoothHandles`) to keep the interface alive for the duration
/// of this task.
pub(super) async fn run_agent(_ownership: hytte_bus::OwnNameSignal) {
    // The receiver is taken before the start-up registration, so the stream
    // exists and its rule is on its way while that registration runs.
    // `agent_loop` does not wait for the rule before it registers (#1680).
    let owner_sub = super::devices::name_owner_changed();
    let mut owner_items = owner_sub.items();
    agent_loop(
        &owner_sub,
        &mut owner_items,
        register_agent_once,
        super::devices::bluez_has_owner,
        crate::wifi::nm_registrar::REGISTER_RETRY,
    )
    .await;
}

/// How long [`agent_loop`] waits, while the bus has not installed the owner
/// rule, before it registers again to re-check bluetoothd (#1707 review,
/// LOW-2).
#[derive(Debug, Clone, Copy)]
struct Recheck {
    /// The wait before each of the first [`Self::quick`] re-checks.
    first: Duration,
    /// How many re-checks wait [`Self::first`]. Each one with no owner signal
    /// since the last counts.
    quick: u32,
    /// The wait before every re-check after those.
    then: Duration,
}

impl Recheck {
    /// The wait before the next re-check, when `done` have gone out since
    /// the last owner signal.
    fn after(self, done: u32) -> Duration {
        if done < self.quick {
            self.first
        } else {
            self.then
        }
    }
}

/// The re-check's numbers: three 10 s waits, then a minute each, starting
/// over on any owner signal.
///
/// - **10 s** is how long a bluetoothd that started in the gap, or one that a
///   reconnect of the shell's own connection dropped the agent from, goes
///   without the agent at first. That is short next to someone reaching for
///   a pairing, and long next to the owner rule's own first `AddMatch`
///   (`hytte-bus` retries it from 250 ms), so on a bus that installs the rule
///   it is in long before the first re-check is due.
/// - **Three** of them cover the first half-minute after a no-owner answer,
///   which is when a bluetoothd starting beside the shell at boot turns up.
/// - **A minute** after that bounds what a bus that never installs the rule
///   costs: one `RegisterAgent` (and a `RequestDefaultAgent` while bluetoothd
///   runs) a minute, each answered at once and logged at `debug!` only.
const RULE_RECHECK: Recheck = Recheck {
    first: Duration::from_secs(10),
    quick: 3,
    then: Duration::from_mins(1),
};

/// What one item of the bus's `NameOwnerChanged` stream means for the
/// pairing agent's registration with bluetoothd.
#[derive(Debug, PartialEq, Eq)]
enum AgentWake {
    /// Register again. Either `org.bluez` has a new owner, a bluetoothd that
    /// knows no agent, or the stream reported a hole (`Resubscribed` /
    /// `Lagged`). A `Resubscribed` is also how a reconnect of this process's
    /// own system-bus connection shows up, and that reconnect gives it a new
    /// unique name: bluetoothd keys agents by the caller's unique name and
    /// drops one whose owner disconnects (`agent_disconnect`, `src/agent.c`),
    /// so the agent is gone although bluetoothd never changed hands (#1551).
    Register,
    /// `org.bluez` has no owner: bluetoothd exited. Stop trying to register
    /// until it is back: there is nobody to register with. Every
    /// registration is sent `no_auto_start()` since #1652, so one sent now
    /// would only be refused by the bus and would start nothing, and a
    /// registration still retrying on its ramp would wait out its backoff
    /// for nothing. (Before #1652 the reason was that the call would
    /// D-Bus-activate a bluetoothd stopped on purpose, which is now true only
    /// of a call sent without the flag.) The next bluetoothd's
    /// `NameOwnerChanged` is the [`Self::Register`] that follows.
    Gone,
}

/// Classify one owner-stream item. `None` for any name other than
/// `org.bluez`, and for a body that does not parse.
fn agent_wake(item: &SignalItem) -> Option<AgentWake> {
    match item {
        SignalItem::Event(evt) => {
            let (name, _old, new) = evt
                .body
                .body()
                .deserialize::<(String, String, String)>()
                .ok()?;
            if name != "org.bluez" {
                return None;
            }
            Some(if new.is_empty() {
                AgentWake::Gone
            } else {
                AgentWake::Register
            })
        }
        SignalItem::Resubscribed | SignalItem::Lagged { .. } => Some(AgentWake::Register),
    }
}

/// [`run_agent`]'s body, with the owner subscription's handshake, the
/// registration, the bus question and the retry ramp injected so a test can
/// drive it under paused time.
///
/// Registers once at start-up, then on every [`AgentWake::Register`]. A wake
/// that lands while a registration is still retrying starts it over;
/// [`AgentWake::Gone`] stops it. Until #1551 only an `org.bluez` owner change
/// woke this, and the stream's markers were dropped (`events()`), so after a
/// reconnect of the shell's own bus connection bluetoothd had no agent until
/// it next restarted, and a pairing that needed a confirmation failed with no
/// prompt.
///
/// The start-up registration goes out at once, without waiting for the bus to
/// have `owner_items`' match rule (`rule`, #1680). With bluetoothd running it
/// is taken, whether or not the bus ever installs the rule. From #1652 until
/// #1680 it waited for the rule first, with no deadline, so a bus that refused
/// this one rule left the agent unregistered with bluetoothd running.
///
/// A registration that went out before the rule was in is made again once it
/// is ([`Pass::Repeat`]). Until then an owner change reaches nobody, so the
/// first answer may be stale by the time the rule lands, either way it went:
///
/// - **It met no owner**: bluetoothd is not running (every registration is
///   sent `no_auto_start()`, so it started nothing), and the registration
///   ended. A bluetoothd that started between that answer and the rule
///   announced itself to nobody. The repeat is the re-check of the owner,
///   and it starts nothing either: the bus answers no owner again, or the new
///   bluetoothd takes the agent. It is sent as a [`Pass::Owed`], so a
///   bluetoothd that takes it is told of at `info!` like any first
///   registration: nothing before it said "registered" (#1707 review,
///   LOW-1). From then on the `NameOwnerChanged` of a bluetoothd that starts
///   is what registers.
/// - **bluetoothd took it**, and then changed hands before the rule. The new
///   one knows no agent, and the repeat registers with it. With the same
///   bluetoothd still there the repeat is answered `AlreadyExists`, which
///   counts as registered ([`register_agent_once`]). That is the usual
///   answer, so this repeat is a [`Pass::Repeat`] and says so at `debug!`
///   only.
///
/// Whether the rule was in is read as the registration goes out
/// ([`RuleWatch::is_subscribed`]), not when it is answered: a rule that
/// lands after bluetoothd took the agent can still have missed an owner
/// change in between. A registration a wake asked for goes out with the rule
/// in, since the wake came through it, so it is the start-up one that is
/// repeated. (A `Resubscribed` marker is queued just before its rule reads
/// as in again, so the registration it asks for can read as sent before the
/// rule. That costs one repeat, not a missed owner.) Until #1710 the read
/// polled `subscribed()` once (`now_or_never`), and tokio's budget for a
/// `watch` wait (`cooperative`) could make a rule that was in read as one
/// that was not (#1707 review, NIT-3). `is_subscribed()` is a plain read,
/// with no budget to spend.
///
/// The wait for the rule has no deadline, and nothing is held up by it.
/// While it lasts, the registration is also made again on a timer
/// ([`RULE_RECHECK`]: every 10 s for three times, then every minute, back to
/// 10 s on any owner signal; #1707 review, LOW-2), with the pass the rule's
/// repeat would have had. That is what keeps the agent registered on a bus
/// that refuses the rule, where no owner change and no `Resubscribed` marker
/// ever arrives:
///
/// - a bluetoothd that starts after a no-owner answer is registered with at
///   the next re-check;
/// - so is the one a reconnect of the shell's own connection left without
///   the agent (bluetoothd keys agents by the caller's unique name, and the
///   reconnect brings a new one).
///
/// Each re-check is sent `no_auto_start()` like every registration, so it
/// starts nothing, and an `AlreadyExists` answer counts as registered
/// ([`register_agent_once`]). On a bus that installs the rule it is in long
/// before the first re-check is due, so the timer never fires.
///
/// # A rule that goes (#1710)
///
/// The rule can also go after it was in. A reconnect of the shell's own
/// connection takes it down, and the bus can refuse it on the new
/// connection (past its match-rule quota, or by policy). Then no owner
/// change and no marker comes until the bus installs it again, which may be
/// never, and bluetoothd has already dropped the agent with the old unique
/// name. Until #1710 nothing told this loop: no re-check was due, and the
/// agent stayed lost until the rule was back, as before #1680.
///
/// So the wait with the rule in also waits for it to go
/// ([`RuleWatch::unsubscribed`]), and its going puts the loop back into the
/// wait for the rule above, with its re-check timer started over. The loss
/// itself sends nothing: on an ordinary reconnect the rule is back well
/// inside the first 10 s, behind the `Resubscribed` marker that registers
/// anyway. Two things differ from the wait at start-up:
///
/// - **The rule's return repeats nothing.** `hytte-bus` queues a
///   `Resubscribed` marker ahead of every rebuild of a rule that was in, so
///   by the time the rule reads as in again the marker is waiting, and it is
///   what registers ([`AgentWake::Register`]). The repeat on the rule is
///   for the first landing only, which comes with no marker.
/// - **The re-checks are repeats** ([`Pass::Repeat`]) once a registration was
///   taken: the one that was cut off by the loss said its own `info!`, and a
///   later one on the new connection that bluetoothd takes fresh says it too
///   ([`Registered::Fresh`]). One after a registration that met no owner is
///   still owed.
///
/// The loop does not wait for the rule to go while it waits for it to come
/// back: the loss is a state, not an event, and a wait on it armed on every
/// pass would resolve at once on every pass for the whole outage (the
/// "In a loop" rule of
/// [`SignalSubscription::unsubscribed`](hytte_bus::SignalSubscription::unsubscribed)).
/// It is armed again once the rule is back, and by both `Gone` arms while it
/// is still out (they clear `before_rule` whatever the rule says): the loss
/// arm then runs once more for each buffered item, one extra pass apiece,
/// not a spin.
///
/// A loss is seen only if it lasts until the loop next waits. A teardown and
/// a rebuild that both land while a registration is in flight are missed,
/// and cost nothing: the rebuild's marker registers.
async fn agent_loop<W, S, R, RF, H, HF>(
    rule: &W,
    owner_items: &mut S,
    register: R,
    has_owner: H,
    policy: retry::Policy,
) where
    W: RuleWatch,
    S: Stream<Item = SignalItem> + Unpin,
    R: Fn() -> RF,
    RF: Future<Output = Result<Registered, hytte_bus::BusError>>,
    H: Fn() -> HF,
    HF: Future<Output = Result<bool, hytte_bus::BusError>>,
{
    // The start-up registration, unasked and at once (#1680). It does not
    // start bluetoothd (#1652): see this function's doc.
    let mut want = Some(Pass::Owed);
    // Whether the loop waits for the owner rule, re-checking on a timer:
    // the last registration went out before the bus had the rule, or the bus
    // has lost it since (#1710), so an owner change may reach nobody.
    let mut before_rule = false;
    // Whether the bus has lost the rule since the loop saw it in. Every
    // landing after that comes behind a `Resubscribed` marker, which
    // registers, so the rule's return need not (#1710). Never cleared: that
    // holds for every later loss too.
    let mut rule_lost = false;
    // How the last registration that ran to its end was answered, which
    // decides how its repeat is logged ([`Pass::repeating`]). A loss of the
    // rule leaves it alone: see the loss arm below.
    let mut last = Answer::NotTaken;
    // While the rule is out: when the next re-check is due, and how many
    // have gone out since the last owner signal ([`RULE_RECHECK`]).
    let mut recheck_due: Option<tokio::time::Instant> = None;
    let mut rechecks: u32 = 0;
    loop {
        let Some(pass) = want.take() else {
            // Nothing owed: wait for a wake, and for the rule if it is not
            // in, re-checking on a timer until it is; with the rule in, wait
            // for it to go as well.
            let item = if before_rule {
                let due = *recheck_due.get_or_insert_with(|| {
                    tokio::time::Instant::now() + RULE_RECHECK.after(rechecks)
                });
                tokio::select! {
                    // The rule first: once it is in, the repeat goes out
                    // before any owner item is weighed.
                    biased;
                    () = rule.subscribed() => {
                        before_rule = false;
                        rechecks = 0;
                        recheck_due = None;
                        // After a loss the marker queued ahead of the rule
                        // registers; only a first landing has none.
                        if !rule_lost {
                            want = Some(Pass::repeating(last));
                        }
                        continue;
                    }
                    item = owner_items.next() => item,
                    () = tokio::time::sleep_until(due) => {
                        rechecks = rechecks.saturating_add(1);
                        tracing::debug!(
                            rechecks,
                            rule_lost,
                            "bluetooth agent: the bus has not installed the owner rule; \
                             registering again to re-check bluetoothd"
                        );
                        want = Some(Pass::repeating(last));
                        continue;
                    }
                }
            } else {
                tokio::select! {
                    // The loss first, so an owner item still queued from
                    // before it is weighed in the wait for the rule.
                    biased;
                    () = rule.unsubscribed() => {
                        tracing::debug!("bluetooth agent: the owner rule went; re-checking");
                        before_rule = true;
                        rule_lost = true;
                        rechecks = 0;
                        recheck_due = None;
                        // `last` stays as it was: a registration the loop has
                        // already seen taken on the new connection said its
                        // own `info!`, so the re-checks after the loss are
                        // repeats (#1737 review, LOW-1).
                        continue;
                    }
                    item = owner_items.next() => item,
                }
            };
            let Some(item) = item else { return };
            match agent_wake(&item) {
                Some(AgentWake::Register) => {
                    rechecks = 0;
                    want = Some(Pass::Owed);
                }
                Some(AgentWake::Gone) => {
                    tracing::warn!("org.bluez lost — will re-register agent on restart");
                    // It came through the rule, so the next owner will too,
                    // unless the rule has gone since: then the wait with the
                    // rule in sees that at once (#1710).
                    before_rule = false;
                    rechecks = 0;
                }
                None => {}
            }
            continue;
        };
        // Each wait for the rule times its re-check from the registration
        // before it.
        recheck_due = None;
        before_rule = !rule.is_subscribed();
        tracing::debug!(?pass, "bluetooth agent: registering with bluetoothd");
        let mut registering =
            std::pin::pin!(register_until_accepted(&register, &has_owner, policy, pass));
        loop {
            tokio::select! {
                answer = &mut registering => {
                    last = answer;
                    break;
                }
                item = owner_items.next() => {
                    let Some(item) = item else { return };
                    match agent_wake(&item) {
                        Some(AgentWake::Register) => {
                            rechecks = 0;
                            want = Some(Pass::Owed);
                            break;
                        }
                        Some(AgentWake::Gone) => {
                            tracing::warn!("org.bluez lost — will re-register agent on restart");
                            // It came through the rule, so the next owner
                            // will too, unless the rule has gone since (see
                            // the waiting arm above).
                            before_rule = false;
                            rechecks = 0;
                            break;
                        }
                        None => {}
                    }
                }
            }
        }
    }
}

/// Why [`agent_loop`] registers, for what a registration that bluetoothd takes
/// at once says ([`log_registration`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pass {
    /// The start-up registration, one an [`AgentWake::Register`] asked for,
    /// or the repeat of a registration that met no owner. A success is the
    /// "bluetooth pairing agent registered" line at `info!`.
    Owed,
    /// A registration made again because the one before it went out before
    /// the bus had the owner rule (#1680), when bluetoothd took that one:
    /// once the rule is in, or on a re-check while it is not
    /// ([`RULE_RECHECK`]). bluetoothd nearly always holds the agent already
    /// and answers `AlreadyExists` ([`Registered::Held`]), so that success is
    /// a `debug!` rather than a second "registered" line. One it takes fresh
    /// ([`Registered::Fresh`]) is the `info!` line: bluetoothd changed hands
    /// since the registration before, and nothing else says "registered" for
    /// the new one (#1710 item 2).
    ///
    /// Only after a registration bluetoothd took ([`Answer::Taken`]). One
    /// that met no owner is followed by a [`Self::Owed`] instead: a success
    /// then is the first registration with a bluetoothd that started in the
    /// meantime, and nothing else would say "registered" at `info!` for it
    /// (#1707 review, LOW-1).
    Repeat,
}

impl Pass {
    /// The pass that repeats a registration whose answer was `last`.
    fn repeating(last: Answer) -> Self {
        match last {
            Answer::Taken => Self::Repeat,
            Answer::NotTaken => Self::Owed,
        }
    }
}

/// How a registration ended ([`register_until_accepted`]), which decides
/// how a repeat of it is logged ([`Pass::repeating`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// bluetoothd took the agent.
    Taken,
    /// It did not: bluetoothd is not running (the bus answered that nothing
    /// owns `org.bluez`, or a retry's question found no owner). The ramp
    /// giving up would end here too, but it is unbounded.
    NotTaken,
}

/// How bluetoothd answered a `RegisterAgent` it took
/// ([`register_agent_once`]), which decides how a repeat is logged
/// ([`log_registration`], #1710 item 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Registered {
    /// bluetoothd held no agent for this connection, and took this one.
    Fresh,
    /// bluetoothd already held this connection's agent, and answered
    /// `org.bluez.Error.AlreadyExists`, which counts as registered.
    Held,
}

/// Register the agent, retrying a failure on `policy` while bluetoothd is
/// running (#1551). Returns once bluetoothd took it ([`Answer::Taken`]), or
/// once it is not running any more ([`Answer::NotTaken`]): its return is
/// an [`AgentWake::Register`].
///
/// Until #1551 a failed registration was one `warn!` and nothing more, and
/// bluetoothd had no agent until it next changed hands. The ramp is the iwd
/// watcher's and the `NetworkManager` agent's (`REGISTER_RETRY`): unbounded
/// attempts, a bounded delay. A refusal that persists is one `warn!`, then
/// `debug!` ([`retry::FailureLatch`]). Each retry first asks the bus whether
/// bluetoothd is running (`has_owner`), never bluetoothd itself, so a retry
/// never starts one that was stopped.
///
/// The bus's own no-owner answer ([`BusError::is_no_owner`](hytte_bus::BusError::is_no_owner))
/// ends the registration at once, without a `warn!`, a wait or a retry
/// (#1652), as the iwd watcher's registration does (#1657 review). Every
/// registration is sent `no_auto_start()` ([`register_agent_once`]), so that
/// answer means bluetoothd is not running: there is nothing to retry until
/// it starts, and its `NameOwnerChanged` is what registers then (or
/// [`agent_loop`]'s repeat, for a registration that went out before the bus
/// had the owner rule, #1680, and its re-check while the bus does not have
/// it, [`RULE_RECHECK`]). Until #1652
/// the registration was sent plain. Its first attempt asks no `has_owner`
/// (the attempt after a reconnect of the shell's own connection among them),
/// so on a bus where bluetoothd had no owner that attempt started it.
async fn register_until_accepted<R, RF, H, HF>(
    register: &R,
    has_owner: &H,
    policy: retry::Policy,
    pass: Pass,
) -> Answer
where
    R: Fn() -> RF,
    RF: Future<Output = Result<Registered, hytte_bus::BusError>>,
    H: Fn() -> HF,
    HF: Future<Output = Result<bool, hytte_bus::BusError>>,
{
    let mut latch = retry::FailureLatch::new();
    // 1-based, and counts the attempt that produced the outcome being
    // weighed, per `retry::Policy::step`.
    let mut attempt: u32 = 1;
    loop {
        let outcome = match register().await {
            Err(e) if e.is_no_owner() => {
                tracing::debug!(
                    attempt,
                    "bluetooth agent: bluetoothd is not running; waiting for it to start"
                );
                return Answer::NotTaken;
            }
            other => other,
        };
        let verdict = policy.step(&outcome, attempt);
        log_registration(
            &outcome,
            latch.record(outcome.is_ok()),
            attempt,
            verdict,
            pass,
        );
        match verdict {
            retry::Step::Retry { after } => {
                tokio::time::sleep(after).await;
                if matches!(has_owner().await, Ok(false)) {
                    tracing::debug!(
                        "bluetooth agent: bluetoothd is not running; waiting for it to return"
                    );
                    return Answer::NotTaken;
                }
                attempt = attempt.saturating_add(1);
            }
            retry::Step::Proceed => return Answer::Taken,
            // Unreachable under the unbounded ramp.
            retry::Step::GiveUp => return Answer::NotTaken,
        }
    }
}

/// What one registration attempt is worth saying, given the ones before it.
/// The iwd watcher's `log_registration` is the same cadence for its agent.
fn log_registration(
    outcome: &Result<Registered, hytte_bus::BusError>,
    report: retry::Report,
    attempt: u32,
    verdict: retry::Step,
    pass: Pass,
) {
    let error = outcome
        .as_ref()
        .err()
        .map_or_else(String::new, ToString::to_string);
    let retry_in_secs = match verdict {
        retry::Step::Retry { after } => after.as_secs_f64(),
        retry::Step::Proceed | retry::Step::GiveUp => 0.0,
    };
    match report {
        retry::Report::Quiet => match (pass, outcome) {
            // A repeat once the owner rule is in, or a re-check while it is
            // not ([`agent_loop`]), that bluetoothd already held; a re-check
            // is announced by its own `debug!` line first.
            (Pass::Repeat, Ok(Registered::Held)) => {
                tracing::debug!("bluetooth pairing agent registered again");
            }
            // Owed, or a repeat a bluetoothd took fresh: one that took over
            // since the registration before, whose first this is (#1710
            // item 2). Until then a repeat was a `debug!` whatever the
            // answer, so that bluetoothd got no "registered" line at all.
            (Pass::Owed | Pass::Repeat, _) => tracing::info!("bluetooth pairing agent registered"),
        },
        retry::Report::Recovered => tracing::info!(
            failed_attempts = attempt.saturating_sub(1),
            "bluetooth pairing agent registered after earlier attempts failed"
        ),
        // Until #1707's review this also said "and again whenever it changes
        // hands". The agent learns of a new bluetoothd from the owner rule,
        // or from the re-check while the rule is out ([`RULE_RECHECK`]), so
        // the line says only what this registration does.
        retry::Report::Opened => tracing::warn!(
            attempt,
            retry_in_secs,
            %error,
            "bluetooth agent registration failed — bluetoothd cannot ask this shell to \
             confirm a pairing until it succeeds. Retrying with backoff while bluetoothd \
             runs; this line does not repeat while the failure does"
        ),
        retry::Report::Repeating => tracing::debug!(
            attempt,
            retry_in_secs,
            %error,
            "bluetooth agent registration still failing"
        ),
    }
}

/// Register the pairing agent with bluetoothd once: `RegisterAgent`, then
/// `RequestDefaultAgent`.
///
/// bluetoothd's `AlreadyExists` for `RegisterAgent` counts as registered: it
/// keys agents by the caller's unique name and answers that only when this
/// connection already has one (`register_agent`, `src/agent.c`), which is what
/// a re-registration after a `Lagged` hole meets when nothing was lost.
/// `RequestDefaultAgent` still follows, so the agent is the default either way.
/// The answer says which it was ([`Registered`]), so a repeat bluetoothd
/// takes fresh can be told from one it already held (#1710 item 2).
///
/// Both calls are sent with `no_auto_start()` (#1652). The shell registers on
/// its own, never because the user asked: at start-up, on bluetoothd's new
/// owner, after a hole in the owner stream (a reconnect of the shell's own
/// connection among them) and on the retry ramp. A plain call to `org.bluez`
/// with no owner D-Bus-activates `bluetooth.service`, so any of those could
/// bring back a bluetoothd the user had stopped. With the flag the bus
/// answers `NameHasNoOwner` instead, which ends the registration
/// ([`register_until_accepted`]). That holds for `RequestDefaultAgent` too:
/// bluetoothd can exit between the two calls.
async fn register_agent_once() -> Result<Registered, hytte_bus::BusError> {
    let agent_op = zbus::ObjectPath::try_from(AGENT_PATH)
        .map_err(|e| hytte_bus::BusError::Permanent {
            reason: format!("bad agent path: {e}"),
            dbus_name: None,
        })?
        .to_owned();

    // RegisterAgent — capability "DisplayYesNo": we can show a code and
    // accept yes/no, which is what RequestConfirmation needs.
    let registered = match hytte_bus::call(BusKind::System, "org.bluez")
        .at_path("/org/bluez")
        .iface("org.bluez.AgentManager1")
        .method("RegisterAgent")
        .no_auto_start()
        .args((agent_op.clone(), "DisplayYesNo".to_string()))
        .send::<()>()
        .await
    {
        Ok(()) => Registered::Fresh,
        Err(e) if super::is_already_exists(&e) => {
            tracing::debug!("bluetoothd already holds this connection's agent");
            Registered::Held
        }
        Err(e) => return Err(e),
    };

    // RequestDefaultAgent — make us the system-wide default. Without this
    // BlueZ may use whichever Agent it sees first, including stale ones
    // from a previous trollshell run if any.
    hytte_bus::call(BusKind::System, "org.bluez")
        .at_path("/org/bluez")
        .iface("org.bluez.AgentManager1")
        .method("RequestDefaultAgent")
        .no_auto_start()
        .args((agent_op,))
        .send::<()>()
        .await?;
    Ok(registered)
}

#[cfg(test)]
mod tests {
    use super::{
        AgentReply, PairPrompt, PromptKind, ReplySlot, answer_in, await_reply_in, cancel_in,
        clear_banner_if,
    };
    use futures_signals::signal::{Mutable, Signal};
    use futures_util::FutureExt;
    use std::sync::Arc;
    use tokio::sync::Mutex as AsyncMutex;

    type Pending = Arc<ReplySlot>;

    fn prompt(id: u64) -> PairPrompt {
        PairPrompt {
            id,
            device_path: "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF".to_owned(),
            alias: "Keyboard".to_owned(),
            address: "AA:BB:CC:DD:EE:FF".to_owned(),
            passkey: Some(123_456),
            kind: PromptKind::ConfirmPasskey,
            service: None,
        }
    }

    /// The id of the prompt on the banner, if any.
    fn shown(banner: &Mutable<Option<PairPrompt>>) -> Option<u64> {
        banner.lock_ref().as_ref().map(|p| p.id)
    }

    /// The user answers prompt `id`, the way `send_reply` does.
    async fn answer(pending: &Pending, id: u64, reply: AgentReply) {
        answer_in(pending, id, reply).await;
    }

    /// Cancel(A), then Request(B), then A's task finally runs. A's late wake
    /// must leave B's banner up.
    ///
    /// The interleaving is forced, not hoped for. On a current-thread runtime,
    /// A cannot run between the cancel that wakes it and B being polled by
    /// hand, so B has installed itself and raised its banner before A clears
    /// anything.
    ///
    /// **Falsification:** clear the banner unconditionally once `rx` resolves
    /// (the pre-fix `clear_prompt()`) and the "A's late wake" assertion fails.
    #[tokio::test(flavor = "current_thread")]
    async fn a_late_wake_of_a_cancelled_request_leaves_the_newer_banner_up() {
        let pending: Pending = Arc::new(AsyncMutex::new(None));
        let banner: Mutable<Option<PairPrompt>> = Mutable::new(None);

        let a = tokio::spawn({
            let pending = pending.clone();
            let banner = banner.clone();
            async move { await_reply_in(&pending, &banner, prompt(1)).await }
        });
        while shown(&banner) != Some(1) {
            tokio::task::yield_now().await;
        }

        // Cancel(A). A is now runnable but has not run.
        cancel_in(&pending).await;

        // Request(B) lands first: one poll by hand installs it and raises its
        // banner, with no await point where A could be scheduled.
        let mut b = std::pin::pin!(await_reply_in(&pending, &banner, prompt(2)));
        assert!(b.as_mut().now_or_never().is_none(), "B waits on the user");
        assert_eq!(shown(&banner), Some(2), "B's banner is up");

        // A finally runs.
        let a_reply = a.await.expect("request A panicked");
        assert!(matches!(a_reply, AgentReply::Reject));
        assert_eq!(
            shown(&banner),
            Some(2),
            "A's late wake must not take down B's banner"
        );

        // B is answered: its own banner goes.
        answer(&pending, 2, AgentReply::Confirm).await;
        assert!(matches!(b.await, AgentReply::Confirm));
        assert_eq!(shown(&banner), None, "B takes its own banner down");
    }

    /// Answering a request takes its banner down: the ordinary path is
    /// unchanged by the id check.
    #[tokio::test(flavor = "current_thread")]
    async fn an_answered_request_takes_its_own_banner_down() {
        let pending: Pending = Arc::new(AsyncMutex::new(None));
        let banner: Mutable<Option<PairPrompt>> = Mutable::new(None);

        let mut a = std::pin::pin!(await_reply_in(&pending, &banner, prompt(7)));
        assert!(a.as_mut().now_or_never().is_none());
        assert_eq!(shown(&banner), Some(7));

        answer(&pending, 7, AgentReply::Confirm).await;
        assert!(matches!(a.await, AgentReply::Confirm));
        assert_eq!(shown(&banner), None);
    }

    /// A request whose future is dropped mid-wait still takes its banner
    /// down, so no prompt is left on screen with nothing behind it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_dropped_request_takes_its_own_banner_down() {
        let pending: Pending = Arc::new(AsyncMutex::new(None));
        let banner: Mutable<Option<PairPrompt>> = Mutable::new(None);

        let mut a = Box::pin(await_reply_in(&pending, &banner, prompt(3)));
        assert!(a.as_mut().now_or_never().is_none());
        assert_eq!(shown(&banner), Some(3));

        drop(a);
        assert_eq!(shown(&banner), None);
    }

    /// A request whose future is dropped before anyone answers it frees the
    /// reply slot, so the next request is not refused.
    ///
    /// Before #1551 only the banner was cleaned up on that path. The dropped
    /// request's sender stayed in the slot, and every later request took it
    /// for a pairing in flight and answered `Reject` without raising a prompt.
    ///
    /// **Falsification:** remove the slot clear from `OwnBanner::drop` and the
    /// "frees the slot" assertion fails.
    #[tokio::test(flavor = "current_thread")]
    async fn a_dropped_request_frees_the_reply_slot() {
        let pending: Pending = Arc::new(AsyncMutex::new(None));
        let banner: Mutable<Option<PairPrompt>> = Mutable::new(None);

        let mut a = Box::pin(await_reply_in(&pending, &banner, prompt(1)));
        assert!(a.as_mut().now_or_never().is_none());
        assert!(pending.lock().await.is_some(), "A's sender is in the slot");

        drop(a);
        assert!(pending.lock().await.is_none(), "dropping A frees the slot");

        let mut b = std::pin::pin!(await_reply_in(&pending, &banner, prompt(2)));
        assert!(
            b.as_mut().now_or_never().is_none(),
            "B waits on the user instead of being refused"
        );
        assert_eq!(shown(&banner), Some(2));
        answer(&pending, 2, AgentReply::Confirm).await;
        assert!(matches!(b.await, AgentReply::Confirm));
    }

    /// The backstop for a drop that could not take the lock: a sender left in
    /// the slot whose request is gone does not refuse the next request.
    ///
    /// **Falsification:** make `await_reply_in` refuse whenever the slot holds
    /// any sender (the pre-#1551 `guard.is_some()`) and B is refused.
    #[tokio::test(flavor = "current_thread")]
    async fn a_dead_sender_left_in_the_slot_does_not_refuse_the_next_request() {
        let pending: Pending = Arc::new(AsyncMutex::new(None));
        let banner: Mutable<Option<PairPrompt>> = Mutable::new(None);

        let mut a = Box::pin(await_reply_in(&pending, &banner, prompt(1)));
        assert!(a.as_mut().now_or_never().is_none());
        {
            // Someone holds the lock while A is dropped, so A's guard cannot
            // free the slot.
            let held = pending.try_lock().expect("the slot is not locked");
            drop(a);
            assert!(
                held.as_ref().is_some_and(|waiting| waiting.tx.is_closed()),
                "A's sender is still in the slot, and closed"
            );
        }

        let mut b = std::pin::pin!(await_reply_in(&pending, &banner, prompt(2)));
        assert!(
            b.as_mut().now_or_never().is_none(),
            "B waits on the user instead of being refused"
        );
        assert_eq!(shown(&banner), Some(2));
        answer(&pending, 2, AgentReply::Confirm).await;
        assert!(matches!(b.await, AgentReply::Confirm));
    }

    /// While a request is waiting on the user, a second one is still refused:
    /// the backstop above only skips a sender nobody is waiting on.
    ///
    /// **Falsification:** let `await_reply_in` take the slot whatever it holds
    /// and B replaces A instead of being refused.
    #[tokio::test(flavor = "current_thread")]
    async fn a_waiting_request_still_refuses_a_second() {
        let pending: Pending = Arc::new(AsyncMutex::new(None));
        let banner: Mutable<Option<PairPrompt>> = Mutable::new(None);

        let mut a = std::pin::pin!(await_reply_in(&pending, &banner, prompt(1)));
        assert!(a.as_mut().now_or_never().is_none());

        let b = await_reply_in(&pending, &banner, prompt(2)).now_or_never();
        assert!(
            matches!(b, Some(AgentReply::Reject)),
            "B is refused at once, got {b:?}"
        );
        assert_eq!(shown(&banner), Some(1), "A's banner stays up");

        answer(&pending, 1, AgentReply::Confirm).await;
        assert!(
            matches!(a.await, AgentReply::Confirm),
            "A is still answerable"
        );
    }

    /// A request answered and then dropped before its task ran leaves the
    /// next request's sender in the slot: the drop frees only a sender
    /// nobody is waiting on.
    ///
    /// **Falsification:** make `OwnBanner::drop` clear the slot whatever it
    /// holds and B's sender is gone, so B can never be answered.
    #[tokio::test(flavor = "current_thread")]
    async fn dropping_an_answered_request_leaves_the_newer_sender() {
        let pending: Pending = Arc::new(AsyncMutex::new(None));
        let banner: Mutable<Option<PairPrompt>> = Mutable::new(None);

        let mut a = Box::pin(await_reply_in(&pending, &banner, prompt(1)));
        assert!(a.as_mut().now_or_never().is_none());
        answer(&pending, 1, AgentReply::Reject).await;

        let mut b = std::pin::pin!(await_reply_in(&pending, &banner, prompt(2)));
        assert!(b.as_mut().now_or_never().is_none());

        drop(a);
        assert!(
            pending.lock().await.is_some(),
            "B's sender must stay in the slot"
        );
        assert_eq!(shown(&banner), Some(2), "B's banner stays up");
        answer(&pending, 2, AgentReply::Confirm).await;
        assert!(matches!(b.await, AgentReply::Confirm));
    }

    /// A Confirm clicked on A's banner never confirms B (#1551).
    ///
    /// bluetoothd cancels A, B installs itself and raises its banner, and
    /// only then is the click the user made on A's banner applied. That click
    /// is for a prompt that is no longer waiting, so it decides nothing: B
    /// keeps waiting on its own prompt, and only an answer for B's id
    /// reaches it.
    ///
    /// **Falsification:** let `answer_in` take whatever request is waiting
    /// (the pre-#1551 `send_reply`) and B is confirmed by A's click, a
    /// pairing for a code the user never saw.
    #[tokio::test(flavor = "current_thread")]
    async fn a_reply_for_a_cancelled_prompt_does_not_answer_the_next_request() {
        let pending: Pending = Arc::new(AsyncMutex::new(None));
        let banner: Mutable<Option<PairPrompt>> = Mutable::new(None);

        let mut a = Box::pin(await_reply_in(&pending, &banner, prompt(1)));
        assert!(a.as_mut().now_or_never().is_none());
        // bluetoothd's Cancel for A.
        cancel_in(&pending).await;

        let mut b = std::pin::pin!(await_reply_in(&pending, &banner, prompt(2)));
        assert!(b.as_mut().now_or_never().is_none());
        assert_eq!(shown(&banner), Some(2), "B's banner is up");

        // The click was on A's banner.
        answer(&pending, 1, AgentReply::Confirm).await;
        assert!(
            b.as_mut().now_or_never().is_none(),
            "A's answer must not reach B"
        );
        assert!(
            pending.lock().await.is_some(),
            "B is still waiting on its own prompt"
        );
        assert_eq!(shown(&banner), Some(2), "B's banner stays up");

        answer(&pending, 2, AgentReply::Reject).await;
        assert!(matches!(b.await, AgentReply::Reject));
        assert!(matches!(a.await, AgentReply::Reject), "A was cancelled");
    }

    /// An answer for a prompt nobody is waiting on any more (already
    /// answered, say, by a double click) changes nothing, and the next request
    /// installs as usual.
    #[tokio::test(flavor = "current_thread")]
    async fn a_reply_with_nothing_waiting_is_dropped() {
        let pending: Pending = Arc::new(AsyncMutex::new(None));
        let banner: Mutable<Option<PairPrompt>> = Mutable::new(None);

        let mut a = std::pin::pin!(await_reply_in(&pending, &banner, prompt(1)));
        assert!(a.as_mut().now_or_never().is_none());
        answer(&pending, 1, AgentReply::Confirm).await;
        answer(&pending, 1, AgentReply::Reject).await;
        assert!(
            matches!(a.await, AgentReply::Confirm),
            "the first answer stands"
        );
        assert!(pending.lock().await.is_none(), "nothing is waiting");

        let mut b = std::pin::pin!(await_reply_in(&pending, &banner, prompt(2)));
        assert!(b.as_mut().now_or_never().is_none(), "B is not refused");
        answer(&pending, 2, AgentReply::Confirm).await;
        assert!(matches!(b.await, AgentReply::Confirm));
    }

    /// The check itself. Clearing for an id that is not on the banner leaves
    /// the banner as it is, and notifies no subscriber: a spurious
    /// notification would rebuild the banner and lose a half-typed PIN.
    #[test]
    fn clearing_another_requests_id_leaves_the_banner_alone() {
        let banner: Mutable<Option<PairPrompt>> = Mutable::new(Some(prompt(2)));
        let mut changes = Box::pin(banner.signal_ref(|p| p.as_ref().map(|p| p.id)));
        let mut cx = std::task::Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(
            changes.as_mut().poll_change(&mut cx).is_ready(),
            "a fresh subscriber sees the current value"
        );

        clear_banner_if(&banner, 1);
        assert_eq!(shown(&banner), Some(2));
        assert!(
            changes.as_mut().poll_change(&mut cx).is_pending(),
            "another request's id must not notify subscribers"
        );

        clear_banner_if(&banner, 2);
        assert_eq!(shown(&banner), None);
        clear_banner_if(&banner, 2);
        assert_eq!(shown(&banner), None, "clearing an empty banner is a no-op");
    }
}

/// `AuthorizeService` (#1491): what it asks, how the answer maps to the
/// reply bluetoothd gets, and what the prompt calls each service; and what
/// answering a pairing prompt does to the device's trust (#1603 review,
/// MED-1). Hermetic: the agent is driven past its caller check (which the
/// system tests cover), with its own banner, reply slot and a recording
/// device bus.
#[cfg(test)]
mod authorize_service_tests {
    use super::{
        AgentError, AgentReply, PairAgent, PairPrompt, PromptKind, ReplySlot, address_from_path,
        allow_or_reject, answer_in, cancel_in, service_label, service_name,
    };
    use crate::bluetooth::trust::fake::{Call, FakeBus};
    use crate::bluetooth::trust::{PAIRING_WINDOW, Pairings, Shown, pair_then_trust};
    use crate::bluetooth::{BluetoothShared, PairOutcome, pair_from_shell};
    use futures_signals::signal::Mutable;
    use futures_util::FutureExt;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Mutex as AsyncMutex;
    use tokio::sync::Notify;
    use zbus::OwnedObjectPath;

    /// What bluetoothd sends for an incoming A2DP stream
    /// (`ADVANCED_AUDIO_UUID`).
    const A2DP: &str = "0000110d-0000-1000-8000-00805f9b34fb";

    /// The unique name of the bluetoothd whose request is being answered, as
    /// the caller check hands it on.
    const BLUETOOTHD: &str = ":1.42";

    /// An agent with its own slots and a recording device bus. Its caller
    /// check is never run here.
    struct Fixture {
        agent: PairAgent,
        pending: Arc<ReplySlot>,
        banner: Mutable<Option<PairPrompt>>,
        devices: Arc<FakeBus>,
        pairings: Pairings,
    }

    fn fixture() -> Fixture {
        let pending: Arc<ReplySlot> = Arc::new(AsyncMutex::new(None));
        let banner = Mutable::new(None);
        let devices = Arc::new(FakeBus::new());
        let pairings = Pairings::default();
        let agent = PairAgent::new(
            pending.clone(),
            banner.clone(),
            devices.clone(),
            pairings.clone(),
        );
        Fixture {
            agent,
            pending,
            banner,
            devices,
            pairings,
        }
    }

    /// [`fixture`] without the device bus.
    fn agent() -> (PairAgent, Arc<ReplySlot>, Mutable<Option<PairPrompt>>) {
        let f = fixture();
        (f.agent, f.pending, f.banner)
    }

    fn device() -> OwnedObjectPath {
        OwnedObjectPath::try_from("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF").expect("object path")
    }

    /// The reply bluetoothd gets for `result`, by D-Bus error name.
    fn reply_name(result: &Result<(), AgentError>) -> Option<String> {
        use zbus::DBusError as _;
        result.as_ref().err().map(|e| e.name().to_string())
    }

    /// `AuthorizeService` asks: the banner shows who wants what, and nothing
    /// is answered until the user does. Allow admits the service.
    ///
    /// **Falsification:** answer `Ok(())` without asking (the old
    /// auto-accept) and the "waits on the user" assertion fails.
    #[tokio::test(flavor = "current_thread")]
    async fn it_asks_the_user_and_allow_admits_the_service() {
        let (agent, pending, banner) = agent();
        let device = device();
        let mut asking = std::pin::pin!(agent.authorize_service_for(BLUETOOTHD, &device, A2DP));
        assert!(
            asking.as_mut().now_or_never().is_none(),
            "AuthorizeService waits on the user"
        );

        let shown = banner.get_cloned().expect("a prompt is raised");
        assert_eq!(shown.kind, PromptKind::AuthorizeService);
        assert_eq!(shown.service.as_deref(), Some("audio streaming (A2DP)"));
        assert_eq!(shown.device_path, device.as_str());
        assert_eq!(
            shown.address, "AA:BB:CC:DD:EE:FF",
            "read off the path when the snapshot has none"
        );
        assert_eq!(shown.passkey, None);

        answer_in(&pending, shown.id, AgentReply::Confirm).await;
        assert!(asking.await.is_ok(), "Allow admits the service");
        assert!(banner.get_cloned().is_none(), "the prompt comes down");
    }

    /// Deny is `org.bluez.Error.Rejected`.
    #[tokio::test(flavor = "current_thread")]
    async fn deny_rejects_the_service() {
        let (agent, pending, banner) = agent();
        let device = device();
        let mut asking = std::pin::pin!(agent.authorize_service_for(BLUETOOTHD, &device, A2DP));
        assert!(asking.as_mut().now_or_never().is_none());
        let shown = banner.get_cloned().expect("a prompt is raised");

        answer_in(&pending, shown.id, AgentReply::Reject).await;
        assert_eq!(
            reply_name(&asking.await).as_deref(),
            Some("org.bluez.Error.Rejected")
        );
    }

    /// A `Cancel` — bluetoothd's own once its 60 s are up, or the watcher's
    /// cleanup after bluetoothd went away — is a rejection, not a default
    /// yes.
    #[tokio::test(flavor = "current_thread")]
    async fn a_cancel_or_timeout_rejects_the_service() {
        let (agent, pending, _banner) = agent();
        let device = device();
        let mut asking = std::pin::pin!(agent.authorize_service_for(BLUETOOTHD, &device, A2DP));
        assert!(asking.as_mut().now_or_never().is_none());

        cancel_in(&pending).await;
        assert_eq!(
            reply_name(&asking.await).as_deref(),
            Some("org.bluez.Error.Rejected")
        );
    }

    /// Allowing a service saves nothing: the device is not made trusted.
    #[tokio::test(flavor = "current_thread")]
    async fn allowing_a_service_does_not_trust_the_device() {
        let f = fixture();
        let device = device();
        let mut asking = std::pin::pin!(f.agent.authorize_service_for(BLUETOOTHD, &device, A2DP));
        assert!(asking.as_mut().now_or_never().is_none());
        let shown = f.banner.get_cloned().expect("a prompt is raised");
        answer_in(&f.pending, shown.id, AgentReply::Confirm).await;
        assert!(asking.await.is_ok());
        assert!(f.devices.calls().is_empty(), "{:?}", f.devices.calls());
    }

    /// Drive one pairing prompt of `kind` on a fresh agent, answer it with
    /// `accept`, and return whether bluetoothd got `Ok`, every device-bus call
    /// made by the time it did, and whether the device was in progress then.
    async fn answer_pairing(kind: PromptKind, accept: bool) -> (bool, Vec<Call>, bool) {
        let f = fixture();
        let device = device();
        let mut asking: std::pin::Pin<Box<dyn std::future::Future<Output = bool> + '_>> = match kind
        {
            PromptKind::ConfirmPasskey => {
                Box::pin(async { f.agent.confirmation_for(&device, 123_456).await.is_ok() })
            }
            PromptKind::Authorize => {
                Box::pin(async { f.agent.authorization_for(&device).await.is_ok() })
            }
            PromptKind::EnterPinCode => {
                Box::pin(async { f.agent.pin_code_for(&device).await.is_ok() })
            }
            PromptKind::EnterPasskey => {
                Box::pin(async { f.agent.passkey_for(&device).await.is_ok() })
            }
            PromptKind::AuthorizeService => unreachable!("not a pairing prompt"),
        };
        assert!(asking.as_mut().now_or_never().is_none(), "{kind:?} waits");
        let shown = f.banner.get_cloned().expect("a prompt is raised");
        assert_eq!(shown.kind, kind);
        let reply = match (accept, kind) {
            (false, _) => AgentReply::Reject,
            (true, PromptKind::EnterPinCode) => AgentReply::Pin("0000".to_owned()),
            (true, PromptKind::EnterPasskey) => AgentReply::Passkey(123_456),
            (true, _) => AgentReply::Confirm,
        };
        answer_in(&f.pending, shown.id, reply).await;
        let ok = asking.await;
        (ok, f.devices.calls(), f.pairings.contains(device.as_str()))
    }

    const PAIRING_PROMPTS: [PromptKind; 4] = [
        PromptKind::ConfirmPasskey,
        PromptKind::Authorize,
        PromptKind::EnterPinCode,
        PromptKind::EnterPasskey,
    ];

    /// Accepting a pairing the device started puts it in progress by the
    /// time bluetoothd has its reply, for every kind of pairing prompt, and
    /// sets nothing in bluetoothd yet: `Trusted` waits for the pairing to
    /// succeed (#1603 review, MED-A).
    ///
    /// **Falsification:** drop the `accepted` call from
    /// `in_progress_if_accepted` and the device is not in progress; trust it
    /// at once (the previous design) and a `SetTrusted(true)` shows up.
    #[tokio::test(flavor = "current_thread")]
    async fn accepting_a_pairing_puts_it_in_progress_and_trusts_nothing_yet() {
        for kind in PAIRING_PROMPTS {
            let (ok, calls, in_progress) = answer_pairing(kind, true).await;
            assert!(ok, "{kind:?} accepted");
            assert!(in_progress, "{kind:?}: in progress by the reply");
            assert!(calls.is_empty(), "{kind:?}: {calls:?}");
        }
    }

    /// A rejected pairing prompt never enters the set and sets nothing.
    ///
    /// **Falsification:** put the device in progress on any answer
    /// (`in_progress_if_accepted` ignoring `result`) and this fails.
    #[tokio::test(flavor = "current_thread")]
    async fn a_rejected_pairing_never_enters_the_set() {
        for kind in PAIRING_PROMPTS {
            let (ok, calls, in_progress) = answer_pairing(kind, false).await;
            assert!(!ok, "{kind:?} rejected");
            assert!(!in_progress, "{kind:?}: entered the set");
            assert!(calls.is_empty(), "{kind:?}: {calls:?}");
        }
    }

    /// While a device is being paired, its `AuthorizeService` is allowed at
    /// once, with no prompt and nothing set.
    ///
    /// **Falsification:** drop the in-progress check from
    /// `authorize_service_for` and the request raises a prompt and waits.
    #[tokio::test(flavor = "current_thread")]
    async fn a_service_request_during_a_pairing_is_allowed_without_a_prompt() {
        let f = fixture();
        let device = device();
        f.pairings.begin_pair(device.as_str());
        let answered = f
            .agent
            .authorize_service_for(BLUETOOTHD, &device, A2DP)
            .now_or_never();
        assert!(
            matches!(answered, Some(Ok(()))),
            "allowed at once, got {answered:?}"
        );
        assert!(f.banner.get_cloned().is_none(), "no prompt");
        assert!(f.devices.calls().is_empty(), "nothing set");
    }

    /// LOW-2 (#1611): the set misses a device whose pairing has just
    /// succeeded, and bluetoothd already has it trusted. No prompt.
    ///
    /// This is the review's sequence: bluetoothd sends `AuthorizeService`,
    /// then applies the shell's `Set Trusted` and answers it, and the shell
    /// takes the device out of the set, all while the request is still in
    /// the caller check. So by the time it reaches the set, the device is out.
    ///
    /// **Falsification:** drop the read of bluetoothd's `Trusted` from
    /// `authorize_service_for` (prompt on every set miss) and the request
    /// raises a prompt and waits; address the read to `org.bluez` instead of
    /// the caller's unique name (#1614 review, LOW-1) and the read's
    /// destination is wrong.
    #[tokio::test(flavor = "current_thread")]
    async fn a_device_trusted_since_bluetoothd_asked_is_allowed_without_a_prompt() {
        let f = fixture();
        let device = device();
        let outcome = pair_then_trust(&*f.devices, &f.pairings, device.as_str()).await;
        assert!(matches!(outcome, PairOutcome::Paired));
        assert!(
            !f.pairings.contains(device.as_str()),
            "the set misses: the pairing has ended"
        );

        let answered = f
            .agent
            .authorize_service_for(BLUETOOTHD, &device, A2DP)
            .now_or_never();
        assert!(
            matches!(answered, Some(Ok(()))),
            "allowed at once, got {answered:?}"
        );
        assert!(f.banner.get_cloned().is_none(), "no prompt");
        assert_eq!(
            f.devices.trusted_reads(),
            vec![BLUETOOTHD],
            "the bluetoothd that asked was asked once, by its unique name"
        );
        assert_eq!(
            f.devices.calls(),
            vec![Call::Pair, Call::SetTrusted(true), Call::Connect],
            "the request itself set nothing"
        );
    }

    /// A read of bluetoothd's `Trusted` that fails asks the user, as a miss
    /// did before the read existed: an unreadable device is not a trusted
    /// one.
    ///
    /// **Falsification:** take a failed read for "trusted" and the request
    /// is allowed without asking.
    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_trust_read_still_asks() {
        let f = fixture();
        f.devices.set_live_trusted(None);
        let device = device();
        let mut asking = std::pin::pin!(f.agent.authorize_service_for(BLUETOOTHD, &device, A2DP));
        assert!(
            asking.as_mut().now_or_never().is_none(),
            "the request asks the user"
        );
        let shown = f.banner.get_cloned().expect("a prompt is raised");
        assert_eq!(shown.kind, PromptKind::AuthorizeService);
        assert_eq!(f.devices.trusted_reads(), vec![BLUETOOTHD]);
        answer_in(&f.pending, shown.id, AgentReply::Reject).await;
        assert!(asking.await.is_err());
    }

    /// LOW-1 (#1611): a device the shell's `Pair` puts in the set is one the
    /// agent built beside that state finds there. While the shell pairs it,
    /// bluetoothd's service request for it is allowed with no prompt.
    ///
    /// **Falsification:** give either side its own set, the review's two
    /// mutations, and the request misses the set and raises a prompt:
    /// - Q2: `pair_from_shell` pairs in `Pairings::default()` instead of
    ///   `shared.pairings`;
    /// - Q3: `BluetoothShared::with_agent` builds the agent with
    ///   `Pairings::default()` instead of `shared.pairings.clone()`.
    #[tokio::test(flavor = "current_thread")]
    async fn the_shells_pair_and_the_agent_share_one_pairing_set() {
        let bus = FakeBus::new();
        let gate = Arc::new(Notify::new());
        *bus.pair_gate.lock().unwrap() = Some(gate.clone());
        let bus = Arc::new(bus);
        let (shared, agent) = BluetoothShared::with_agent(bus.clone());
        let shared = Arc::new(shared);
        let device = device();

        let pairing = tokio::spawn({
            let shared = shared.clone();
            let bus = bus.clone();
            let path = device.as_str().to_owned();
            async move { pair_from_shell(&shared, &*bus, &path).await }
        });
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        assert_eq!(bus.calls(), vec![Call::Pair], "the shell's Pair is running");

        let answered = agent
            .authorize_service_for(BLUETOOTHD, &device, A2DP)
            .now_or_never();
        assert!(
            matches!(answered, Some(Ok(()))),
            "a request during the shell's Pair is allowed at once, got {answered:?}"
        );
        assert!(shared.pair_prompt.get_cloned().is_none(), "no prompt");

        gate.notify_one();
        pairing.await.expect("pairing task");
        assert_eq!(
            bus.calls(),
            vec![Call::Pair, Call::SetTrusted(true), Call::Connect]
        );
        assert!(shared.action_error.get_cloned().is_none(), "no toast");
    }

    /// The agent built beside the shared state raises its prompts on that
    /// state's banner, the one the UI shows, and is answered through its reply
    /// slot, the one the UI answers through.
    ///
    /// **Falsification:** build the agent in `with_agent` with a banner or a
    /// reply slot of its own and the prompt never reaches the shared state.
    #[tokio::test(flavor = "current_thread")]
    async fn the_agent_prompts_on_the_shared_banner_and_reply_slot() {
        let (shared, agent) = BluetoothShared::with_agent(Arc::new(FakeBus::new()));
        let device = device();
        let mut asking = std::pin::pin!(agent.authorize_service_for(BLUETOOTHD, &device, A2DP));
        assert!(asking.as_mut().now_or_never().is_none());
        let shown = shared
            .pair_prompt
            .get_cloned()
            .expect("the prompt is on the shared banner");
        answer_in(&shared.pending_response, shown.id, AgentReply::Confirm).await;
        let answered = asking.now_or_never();
        assert!(
            matches!(answered, Some(Ok(()))),
            "answered through the shared slot, got {answered:?}"
        );
    }

    /// A pairing the shell starts that fails reaches the toast through the
    /// state it paired in.
    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_shell_pairing_reaches_the_toast() {
        let bus = FakeBus::new();
        *bus.pair_reply.lock().unwrap() = Some(Err(hytte_bus::BusError::Permanent {
            reason: "AuthenticationFailed".to_owned(),
            dbus_name: Some("org.bluez.Error.AuthenticationFailed".to_owned()),
        }));
        let bus = Arc::new(bus);
        let (shared, _agent) = BluetoothShared::with_agent(bus.clone());
        pair_from_shell(&shared, &*bus, device().as_str()).await;
        let toast = shared.action_error.get_cloned().expect("a toast");
        assert!(toast.message.starts_with("Couldn't pair: "), "{toast:?}");
        assert!(!shared.pairings.contains(device().as_str()));
    }

    /// Once an accepted pairing's window has passed without it completing,
    /// the device's service requests ask again.
    ///
    /// **Falsification:** let the in-progress entry outlive the window and
    /// the request is still allowed without a prompt.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn after_the_pairing_window_a_service_request_asks_again() {
        let f = fixture();
        let device = device();
        f.devices.show(Some(Shown::default()));
        let mut asking = std::pin::pin!(f.agent.confirmation_for(&device, 123_456));
        assert!(asking.as_mut().now_or_never().is_none());
        let shown = f.banner.get_cloned().expect("a prompt is raised");
        answer_in(&f.pending, shown.id, AgentReply::Confirm).await;
        assert!(asking.await.is_ok());
        assert!(f.pairings.contains(device.as_str()));

        tokio::time::sleep(PAIRING_WINDOW + Duration::from_secs(1)).await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!f.pairings.contains(device.as_str()), "the window passed");

        let mut asking = std::pin::pin!(f.agent.authorize_service_for(BLUETOOTHD, &device, A2DP));
        assert!(
            asking.as_mut().now_or_never().is_none(),
            "the request asks the user again"
        );
        assert_eq!(
            f.banner.get_cloned().map(|p| p.kind),
            Some(PromptKind::AuthorizeService)
        );
        assert!(f.devices.calls().is_empty(), "nothing was trusted");
    }

    /// The mapping itself: only an explicit yes is `Ok`.
    #[test]
    fn only_a_yes_is_allowed() {
        assert!(allow_or_reject(&AgentReply::Confirm, "no").is_ok());
        for reply in [
            AgentReply::Reject,
            AgentReply::Pin("0000".to_owned()),
            AgentReply::Passkey(1),
        ] {
            assert_eq!(
                reply_name(&allow_or_reject(&reply, "no")).as_deref(),
                Some("org.bluez.Error.Rejected"),
                "{reply:?} must reject"
            );
        }
    }

    /// The services a prompt names, by the UUID bluetoothd sends. The
    /// numbers are the SIG's assigned numbers; see `service_name`.
    #[test]
    fn common_services_have_readable_names() {
        let base = |short: &str| format!("0000{short}-0000-1000-8000-00805f9b34fb");
        let cases = [
            ("110a", "audio streaming (A2DP source)"),
            ("110b", "audio streaming (A2DP sink)"),
            ("110d", "audio streaming (A2DP)"),
            ("110c", "media controls (AVRCP)"),
            ("110e", "media controls (AVRCP)"),
            ("110f", "media controls (AVRCP)"),
            ("1108", "headset audio (HSP)"),
            ("1112", "headset audio (HSP)"),
            ("1131", "headset audio (HSP)"),
            ("111e", "hands-free calling (HFP)"),
            ("111f", "hands-free calling (HFP)"),
            ("1124", "keyboard and mouse input (HID)"),
            ("1812", "keyboard and mouse input (HID)"),
            ("000f", "network sharing (PAN)"),
            ("1115", "network sharing (PAN)"),
            ("1116", "network sharing (PAN)"),
            ("1117", "network sharing (PAN)"),
        ];
        for (short, name) in cases {
            assert_eq!(service_name(&base(short)), Some(name), "0x{short}");
        }
        assert_eq!(
            service_name("0000110B-0000-1000-8000-00805F9B34FB"),
            Some("audio streaming (A2DP sink)"),
            "UUIDs compare case-insensitively"
        );
    }

    /// The address comes out of a `BlueZ` device path, and nothing comes out
    /// of a path that does not end in one.
    #[test]
    fn the_address_is_read_off_the_device_path() {
        assert_eq!(
            address_from_path("/org/bluez/hci0/dev_0A_1b_2C_3d_4E_5f").as_deref(),
            Some("0A:1b:2C:3d:4E:5f")
        );
        for path in [
            "/org/bluez/hci0",
            "/org/bluez/hci0/dev_AA_BB_CC_DD_EE",
            "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/sep1",
            "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_GG",
            "",
        ] {
            assert_eq!(address_from_path(path), None, "{path:?}");
        }
    }

    /// Anything else is shown as the UUID bluetoothd sent.
    #[test]
    fn any_other_service_is_shown_as_its_uuid() {
        for uuid in [
            // Serial Port: assigned, but not one we name.
            "00001101-0000-1000-8000-00805f9b34fb",
            // A vendor's own 128-bit UUID.
            "d0611e78-bbb4-4591-a5f8-487910ae4366",
            // Not hex where the short number goes.
            "0000+10b-0000-1000-8000-00805f9b34fb",
            "",
        ] {
            assert_eq!(service_name(uuid), None, "{uuid:?}");
            assert_eq!(service_label(uuid), uuid);
        }
        assert_eq!(
            service_label("0000110b-0000-1000-8000-00805f9b34fb"),
            "audio streaming (A2DP sink)"
        );
    }
}

/// The registration loop (#1551): what wakes it, the retry, when the retry
/// stops, the start-up order against the owner rule (#1680), and the rule
/// going after it was in (#1710). All under paused time, with the
/// registration, the bus question, the owner rule and the owner stream
/// scripted.
#[cfg(test)]
mod registration_tests {
    use super::{
        AgentWake, Answer, Pass, RULE_RECHECK, Registered, agent_loop, agent_wake,
        register_until_accepted,
    };
    use crate::handshake::{Handshake, RuleWatch};
    use crate::retry;
    use hytte_bus::{BusError, SignalEvent, SignalItem};
    use hytte_config::test_support::Captured;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::time::Duration;

    /// A ramp of the shipped policy's shape with its own numbers, so tuning
    /// `REGISTER_RETRY` cannot redden these tests.
    const TEST_RAMP: retry::Policy = retry::Policy {
        max_attempts: None,
        initial: Duration::from_secs(1),
        max_backoff: Duration::from_secs(4),
    };

    /// An owner subscription whose match rule is already installed, and
    /// stays so.
    struct Installed;

    impl Handshake for Installed {
        fn subscribed(&self) -> impl Future<Output = ()> {
            std::future::ready(())
        }
    }

    impl RuleWatch for Installed {
        fn unsubscribed(&self) -> impl Future<Output = ()> {
            std::future::pending()
        }

        fn is_subscribed(&self) -> bool {
            true
        }
    }

    /// An owner subscription whose match rule is installed while the test
    /// holds the gate open (`true`), and not while it holds it shut: the
    /// same state `hytte-bus` publishes, read the same three ways. A test
    /// keeps the sender alive for as long as the loop runs, since a dropped
    /// one reads as installed to `subscribed()`.
    struct Gated(tokio::sync::watch::Receiver<bool>);

    impl Handshake for Gated {
        fn subscribed(&self) -> impl Future<Output = ()> {
            let mut installed = self.0.clone();
            async move {
                let _ = installed.wait_for(|installed| *installed).await;
            }
        }
    }

    impl RuleWatch for Gated {
        fn unsubscribed(&self) -> impl Future<Output = ()> {
            let mut installed = self.0.clone();
            async move {
                installed
                    .wait_for(|installed| !*installed)
                    .await
                    .expect("the test keeps the rule's sender alive");
            }
        }

        fn is_subscribed(&self) -> bool {
            *self.0.borrow()
        }
    }

    /// How many waits for the rule to go [`Counted`] lets a loop arm before
    /// it fails the test. A loop that waits on the rule as it should arms one
    /// per wait with the rule in, so the tests here arm a handful.
    const ARM_LIMIT: u32 = 100;

    /// [`Gated`], counting the waits for the rule to go (`unsubscribed()`)
    /// the loop arms, and failing the test past [`ARM_LIMIT`].
    ///
    /// The limit is what can see a busy loop at all. A loop that arms that
    /// wait while the rule is out has it resolve at once, on every pass, for
    /// the whole outage (#1710; `hytte-bus`'s "In a loop" rule). tokio's
    /// budget makes such a loop yield, but it wakes itself as it does, so the
    /// runtime is never idle and paused time never moves: no sleep in the
    /// test would end for an assertion to look at the count.
    struct Counted {
        rule: Gated,
        armed: Cell<u32>,
    }

    impl Counted {
        fn new(installed: tokio::sync::watch::Receiver<bool>) -> Self {
            Self {
                rule: Gated(installed),
                armed: Cell::new(0),
            }
        }

        fn armed(&self) -> u32 {
            self.armed.get()
        }
    }

    impl Handshake for Counted {
        fn subscribed(&self) -> impl Future<Output = ()> {
            self.rule.subscribed()
        }
    }

    impl RuleWatch for Counted {
        fn unsubscribed(&self) -> impl Future<Output = ()> {
            let armed = self.armed.get() + 1;
            assert!(
                armed <= ARM_LIMIT,
                "the wait for the rule to go was armed {armed} times: a busy loop"
            );
            self.armed.set(armed);
            self.rule.unsubscribed()
        }

        fn is_subscribed(&self) -> bool {
            self.rule.is_subscribed()
        }
    }

    /// bluetoothd taking the agent: one it held none for this connection.
    const FRESH: Result<Registered, BusError> = Ok(Registered::Fresh);

    /// bluetoothd answering that it already holds this connection's agent
    /// (`AlreadyExists`), which counts as registered.
    const HELD: Result<Registered, BusError> = Ok(Registered::Held);

    /// What the loop said each registration it started was for
    /// (`Pass::Owed`, `Pass::Repeat`), in order, read off its `debug!` line.
    fn passes(captured: &Captured) -> Vec<String> {
        captured
            .events()
            .into_iter()
            .filter(|e| e.message == "bluetooth agent: registering with bluetoothd")
            .map(|e| e.fields.get("pass").cloned().unwrap_or_default())
            .collect()
    }

    fn refused(name: &str) -> BusError {
        BusError::Permanent {
            reason: name.rsplit('.').next().unwrap_or(name).to_owned(),
            dbus_name: Some(name.to_owned()),
        }
    }

    /// The bus's answer to a registration while nothing owns `org.bluez`:
    /// bluetoothd is not running.
    fn no_owner() -> BusError {
        refused("org.freedesktop.DBus.Error.NameHasNoOwner")
    }

    /// A registration stand-in: answers from a script, in order, and counts
    /// the registrations made. One past the script panics, so a registration
    /// the test did not expect fails it.
    struct Script {
        answers: RefCell<VecDeque<Result<Registered, BusError>>>,
        made: Cell<u32>,
    }

    impl Script {
        fn new<const N: usize>(answers: [Result<Registered, BusError>; N]) -> Self {
            Self {
                answers: RefCell::new(VecDeque::from(answers)),
                made: Cell::new(0),
            }
        }

        fn register(&self) -> std::future::Ready<Result<Registered, BusError>> {
            self.made.set(self.made.get() + 1);
            let answer = self
                .answers
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| panic!("registration {} was not scripted", self.made.get()));
            std::future::ready(answer)
        }

        fn made(&self) -> u32 {
            self.made.get()
        }
    }

    fn noc_item(name: &str, old: &str, new: &str) -> SignalItem {
        let body = zbus::Message::signal(
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameOwnerChanged",
        )
        .build(&(name, old, new))
        .expect("build NameOwnerChanged");
        SignalItem::Event(SignalEvent {
            body,
            sender: None,
            timestamp: std::time::SystemTime::now(),
        })
    }

    /// bluetoothd changing hands, bluetoothd going away and a hole in the
    /// stream are told apart; any other name is not the agent's business.
    #[test]
    fn owner_items_are_classified() {
        assert_eq!(
            agent_wake(&noc_item("org.bluez", "", ":1.7")),
            Some(AgentWake::Register)
        );
        assert_eq!(
            agent_wake(&noc_item("org.bluez", ":1.6", ":1.7")),
            Some(AgentWake::Register)
        );
        assert_eq!(
            agent_wake(&noc_item("org.bluez", ":1.7", "")),
            Some(AgentWake::Gone)
        );
        assert_eq!(agent_wake(&noc_item("net.connman.iwd", "", ":1.8")), None);
        assert_eq!(agent_wake(&noc_item(":1.9", ":1.9", "")), None);
        assert_eq!(
            agent_wake(&SignalItem::Resubscribed),
            Some(AgentWake::Register)
        );
        assert_eq!(
            agent_wake(&SignalItem::Lagged { skipped: 3 }),
            Some(AgentWake::Register)
        );
    }

    /// A reconnect of the shell's own bus connection registers the agent
    /// again (#1551): it shows up as a `Resubscribed` marker, not as an
    /// `org.bluez` owner change, and bluetoothd dropped the agent with the
    /// old unique name.
    ///
    /// **Falsification:** ignore the stream's markers (the pre-#1551
    /// `events()`, or a `Resubscribed` arm answering `None`) and only the
    /// start-up registration is made.
    #[tokio::test(start_paused = true)]
    async fn a_reconnect_of_our_own_connection_registers_again() {
        let registrations = Cell::new(0_u32);
        let (tx, mut items) = futures_channel::mpsc::unbounded::<SignalItem>();

        let looping = agent_loop(
            &Installed,
            &mut items,
            || {
                registrations.set(registrations.get() + 1);
                async { FRESH }
            },
            || async { Ok(true) },
            TEST_RAMP,
        );
        let script = async {
            // The marker comes once the start-up registration is done, as a
            // reconnect does: a wake that lands before the first attempt
            // just starts it over, and one registration covers both.
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(registrations.get(), 1, "the start-up registration");
            tx.unbounded_send(SignalItem::Resubscribed)
                .expect("loop is listening");
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert_eq!(
                registrations.get(),
                2,
                "the reconnect registers the agent again"
            );
        };
        tokio::select! {
            () = looping => panic!("the loop never ends while its stream is open"),
            () = script => {}
        }
    }

    /// A refused registration is tried again on the ramp until bluetoothd
    /// takes it, rather than once (#1551).
    ///
    /// **Falsification:** return after the first attempt whatever its
    /// outcome (the pre-#1551 single `warn!`) and only one attempt is made.
    #[tokio::test(start_paused = true)]
    async fn a_refused_registration_is_retried_until_bluetoothd_takes_it() {
        let answers = RefCell::new(VecDeque::from([
            Err(refused("org.freedesktop.DBus.Error.NoReply")),
            Err(refused("org.bluez.Error.Failed")),
            FRESH,
        ]));
        let attempts = Cell::new(0_u32);
        let started = tokio::time::Instant::now();

        let answer = tokio::time::timeout(
            Duration::from_mins(1),
            register_until_accepted(
                &|| {
                    attempts.set(attempts.get() + 1);
                    let answer = answers.borrow_mut().pop_front().expect("scripted");
                    async move { answer }
                },
                &|| async { Ok(true) },
                TEST_RAMP,
                Pass::Owed,
            ),
        )
        .await
        .expect("the registration must end once bluetoothd takes it");

        assert_eq!(answer, Answer::Taken);
        assert_eq!(attempts.get(), 3, "two refusals, then the one it took");
        assert_eq!(
            started.elapsed(),
            Duration::from_secs(1 + 2),
            "the retries wait on the ramp"
        );
    }

    /// A retry asks the bus first, and stops while bluetoothd is not running,
    /// so it never D-Bus-activates a bluetoothd that was stopped on purpose.
    /// Its return is the wake that registers again.
    ///
    /// The refusal is bluetoothd's own (`Failed`), not the bus's no-owner
    /// answer, which ends the registration before any question
    /// (`a_registration_that_meets_no_owner_ends_at_once`).
    ///
    /// **Falsification:** drop the `has_owner` check and the registration
    /// keeps calling `org.bluez` for the whole minute.
    #[tokio::test(start_paused = true)]
    async fn a_retry_waits_for_bluetoothd_to_be_running() {
        let attempts = Cell::new(0_u32);
        let answer = tokio::time::timeout(
            Duration::from_mins(1),
            register_until_accepted(
                &|| {
                    attempts.set(attempts.get() + 1);
                    async { Err(refused("org.bluez.Error.Failed")) }
                },
                &|| async { Ok(false) },
                TEST_RAMP,
                Pass::Owed,
            ),
        )
        .await
        .expect("no owner must end the retry");
        assert_eq!(answer, Answer::NotTaken);
        assert_eq!(attempts.get(), 1, "only the attempt before the question");
    }

    /// The bus answering that nothing owns `org.bluez` ends the registration
    /// on that attempt: no wait on the ramp, no `has_owner` question, no
    /// retry (#1652). Every registration is sent `no_auto_start()`, so that
    /// answer is bluetoothd not running, and its `NameOwnerChanged` registers
    /// once it starts. `ServiceUnknown` is the same answer worded another
    /// way.
    ///
    /// `has_owner` answers `true` here, which is the race the arm closes:
    /// bluetoothd gone when the registration went out, back by the time a
    /// retry would ask.
    ///
    /// **Falsification:** drop the no-owner arm in `register_until_accepted`
    /// and the answer is retried on the ramp: the question is asked and the
    /// registration is sent again until the minute runs out.
    #[tokio::test(start_paused = true)]
    async fn a_registration_that_meets_no_owner_ends_at_once() {
        for name in [
            "org.freedesktop.DBus.Error.NameHasNoOwner",
            "org.freedesktop.DBus.Error.ServiceUnknown",
        ] {
            let attempts = Cell::new(0_u32);
            let questions = Cell::new(0_u32);
            let started = tokio::time::Instant::now();
            let answer = tokio::time::timeout(
                Duration::from_mins(1),
                register_until_accepted(
                    &|| {
                        attempts.set(attempts.get() + 1);
                        async move { Err(refused(name)) }
                    },
                    &|| {
                        questions.set(questions.get() + 1);
                        async { Ok(true) }
                    },
                    TEST_RAMP,
                    Pass::Owed,
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("{name}: a no-owner answer was retried"));
            assert_eq!(answer, Answer::NotTaken, "{name}");
            assert_eq!(attempts.get(), 1, "{name}: one attempt");
            assert_eq!(questions.get(), 0, "{name}: no question asked");
            assert_eq!(started.elapsed(), Duration::ZERO, "{name}: no wait");
        }
    }

    /// With bluetoothd running, the start-up registration goes out at once
    /// and is taken although the bus has not installed the owner rule, with
    /// no question asked first (#1680). From #1652 until #1680 it waited for
    /// the rule, with no deadline, so a bus that refused the rule left a
    /// running bluetoothd without an agent. Nothing more goes out before the
    /// first re-check (`RULE_RECHECK`, whose own tests are below).
    ///
    /// **Falsification:** put `rule.subscribed().await` back in front of the
    /// start-up registration and no registration is made.
    #[tokio::test(start_paused = true)]
    async fn with_bluetoothd_running_the_agent_registers_without_the_owner_rule() {
        let script = Script::new([FRESH]);
        let questions = Cell::new(0_u32);
        // Never opened. Kept alive, since a dropped sender reads as installed.
        let (_never, installed_rx) = tokio::sync::watch::channel(false);
        let rule = Gated(installed_rx);
        let (_tx, mut items) = futures_channel::mpsc::unbounded::<SignalItem>();

        let looping = agent_loop(
            &rule,
            &mut items,
            || script.register(),
            || {
                questions.set(questions.get() + 1);
                async { Ok(true) }
            },
            TEST_RAMP,
        );
        let check = async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert_eq!(
                script.made(),
                1,
                "the start-up registration waited for the owner rule"
            );
            tokio::time::sleep(RULE_RECHECK.first.saturating_sub(Duration::from_millis(2))).await;
            assert_eq!(script.made(), 1, "nothing more before the first re-check");
            assert_eq!(questions.get(), 0, "no question before the registration");
        };
        tokio::select! {
            () = looping => panic!("the loop never ends while its stream is open"),
            () = check => {}
        }
    }

    /// With bluetoothd not running, the start-up registration meets no owner
    /// and ends, and the agent waits for bluetoothd to start (#1680). Nothing
    /// is retried while the owner rule is out (the rule lands before the
    /// first timed re-check is due, as it does on a bus that installs it).
    /// Once it is in, the registration is made once more, the re-check, which
    /// meets no owner too. Then the `NameOwnerChanged` of the bluetoothd that
    /// starts registers. No question is asked on the way: a no-owner answer
    /// already says bluetoothd is not running.
    ///
    /// **Falsification:** let a new owner not wake the waiting loop (its
    /// `AgentWake::Register` arm sets nothing) and the bluetoothd that starts
    /// is never registered with.
    #[tokio::test(start_paused = true)]
    async fn with_bluetoothd_stopped_the_agent_registers_once_it_starts() {
        let script = Script::new([Err(no_owner()), Err(no_owner()), FRESH]);
        let questions = Cell::new(0_u32);
        let (installed_tx, installed_rx) = tokio::sync::watch::channel(false);
        let rule = Gated(installed_rx);
        let (tx, mut items) = futures_channel::mpsc::unbounded::<SignalItem>();

        let looping = agent_loop(
            &rule,
            &mut items,
            || script.register(),
            || {
                questions.set(questions.get() + 1);
                async { Ok(true) }
            },
            TEST_RAMP,
        );
        let check = async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert_eq!(script.made(), 1, "the start-up registration");
            tokio::time::sleep(RULE_RECHECK.first / 2).await;
            assert_eq!(script.made(), 1, "a no-owner answer was retried");
            installed_tx.send_replace(true);
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert_eq!(script.made(), 2, "no re-check once the rule was in");
            tokio::time::sleep(Duration::from_secs(30)).await;
            assert_eq!(
                script.made(),
                2,
                "the re-check's no-owner answer was retried"
            );
            tx.unbounded_send(noc_item("org.bluez", "", ":1.7"))
                .expect("loop is listening");
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert_eq!(
                script.made(),
                3,
                "the bluetoothd that started was not registered with"
            );
            assert_eq!(questions.get(), 0, "a question was asked");
        };
        tokio::select! {
            () = looping => panic!("the loop never ends while its stream is open"),
            () = check => {}
        }
    }

    /// A bluetoothd that starts between the start-up registration's no-owner
    /// answer and the owner rule's installation is not missed (#1680). Its
    /// `NameOwnerChanged` went out before the rule was in and reached nobody,
    /// so nothing on the stream says it started. Once the rule is in, the
    /// registration is made again, and the new bluetoothd takes it. The rule
    /// lands before the first timed re-check is due, so the repeat is the
    /// rule's.
    ///
    /// **Falsification:** drop the repeat (`agent_loop`'s `rule.subscribed()`
    /// arm owes nothing) and the agent is not registered with it.
    #[tokio::test(start_paused = true)]
    async fn a_bluetoothd_that_starts_before_the_owner_rule_is_in_is_registered_with() {
        let script = Script::new([Err(no_owner()), FRESH]);
        let (installed_tx, installed_rx) = tokio::sync::watch::channel(false);
        let rule = Gated(installed_rx);
        let (_tx, mut items) = futures_channel::mpsc::unbounded::<SignalItem>();

        let looping = agent_loop(
            &rule,
            &mut items,
            || script.register(),
            || async { Ok(true) },
            TEST_RAMP,
        );
        let check = async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert_eq!(script.made(), 1, "the start-up registration");
            // bluetoothd starts now; its `NameOwnerChanged` is lost.
            tokio::time::sleep(RULE_RECHECK.first / 2).await;
            installed_tx.send_replace(true);
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert_eq!(
                script.made(),
                2,
                "the bluetoothd that started before the rule was not registered with"
            );
            tokio::time::sleep(Duration::from_mins(1)).await;
            assert_eq!(script.made(), 2, "it took the agent: nothing more");
        };
        tokio::select! {
            () = looping => panic!("the loop never ends while its stream is open"),
            () = check => {}
        }
    }

    /// bluetoothd taking the start-up registration and then changing hands
    /// before the owner rule is installed: the new bluetoothd is registered
    /// with once the rule is in (#1680). Here the rule lands while the
    /// registration is in flight, so it is in when the old bluetoothd's
    /// answer arrives; what counts is that the registration went out before
    /// it. From #1652 until #1680 the wait for the rule in front of the
    /// start-up registration covered this.
    ///
    /// **Falsification:** read whether the rule was in once the registration
    /// is answered rather than as it goes out, or drop the repeat, and the
    /// new bluetoothd is never registered with.
    #[tokio::test(start_paused = true)]
    async fn a_bluetoothd_that_changes_hands_before_the_owner_rule_is_in_is_registered_with() {
        let script = Script::new([FRESH, FRESH]);
        let (installed_tx, installed_rx) = tokio::sync::watch::channel(false);
        let rule = Gated(installed_rx);
        let (_tx, mut items) = futures_channel::mpsc::unbounded::<SignalItem>();

        let looping = agent_loop(
            &rule,
            &mut items,
            || {
                if script.made() == 0 {
                    // The rule lands while the start-up registration is in
                    // flight, and bluetoothd changes hands before it does.
                    installed_tx.send_replace(true);
                }
                script.register()
            },
            || async { Ok(true) },
            TEST_RAMP,
        );
        let check = async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert_eq!(
                script.made(),
                2,
                "the registration that went out before the rule was not made again"
            );
            tokio::time::sleep(Duration::from_mins(1)).await;
            assert_eq!(script.made(), 2, "the repeat was taken: nothing more");
        };
        tokio::select! {
            () = looping => panic!("the loop never ends while its stream is open"),
            () = check => {}
        }
    }

    /// The "bluetooth pairing agent registered" line is said once at `info!`,
    /// for whichever registration bluetoothd took first (#1707 review,
    /// LOW-1).
    ///
    /// - **A normal start**: bluetoothd takes the start-up registration, and
    ///   then its repeat once the owner rule is in. In life the repeat is
    ///   answered `AlreadyExists`, so it says so at `debug!` only.
    /// - **bluetoothd starting in the gap**: the start-up registration meets
    ///   no owner, a bluetoothd starts before the owner rule is in, and only
    ///   the repeat registers with it. Until the review that repeat was a
    ///   `Pass::Repeat`, so the agent was registered with no `info!` line.
    ///
    /// Since #1710 item 2 the gap's repeat would be said at `info!` as a
    /// `Pass::Repeat` too, since bluetoothd takes it fresh, so the pass it
    /// went out as is read off the loop's own `debug!` line as well.
    ///
    /// **Falsification:** send every repeat as a `Pass::Repeat`
    /// (`Pass::repeating` ignoring the answer) and the gap's passes read
    /// `Repeat` (before #1710 item 2 it also logged no `info!` line); send
    /// every one as a `Pass::Owed` and the normal start logs two.
    #[tokio::test(start_paused = true)]
    async fn the_first_registration_bluetoothd_takes_is_said_once_at_info() {
        for (case, answers, sent_as) in [
            ("a normal start", [FRESH, HELD], ["Owed", "Repeat"]),
            (
                "bluetoothd starting in the gap",
                [Err(no_owner()), FRESH],
                ["Owed", "Owed"],
            ),
        ] {
            let script = Script::new(answers);
            let (installed_tx, installed_rx) = tokio::sync::watch::channel(false);
            let rule = Gated(installed_rx);
            let (_tx, mut items) = futures_channel::mpsc::unbounded::<SignalItem>();
            let (captured, guard) = hytte_config::test_support::capture();

            let looping = agent_loop(
                &rule,
                &mut items,
                || script.register(),
                || async { Ok(true) },
                TEST_RAMP,
            );
            let check = async {
                tokio::time::sleep(Duration::from_millis(1)).await;
                assert_eq!(script.made(), 1, "{case}: the start-up registration");
                installed_tx.send_replace(true);
                tokio::time::sleep(Duration::from_millis(1)).await;
                assert_eq!(script.made(), 2, "{case}: the repeat once the rule is in");
            };
            tokio::select! {
                () = looping => panic!("the loop never ends while its stream is open"),
                () = check => {}
            }
            drop(guard);
            assert_eq!(
                captured.messages_at(tracing::Level::INFO),
                ["bluetooth pairing agent registered"],
                "{case}"
            );
            assert_eq!(passes(&captured), sent_as, "{case}");
        }
    }

    /// A bluetoothd that changes hands between a registration it took and
    /// that registration's repeat is said at `info!` when the new one takes
    /// the repeat (#1710 item 2). Its own owner change went out while the
    /// owner rule was out, so reached nobody, and the repeat is the first
    /// registration with it. Until item 2 the repeat (`Pass::Repeat`) was a
    /// `debug!` whatever bluetoothd answered, since nearly always it answers
    /// `AlreadyExists`, so the new bluetoothd got no "registered" line.
    /// `register` now tells the two answers apart ([`Registered`]).
    ///
    /// Two cases, one per kind of repeat:
    ///
    /// - **on the rule**: the rule lands, and the start-up registration is
    ///   made again;
    /// - **on a re-check**: the bus never installs the rule, and the first
    ///   re-check is the repeat.
    ///
    /// **Falsification:** say a `Pass::Repeat` at `debug!` whatever the
    /// answer (the pre-item-2 `log_registration`) and each case logs one
    /// `info!` line, not two.
    #[tokio::test(start_paused = true)]
    async fn a_bluetoothd_that_took_over_before_the_repeat_is_said_at_info() {
        for (case, opens) in [("on the rule", true), ("on a re-check", false)] {
            // Both taken fresh: the second by a bluetoothd that took over.
            let script = Script::new([FRESH, FRESH]);
            let (installed_tx, installed_rx) = tokio::sync::watch::channel(false);
            let rule = Gated(installed_rx);
            let (_tx, mut items) = futures_channel::mpsc::unbounded::<SignalItem>();
            let (captured, guard) = hytte_config::test_support::capture();

            let looping = agent_loop(
                &rule,
                &mut items,
                || script.register(),
                || async { Ok(true) },
                TEST_RAMP,
            );
            let check = async {
                tokio::time::sleep(Duration::from_millis(1)).await;
                assert_eq!(script.made(), 1, "{case}: the start-up registration");
                // bluetoothd changes hands now, and nothing reaches the loop.
                if opens {
                    installed_tx.send_replace(true);
                    tokio::time::sleep(Duration::from_millis(1)).await;
                } else {
                    tokio::time::sleep(RULE_RECHECK.first).await;
                }
                assert_eq!(script.made(), 2, "{case}: the repeat");
            };
            tokio::select! {
                () = looping => panic!("the loop never ends while its stream is open"),
                () = check => {}
            }
            drop(guard);
            assert_eq!(
                captured.messages_at(tracing::Level::INFO),
                [
                    "bluetooth pairing agent registered",
                    "bluetooth pairing agent registered"
                ],
                "{case}: one line per bluetoothd that took the agent"
            );
            assert_eq!(passes(&captured), ["Owed", "Repeat"], "{case}");
        }
    }

    /// A refusal that is not the bus's no-owner answer is retried on the ramp
    /// with the owner rule still out (#1680): bluetoothd is running and
    /// refused, which is no reason to wait for it to start. Each retry asks
    /// `has_owner` first, as before.
    ///
    /// **Falsification:** read every refusal as no owner
    /// (`register_until_accepted`'s no-owner arm on any `Err`) and the
    /// registration ends at the first refusal, to wait for a rule that never
    /// comes and a re-check that is not due yet.
    #[tokio::test(start_paused = true)]
    async fn a_refusal_that_is_not_no_owner_is_retried_without_the_owner_rule() {
        let script = Script::new([
            Err(refused("org.bluez.Error.Failed")),
            Err(refused("org.bluez.Error.Failed")),
            FRESH,
        ]);
        let questions = Cell::new(0_u32);
        let (_never, installed_rx) = tokio::sync::watch::channel(false);
        let rule = Gated(installed_rx);
        let (_tx, mut items) = futures_channel::mpsc::unbounded::<SignalItem>();

        let looping = agent_loop(
            &rule,
            &mut items,
            || script.register(),
            || {
                questions.set(questions.get() + 1);
                async { Ok(true) }
            },
            TEST_RAMP,
        );
        let check = async {
            tokio::time::sleep(Duration::from_secs(1 + 2) + Duration::from_millis(1)).await;
            assert_eq!(
                script.made(),
                3,
                "two refusals retried on the ramp, then the one it took"
            );
            assert_eq!(questions.get(), 2, "one question before each retry");
            tokio::time::sleep(RULE_RECHECK.first.saturating_sub(Duration::from_millis(2))).await;
            assert_eq!(script.made(), 3, "nothing more before the first re-check");
        };
        tokio::select! {
            () = looping => panic!("the loop never ends while its stream is open"),
            () = check => {}
        }
    }

    /// On a bus that refuses the owner rule, a bluetoothd that starts after
    /// the start-up registration met no owner is registered with at the first
    /// re-check (#1707 review, LOW-2). No owner change and no marker ever
    /// comes on such a bus, so before the re-check the agent waited for the
    /// rule for good. The re-check of a registration that met no owner is a
    /// `Pass::Owed`, so the bluetoothd that takes it is said at `info!`.
    ///
    /// **Falsification:** remove the timer arm from `agent_loop`'s wait for
    /// the rule and the bluetoothd is never registered with.
    #[tokio::test(start_paused = true)]
    async fn on_a_bus_that_refuses_the_owner_rule_a_bluetoothd_that_starts_is_registered_with() {
        let script = Script::new([Err(no_owner()), FRESH]);
        let (_never, installed_rx) = tokio::sync::watch::channel(false);
        let rule = Gated(installed_rx);
        let (_tx, mut items) = futures_channel::mpsc::unbounded::<SignalItem>();
        let (captured, guard) = hytte_config::test_support::capture();

        let looping = agent_loop(
            &rule,
            &mut items,
            || script.register(),
            || async { Ok(true) },
            TEST_RAMP,
        );
        let check = async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert_eq!(script.made(), 1, "the start-up registration");
            // bluetoothd starts now, and nothing on the stream says so.
            tokio::time::sleep(RULE_RECHECK.first.saturating_sub(Duration::from_millis(2))).await;
            assert_eq!(script.made(), 1, "a re-check before it was due");
            tokio::time::sleep(Duration::from_millis(2)).await;
            assert_eq!(
                script.made(),
                2,
                "the bluetoothd that started was not re-checked"
            );
        };
        tokio::select! {
            () = looping => panic!("the loop never ends while its stream is open"),
            () = check => {}
        }
        drop(guard);
        assert_eq!(
            captured.messages_at(tracing::Level::INFO),
            ["bluetooth pairing agent registered"]
        );
    }

    /// The re-check backs off: three at `RULE_RECHECK.first`, then one every
    /// `RULE_RECHECK.then`, so a bus that never installs the owner rule costs
    /// a registration a minute rather than one every 10 s for good (#1707
    /// review, LOW-2). Any owner signal starts the ramp over. bluetoothd holds
    /// the agent throughout, as on a bus that refuses the rule with
    /// bluetoothd running, where each re-check is answered `AlreadyExists`.
    ///
    /// **Falsification:** never back off (`Recheck::after` always `first`)
    /// and the fourth re-check comes 10 s after the third; leave `rechecks`
    /// alone on an owner signal and the first re-check after it waits a
    /// minute.
    #[tokio::test(start_paused = true)]
    async fn the_recheck_backs_off_and_starts_over_on_an_owner_signal() {
        let start = tokio::time::Instant::now();
        let made = RefCell::new(Vec::<Duration>::new());
        let (_never, installed_rx) = tokio::sync::watch::channel(false);
        let rule = Gated(installed_rx);
        let (tx, mut items) = futures_channel::mpsc::unbounded::<SignalItem>();
        let (first, then) = (RULE_RECHECK.first, RULE_RECHECK.then);
        // A registration at `from`, then three quick re-checks and a slow one.
        let ramp = |from: Duration| {
            [
                from,
                from + first,
                from + first * 2,
                from + first * 3,
                from + first * 3 + then,
            ]
        };
        // While the sixth re-check is waited for: a minute, so 10 s in.
        let signal = first * 3 + then * 2 + first;

        let looping = agent_loop(
            &rule,
            &mut items,
            || {
                made.borrow_mut().push(start.elapsed());
                // The start-up registration is taken fresh; bluetoothd holds
                // the agent for every re-check after it.
                let answer = if made.borrow().len() == 1 {
                    FRESH
                } else {
                    HELD
                };
                async move { answer }
            },
            || async { Ok(true) },
            TEST_RAMP,
        );
        let check = async {
            tokio::time::sleep_until(start + signal).await;
            // bluetoothd changes hands.
            tx.unbounded_send(noc_item("org.bluez", ":1.6", ":1.7"))
                .expect("loop is listening");
            tokio::time::sleep_until(start + signal + first * 3 + then + Duration::from_millis(1))
                .await;
        };
        tokio::select! {
            () = looping => panic!("the loop never ends while its stream is open"),
            () = check => {}
        }
        let mut expected = ramp(Duration::ZERO).to_vec();
        expected.push(first * 3 + then * 2);
        expected.extend(ramp(signal));
        assert_eq!(*made.borrow(), expected);
    }

    /// On a bus that installs the owner rule the re-check never fires (#1707
    /// review, LOW-2). The rule lands while the start-up registration is
    /// answered, as on a fresh connection (`hytte-bus` first retries the
    /// `AddMatch` 250 ms in), its repeat goes out with the rule in, and from
    /// then on the loop waits on the owner stream alone. Both answers
    /// bluetoothd can give are covered: it is running, or it is not.
    ///
    /// **Falsification:** arm the re-check in every wait, not only in the
    /// wait for the rule, and a registration goes out 10 s after the repeat.
    #[tokio::test(start_paused = true)]
    async fn on_a_bus_that_installs_the_owner_rule_the_recheck_never_fires() {
        for (case, answers) in [
            ("bluetoothd running", [FRESH, HELD]),
            ("bluetoothd stopped", [Err(no_owner()), Err(no_owner())]),
        ] {
            let script = Script::new(answers);
            let (installed_tx, installed_rx) = tokio::sync::watch::channel(false);
            let rule = Gated(installed_rx);
            let (_tx, mut items) = futures_channel::mpsc::unbounded::<SignalItem>();

            let looping = agent_loop(
                &rule,
                &mut items,
                || script.register(),
                || async { Ok(true) },
                TEST_RAMP,
            );
            let check = async {
                tokio::time::sleep(Duration::from_millis(250)).await;
                installed_tx.send_replace(true);
                tokio::time::sleep(Duration::from_millis(1)).await;
                assert_eq!(
                    script.made(),
                    2,
                    "{case}: the start-up registration and its repeat"
                );
                tokio::time::sleep(RULE_RECHECK.then * 10).await;
                assert_eq!(script.made(), 2, "{case}: a re-check with the rule in");
            };
            tokio::select! {
                () = looping => panic!("the loop never ends while its stream is open"),
                () = check => {}
            }
        }
    }

    /// bluetoothd going away ends the wait for the owner rule (#1707 review,
    /// NIT-1). The `Gone` came through the rule, so the next owner will come
    /// through it too: nothing is repeated, on the rule or on the timer,
    /// until a new bluetoothd starts. Two cases, one per `Gone` arm:
    ///
    /// - **in flight**: it arrives while the start-up registration, sent
    ///   before the rule, still waits for its answer, and with the rule in;
    /// - **waiting**: it arrives once that registration was taken, while the
    ///   loop waits for the rule, which lands after it.
    ///
    /// A registration sent then would start nothing (`no_auto_start()`), but
    /// it is one sent with bluetoothd gone.
    ///
    /// **Falsification:** leave `before_rule` set in the in-flight `Gone` arm
    /// and the first case repeats the registration; in the waiting arm, and
    /// the second does.
    #[tokio::test(start_paused = true)]
    async fn bluetoothd_going_away_before_the_owner_rule_ends_the_wait_for_it() {
        // In flight: the start-up registration is never answered.
        let made = Cell::new(0_u32);
        let (installed_tx, installed_rx) = tokio::sync::watch::channel(false);
        let rule = Gated(installed_rx);
        let (tx, mut items) = futures_channel::mpsc::unbounded::<SignalItem>();
        let looping = agent_loop(
            &rule,
            &mut items,
            || {
                made.set(made.get() + 1);
                std::future::pending::<Result<Registered, BusError>>()
            },
            || async { Ok(true) },
            TEST_RAMP,
        );
        let check = async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert_eq!(made.get(), 1, "in flight: the start-up registration");
            // The rule lands, and bluetoothd's exit comes through it.
            installed_tx.send_replace(true);
            tx.unbounded_send(noc_item("org.bluez", ":1.6", ""))
                .expect("loop is listening");
            tokio::time::sleep(RULE_RECHECK.then * 10).await;
            assert_eq!(
                made.get(),
                1,
                "in flight: a registration with bluetoothd gone"
            );
        };
        tokio::select! {
            () = looping => panic!("the loop never ends while its stream is open"),
            () = check => {}
        }

        // Waiting: the start-up registration was taken before the rule.
        let script = Script::new([FRESH]);
        let (installed_tx, installed_rx) = tokio::sync::watch::channel(false);
        let rule = Gated(installed_rx);
        let (tx, mut items) = futures_channel::mpsc::unbounded::<SignalItem>();
        let looping = agent_loop(
            &rule,
            &mut items,
            || script.register(),
            || async { Ok(true) },
            TEST_RAMP,
        );
        let check = async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert_eq!(script.made(), 1, "waiting: the start-up registration");
            tx.unbounded_send(noc_item("org.bluez", ":1.6", ""))
                .expect("loop is listening");
            tokio::time::sleep(Duration::from_millis(1)).await;
            installed_tx.send_replace(true);
            tokio::time::sleep(RULE_RECHECK.then * 10).await;
            assert_eq!(
                script.made(),
                1,
                "waiting: a registration with bluetoothd gone"
            );
        };
        tokio::select! {
            () = looping => panic!("the loop never ends while its stream is open"),
            () = check => {}
        }
    }

    /// bluetoothd going away while a registration is retrying stops it, and
    /// its return registers again.
    ///
    /// **Falsification:** let `Gone` leave the retry running and it keeps
    /// calling `org.bluez` after bluetoothd is gone.
    #[tokio::test(start_paused = true)]
    async fn bluetoothd_going_away_stops_the_retry() {
        let attempts = Cell::new(0_u32);
        let (tx, mut items) = futures_channel::mpsc::unbounded::<SignalItem>();

        let looping = agent_loop(
            &Installed,
            &mut items,
            || {
                attempts.set(attempts.get() + 1);
                async { Err(refused("org.bluez.Error.Failed")) }
            },
            || async { Ok(true) },
            TEST_RAMP,
        );
        let script = async {
            // Let the start-up registration fail and retry for a while.
            tokio::time::sleep(Duration::from_secs(10)).await;
            let before = attempts.get();
            assert!(before > 1, "the refusal is retried, got {before}");
            tx.unbounded_send(noc_item("org.bluez", ":1.6", ""))
                .expect("loop is listening");
            tokio::time::sleep(Duration::from_secs(30)).await;
            assert_eq!(
                attempts.get(),
                before,
                "no attempt while bluetoothd is gone"
            );
            tx.unbounded_send(noc_item("org.bluez", "", ":1.7"))
                .expect("loop is listening");
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert_eq!(attempts.get(), before + 1, "its return registers again");
        };
        tokio::select! {
            () = looping => panic!("the loop never ends while its stream is open"),
            () = script => {}
        }
    }

    /// A reconnect of the shell's own connection that costs the owner rule,
    /// on a bus that refuses the rule on the new connection, no longer loses
    /// the agent (#1710 item 1). bluetoothd dropped the agent with the old
    /// unique name, and with the rule out no owner change and no marker
    /// comes. Until #1710 the loop waited on the owner stream alone, and the
    /// agent stayed lost until the rule was back. Now the loss puts the loop
    /// on the re-check timer:
    ///
    /// - the loss itself sends nothing;
    /// - the first re-check, `RULE_RECHECK.first` later, registers on the new
    ///   connection as a `Pass::Repeat`, since the start-up registration was
    ///   taken; bluetoothd holds no agent for the new unique name, so it takes
    ///   this one fresh, which is said at `info!` whatever the pass;
    /// - the next is a `Pass::Repeat`, which bluetoothd already holds;
    /// - once the rule is back, its `Resubscribed` marker, queued ahead of it
    ///   as `hytte-bus` queues it, registers once, and the rule's return
    ///   repeats nothing itself;
    /// - from then on nothing more goes out: the timer is off with the rule
    ///   in.
    ///
    /// **Falsification:** remove the loss arm from the wait with the rule
    /// in, and no re-check comes. Let the rule's return repeat the
    /// registration after a loss (ignore `rule_lost`), and the return makes two,
    /// one past the script. Set `last` back to `NotTaken` at the loss, and the
    /// first re-check goes out as a `Pass::Owed` (#1737 review, LOW-1).
    #[tokio::test(start_paused = true)]
    async fn a_rule_lost_after_registering_is_rechecked_until_its_marker_registers() {
        // The start-up registration; the two re-checks while the rule is
        // out, on the new connection, the first taken fresh and the second
        // held; and the marker's once the rule is back, held as well.
        let script = Script::new([FRESH, FRESH, HELD, HELD]);
        let (installed_tx, installed_rx) = tokio::sync::watch::channel(true);
        let rule = Counted::new(installed_rx);
        let (tx, mut items) = futures_channel::mpsc::unbounded::<SignalItem>();
        let (captured, guard) = hytte_config::test_support::capture();
        let first = RULE_RECHECK.first;
        let tick = Duration::from_millis(1);

        let looping = agent_loop(
            &rule,
            &mut items,
            || script.register(),
            || async { Ok(true) },
            TEST_RAMP,
        );
        let check = async {
            tokio::time::sleep(tick).await;
            assert_eq!(script.made(), 1, "the start-up registration, rule in");
            // The reconnect: the rule goes, and the new connection's is
            // refused.
            installed_tx.send_replace(false);
            tokio::time::sleep(first.saturating_sub(tick)).await;
            assert_eq!(script.made(), 1, "the loss itself registered");
            tokio::time::sleep(tick * 2).await;
            assert_eq!(script.made(), 2, "no re-check after the loss");
            tokio::time::sleep(first).await;
            assert_eq!(script.made(), 3, "no second re-check");
            assert_eq!(
                captured.messages_at(tracing::Level::INFO),
                [
                    "bluetooth pairing agent registered",
                    "bluetooth pairing agent registered"
                ],
                "the start-up registration and the first on the new connection"
            );
            // The rule is back, behind its marker.
            tx.unbounded_send(SignalItem::Resubscribed)
                .expect("loop is listening");
            installed_tx.send_replace(true);
            tokio::time::sleep(tick).await;
            assert_eq!(script.made(), 4, "the marker did not register");
            tokio::time::sleep(RULE_RECHECK.then * 10).await;
            assert_eq!(script.made(), 4, "a re-check with the rule back");
        };
        tokio::select! {
            () = looping => panic!("the loop never ends while its stream is open"),
            () = check => {}
        }
        drop(guard);
        assert_eq!(passes(&captured), ["Owed", "Repeat", "Repeat", "Owed"]);
    }

    /// A registration retried across the reconnect, taken on the new
    /// connection, and then the rule's loss: one registration, one `info!`
    /// line (#1737 review, LOW-1). The start-up attempt fails with the dying
    /// connection, the ramp retries onto the new one and bluetoothd takes it
    /// (`registered after earlier attempts failed`); the loss that follows
    /// leaves `last` alone, so the first re-check is a repeat, and
    /// bluetoothd's `AlreadyExists` for it is a `debug!`.
    ///
    /// **Falsification:** set `last` back to `NotTaken` in the loss arm, and
    /// the re-check is owed, so the same registration is said a second time
    /// at `info!`.
    #[tokio::test(start_paused = true)]
    async fn a_retry_across_the_reconnect_is_said_once_when_the_rule_is_lost() {
        let script = Script::new([
            Err(refused("org.freedesktop.DBus.Error.Disconnected")),
            FRESH,
            HELD,
        ]);
        let (installed_tx, installed_rx) = tokio::sync::watch::channel(true);
        let rule = Gated(installed_rx);
        let (_tx, mut items) = futures_channel::mpsc::unbounded::<SignalItem>();
        let (captured, guard) = hytte_config::test_support::capture();
        let looping = agent_loop(
            &rule,
            &mut items,
            || script.register(),
            || async { Ok(true) },
            TEST_RAMP,
        );
        let check = async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert_eq!(
                script.made(),
                1,
                "the start-up attempt failed with the connection"
            );
            installed_tx.send_replace(false);
            tokio::time::sleep(Duration::from_secs(15)).await;
            assert_eq!(script.made(), 3, "the retry and the first re-check");
        };
        tokio::select! {
            () = looping => panic!("the loop never ends"),
            () = check => {}
        }
        drop(guard);
        assert_eq!(
            captured.messages_at(tracing::Level::INFO),
            ["bluetooth pairing agent registered after earlier attempts failed"],
            "one registration, one line"
        );
        assert_eq!(passes(&captured), ["Owed", "Repeat"]);
    }

    /// A registration cut off by a wake after bluetoothd took it still says
    /// its `info!` line (#1737 review, NIT-1). The in-flight `RegisterAgent`
    /// is dropped on the wake before its answer is read, so nothing was
    /// logged; the `Owed` registration that follows is answered
    /// `AlreadyExists`, and its line is the only one for that bluetoothd.
    ///
    /// **Falsification:** log on the answer alone (`Held` at `debug!`
    /// whatever the pass), and bluetoothd is never said to have been
    /// registered with.
    #[tokio::test(start_paused = true)]
    async fn a_registration_cut_off_by_a_wake_after_bluetoothd_took_it_is_still_said() {
        let made = Cell::new(0_u32);
        let (tx, mut items) = futures_channel::mpsc::unbounded::<SignalItem>();
        let (captured, guard) = hytte_config::test_support::capture();
        let looping = agent_loop(
            &Installed,
            &mut items,
            || {
                made.set(made.get() + 1);
                let first = made.get() == 1;
                async move {
                    if first {
                        // bluetoothd took it; the answer never gets read.
                        std::future::pending::<Result<Registered, BusError>>().await
                    } else {
                        HELD
                    }
                }
            },
            || async { Ok(true) },
            TEST_RAMP,
        );
        let check = async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert_eq!(made.get(), 1, "the start-up registration is in flight");
            tx.unbounded_send(noc_item("org.bluez", ":1.6", ":1.7"))
                .expect("loop is listening");
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert_eq!(made.get(), 2, "the wake registered again");
        };
        tokio::select! {
            () = looping => panic!("the loop never ends"),
            () = check => {}
        }
        drop(guard);
        assert_eq!(
            captured.messages_at(tracing::Level::INFO),
            ["bluetooth pairing agent registered"]
        );
    }

    /// A rule lost for good keeps the agent registered on the re-check for
    /// as long as it is out, at the cost the re-check has at start-up
    /// (#1710): three at `RULE_RECHECK.first`, then one every
    /// `RULE_RECHECK.then`. Only the first is said at `info!`, since
    /// bluetoothd holds the agent for every one after it.
    ///
    /// And the loop does not spin while the rule is out. The wait for the
    /// rule to go is armed once, with the rule in, and never on any of the
    /// re-checks (`Counted` counts, and fails a busy loop).
    ///
    /// **Falsification:** arm the wait for the rule to go in the wait for
    /// the rule as well, or let the loss leave the loop in the wait with the
    /// rule in, and `Counted` fails the test as a busy loop. Owe every
    /// re-check after a loss (`Pass::Owed`), and every one is said at `info!`.
    #[tokio::test(start_paused = true)]
    async fn a_rule_lost_for_good_is_rechecked_without_spinning() {
        let start = tokio::time::Instant::now();
        let made = RefCell::new(Vec::<Duration>::new());
        let (installed_tx, installed_rx) = tokio::sync::watch::channel(true);
        let rule = Counted::new(installed_rx);
        let (_tx, mut items) = futures_channel::mpsc::unbounded::<SignalItem>();
        let (captured, guard) = hytte_config::test_support::capture();
        let (first, then) = (RULE_RECHECK.first, RULE_RECHECK.then);
        let lost_at = Duration::from_secs(5);
        let until = lost_at + Duration::from_mins(30);

        let looping = agent_loop(
            &rule,
            &mut items,
            || {
                made.borrow_mut().push(start.elapsed());
                // Each connection's first registration is taken fresh: the
                // start-up one, and the first re-check after the loss.
                let answer = if made.borrow().len() <= 2 {
                    FRESH
                } else {
                    HELD
                };
                async move { answer }
            },
            || async { Ok(true) },
            TEST_RAMP,
        );
        let check = async {
            tokio::time::sleep_until(start + lost_at).await;
            assert_eq!(rule.armed(), 1, "the wait with the rule in");
            installed_tx.send_replace(false);
            tokio::time::sleep_until(start + until).await;
        };
        tokio::select! {
            () = looping => panic!("the loop never ends while its stream is open"),
            () = check => {}
        }
        drop(guard);
        let mut expected = vec![Duration::ZERO];
        expected.extend([1, 2, 3].map(|n| lost_at + first * n));
        let mut at = lost_at + first * 3 + then;
        while at < until {
            expected.push(at);
            at += then;
        }
        assert_eq!(*made.borrow(), expected);
        assert_eq!(
            rule.armed(),
            1,
            "the wait for the rule to go was armed again while the rule was out"
        );
        assert_eq!(
            captured.messages_at(tracing::Level::INFO),
            [
                "bluetooth pairing agent registered",
                "bluetooth pairing agent registered"
            ],
            "the start-up registration and the first on the new connection"
        );
    }

    /// A rule that comes back is watched for going again (#1710). An ordinary
    /// reconnect, whose rule is back well inside the first re-check, costs
    /// the marker's registration and nothing from the timer; a second loss
    /// after it is re-checked as the first would have been.
    ///
    /// The passes are read off the loop's `debug!` line as well as the
    /// registrations off the stand-in. A repeat on the rule's return goes
    /// out beside the marker's registration, and whichever the in-flight
    /// wait polls first decides whether the repeat reaches the stand-in
    /// before the marker cuts it short. Its `debug!` line is there either
    /// way.
    ///
    /// **Falsification:** let the rule's return repeat the registration
    /// after a loss (ignore `rule_lost`), and a pass too many goes out (and,
    /// when the repeat is polled first, a registration too many); stop
    /// waiting for the rule to go after a first loss (arm the loss arm only
    /// while `!rule_lost`), and the second loss is never re-checked.
    #[tokio::test(start_paused = true)]
    async fn a_rule_that_comes_back_is_watched_for_going_again() {
        let start = tokio::time::Instant::now();
        let made = RefCell::new(Vec::<Duration>::new());
        let (installed_tx, installed_rx) = tokio::sync::watch::channel(true);
        let rule = Counted::new(installed_rx);
        let (tx, mut items) = futures_channel::mpsc::unbounded::<SignalItem>();
        let (captured, guard) = hytte_config::test_support::capture();
        let first = RULE_RECHECK.first;
        let (lost, back, lost_again) = (
            Duration::from_secs(1),
            Duration::from_secs(3),
            Duration::from_secs(5),
        );

        let looping = agent_loop(
            &rule,
            &mut items,
            || {
                made.borrow_mut().push(start.elapsed());
                async { FRESH }
            },
            || async { Ok(true) },
            TEST_RAMP,
        );
        let check = async {
            tokio::time::sleep_until(start + lost).await;
            installed_tx.send_replace(false);
            tokio::time::sleep_until(start + back).await;
            tx.unbounded_send(SignalItem::Resubscribed)
                .expect("loop is listening");
            installed_tx.send_replace(true);
            tokio::time::sleep_until(start + lost_again).await;
            installed_tx.send_replace(false);
            tokio::time::sleep_until(start + lost_again + RULE_RECHECK.then).await;
        };
        tokio::select! {
            () = looping => panic!("the loop never ends while its stream is open"),
            () = check => {}
        }
        drop(guard);
        assert_eq!(
            *made.borrow(),
            [
                Duration::ZERO,
                back,
                lost_again + first,
                lost_again + first * 2,
                lost_again + first * 3,
            ],
            "the start-up registration, the marker's, and the second loss's re-checks"
        );
        assert_eq!(
            passes(&captured),
            ["Owed", "Owed", "Repeat", "Repeat", "Repeat"],
            "the start-up registration, the marker's, and the second loss's re-checks"
        );
    }
}

// ── System tests: the agent's sender check over a real bus ───────────────────
//
// What only a broker can show: that each `Agent1` method reads its sender off
// the call and answers bluetoothd — whoever owns `org.bluez` — and refuses
// everyone else before raising a prompt or touching the reply slot. The agent
// is mounted on an ephemeral `dbus-daemon`, one connection owns `org.bluez`
// the way bluetoothd does, and another owns nothing. The `BusGuard` /
// `ephemeral_bus` harness is `wifi::nm_agent`'s, copied per module as this
// crate does (`devices.rs` and `screensaver.rs` carry the same copy). Run with:
//   cargo test -p hytte-services --features system-tests --lib bluetooth::agent
#[cfg(all(test, feature = "system-tests"))]
mod system_tests {
    use super::{
        AGENT_PATH, AgentReply, BLUEZ_BUS_NAME, PairAgent, PairPrompt, ReplySlot, answer_in,
    };
    use crate::bluetooth::trust::fake::FakeBus;
    use crate::bluetooth::trust::read_trusted;
    use futures_signals::signal::Mutable;
    use hytte_bus::test_support::SharedConnection;
    use std::path::PathBuf;
    use std::process::Stdio;
    use std::sync::Arc;
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::{Child, Command};
    use tokio::sync::Mutex as AsyncMutex;
    use zbus::Connection;
    use zbus::OwnedObjectPath;
    use zbus::connection::Builder;

    /// Upper bound on any one round trip. A liveness guard, not a latency
    /// assertion: the same number and the same reasoning as
    /// `wifi::nm_agent`'s budget.
    const DBUS_REPLY_BUDGET: Duration = Duration::from_secs(30);

    const AGENT_IFACE: &str = "org.bluez.Agent1";
    const DEVICE: &str = "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF";
    const REJECTED: &str = "org.bluez.Error.Rejected";

    /// Kills the spawned `dbus-daemon` on drop (see `wifi::nm_agent`).
    struct BusGuard {
        child: Option<Child>,
        _tmp: TempDir,
        address: String,
    }

    impl Drop for BusGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.child.take() {
                let _ = child.start_kill();
                tokio::task::block_in_place(|| {
                    let handle = tokio::runtime::Handle::current();
                    let _ = handle.block_on(child.wait());
                });
            }
        }
    }

    /// Spawn a fresh `dbus-daemon` and return a guard that kills it on drop.
    async fn ephemeral_bus() -> BusGuard {
        let tmp = TempDir::new().expect("create tempdir for dbus-daemon");
        let socket: PathBuf = tmp.path().join("bus");
        let address = format!("unix:path={}", socket.display());

        let config = tmp.path().join("session.conf");
        std::fs::write(
            &config,
            format!(
                r#"<?xml version="1.0"?>
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>{address}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#
            ),
        )
        .expect("write dbus-daemon config");

        let mut child = Command::new("dbus-daemon")
            .arg("--config-file")
            .arg(&config)
            .arg("--print-address=1")
            .arg("--nofork")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn dbus-daemon — install package `dbus` if missing");

        let stdout = child.stdout.take().expect("dbus-daemon stdout");
        let mut lines = BufReader::new(stdout).lines();
        let printed = tokio::time::timeout(DBUS_REPLY_BUDGET, lines.next_line())
            .await
            .expect("dbus-daemon address timeout")
            .expect("dbus-daemon read address")
            .expect("dbus-daemon closed stdout");
        assert!(
            printed.contains("unix:path="),
            "unexpected dbus-daemon address: {printed}"
        );

        BusGuard {
            child: Some(child),
            _tmp: tmp,
            address,
        }
    }

    /// The agent under test, mounted on the bus, plus the two slots it raises
    /// prompts on and waits in.
    struct Mounted {
        /// Keeps the agent mounted; never read.
        _server: Connection,
        /// The agent's unique name, which every proxy addresses.
        dest: String,
        pending: Arc<ReplySlot>,
        banner: Mutable<Option<PairPrompt>>,
        /// The agent's device bus, which records where each `Trusted` read
        /// was sent.
        devices: Arc<FakeBus>,
    }

    /// Mount a `PairAgent`, built exactly as production builds it: its caller
    /// check asks the bus each call arrives on, which here is this test's.
    /// The agent is staged on the connection's builder, so its object server
    /// dispatches before anything can be read off the socket
    /// (`wifi::nm_agent`'s `mount_and_proxy` has the whole argument, #756).
    async fn mount(guard: &BusGuard) -> Mounted {
        let pending: Arc<ReplySlot> = Arc::new(AsyncMutex::new(None));
        let banner: Mutable<Option<PairPrompt>> = Mutable::new(None);
        let devices = Arc::new(FakeBus::new());
        let agent = PairAgent::new(
            pending.clone(),
            banner.clone(),
            devices.clone(),
            crate::bluetooth::trust::Pairings::default(),
        );
        let server = Builder::address(guard.address.as_str())
            .serve_at(AGENT_PATH, agent)
            .build()
            .await
            .expect("mount the agent");
        let dest = server
            .unique_name()
            .expect("server has a unique name")
            .to_string();
        Mounted {
            _server: server,
            dest,
            pending,
            banner,
            devices,
        }
    }

    /// A proxy to the agent from a fresh connection that owns `name`
    /// (`org.bluez` for bluetoothd, `None` for anyone else).
    async fn proxy(
        guard: &BusGuard,
        mounted: &Mounted,
        name: Option<&str>,
    ) -> zbus::Proxy<'static> {
        let mut builder = Builder::address(guard.address.as_str());
        if let Some(name) = name {
            builder = builder.name(name);
        }
        let client = builder.build().await.expect("connect a client to the bus");
        zbus::Proxy::new(&client, mounted.dest.clone(), AGENT_PATH, AGENT_IFACE)
            .await
            .expect("build Agent1 proxy")
    }

    fn device() -> OwnedObjectPath {
        OwnedObjectPath::try_from(DEVICE).expect("a valid object path")
    }

    /// Wait until the banner shows a prompt, and return it.
    async fn shown(banner: &Mutable<Option<PairPrompt>>) -> PairPrompt {
        let end = tokio::time::Instant::now() + DBUS_REPLY_BUDGET;
        while tokio::time::Instant::now() < end {
            if let Some(prompt) = banner.get_cloned() {
                return prompt;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("no prompt was raised within {DBUS_REPLY_BUDGET:?}");
    }

    /// Assert the result is an error reply named exactly `expected`.
    fn assert_error_name_is<T: std::fmt::Debug>(result: &Result<T, zbus::Error>, expected: &str) {
        match result {
            Err(zbus::Error::MethodError(name, _detail, _reply)) => {
                assert_eq!(name.as_str(), expected);
            }
            // zbus 6 reports a reply whose name `fdo::Error` defines as
            // `Error::FDO`, every other name as a `MethodError` (#1469).
            Err(zbus::Error::FDO(fdo)) => {
                assert_eq!(zbus::DBusError::name(&**fdo).as_str(), expected);
            }
            Err(other) => panic!("expected MethodError {expected:?}, got {other:?}"),
            Ok(value) => panic!("expected MethodError {expected:?}, got Ok({value:?})"),
        }
    }

    /// Every method that raises a prompt, called by a peer that is not
    /// bluetoothd, is rejected at once: no banner, nothing in the reply
    /// slot. bluetoothd's own request on the same agent is still asked and
    /// answered.
    ///
    /// **Falsification:** drop the `admit` call from any of
    /// `request_pin_code`, `request_passkey`, `request_confirmation`,
    /// `request_authorization` or `authorize_service`, and the intruder's
    /// request raises a banner and waits on it, so its "rejected at once"
    /// expectation times out.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_from_a_peer_that_is_not_bluez_is_rejected_and_raises_no_prompt() {
        const A2DP: &str = "0000110d-0000-1000-8000-00805f9b34fb";

        let guard = ephemeral_bus().await;
        let mounted = mount(&guard).await;
        let intruder = proxy(&guard, &mounted, None).await;
        let bluez = proxy(&guard, &mounted, Some(BLUEZ_BUS_NAME)).await;

        for method in [
            "RequestPinCode",
            "RequestPasskey",
            "RequestConfirmation",
            "RequestAuthorization",
            "AuthorizeService",
        ] {
            let asked = async {
                match method {
                    "RequestConfirmation" => {
                        intruder.call_method(method, &(device(), 123_456_u32)).await
                    }
                    "AuthorizeService" => {
                        intruder
                            .call_method(method, &(device(), A2DP.to_string()))
                            .await
                    }
                    _ => intruder.call_method(method, &(device(),)).await,
                }
            };
            let refused = tokio::time::timeout(DBUS_REPLY_BUDGET, asked)
                .await
                .unwrap_or_else(|_| {
                    panic!("{method} from an intruder waited on a prompt instead of being rejected")
                });
            assert_error_name_is(&refused, REJECTED);
            assert!(
                mounted.banner.get_cloned().is_none(),
                "{method}: no banner raised"
            );
            assert!(
                mounted.pending.lock().await.is_none(),
                "{method}: nothing put in the reply slot"
            );
        }

        // bluetoothd, on the same agent, is asked as before.
        let call = tokio::spawn(async move {
            bluez
                .call::<_, _, ()>("RequestConfirmation", &(device(), 123_456_u32))
                .await
        });
        let prompt = shown(&mounted.banner).await;
        assert_eq!(prompt.passkey, Some(123_456));
        answer_in(&mounted.pending, prompt.id, AgentReply::Confirm).await;
        tokio::time::timeout(DBUS_REPLY_BUDGET, call)
            .await
            .expect("bluetoothd's request did not return in time")
            .expect("request task panicked")
            .expect("bluetoothd's confirmed request returned an error");
    }

    /// A `Cancel` from a peer that is not bluetoothd is rejected and cancels
    /// nothing: bluetoothd's waiting request keeps its banner and its reply
    /// slot, and the user's answer still reaches it.
    ///
    /// **Falsification:** drop the `admit` call from `cancel` and the
    /// intruder's cancel succeeds, rejecting bluetoothd's request, so the
    /// refusal assertion fails.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancel_from_a_peer_that_is_not_bluez_leaves_the_request_waiting() {
        let guard = ephemeral_bus().await;
        let mounted = mount(&guard).await;
        let intruder = proxy(&guard, &mounted, None).await;
        let bluez = proxy(&guard, &mounted, Some(BLUEZ_BUS_NAME)).await;

        let call = tokio::spawn(async move {
            bluez
                .call::<_, _, ()>("RequestAuthorization", &(device(),))
                .await
        });
        let prompt = shown(&mounted.banner).await;

        let cancel: Result<(), zbus::Error> =
            tokio::time::timeout(DBUS_REPLY_BUDGET, intruder.call("Cancel", &()))
                .await
                .expect("Cancel did not return in time");
        assert_error_name_is(&cancel, REJECTED);
        assert_eq!(
            mounted.banner.get_cloned().map(|p| p.id),
            Some(prompt.id),
            "a refused cancel leaves bluetoothd's banner up"
        );
        assert!(
            mounted.pending.lock().await.is_some(),
            "a refused cancel leaves bluetoothd's request waiting"
        );
        assert!(!call.is_finished(), "bluetoothd's request is still pending");

        answer_in(&mounted.pending, prompt.id, AgentReply::Confirm).await;
        tokio::time::timeout(DBUS_REPLY_BUDGET, call)
            .await
            .expect("bluetoothd's request did not return in time")
            .expect("request task panicked")
            .expect("bluetoothd's authorized request returned an error");
    }

    /// `AuthorizeService` over the wire: bluetoothd's request raises the
    /// prompt with the service's name and gets `Ok` on Allow and `Rejected`
    /// on Deny; anyone else's is rejected without a prompt. Before each
    /// prompt, the device's `Trusted` is read from the unique name of the
    /// bluetoothd that sent the request, the sender the caller check
    /// verified, and never from `org.bluez` (#1614 review, LOW-1).
    ///
    /// **Falsification:** hand `authorize_service_for` `"org.bluez"` instead
    /// of the header's sender and the recorded destinations are wrong.
    #[tokio::test(flavor = "multi_thread")]
    async fn authorize_service_asks_for_bluez_and_refuses_anyone_else() {
        const A2DP: &str = "0000110d-0000-1000-8000-00805f9b34fb";

        let guard = ephemeral_bus().await;
        let mounted = mount(&guard).await;
        let intruder = proxy(&guard, &mounted, None).await;
        let bluez = proxy(&guard, &mounted, Some(BLUEZ_BUS_NAME)).await;
        let bluez_name = bluez
            .connection()
            .unique_name()
            .expect("bluetoothd's connection has a unique name")
            .to_string();

        let refused: Result<(), zbus::Error> = tokio::time::timeout(
            DBUS_REPLY_BUDGET,
            intruder.call("AuthorizeService", &(device(), A2DP.to_string())),
        )
        .await
        .expect("a refused request is rejected at once");
        assert_error_name_is(&refused, REJECTED);
        assert!(mounted.banner.get_cloned().is_none(), "no banner raised");

        for (answer, allowed) in [(AgentReply::Confirm, true), (AgentReply::Reject, false)] {
            let call = {
                let bluez = bluez.clone();
                tokio::spawn(async move {
                    bluez
                        .call::<_, _, ()>("AuthorizeService", &(device(), A2DP.to_string()))
                        .await
                })
            };
            let prompt = shown(&mounted.banner).await;
            assert_eq!(prompt.kind, super::PromptKind::AuthorizeService);
            assert_eq!(prompt.service.as_deref(), Some("audio streaming (A2DP)"));
            answer_in(&mounted.pending, prompt.id, answer).await;
            let reply = tokio::time::timeout(DBUS_REPLY_BUDGET, call)
                .await
                .expect("AuthorizeService did not return in time")
                .expect("request task panicked");
            if allowed {
                reply.expect("Allow admits the service");
            } else {
                assert_error_name_is(&reply, REJECTED);
            }
            // The request takes its prompt down before it replies, so the
            // next round's prompt is its own.
            assert!(
                mounted.banner.get_cloned().is_none(),
                "the prompt comes down with the reply"
            );
        }
        assert_eq!(
            mounted.devices.trusted_reads(),
            vec![bluez_name.clone(), bluez_name],
            "each request's Trusted read goes to the bluetoothd that sent it, by its \
             unique name; the intruder's refused request reads nothing"
        );
    }

    /// A stand-in for a bluetoothd's `org.bluez.Device1` object: the one
    /// property the trust read asks for. zbus serves its
    /// `org.freedesktop.DBus.Properties` for it.
    struct FakeDevice {
        trusted: bool,
    }

    #[zbus::interface(name = "org.bluez.Device1")]
    impl FakeDevice {
        #[zbus(property)]
        fn trusted(&self) -> bool {
            self.trusted
        }
    }

    /// Whether `name` has an owner on the bus `shared` is connected to.
    async fn has_owner(shared: &SharedConnection, name: &str) -> bool {
        hytte_bus::call_with(shared, "org.freedesktop.DBus")
            .at_path("/org/freedesktop/DBus")
            .iface("org.freedesktop.DBus")
            .method("NameHasOwner")
            .args((name.to_owned(),))
            .send::<bool>()
            .await
            .expect("NameHasOwner")
    }

    /// The real `Trusted` read (`trust::read_trusted`, what `SystemBluez`
    /// runs on the system bus) on a real bus: it asks the bluetoothd it is
    /// handed, by unique name, and answers what that one says, even while
    /// something else owns `org.bluez` and says otherwise. Once that
    /// bluetoothd is gone, the read fails instead of reaching anyone, which is
    /// what keeps it from D-Bus-activating a stopped one (#1614 review,
    /// LOW-1).
    ///
    /// **Falsification:** address the read to `org.bluez` in `read_trusted`
    /// and the decoy that owns that name answers `false`, and keeps answering
    /// once the asking bluetoothd is gone.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_trust_read_asks_the_calling_bluetoothd_by_its_unique_name() {
        let guard = ephemeral_bus().await;
        // The bluetoothd whose request is being answered: owns no name.
        let asking = Builder::address(guard.address.as_str())
            .serve_at(DEVICE, FakeDevice { trusted: true })
            .build()
            .await
            .expect("connect the asking bluetoothd");
        let asking_name = asking
            .unique_name()
            .expect("the asking bluetoothd has a unique name")
            .to_string();
        // Whoever owns `org.bluez` here, with the opposite answer.
        let _decoy = Builder::address(guard.address.as_str())
            .name(BLUEZ_BUS_NAME)
            .serve_at(DEVICE, FakeDevice { trusted: false })
            .build()
            .await
            .expect("connect the decoy");
        let shared = SharedConnection::for_test_system(
            hytte_bus::test_support::connect(guard.address.as_str())
                .await
                .expect("connect the reader"),
        );
        let read = |to: &str| hytte_bus::call_with(&shared, to);

        let trusted =
            tokio::time::timeout(DBUS_REPLY_BUDGET, read_trusted(read, &asking_name, DEVICE))
                .await
                .expect("the read did not return in time");
        assert_eq!(
            trusted.ok(),
            Some(true),
            "the read asks the bluetoothd that called, not org.bluez's owner"
        );

        // That bluetoothd goes away; its unique name is never handed out again.
        asking.close().await.expect("close the asking bluetoothd");
        let end = tokio::time::Instant::now() + DBUS_REPLY_BUDGET;
        while has_owner(&shared, &asking_name).await {
            assert!(
                tokio::time::Instant::now() < end,
                "the bus never dropped {asking_name}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let gone =
            tokio::time::timeout(DBUS_REPLY_BUDGET, read_trusted(read, &asking_name, DEVICE))
                .await
                .expect("the read did not return in time");
        assert!(
            gone.is_err(),
            "a read for a bluetoothd that is gone fails, got {gone:?}"
        );
    }

    /// The methods that raise no prompt are checked too: bluetoothd gets its
    /// empty reply, anyone else `Rejected`.
    ///
    /// **Falsification:** drop the `admit` call from any of the three and
    /// the intruder's call succeeds.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_methods_without_a_prompt_answer_only_bluez() {
        async fn all_three(proxy: &zbus::Proxy<'_>) -> [Result<(), zbus::Error>; 3] {
            let release = proxy.call("Release", &()).await;
            let pin = proxy
                .call("DisplayPinCode", &(device(), "0000".to_string()))
                .await;
            let passkey = proxy
                .call("DisplayPasskey", &(device(), 123_456_u32, 0_u16))
                .await;
            [release, pin, passkey]
        }

        let guard = ephemeral_bus().await;
        let mounted = mount(&guard).await;
        let intruder = proxy(&guard, &mounted, None).await;
        let bluez = proxy(&guard, &mounted, Some(BLUEZ_BUS_NAME)).await;

        let from_bluez = tokio::time::timeout(DBUS_REPLY_BUDGET, all_three(&bluez))
            .await
            .expect("the calls did not return in time");
        for reply in &from_bluez {
            assert!(reply.is_ok(), "bluetoothd was refused: {reply:?}");
        }

        let from_intruder = tokio::time::timeout(DBUS_REPLY_BUDGET, all_three(&intruder))
            .await
            .expect("the calls did not return in time");
        for reply in &from_intruder {
            assert_error_name_is(reply, REJECTED);
        }
    }
}

// ── System tests: the registration through the system connection ────────────
//
// The production registration, through the process-global system connection,
// against a real `dbus-daemon` that counts its `org.bluez` activations, in a
// re-exec'd child (#1652). A child module, not a file under `tests/`, because
// the registration is private; and not `system_tests` above, whose agent is
// mounted on a test connection rather than the system one.
#[cfg(all(test, feature = "system-tests"))]
mod real_bus;
