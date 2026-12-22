//! `NetworkManager` `org.freedesktop.NetworkManager.SecretAgent` D-Bus
//! interface implementation.
//!
//! `NetworkManager` asks a registered secret agent for the credentials it can't
//! find in its own keyring (a freshly-typed Wi-Fi passphrase, for example). The
//! agent registers an object with NM's `AgentManager`; NM then records our
//! connection's *unique* name and issues `GetSecrets` callbacks on it — no
//! well-known bus name is involved, unlike the iwd agent. So this agent needs
//! no `<allow own=...>` system-bus policy entry; NM's own policy already lets a
//! console user register a secret agent.
//!
//! It reuses the exact same waiter/prompt plumbing as [`super::agent::IwdAgent`]
//! (`NEXT_ID` → oneshot into `waiters` → surface a [`PromptRequest`] → await),
//! so `submit_prompt`/`cancel_prompt` and the prompt overlay work unchanged.

use futures_channel::oneshot;
use futures_signals::signal::Mutable;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::sync::Mutex as AsyncMutex;
use zbus::{OwnedObjectPath, OwnedVariant, Variant};

use super::types::{PromptKind, PromptRequest};
use super::{NEXT_ID, WaitersMap};
use crate::wifi_backend::NM_BUS_NAME;

// ── Agent error ────────────────────────────────────────────────────────────────

/// Errors returned to `NetworkManager` from the secret agent.
///
/// The `#[zbus(prefix)]` maps each variant to the D-Bus error name NM
/// registers for its `NMSecretAgentError` domain: the interface name, a dot,
/// then the enum value's nick, with no `.Error` segment in between
/// (`register_error_domain` in NM's `src/libnm-core-impl/nm-errors.c`, nicks
/// in `src/libnm-core-public/nm-errors.h`, NM 1.58). `GDBus` maps a reply
/// carrying one of those names back to the `NM_SECRET_AGENT_ERROR` code, and
/// NM acts on the code:
///   * `NoSecrets` → NM asks the next agent, or fails the request (we hold no
///     secrets of our own).
///   * `UserCanceled` → the user dismissed the prompt. NM stops asking other
///     agents and fails the request as cancelled (`nm-agent-manager.c`,
///     `_con_get_request_done`).
///
/// Until this was corrected the prefix read `…SecretAgent.Error`, a name NM
/// has never registered. NM saw every one of these replies as an unknown
/// error, so a dismissed prompt sent it on to the next agent instead of
/// cancelling the request.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.NetworkManager.SecretAgent")]
enum NmAgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    NoSecrets(String),
    UserCanceled(String),
    /// The call did not come from `NetworkManager`: its sender is not the
    /// current owner of `org.freedesktop.NetworkManager`.
    /// `NM_SECRET_AGENT_ERROR_PERMISSION_DENIED`, which `nm-errors.h`
    /// describes as "the caller (ie, `NetworkManager`) is not authorized to
    /// make this request".
    PermissionDenied(String),
}

// ── Constants ──────────────────────────────────────────────────────────────────

/// The 802-11 wireless-security setting NM asks us to fill for a PSK network.
const WIRELESS_SECURITY_SETTING: &str = "802-11-wireless-security";

/// The `vpn` setting NM asks us to fill for a VPN connection's credentials.
const VPN_SETTING: &str = "vpn";

/// Default VPN secret key when NM gives no usable hint. The overwhelmingly
/// common single-secret VPN case (`OpenVPN` / PPTP / L2TP user auth, many
/// plugins) keys the credential under `"password"`.
const VPN_DEFAULT_SECRET_KEY: &str = "password";

/// Default wireless-security secret key when NM's `hints` are absent, empty,
/// or contain nothing we recognise. WPA/WPA2/WPA3-Personal (`psk`) is the
/// overwhelmingly common case and today's pre-existing behaviour — an
/// unrecognised hint must fall back here, never be passed through blindly.
const WIRELESS_DEFAULT_SECRET_KEY: &str = "psk";

/// Wireless-security secret keys we recognise out of NM's `hints`, each
/// naming the credential for a different `key-mgmt`:
///   * `"psk"` — WPA/WPA2/WPA3-Personal (`wpa-psk`, `sae`).
///   * `"wep-key0"` — static WEP (`key-mgmt = "none"`).
///   * `"leap-password"` — dynamic WEP / Cisco LEAP (`key-mgmt = "ieee8021x"`).
const RECOGNISED_WIRELESS_SECRET_KEYS: &[&str] = &["psk", "wep-key0", "leap-password"];

/// `NMSecretAgentGetSecretsFlags` bit 0 — `ALLOW_INTERACTION`. When unset, NM
/// only wants secrets it can return without prompting the user, so we must not
/// pop a passphrase dialog.
const FLAG_ALLOW_INTERACTION: u32 = 0x1;

/// `NMSecretAgentGetSecretsFlags` bit 1 — `REQUEST_NEW`. NM sets this when it
/// is re-asking because the secret we (or another agent) last supplied was
/// rejected — a stateless, per-call, authoritative "the last secret was
/// wrong" bit. Mapped into [`PromptRequest::prior_failure`] so the overlay can
/// render error feedback on the reopened prompt.
const FLAG_REQUEST_NEW: u32 = 0x2;

/// A connection settings dict: `a{sa{sv}}` — setting name → (key → value).
type ConnectionDict = HashMap<String, HashMap<String, OwnedVariant>>;

// ── Agent ─────────────────────────────────────────────────────────────────────

#[derive(Clone)]
pub(super) struct NmAgent {
    prompts: Mutable<Option<PromptRequest>>,
    waiters: WaitersMap,
    /// Which request each of this agent's in-flight waiters answers, so a
    /// `CancelGetSecrets` can name the ones it means. Shared across the clones
    /// the object server takes on every re-mount, like `waiters`.
    ///
    /// Only ever locked **while holding `waiters`** when inserting or taking
    /// entries (see `get_secrets` and `cancel_get_secrets`), so a cancel never
    /// sees a waiter without its key or a key without its waiter.
    inflight: Arc<AsyncMutex<HashMap<u64, RequestKey>>>,
    /// Admits a call only from `NetworkManager`: the current owner of
    /// `org.freedesktop.NetworkManager`, looked up on the call's own
    /// connection when it arrives.
    caller: hytte_bus::CallerCheck,
}

impl NmAgent {
    /// An agent surfacing its prompts on `prompts` and parking their answers
    /// in `waiters` — the service-wide handles `submit_prompt`/`cancel_prompt`
    /// resolve — and answering only `NetworkManager`.
    pub(super) fn new(prompts: Mutable<Option<PromptRequest>>, waiters: WaitersMap) -> Self {
        Self {
            prompts,
            waiters,
            inflight: Arc::default(),
            caller: hytte_bus::caller_check(NM_BUS_NAME),
        }
    }

    /// Answer a `method` call only if it came from `NetworkManager`.
    ///
    /// The agent is exported on our system connection's unique name, so any
    /// peer the bus policy lets through can call it, not only NM. Unchecked,
    /// such a peer could raise a passphrase prompt that reads like NM's and
    /// collect what the user types, or cancel NM's real requests. Every
    /// method checks first and touches nothing (no prompt, no waiter) when
    /// the check refuses. NM's policy file lets only root send to this
    /// interface, so this stops a root process other than NM from reaching
    /// NM's requests **through this interface**. The iwd agent shares the
    /// same prompt slot and waiters; it answers only iwd, and its `Cancel`
    /// reaches only the requests it raised itself (#1605).
    ///
    /// The owner is looked up per call ([`hytte_bus::CallerCheck`]), on `conn`,
    /// the connection the call arrived on: NM keeps its registry of agents in
    /// memory and re-learns it after a restart under a new unique name, and a
    /// cached owner would refuse it.
    async fn admit(
        &self,
        conn: &zbus::Connection,
        header: &zbus::message::Header<'_>,
        method: &str,
    ) -> Result<(), NmAgentError> {
        self.caller.check(conn, header).await.map_err(|refused| {
            tracing::warn!(
                method,
                %refused,
                "NM SecretAgent: refused a call that did not come from NetworkManager",
            );
            NmAgentError::PermissionDenied(format!(
                "only {} may call this agent: {refused}",
                self.caller.name()
            ))
        })
    }
}

/// What NM names a `GetSecrets` request by when it cancels one: the
/// connection and the setting whose secrets were asked for.
/// `CancelGetSecrets(connection_path, setting_name)` applies to exactly the
/// pending requests with that pair, and NM can have several in flight with
/// one agent at once — a VPN and a Wi-Fi join, say.
#[derive(Clone, Debug, Eq, PartialEq)]
struct RequestKey {
    connection_path: String,
    setting_name: String,
}

/// Remove and return the ids of every in-flight request `key` names.
fn take_matching(inflight: &mut HashMap<u64, RequestKey>, key: &RequestKey) -> Vec<u64> {
    inflight
        .extract_if(|_, pending| *pending == *key)
        .map(|(id, _)| id)
        .collect()
}

/// Clear the prompt slot **only if it still shows request `id`'s prompt**.
///
/// The slot holds one prompt, and a second `GetSecrets` replaces the first on
/// screen while the first is still pending. Clearing it unconditionally — as
/// both the completion path and `CancelGetSecrets` did — let the *earlier*
/// request ending wipe the *later* one's prompt while it was still waiting for
/// an answer. A single `lock_mut`, so the check and the clear cannot be split
/// by another writer, and no change is signalled when the slot is left alone.
fn clear_prompt_if_shown(prompts: &Mutable<Option<PromptRequest>>, id: u64) {
    let mut slot = prompts.lock_mut();
    if slot.as_ref().is_some_and(|shown| shown.id == id) {
        *slot = None;
    }
}

// ── Connection-dict helpers ────────────────────────────────────────────────────

/// Read a `String`-typed value out of one of the connection dict's settings.
fn setting_str(connection: &ConnectionDict, setting: &str, key: &str) -> Option<String> {
    connection
        .get(setting)
        .and_then(|s| s.get(key))
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| String::try_from(v).ok())
}

/// Derive the SSID from a connection dict's `802-11-wireless.ssid` byte array,
/// falling back to `connection.id` (the profile name) and finally the empty
/// string. NM stores the SSID as `ay` (a byte array).
fn ssid_from_connection(connection: &ConnectionDict) -> String {
    let from_ssid = connection
        .get("802-11-wireless")
        .and_then(|w| w.get("ssid"))
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| <Vec<u8>>::try_from(v).ok())
        .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string())
        .filter(|s| !s.is_empty());

    from_ssid
        // Fall back to the human-readable connection id.
        .or_else(|| setting_str(connection, "connection", "id"))
        .unwrap_or_default()
}

/// Derive a security string from the connection's
/// `802-11-wireless-security.key-mgmt`, normalised to the same vocabulary the
/// iwd backend uses (`"psk"`, `"8021x"`, `"wep"`, `"open"`). Defaults to
/// `"psk"` when NM is asking for wireless-security secrets but no key-mgmt is
/// present (the overwhelmingly common case is WPA-PSK).
fn security_from_connection(connection: &ConnectionDict) -> String {
    let key_mgmt =
        setting_str(connection, WIRELESS_SECURITY_SETTING, "key-mgmt").unwrap_or_default();
    match key_mgmt.as_str() {
        "wpa-eap" | "wpa-eap-suite-b-192" => "8021x".to_string(),
        "none" | "ieee8021x" => "wep".to_string(),
        // "wpa-psk", "sae", "wpa-none", or unknown → treat as PSK.
        _ => "psk".to_string(),
    }
}

/// Decide which key to nest the wireless-security secret under.
///
/// NM names the secret it actually wants in `hints` — mirrors
/// [`vpn_secret_keys_to_prompt`]'s precedent of trusting NM's hint list, but
/// simpler: wireless has no equivalent of `vpn.secrets` to check off, and NM
/// doesn't qualify these hints as `"<setting>.<key>"` the way it sometimes
/// does for VPN, so hints here are always bare candidate secret names.
///
/// **Conservative default:** hints absent, empty, or containing nothing in
/// [`RECOGNISED_WIRELESS_SECRET_KEYS`] all fall back to
/// [`WIRELESS_DEFAULT_SECRET_KEY`] (`"psk"`) — correct for the overwhelmingly
/// common WPA/WPA2/WPA3-Personal case and today's pre-existing behaviour, so
/// an unrecognised hint value is never passed through blindly.
fn wireless_secret_key_from_hints(hints: &[String]) -> String {
    hints
        .iter()
        .map(String::as_str)
        .find(|h| RECOGNISED_WIRELESS_SECRET_KEYS.contains(h))
        .map_or_else(
            || WIRELESS_DEFAULT_SECRET_KEY.to_string(),
            ToString::to_string,
        )
}

/// Build the nested reply dict `{ setting_name: { <secret_key>: <passphrase> } }`.
fn build_secret_reply(setting_name: &str, secret_key: &str, passphrase: &str) -> ConnectionDict {
    let mut setting: HashMap<String, OwnedVariant> = HashMap::new();
    if let Ok(v) = Variant::from(passphrase).try_to_owned() {
        setting.insert(secret_key.to_string(), v);
    }
    let mut out: ConnectionDict = HashMap::new();
    out.insert(setting_name.to_string(), setting);
    out
}

// ── VPN secrets ────────────────────────────────────────────────────────────────

/// The VPN connection name shown in the prompt: `connection.id`, falling back to
/// the empty string. (VPN connections have no SSID; the id is the display name.)
fn vpn_name_from_connection(connection: &ConnectionDict) -> String {
    setting_str(connection, "connection", "id").unwrap_or_default()
}

/// Read the `vpn.secrets` sub-dict (`a{ss}` — already-known secret values) out
/// of the connection. NM nests VPN secrets one level deeper than other settings:
/// `connection["vpn"]["secrets"]` is itself a string→string map. Returns the
/// keys already present (so we only prompt for the genuinely-missing ones).
fn existing_vpn_secret_keys(connection: &ConnectionDict) -> std::collections::HashSet<String> {
    connection
        .get(VPN_SETTING)
        .and_then(|vpn| vpn.get("secrets"))
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| <HashMap<String, String>>::try_from(v).ok())
        .map(|m| m.into_keys().collect())
        .unwrap_or_default()
}

/// Decide which VPN secret keys to prompt for, in the order NM hinted them.
///
/// NM names the secrets it wants in `hints` — usually one (`["password"]`,
/// `["Gateway Password"]`), but a VPN plugin is free to ask for several in a
/// single round (a static password *and* a one-time code, say). Every hint is
/// normalised (NM sometimes qualifies one as `"<setting>.<key>"`), stripped of
/// blanks, de-duplicated with order preserved, and — on a first ask — filtered
/// against the secrets the connection already carries, so we only prompt for
/// what is genuinely missing.
///
/// **`prior_failure` (NM's `REQUEST_NEW`) disables that filter.** NM sets it to
/// say the secrets it holds were *rejected*, so a stored value is precisely
/// what must be re-collected rather than skipped. Without this, a re-ask over
/// hints `["password", "otp"]` with a stale `password` still in `vpn.secrets`
/// would silently prompt for `otp` alone and hand back the wrong half.
///
/// Falls back to a lone [`VPN_DEFAULT_SECRET_KEY`] (`"password"`) when that
/// leaves nothing — no usable hints, or every hinted key already stored — which
/// is the common single-secret case (`OpenVPN` / PPTP / L2TP user auth). The
/// returned vector is therefore never empty.
fn vpn_secret_keys_to_prompt(
    connection: &ConnectionDict,
    hints: &[String],
    prior_failure: bool,
) -> Vec<String> {
    let existing = if prior_failure {
        std::collections::HashSet::new()
    } else {
        existing_vpn_secret_keys(connection)
    };

    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let keys: Vec<String> = hints
        .iter()
        // NM sometimes qualifies a hint as "<setting>.<key>"; take the key.
        .map(|h| h.rsplit_once('.').map_or(h.as_str(), |(_, k)| k))
        .filter(|key| !key.is_empty() && !existing.contains(*key))
        .filter(|key| seen.insert((*key).to_string()))
        .map(ToString::to_string)
        .collect();

    if keys.is_empty() {
        vec![VPN_DEFAULT_SECRET_KEY.to_string()]
    } else {
        keys
    }
}

/// Build the VPN reply dict `{ "vpn": { "secrets": { <key>: <value>, … } } }`.
///
/// This is the exact shape NM expects back from `GetSecrets` for the `vpn`
/// setting: the `vpn` setting carries a single `"secrets"` key whose value is an
/// `a{ss}` (string→string) sub-dict of the credential(s). It is **distinct**
/// from the Wi-Fi PSK shape (`{ "802-11-wireless-security": { "psk": … } }`),
/// where the secret sits directly under the setting.
///
/// Takes *every* collected pair, not one: NM re-asks (or fails the activation)
/// for any key it requested and did not get back, so a round that asked for
/// two secrets must answer with both in the same `a{ss}`.
fn build_vpn_secret_reply<'a>(
    secrets: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> ConnectionDict {
    // Inner a{ss}: the secret key → value map.
    let secrets: HashMap<String, String> = secrets
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

    let mut vpn_setting: HashMap<String, OwnedVariant> = HashMap::new();
    if let Ok(v) = Variant::from(secrets).try_to_owned() {
        vpn_setting.insert("secrets".to_string(), v);
    }

    let mut out: ConnectionDict = HashMap::new();
    out.insert(VPN_SETTING.to_string(), vpn_setting);
    out
}

/// How to shape the `GetSecrets` reply once the user supplies the secret(s).
/// The two kinds differ in the nested dict NM expects back (see
/// [`build_secret_reply`] vs [`build_vpn_secret_reply`]).
///
/// Neither variant stores the secret *keys* — those live on the
/// [`PromptRequest`] the overlay answered, which is the single source of truth
/// for both what was asked and what order the values come back in.
enum ReplyShape {
    /// Wi-Fi: `{ <setting_name>: { <secret_key>: <secret> } }`. Exactly one
    /// key; NM's wireless-security hints name one credential per `key-mgmt`.
    WirelessSecurity { setting_name: String },
    /// VPN: `{ "vpn": { "secrets": { <key>: <secret>, … } } }`. Every key.
    Vpn,
}

impl ReplyShape {
    /// Pair `keys` (what we asked for) with `secrets` (what the user typed,
    /// same order) and nest them the way NM expects.
    ///
    /// A length mismatch can only be a shell-side bug; `zip` truncates rather
    /// than panicking, so the worst case degrades to today's behaviour — a
    /// partial answer NM re-asks for — and the caller logs it.
    fn build(&self, keys: &[String], secrets: &[String]) -> ConnectionDict {
        match self {
            ReplyShape::WirelessSecurity { setting_name } => build_secret_reply(
                setting_name,
                keys.first()
                    .map_or(WIRELESS_DEFAULT_SECRET_KEY, String::as_str),
                secrets.first().map_or("", String::as_str),
            ),
            ReplyShape::Vpn => build_vpn_secret_reply(
                keys.iter()
                    .zip(secrets)
                    .map(|(k, v)| (k.as_str(), v.as_str())),
            ),
        }
    }
}

// ── Interface ───────────────────────────────────────────────────────────────

// `unused_variables` silences the deliberately-ignored connection dicts in
// the Save/Delete stubs, which only run the caller check.
#[allow(unused_variables)]
#[zbus::interface(name = "org.freedesktop.NetworkManager.SecretAgent")]
impl NmAgent {
    /// Called by NM when it needs secrets it doesn't already hold.
    ///
    /// `connection` is the full `a{sa{sv}}` settings dict, `setting_name` the
    /// setting whose secrets are wanted (e.g. `"802-11-wireless-security"` or
    /// `"vpn"`), `hints` the specific keys (e.g. `["psk"]` / `["password"]`),
    /// and `flags` the `NMSecretAgentGetSecretsFlags`. We handle the
    /// wireless-security PSK case and the VPN-secret case interactively;
    /// everything else returns the NM "no secrets" error so NM can fall through
    /// to another agent or fail the activation cleanly.
    ///
    /// A call from anyone but `NetworkManager` is refused with
    /// `PermissionDenied` before anything else happens ([`NmAgent::admit`]).
    // NM's method has five arguments, and the caller check needs the two
    // zbus hands in (the connection and the header); none of them can move.
    #[allow(clippy::too_many_arguments)]
    async fn get_secrets(
        &self,
        connection: ConnectionDict,
        connection_path: OwnedObjectPath,
        setting_name: String,
        hints: Vec<String>,
        flags: u32,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<ConnectionDict, NmAgentError> {
        self.admit(conn, &header, "GetSecrets").await?;

        // Classify the request: wireless-security PSK, VPN secret, or neither.
        let wants_wireless =
            setting_name == WIRELESS_SECURITY_SETTING || hints.iter().any(|h| h == "psk");
        let wants_vpn = setting_name == VPN_SETTING;
        if !wants_wireless && !wants_vpn {
            return Err(NmAgentError::NoSecrets(
                "only 802-11-wireless-security and vpn secrets supported".into(),
            ));
        }

        // If NM didn't grant interaction, we can't pop a dialog — and we hold
        // no stored secrets, so there is nothing to return.
        if flags & FLAG_ALLOW_INTERACTION == 0 {
            return Err(NmAgentError::NoSecrets(
                "interaction not allowed; no stored secret".into(),
            ));
        }

        let conn_path = connection_path.as_str().to_string();
        let prior_failure = flags & FLAG_REQUEST_NEW != 0;
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let key = RequestKey {
            connection_path: conn_path.clone(),
            setting_name: setting_name.clone(),
        };

        // Build the prompt request and remember how to shape the reply, branching
        // on the setting kind. Both kinds share the waiter/oneshot plumbing.
        let (prompt, reply_shape): (PromptRequest, ReplyShape) = if wants_vpn {
            let name = vpn_name_from_connection(&connection);
            // Every missing secret NM hinted, not just the first — a partial
            // reply is a failed round, since NM re-asks or fails activation
            // for anything it requested and did not get back.
            let secret_keys = vpn_secret_keys_to_prompt(&connection, &hints, prior_failure);
            tracing::info!(
                name = %name,
                secret_keys = ?secret_keys,
                path = %conn_path,
                prior_failure,
                "NM SecretAgent::GetSecrets — requesting VPN secret(s)",
            );
            (
                PromptRequest {
                    id,
                    network_path: conn_path,
                    ssid: name,
                    security: String::new(),
                    kind: PromptKind::VpnSecret,
                    prior_failure,
                    secret_keys,
                },
                ReplyShape::Vpn,
            )
        } else {
            let ssid = ssid_from_connection(&connection);
            let security = security_from_connection(&connection);
            let secret_key = wireless_secret_key_from_hints(&hints);
            tracing::info!(
                ssid = %ssid,
                security = %security,
                secret_key = %secret_key,
                path = %conn_path,
                prior_failure,
                "NM SecretAgent::GetSecrets — requesting passphrase",
            );
            (
                PromptRequest {
                    id,
                    network_path: conn_path,
                    ssid,
                    security,
                    kind: PromptKind::WifiPassphrase,
                    prior_failure,
                    secret_keys: vec![secret_key],
                },
                ReplyShape::WirelessSecurity { setting_name },
            )
        };

        let (tx, rx) = oneshot::channel::<Result<Vec<String>, String>>();
        {
            // The key goes in under the waiters lock, so `cancel_get_secrets`
            // (which takes the same two locks in the same order) sees both or
            // neither.
            let mut waiters = self.waiters.lock().await;
            waiters.insert(id, tx);
            self.inflight.lock().await.insert(id, key);
        }
        // Keep the key list: the prompt itself is moved into the signal, but
        // the reply has to be nested under exactly the keys we asked for.
        let secret_keys = prompt.secret_keys.clone();
        // A second request still *replaces* the first on screen — the slot
        // holds one prompt. Whether concurrent requests should queue instead
        // is an open question; what this request must not do is clear a
        // prompt that is no longer its own when it ends, below.
        self.prompts.set(Some(prompt));

        let answer = rx.await;
        // Done, whichever way it ended: no cancel can name it any more, and
        // its prompt comes down — only if it is still the one on screen.
        self.inflight.lock().await.remove(&id);
        clear_prompt_if_shown(&self.prompts, id);

        if let Ok(Ok(secrets)) = answer {
            if secrets.len() != secret_keys.len() {
                // The overlay's contract is one value per requested key, so a
                // mismatch is a shell-side bug. Answer what we can (the zip in
                // `ReplyShape::build` truncates) and leave a trace — a partial
                // reply is what NM re-asks for, not a crash.
                tracing::warn!(
                    requested = secret_keys.len(),
                    returned = secrets.len(),
                    "secret prompt returned a different number of values than keys requested",
                );
            }
            Ok(reply_shape.build(&secret_keys, &secrets))
        } else {
            Err(NmAgentError::UserCanceled("user dismissed prompt".into()))
        }
    }

    /// Called by NM to abort an in-flight `GetSecrets` (e.g. the activation was
    /// cancelled). Resolves the waiter of **each request this names** — the
    /// ones for `(connection_path, setting_name)` — with a cancel, and takes
    /// their prompt down if it is the one on screen.
    ///
    /// Until this was targeted it drained *every* waiter in the service-wide
    /// map and cleared the prompt unconditionally, so NM cancelling one
    /// request (a VPN activation the user aborted) also failed another still
    /// waiting on the user (a Wi-Fi join), and took its prompt away.
    ///
    /// Only `NetworkManager` may cancel. Anyone else gets `PermissionDenied`
    /// and every request stays pending ([`NmAgent::admit`]).
    async fn cancel_get_secrets(
        &self,
        connection_path: OwnedObjectPath,
        setting_name: String,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<(), NmAgentError> {
        self.admit(conn, &header, "CancelGetSecrets").await?;

        let key = RequestKey {
            connection_path: connection_path.as_str().to_string(),
            setting_name,
        };
        let cancelled = {
            let mut waiters = self.waiters.lock().await;
            let ids = take_matching(&mut *self.inflight.lock().await, &key);
            for id in &ids {
                // Absent when the user's answer won the race: that request is
                // completing anyway, and NM ignores the reply to a cancelled
                // one.
                if let Some(tx) = waiters.remove(id) {
                    let _ = tx.send(Err("cancelled".into()));
                }
            }
            ids
        };
        // The waking `get_secrets` clears its own prompt too; doing it here as
        // well means a request whose handler is no longer listening still
        // loses its prompt. Both are no-ops unless that prompt is on screen.
        for id in &cancelled {
            clear_prompt_if_shown(&self.prompts, *id);
        }
        tracing::info!(
            path = %key.connection_path,
            setting = %key.setting_name,
            cancelled = cancelled.len(),
            "NM SecretAgent::CancelGetSecrets",
        );
        Ok(())
    }

    /// No-op: we never persist secrets — NM stores its own connection profiles.
    /// Checked all the same, so this interface answers no one but NM.
    async fn save_secrets(
        &self,
        connection: ConnectionDict,
        connection_path: OwnedObjectPath,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<(), NmAgentError> {
        self.admit(conn, &header, "SaveSecrets").await
    }

    /// No-op: we hold no secrets of our own to delete. Checked like
    /// `SaveSecrets`.
    async fn delete_secrets(
        &self,
        connection: ConnectionDict,
        connection_path: OwnedObjectPath,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> Result<(), NmAgentError> {
        self.admit(conn, &header, "DeleteSecrets").await
    }
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn val(v: impl Into<Variant<'static>>) -> OwnedVariant {
        v.into().try_to_owned().expect("to OwnedVariant")
    }

    fn setting(pairs: &[(&str, OwnedVariant)]) -> HashMap<String, OwnedVariant> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.try_clone().expect("clone")))
            .collect()
    }

    // -- ssid_from_connection -------------------------------------------------

    #[test]
    fn ssid_from_wireless_ssid_bytes() {
        let mut conn: ConnectionDict = HashMap::new();
        conn.insert(
            "802-11-wireless".to_string(),
            setting(&[("ssid", val(b"FRITZ!Box".to_vec()))]),
        );
        assert_eq!(ssid_from_connection(&conn), "FRITZ!Box");
    }

    #[test]
    fn ssid_falls_back_to_connection_id() {
        let mut conn: ConnectionDict = HashMap::new();
        // Wireless ssid present but empty → fall through to connection.id.
        conn.insert(
            "802-11-wireless".to_string(),
            setting(&[("ssid", val(Vec::<u8>::new()))]),
        );
        conn.insert(
            "connection".to_string(),
            setting(&[("id", val("My Home Net"))]),
        );
        assert_eq!(ssid_from_connection(&conn), "My Home Net");
    }

    #[test]
    fn ssid_empty_when_nothing_present() {
        let conn: ConnectionDict = HashMap::new();
        assert_eq!(ssid_from_connection(&conn), "");
    }

    // -- security_from_connection ---------------------------------------------

    #[test]
    fn security_wpa_psk_is_psk() {
        let mut conn: ConnectionDict = HashMap::new();
        conn.insert(
            WIRELESS_SECURITY_SETTING.to_string(),
            setting(&[("key-mgmt", val("wpa-psk"))]),
        );
        assert_eq!(security_from_connection(&conn), "psk");
    }

    #[test]
    fn security_sae_is_psk() {
        let mut conn: ConnectionDict = HashMap::new();
        conn.insert(
            WIRELESS_SECURITY_SETTING.to_string(),
            setting(&[("key-mgmt", val("sae"))]),
        );
        assert_eq!(security_from_connection(&conn), "psk");
    }

    #[test]
    fn security_wpa_eap_is_8021x() {
        let mut conn: ConnectionDict = HashMap::new();
        conn.insert(
            WIRELESS_SECURITY_SETTING.to_string(),
            setting(&[("key-mgmt", val("wpa-eap"))]),
        );
        assert_eq!(security_from_connection(&conn), "8021x");
    }

    #[test]
    fn security_none_is_wep() {
        let mut conn: ConnectionDict = HashMap::new();
        conn.insert(
            WIRELESS_SECURITY_SETTING.to_string(),
            setting(&[("key-mgmt", val("none"))]),
        );
        assert_eq!(security_from_connection(&conn), "wep");
    }

    #[test]
    fn security_missing_key_mgmt_defaults_to_psk() {
        let conn: ConnectionDict = HashMap::new();
        assert_eq!(security_from_connection(&conn), "psk");
    }

    // -- build_secret_reply ---------------------------------------------------

    #[test]
    fn reply_nests_psk_under_setting_name() {
        let reply = build_secret_reply(WIRELESS_SECURITY_SETTING, "psk", "hunter2");
        let inner = reply
            .get(WIRELESS_SECURITY_SETTING)
            .expect("setting present");
        let psk = inner.get("psk").expect("psk present");
        assert_eq!(
            String::try_from(psk.try_clone().unwrap()).unwrap(),
            "hunter2"
        );
    }

    #[test]
    fn reply_nests_under_the_requested_secret_key() {
        let reply = build_secret_reply(WIRELESS_SECURITY_SETTING, "wep-key0", "abcde");
        let inner = reply
            .get(WIRELESS_SECURITY_SETTING)
            .expect("setting present");
        assert!(!inner.contains_key("psk"), "must not use the psk key");
        let wep_key0 = inner.get("wep-key0").expect("wep-key0 present");
        assert_eq!(
            String::try_from(wep_key0.try_clone().unwrap()).unwrap(),
            "abcde"
        );
    }

    // -- wireless_secret_key_from_hints ----------------------------------------

    #[test]
    fn wireless_secret_key_defaults_to_psk_when_hints_absent() {
        assert_eq!(wireless_secret_key_from_hints(&[]), "psk");
    }

    #[test]
    fn wireless_secret_key_defaults_to_psk_when_hints_empty() {
        let hints = vec![String::new()];
        assert_eq!(wireless_secret_key_from_hints(&hints), "psk");
    }

    #[test]
    fn wireless_secret_key_recognises_psk_hint() {
        let hints = vec!["psk".to_string()];
        assert_eq!(wireless_secret_key_from_hints(&hints), "psk");
    }

    #[test]
    fn wireless_secret_key_recognises_wep_key0_hint() {
        let hints = vec!["wep-key0".to_string()];
        assert_eq!(wireless_secret_key_from_hints(&hints), "wep-key0");
    }

    #[test]
    fn wireless_secret_key_recognises_leap_password_hint() {
        let hints = vec!["leap-password".to_string()];
        assert_eq!(wireless_secret_key_from_hints(&hints), "leap-password");
    }

    #[test]
    fn wireless_secret_key_falls_back_to_psk_on_unrecognised_hint() {
        let hints = vec!["some-unrecognised-hint".to_string()];
        assert_eq!(wireless_secret_key_from_hints(&hints), "psk");
    }

    // -- VPN secrets ----------------------------------------------------------

    /// Decode the `vpn.secrets` `a{ss}` sub-dict out of a reply dict and return
    /// the value stored under `key` (panics if the nested shape is wrong — which
    /// is exactly what we're asserting against).
    fn vpn_reply_secret(reply: &ConnectionDict, key: &str) -> String {
        let vpn = reply.get("vpn").expect("vpn setting present in reply");
        let secrets_val = vpn
            .get("secrets")
            .expect("secrets sub-dict present")
            .try_clone()
            .expect("clone secrets value");
        let secrets =
            <HashMap<String, String>>::try_from(secrets_val).expect("secrets decodes as a{ss}");
        secrets.get(key).cloned().expect("secret key present")
    }

    /// Decode the whole `vpn.secrets` `a{ss}` sub-dict out of a reply.
    fn vpn_reply_secrets(reply: &ConnectionDict) -> HashMap<String, String> {
        let vpn = reply.get("vpn").expect("vpn setting present in reply");
        let secrets_val = vpn
            .get("secrets")
            .expect("secrets sub-dict present")
            .try_clone()
            .expect("clone secrets value");
        <HashMap<String, String>>::try_from(secrets_val).expect("secrets decodes as a{ss}")
    }

    #[test]
    fn vpn_reply_nests_secret_under_vpn_secrets() {
        let reply = build_vpn_secret_reply([("password", "s3cr3t")]);
        // The top-level setting must be exactly "vpn" — not the bare key.
        assert!(reply.contains_key("vpn"), "vpn setting present");
        assert!(
            !reply.contains_key("password"),
            "secret must be nested, not top-level",
        );
        assert_eq!(vpn_reply_secret(&reply, "password"), "s3cr3t");
    }

    #[test]
    fn vpn_reply_uses_requested_secret_key() {
        // A non-default key (e.g. a per-gateway password) is preserved verbatim.
        let reply = build_vpn_secret_reply([("Gateway Password", "abc")]);
        assert_eq!(vpn_reply_secret(&reply, "Gateway Password"), "abc");
    }

    #[test]
    fn vpn_reply_carries_every_secret_in_one_dict() {
        // The #652 defect: a round that collected several secrets must answer
        // with all of them nested under the single `vpn.secrets` a{ss}.
        let reply = build_vpn_secret_reply([("password", "pw"), ("otp", "123456")]);
        let secrets = vpn_reply_secrets(&reply);
        assert_eq!(secrets.len(), 2, "both secrets present: {secrets:?}");
        assert_eq!(secrets.get("password").map(String::as_str), Some("pw"));
        assert_eq!(secrets.get("otp").map(String::as_str), Some("123456"));
    }

    #[test]
    fn vpn_reply_is_empty_dict_when_no_secrets_collected() {
        // Degenerate but well-formed: still the `vpn` → `secrets` nesting, just
        // with nothing in it. NM treats this as "no secrets", not a protocol
        // error, so it must not panic or produce a differently-shaped dict.
        let reply = build_vpn_secret_reply([]);
        assert!(reply.contains_key("vpn"));
        assert!(vpn_reply_secrets(&reply).is_empty());
    }

    /// Build a minimal VPN connection dict: a `connection.id` plus an optional
    /// `vpn.secrets` `a{ss}` of already-stored secret keys.
    fn vpn_connection(id: &str, existing_secrets: &[(&str, &str)]) -> ConnectionDict {
        let mut conn: ConnectionDict = HashMap::new();
        conn.insert(
            "connection".to_string(),
            setting(&[("id", val(id.to_string()))]),
        );
        let mut vpn: HashMap<String, OwnedVariant> = HashMap::new();
        if !existing_secrets.is_empty() {
            let secrets: HashMap<String, String> = existing_secrets
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect();
            vpn.insert("secrets".to_string(), val(secrets));
        }
        conn.insert("vpn".to_string(), vpn);
        conn
    }

    #[test]
    fn vpn_name_from_connection_id() {
        let conn = vpn_connection("Work VPN", &[]);
        assert_eq!(vpn_name_from_connection(&conn), "Work VPN");
    }

    #[test]
    fn vpn_name_empty_when_no_id() {
        let conn: ConnectionDict = HashMap::new();
        assert_eq!(vpn_name_from_connection(&conn), "");
    }

    /// `vpn_secret_keys_to_prompt` with `prior_failure = false` (a first ask).
    fn keys_to_prompt(conn: &ConnectionDict, hints: &[&str]) -> Vec<String> {
        let hints: Vec<String> = hints.iter().map(|h| (*h).to_string()).collect();
        vpn_secret_keys_to_prompt(conn, &hints, false)
    }

    #[test]
    fn vpn_secret_key_defaults_to_password_without_hints() {
        let conn = vpn_connection("Work VPN", &[]);
        assert_eq!(keys_to_prompt(&conn, &[]), vec!["password".to_string()]);
    }

    #[test]
    fn vpn_secret_key_uses_the_hint() {
        let conn = vpn_connection("Work VPN", &[]);
        assert_eq!(
            keys_to_prompt(&conn, &["Gateway Password"]),
            vec!["Gateway Password".to_string()],
        );
    }

    #[test]
    fn vpn_secret_key_strips_setting_prefix_from_hint() {
        // NM sometimes qualifies the hint as "<setting>.<key>".
        let conn = vpn_connection("Work VPN", &[]);
        assert_eq!(
            keys_to_prompt(&conn, &["vpn.password"]),
            vec!["password".to_string()],
        );
    }

    #[test]
    fn vpn_secret_key_skips_already_stored_secret() {
        // The first hint is already present → prompt only for the missing one.
        let conn = vpn_connection("Work VPN", &[("password", "stored")]);
        assert_eq!(
            keys_to_prompt(&conn, &["password", "otp"]),
            vec!["otp".to_string()],
        );
    }

    // -- #652: every missing secret in one round -------------------------------

    #[test]
    fn vpn_secret_keys_returns_every_missing_hint_in_order() {
        // The #652 defect: NM asks for two secrets in one GetSecrets round, so
        // both must be collected — previously only the first was.
        let conn = vpn_connection("Work VPN", &[]);
        assert_eq!(
            keys_to_prompt(&conn, &["password", "otp"]),
            vec!["password".to_string(), "otp".to_string()],
        );
    }

    #[test]
    fn vpn_secret_keys_preserve_hint_order() {
        let conn = vpn_connection("Work VPN", &[]);
        assert_eq!(
            keys_to_prompt(&conn, &["otp", "password", "Group Password"]),
            vec![
                "otp".to_string(),
                "password".to_string(),
                "Group Password".to_string(),
            ],
        );
    }

    #[test]
    fn vpn_secret_keys_dedup_repeated_hints() {
        // A qualified and an unqualified hint normalise to the same key; the
        // user must not be shown the same field twice.
        let conn = vpn_connection("Work VPN", &[]);
        assert_eq!(
            keys_to_prompt(&conn, &["password", "vpn.password", "password"]),
            vec!["password".to_string()],
        );
    }

    #[test]
    fn vpn_secret_keys_drop_blank_hints() {
        let conn = vpn_connection("Work VPN", &[]);
        assert_eq!(keys_to_prompt(&conn, &["", "otp"]), vec!["otp".to_string()],);
    }

    #[test]
    fn vpn_secret_keys_fall_back_when_every_hint_is_stored() {
        // Nothing missing, yet NM still asked → re-collect the default rather
        // than returning an empty key list (which would answer nothing).
        let conn = vpn_connection("Work VPN", &[("password", "stored"), ("otp", "123")]);
        assert_eq!(
            keys_to_prompt(&conn, &["password", "otp"]),
            vec!["password".to_string()],
        );
    }

    #[test]
    fn vpn_secret_keys_ignore_stored_secrets_on_request_new() {
        // REQUEST_NEW means the stored secrets were *rejected*. Filtering them
        // out would prompt for `otp` alone and re-submit the bad `password`.
        let conn = vpn_connection("Work VPN", &[("password", "rejected")]);
        let hints = vec!["password".to_string(), "otp".to_string()];
        assert_eq!(
            vpn_secret_keys_to_prompt(&conn, &hints, true),
            vec!["password".to_string(), "otp".to_string()],
        );
    }

    #[test]
    fn vpn_secret_keys_are_never_empty() {
        // The overlay and the reply builder both rely on this.
        let conn = vpn_connection("Work VPN", &[("password", "stored")]);
        assert!(!keys_to_prompt(&conn, &["password"]).is_empty());
        assert!(!keys_to_prompt(&conn, &[""]).is_empty());
        assert!(!vpn_secret_keys_to_prompt(&ConnectionDict::new(), &[], false).is_empty());
    }

    // -- ReplyShape ------------------------------------------------------------

    #[test]
    fn reply_shape_vpn_pairs_every_key_with_its_value() {
        let shape = ReplyShape::Vpn;
        let keys = vec!["password".to_string(), "otp".to_string()];
        let secrets = vec!["pw".to_string(), "123456".to_string()];
        let reply = shape.build(&keys, &secrets);
        let got = vpn_reply_secrets(&reply);
        assert_eq!(got.get("password").map(String::as_str), Some("pw"));
        assert_eq!(got.get("otp").map(String::as_str), Some("123456"));
    }

    #[test]
    fn reply_shape_wireless_uses_the_single_key() {
        let shape = ReplyShape::WirelessSecurity {
            setting_name: WIRELESS_SECURITY_SETTING.to_string(),
        };
        let keys = vec!["wep-key0".to_string()];
        let secrets = vec!["abcde".to_string()];
        let reply = shape.build(&keys, &secrets);
        let inner = reply
            .get(WIRELESS_SECURITY_SETTING)
            .expect("setting present");
        assert_eq!(
            String::try_from(inner.get("wep-key0").unwrap().try_clone().unwrap()).unwrap(),
            "abcde",
        );
    }

    #[test]
    fn reply_shape_truncates_rather_than_panicking_on_a_short_value_list() {
        // A shell-side bug (fewer values than keys) must degrade to a partial
        // reply NM re-asks for — never a panic inside the D-Bus method.
        let shape = ReplyShape::Vpn;
        let keys = vec!["password".to_string(), "otp".to_string()];
        let secrets = vec!["pw".to_string()];
        let got = vpn_reply_secrets(&shape.build(&keys, &secrets));
        assert_eq!(got.len(), 1);
        assert_eq!(got.get("password").map(String::as_str), Some("pw"));
    }

    #[test]
    fn existing_vpn_secret_keys_reads_stored_secrets() {
        let conn = vpn_connection("Work VPN", &[("password", "stored"), ("otp", "123")]);
        let keys = existing_vpn_secret_keys(&conn);
        assert!(keys.contains("password"));
        assert!(keys.contains("otp"));
        assert_eq!(keys.len(), 2);
    }

    #[test]
    fn existing_vpn_secret_keys_empty_when_none_stored() {
        let conn = vpn_connection("Work VPN", &[]);
        assert!(existing_vpn_secret_keys(&conn).is_empty());
    }

    // -- targeted CancelGetSecrets ---------------------------------------------

    fn key(connection_path: &str, setting_name: &str) -> RequestKey {
        RequestKey {
            connection_path: connection_path.to_string(),
            setting_name: setting_name.to_string(),
        }
    }

    fn prompt(id: u64) -> PromptRequest {
        PromptRequest {
            id,
            network_path: "/org/freedesktop/NetworkManager/Settings/1".to_string(),
            ssid: "FRITZ!Box".to_string(),
            security: "psk".to_string(),
            kind: PromptKind::WifiPassphrase,
            prior_failure: false,
            secret_keys: vec!["psk".to_string()],
        }
    }

    /// A cancel takes exactly the requests it names — same connection *and*
    /// same setting — and leaves every other one in flight. Before the fix it
    /// took all of them.
    #[test]
    fn a_cancel_takes_only_the_requests_it_names() {
        let wifi = key("/Settings/1", WIRELESS_SECURITY_SETTING);
        let mut inflight: HashMap<u64, RequestKey> = HashMap::from([
            (1, wifi.clone()),
            (2, key("/Settings/2", VPN_SETTING)),
            // Same connection, a different setting: not the same request.
            (3, key("/Settings/1", VPN_SETTING)),
            // NM re-asking the same pair while the first is pending.
            (4, wifi.clone()),
        ]);

        let mut taken = take_matching(&mut inflight, &wifi);
        taken.sort_unstable();
        assert_eq!(taken, vec![1, 4]);

        let mut left: Vec<u64> = inflight.keys().copied().collect();
        left.sort_unstable();
        assert_eq!(left, vec![2, 3], "the other requests stay in flight");
    }

    #[test]
    fn a_cancel_naming_nothing_in_flight_takes_nothing() {
        let mut inflight = HashMap::from([(7, key("/Settings/2", VPN_SETTING))]);
        assert!(take_matching(&mut inflight, &key("/Settings/9", VPN_SETTING)).is_empty());
        assert_eq!(inflight.len(), 1);
    }

    /// The other half of the fix: a request ending clears the prompt only if
    /// the prompt shown is still its own. A later request's prompt on screen
    /// must survive an earlier request completing or being cancelled.
    #[test]
    fn a_request_ending_leaves_another_request_s_prompt_on_screen() {
        let prompts = Mutable::new(Some(prompt(2)));
        clear_prompt_if_shown(&prompts, 1);
        assert_eq!(prompts.get_cloned().map(|p| p.id), Some(2));
    }

    #[test]
    fn a_request_ending_takes_its_own_prompt_down() {
        let prompts = Mutable::new(Some(prompt(2)));
        clear_prompt_if_shown(&prompts, 2);
        assert!(prompts.get_cloned().is_none());

        // …and is a no-op on an empty slot.
        clear_prompt_if_shown(&prompts, 2);
        assert!(prompts.get_cloned().is_none());
    }

    // -- error names ------------------------------------------------------------

    /// The names NM registers for its `NMSecretAgentError` domain, written
    /// out as literals rather than built from the prefix, so a change to the
    /// prefix cannot carry this expectation along with it. Source: NM 1.58,
    /// `register_error_domain` (`src/libnm-core-impl/nm-errors.c`) joins
    /// `NM_DBUS_INTERFACE_SECRET_AGENT` and each value's nick
    /// (`src/libnm-core-public/nm-errors.h`).
    ///
    /// **Falsification:** put the old `…SecretAgent.Error` prefix back and
    /// every assertion fails.
    #[test]
    fn errors_carry_the_names_nm_registers() {
        use zbus::DBusError as _;
        assert_eq!(
            NmAgentError::NoSecrets(String::new()).name().as_str(),
            "org.freedesktop.NetworkManager.SecretAgent.NoSecrets"
        );
        assert_eq!(
            NmAgentError::UserCanceled(String::new()).name().as_str(),
            "org.freedesktop.NetworkManager.SecretAgent.UserCanceled"
        );
    }
}

// ── System tests: dbus-daemon-backed GetSecrets round-trip ───────────────────
//
// The unit tests above cover the pure-logic helpers. These tests cover the part
// that *can't* be exercised in-process: the real `GetSecrets` D-Bus round trip.
// We spawn an ephemeral `dbus-daemon` (one fresh broker per test, mirroring
// `hytte-bus/tests/common/mod.rs`), mount the real `NmAgent` `#[zbus::interface]`
// on it, then call it from a second connection acting as `NetworkManager`. This
// exercises the actual `a{sa{sv}}` marshalling, method dispatch, error-name
// mapping (`org.freedesktop.NetworkManager.SecretAgent.Error.*`), and the
// prompt/waiter handshake over the wire — the closest-to-end-to-end the agent
// can be tested without a live `NetworkManager` + a real Wi-Fi radio + the GTK
// prompt overlay. That true hardware path stays live-verified on Annika's NM
// host.
//
// Gated behind the `system-tests` cargo feature (whole-module `cfg`) so the
// default `cargo test` doesn't even compile it, keeping the default run
// hermetic (no `dbus-daemon` dependency). Run with:
//   cargo test -p hytte-services --features system-tests --lib nm_agent
//
// Every await that could hang on a wrong wire signature is wrapped in
// `tokio::time::timeout(DBUS_REPLY_BUDGET, …)`, so a marshalling regression
// still fails — bounded, not fast; see that const's doc comment for why the
// budget is deliberately generous — instead of hanging the suite forever.
// `#[tokio::test(flavor = "multi_thread")]` is mandatory: the bus guard's
// Drop calls `block_in_place`, which panics on a current-thread runtime.
//
// Setup goes through `mount_and_proxy`, which stages the agent on the
// *connection builder* rather than mounting it on an already-built connection.
// That is not a style choice: see that function's doc comment for the zbus
// object-server startup race the builder path closes by construction, and which
// otherwise swallows a test's first method call outright (#756).
#[cfg(all(test, feature = "system-tests"))]
mod system_tests {
    use super::*;

    use crate::wifi::DaemonChange;
    use crate::wifi::nm_registrar::{Answer, Ask, Wake, attempt_via, run_registrar};
    use crate::wifi_backend::NM_BUS_NAME;
    use crate::wifi_nm::NM_AGENT_IDENTIFIER;
    use futures_util::StreamExt as _;
    use hytte_bus::SignalItem;
    use hytte_bus::test_support::SharedConnection;
    use std::path::PathBuf;
    use std::process::Stdio;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::{Child, Command};
    use tokio::sync::Mutex as AsyncMutex;
    use zbus::Connection;
    use zbus::connection::Builder;

    /// Upper bound on how long any single D-Bus round trip (or the prompt
    /// handshake it drives) is allowed to take before a test gives up.
    ///
    /// **This is a liveness guard, not a latency assertion.** No test in this
    /// module claims that a `GetSecrets` call, a `CancelGetSecrets` call, or
    /// the ephemeral `dbus-daemon`'s startup handshake *should* complete
    /// within any particular time — that would be a meaningless thing to
    /// assert about a sandboxed builder under load. The only job of this
    /// budget is to stop a genuinely hung call from wedging the suite (and
    /// therefore `nix flake check`) forever; a real regression still fails,
    /// just later rather than sooner.
    ///
    /// These tests run inside `nix flake check`, which in the same
    /// invocation also builds two `nixosTest` VMs plus the full workspace
    /// clippy and package builds — CPU contention is the normal condition,
    /// not an edge case. A tight budget here buys nothing (nobody is
    /// measuring latency) and costs false reds (#676: a markdown-only PR
    /// tripped a 3-second budget on an unrelated `GetSecrets` call under
    /// load). If you're looking at this thinking "30 seconds seems
    /// excessive for a loopback D-Bus call" — it is, for the happy path, and
    /// that's the point: this number is sized against worst-case CI
    /// contention, not typical-case latency. Tightening it does not
    /// strengthen any assertion in this file; it only makes the suite flake
    /// more often under load. If you want faster failure signal for a real
    /// hang, run the test locally — CI's job is to not lie.
    const DBUS_REPLY_BUDGET: Duration = Duration::from_secs(30);

    /// Path the agent is mounted at on the ephemeral bus. NM uses a fixed
    /// well-known path in production; any valid object path works for the test.
    const AGENT_PATH: &str = "/org/freedesktop/NetworkManager/SecretAgent";
    const AGENT_IFACE: &str = "org.freedesktop.NetworkManager.SecretAgent";

    /// Kills the spawned `dbus-daemon` on drop. Mirrors `hytte-bus`'s `BusGuard`:
    /// SIGKILL + a `block_in_place` wait so the socket `TempDir` outlives the
    /// process (hence the multi-thread runtime requirement).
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
    /// Replicates `hytte-bus/tests/common/mod.rs::ephemeral_bus` (we can't
    /// import that crate's test-only module across crate boundaries).
    ///
    /// Deliberately hands back only the guard, *not* a ready-made connection:
    /// the connection that hosts the agent has to be built by
    /// [`mount_and_proxy`] with the interface staged on the builder, so there
    /// is nothing useful to pre-build here (#756).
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

        // Read the printed address from stdout to confirm the daemon is up.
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

    /// Build a fresh `NmAgent` with empty handles; return it plus clones of its
    /// `prompts`/`waiters` so the test can drive the handshake after the agent
    /// is moved into the object server.
    ///
    /// Built exactly as production builds it: its caller check asks whatever
    /// bus the call arrives on, which here is this test's.
    fn fresh_agent() -> (NmAgent, Mutable<Option<PromptRequest>>, WaitersMap) {
        let waiters: WaitersMap = Arc::new(AsyncMutex::new(HashMap::new()));
        let prompts: Mutable<Option<PromptRequest>> = Mutable::new(None);
        let agent = NmAgent::new(prompts.clone(), waiters.clone());
        (agent, prompts, waiters)
    }

    /// A proxy to the agent hosted on `server`, from a fresh connection to
    /// the same bus that owns `name` (or nothing, for `None`).
    async fn agent_proxy(
        guard: &BusGuard,
        server: &Connection,
        name: Option<&str>,
    ) -> zbus::Proxy<'static> {
        let mut builder = Builder::address(guard.address.as_str());
        if let Some(name) = name {
            builder = builder.name(name);
        }
        let client = builder.build().await.expect("connect a client to the bus");
        let dest = server
            .unique_name()
            .expect("server has a unique name")
            .to_string();
        zbus::Proxy::new(&client, dest, AGENT_PATH, AGENT_IFACE)
            .await
            .expect("build SecretAgent proxy")
    }

    /// Build the connection that hosts `agent`, open a second connection to the
    /// same bus acting as "`NetworkManager`" (it owns [`NM_BUS_NAME`], so the
    /// agent's caller check admits it), and return both: the host connection
    /// and a proxy targeting the agent by that connection's unique name. Uses
    /// `Builder::address` (NOT the clippy-banned
    /// `Connection::session`/`::system`).
    ///
    /// **Bind the returned connection, don't discard it** — `let (_server,
    /// proxy) = …`, never `let (_, proxy) = …`. It is the only thing keeping
    /// the agent mounted; a bare `_` pattern drops it on the spot and the
    /// proxy's destination stops existing. Nothing else is done with it.
    ///
    /// # The agent is staged on the *builder*, and that is load-bearing (#756)
    ///
    /// `.serve_at(AGENT_PATH, agent)` before `.build()` is **not**
    /// interchangeable with the more obvious
    /// `conn.object_server().at(AGENT_PATH, agent)` after it. The latter races,
    /// and the race is what reddened #714 and #743.
    ///
    /// All line numbers below are zbus 6.6.0, the version this workspace pins
    /// (re-read for #1469; the mechanism is the one first found in 5.14.0).
    ///
    /// `Connection::object_server()` builds the object server *on demand*: it
    /// spawns a dispatch task and returns without waiting for it
    /// (`connection/mod.rs:1206-1239`; zbus 6 now says so itself,
    /// `:1195-1200`). That task's first act is `Connection::add_match` for a
    /// `msg_type = MethodCall` rule — and for a
    /// `MethodCall` rule zbus issues **no** `AddMatch` to the broker (it only
    /// does that for `Signal` rules: `mod.rs:1380`); the subscription is purely
    /// local bookkeeping in the connection's sender map, so nothing externally
    /// observable orders it against anything the caller does next. Meanwhile
    /// `SocketReader::receive_msg` (`socket_reader.rs:103-176`) fans each inbound
    /// message out exactly once, to whichever senders are registered at that
    /// instant, and never replays for a late subscriber — and the catch-all
    /// channel is created deactivated (`mod.rs:1496-1506`), so an unclaimed
    /// message is dropped, not buffered. A method call that reaches the socket
    /// before the dispatch task has registered is therefore lost
    /// *permanently*, even though the subscription lands microseconds later:
    /// the handler never runs, no reply is ever generated, and the caller waits
    /// out its entire timeout. That is why #756 looked like a 30-second hang on
    /// a `get_secrets` path that contains no `await` at all, and why widening
    /// `DBUS_REPLY_BUDGET` twice (#676) never helped.
    ///
    /// The builder path has an explicit barrier against exactly this.
    /// `Builder::serve_at` (`connection/builder.rs:509`) only populates
    /// `self.interfaces`; `Builder::build_` then, *because* that map is
    /// non-empty, registers the interfaces, creates a `started_event`, passes
    /// it into `start_object_server`, and `listener.await`s it — and only
    /// afterwards calls `init_socket_reader` (`builder.rs:830-852` then
    /// `:860`). The event is notified by the dispatch task itself, once its
    /// `add_match` has returned (`mod.rs:1264`, `:1290-1292`),
    /// and `add_match`'s "socket reader has errored out" early-return cannot
    /// misfire here because `Connection::new` seeds `msg_senders` with the
    /// catch-all entry before any of this (`mod.rs:1505-1510`; zbus 5 seeded
    /// three). So the socket reader does not exist until the `MethodCall`
    /// subscription does, and there is no window for a message to arrive into.
    /// No probe, no retry, no extra budget, no assumption about round-trip
    /// latency.
    ///
    /// **See also**, because this is not the only transcription of that
    /// mechanism in the tree: `hytte-bus`'s `connection.rs` documents it at
    /// `build_pooled` and its `tests/common/mod.rs` at `CALL_BUDGET` — the same
    /// race, reached through the pooled `SharedConnection` (#1011), where it
    /// cost five `nix flake check` runs ~51 minutes of silence apiece instead
    /// of a 30-second hang. Since #1423 those connections take this function's
    /// barrier too. A pooled connection is not built per interface, so it has
    /// no real interface to stage; `build_pooled` stages a placeholder instead
    /// (`mov.vibec0re.hytte.Ready` at `/mov/vibec0re/hytte`, no members), which
    /// is enough to send `build_` down the same `started_event` path. That
    /// replaced #1011's early `object_server()`, which only narrowed the window.
    /// Production's secret agent rides one of those pooled connections (it is
    /// mounted through `hytte_bus::export_object` on the system bus), so what
    /// this harness gets from staging the agent on its builder, production now
    /// gets from the placeholder. Keep the three accounts in step if zbus's
    /// internals move.
    async fn mount_and_proxy(
        guard: &BusGuard,
        agent: NmAgent,
    ) -> (Connection, zbus::Proxy<'static>) {
        let server = Builder::address(guard.address.as_str())
            .serve_at(AGENT_PATH, agent)
            .build()
            .await
            .expect("connect agent host to ephemeral bus");

        let proxy = agent_proxy(guard, &server, Some(NM_BUS_NAME)).await;
        (server, proxy)
    }

    /// A realistic `a{sa{sv}}` connection dict for a WPA-PSK network, with the
    /// SSID stored as `ay` bytes the way NM marshals it.
    fn wpa_connection(ssid: &[u8], key_mgmt: &str) -> ConnectionDict {
        let to_owned = |v: Variant<'static>| v.try_to_owned().expect("to OwnedVariant");
        let mut wireless: HashMap<String, OwnedVariant> = HashMap::new();
        wireless.insert("ssid".to_string(), to_owned(Variant::from(ssid.to_vec())));
        let mut security: HashMap<String, OwnedVariant> = HashMap::new();
        security.insert(
            "key-mgmt".to_string(),
            to_owned(Variant::from(key_mgmt.to_string())),
        );
        let mut conn: ConnectionDict = HashMap::new();
        conn.insert("802-11-wireless".to_string(), wireless);
        conn.insert(WIRELESS_SECURITY_SETTING.to_string(), security);
        conn
    }

    /// A realistic `a{sa{sv}}` VPN connection dict: a `connection.id` and a
    /// `vpn` setting (with `service-type`), the way NM marshals one. No stored
    /// `vpn.secrets`, so the agent must prompt.
    fn vpn_connection_dict(id: &str, service_type: &str) -> ConnectionDict {
        let to_owned = |v: Variant<'static>| v.try_to_owned().expect("to OwnedVariant");
        let mut connection: HashMap<String, OwnedVariant> = HashMap::new();
        connection.insert("id".to_string(), to_owned(Variant::from(id.to_string())));
        connection.insert(
            "type".to_string(),
            to_owned(Variant::from("vpn".to_string())),
        );
        let mut vpn: HashMap<String, OwnedVariant> = HashMap::new();
        vpn.insert(
            "service-type".to_string(),
            to_owned(Variant::from(service_type.to_string())),
        );
        let mut conn: ConnectionDict = HashMap::new();
        conn.insert("connection".to_string(), connection);
        conn.insert("vpn".to_string(), vpn);
        conn
    }

    /// Poll `prompts` until it holds `Some`, up to `deadline`. Returns the
    /// surfaced [`PromptRequest`] or panics on timeout.
    async fn await_prompt(
        prompts: &Mutable<Option<PromptRequest>>,
        deadline: Duration,
    ) -> PromptRequest {
        let end = tokio::time::Instant::now() + deadline;
        while tokio::time::Instant::now() < end {
            if let Some(req) = prompts.get_cloned() {
                return req;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("prompt was never surfaced within {deadline:?}");
    }

    // -- 1. happy path --------------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn happy_path_returns_psk_over_the_bus() {
        let guard = ephemeral_bus().await;
        let (agent, prompts, waiters) = fresh_agent();
        let (_server, proxy) = mount_and_proxy(&guard, agent).await;

        // Fire the GetSecrets call as a task — it blocks inside the agent
        // awaiting the oneshot, so we must drive the handshake concurrently.
        let conn = wpa_connection(b"FRITZ!Box", "wpa-psk");
        let call: tokio::task::JoinHandle<Result<ConnectionDict, zbus::Error>> =
            tokio::spawn(async move {
                proxy
                    .call(
                        "GetSecrets",
                        &(
                            conn,
                            OwnedObjectPath::try_from(
                                "/org/freedesktop/NetworkManager/Connection/1",
                            )
                            .unwrap(),
                            "802-11-wireless-security".to_string(),
                            vec!["psk".to_string()],
                            FLAG_ALLOW_INTERACTION,
                        ),
                    )
                    .await
            });

        // The agent should surface a prompt carrying the SSID + security.
        let req = await_prompt(&prompts, DBUS_REPLY_BUDGET).await;
        assert_eq!(req.ssid, "FRITZ!Box");
        assert_eq!(req.security, "psk");
        // Wireless asks for exactly one secret, so the overlay stays on its
        // single-entry path.
        assert_eq!(req.secret_keys, vec!["psk".to_string()]);

        // Resolve the waiter as the prompt overlay would on submit: one value
        // per requested key.
        waiters
            .lock()
            .await
            .remove(&req.id)
            .expect("waiter registered")
            .send(Ok(vec!["hunter2".to_string()]))
            .expect("send passphrase to waiter");

        let reply = tokio::time::timeout(DBUS_REPLY_BUDGET, call)
            .await
            .expect("GetSecrets did not return in time")
            .expect("GetSecrets task panicked")
            .expect("GetSecrets returned a D-Bus error");

        let psk = reply
            .get("802-11-wireless-security")
            .expect("security setting present in reply")
            .get("psk")
            .expect("psk present in reply");
        assert_eq!(
            String::try_from(psk.try_clone().unwrap()).unwrap(),
            "hunter2"
        );

        // The agent clears the prompt once resolved.
        assert!(
            prompts.get_cloned().is_none(),
            "prompt should be cleared after the passphrase is returned"
        );
    }

    // -- 1b. VPN happy path: nested vpn.secrets reply over the bus -------------

    #[tokio::test(flavor = "multi_thread")]
    async fn vpn_happy_path_returns_nested_secret_over_the_bus() {
        let guard = ephemeral_bus().await;
        let (agent, prompts, waiters) = fresh_agent();
        let (_server, proxy) = mount_and_proxy(&guard, agent).await;

        let conn = vpn_connection_dict("Work VPN", "org.freedesktop.NetworkManager.openvpn");
        let call: tokio::task::JoinHandle<Result<ConnectionDict, zbus::Error>> =
            tokio::spawn(async move {
                proxy
                    .call(
                        "GetSecrets",
                        &(
                            conn,
                            OwnedObjectPath::try_from(
                                "/org/freedesktop/NetworkManager/Connection/2",
                            )
                            .unwrap(),
                            "vpn".to_string(),
                            vec!["password".to_string()],
                            FLAG_ALLOW_INTERACTION,
                        ),
                    )
                    .await
            });

        // The prompt should carry the VPN name and be flagged as a VPN secret.
        let req = await_prompt(&prompts, DBUS_REPLY_BUDGET).await;
        assert_eq!(req.ssid, "Work VPN");
        assert_eq!(req.kind, PromptKind::VpnSecret);

        waiters
            .lock()
            .await
            .remove(&req.id)
            .expect("waiter registered")
            .send(Ok(vec!["vpnpass".to_string()]))
            .expect("send VPN secret to waiter");

        let reply = tokio::time::timeout(DBUS_REPLY_BUDGET, call)
            .await
            .expect("GetSecrets did not return in time")
            .expect("GetSecrets task panicked")
            .expect("GetSecrets returned a D-Bus error");

        // The reply must be `{ "vpn": { "secrets": { "password": "vpnpass" } } }`
        // — assert the full nesting survives the round trip on the wire.
        let vpn = reply.get("vpn").expect("vpn setting present in reply");
        let secrets_val = vpn
            .get("secrets")
            .expect("secrets sub-dict present")
            .try_clone()
            .expect("clone secrets");
        let secrets = <HashMap<String, String>>::try_from(secrets_val)
            .expect("secrets decodes as a{ss} over the wire");
        assert_eq!(secrets.get("password").map(String::as_str), Some("vpnpass"));

        assert!(
            prompts.get_cloned().is_none(),
            "prompt should be cleared after the VPN secret is returned"
        );
    }

    // -- 1b-ii. #652: several VPN secrets in ONE GetSecrets round --------------

    /// The regression test for the #652 multi-secret defect, driven over the
    /// wire rather than through the pure helpers.
    ///
    /// NM asks for `password` **and** `otp` in a single `GetSecrets` call. The
    /// agent must surface *both* keys on the prompt (so the overlay can collect
    /// both) and nest *both* values into the one `vpn.secrets` `a{ss}` it
    /// replies with. Before the fix the agent prompted for `password` only and
    /// answered with a one-entry dict, leaving `otp` unfilled — NM then either
    /// re-asks or fails the activation, which is the hard block the issue
    /// describes.
    #[tokio::test(flavor = "multi_thread")]
    async fn vpn_multi_secret_round_answers_every_requested_key() {
        let guard = ephemeral_bus().await;
        let (agent, prompts, waiters) = fresh_agent();
        let (_server, proxy) = mount_and_proxy(&guard, agent).await;

        let conn = vpn_connection_dict("Work VPN", "org.freedesktop.NetworkManager.openconnect");
        let call: tokio::task::JoinHandle<Result<ConnectionDict, zbus::Error>> =
            tokio::spawn(async move {
                proxy
                    .call(
                        "GetSecrets",
                        &(
                            conn,
                            OwnedObjectPath::try_from(
                                "/org/freedesktop/NetworkManager/Connection/4",
                            )
                            .unwrap(),
                            "vpn".to_string(),
                            // Two secrets, one round.
                            vec!["password".to_string(), "otp".to_string()],
                            FLAG_ALLOW_INTERACTION,
                        ),
                    )
                    .await
            });

        // The prompt must carry BOTH keys, in hint order, so the overlay knows
        // to render two fields.
        let req = await_prompt(&prompts, DBUS_REPLY_BUDGET).await;
        assert_eq!(req.kind, PromptKind::VpnSecret);
        assert_eq!(
            req.secret_keys,
            vec!["password".to_string(), "otp".to_string()],
            "both requested secrets must reach the prompt",
        );

        // Answer as a two-field overlay would: one value per key, in order.
        waiters
            .lock()
            .await
            .remove(&req.id)
            .expect("waiter registered")
            .send(Ok(vec!["pw".to_string(), "123456".to_string()]))
            .expect("send VPN secrets to waiter");

        let reply = tokio::time::timeout(DBUS_REPLY_BUDGET, call)
            .await
            .expect("GetSecrets did not return in time")
            .expect("GetSecrets task panicked")
            .expect("GetSecrets returned a D-Bus error");

        // Both secrets must survive the round trip inside the single a{ss}.
        let vpn = reply.get("vpn").expect("vpn setting present in reply");
        let secrets_val = vpn
            .get("secrets")
            .expect("secrets sub-dict present")
            .try_clone()
            .expect("clone secrets");
        let secrets = <HashMap<String, String>>::try_from(secrets_val)
            .expect("secrets decodes as a{ss} over the wire");
        assert_eq!(
            secrets.len(),
            2,
            "every requested secret must come back in one reply, got {secrets:?}",
        );
        assert_eq!(secrets.get("password").map(String::as_str), Some("pw"));
        assert_eq!(secrets.get("otp").map(String::as_str), Some("123456"));

        assert!(
            prompts.get_cloned().is_none(),
            "prompt should be cleared after the VPN secrets are returned"
        );
    }

    // -- 1c. WEP: a `wep-key0` hint is honoured over the bus -------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn wep_hint_returns_secret_under_wep_key0_over_the_bus() {
        let guard = ephemeral_bus().await;
        let (agent, prompts, waiters) = fresh_agent();
        let (_server, proxy) = mount_and_proxy(&guard, agent).await;

        // Static WEP: key-mgmt "none", and NM names the wanted secret
        // "wep-key0" in hints instead of "psk".
        let conn = wpa_connection(b"OldRouter", "none");
        let call: tokio::task::JoinHandle<Result<ConnectionDict, zbus::Error>> =
            tokio::spawn(async move {
                proxy
                    .call(
                        "GetSecrets",
                        &(
                            conn,
                            OwnedObjectPath::try_from(
                                "/org/freedesktop/NetworkManager/Connection/3",
                            )
                            .unwrap(),
                            "802-11-wireless-security".to_string(),
                            vec!["wep-key0".to_string()],
                            FLAG_ALLOW_INTERACTION,
                        ),
                    )
                    .await
            });

        let req = await_prompt(&prompts, DBUS_REPLY_BUDGET).await;
        assert_eq!(req.ssid, "OldRouter");
        assert_eq!(req.security, "wep");

        waiters
            .lock()
            .await
            .remove(&req.id)
            .expect("waiter registered")
            .send(Ok(vec!["abcde".to_string()]))
            .expect("send WEP key to waiter");

        let reply = tokio::time::timeout(DBUS_REPLY_BUDGET, call)
            .await
            .expect("GetSecrets did not return in time")
            .expect("GetSecrets task panicked")
            .expect("GetSecrets returned a D-Bus error");

        let setting = reply
            .get("802-11-wireless-security")
            .expect("security setting present in reply");
        assert!(
            !setting.contains_key("psk"),
            "a wep-key0 hint must not be answered under psk"
        );
        let wep_key0 = setting.get("wep-key0").expect("wep-key0 present in reply");
        assert_eq!(
            String::try_from(wep_key0.try_clone().unwrap()).unwrap(),
            "abcde"
        );

        assert!(
            prompts.get_cloned().is_none(),
            "prompt should be cleared after the WEP key is returned"
        );
    }

    // -- 2. no-interaction flag → NoSecrets -----------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn no_interaction_flag_is_rejected() {
        let guard = ephemeral_bus().await;
        let (agent, _prompts, _waiters) = fresh_agent();
        let (_server, proxy) = mount_and_proxy(&guard, agent).await;

        let conn = wpa_connection(b"FRITZ!Box", "wpa-psk");
        let result: Result<ConnectionDict, zbus::Error> = tokio::time::timeout(
            DBUS_REPLY_BUDGET,
            proxy.call(
                "GetSecrets",
                &(
                    conn,
                    OwnedObjectPath::try_from("/org/freedesktop/NetworkManager/Connection/1")
                        .unwrap(),
                    "802-11-wireless-security".to_string(),
                    Vec::<String>::new(),
                    0u32, // no ALLOW_INTERACTION
                ),
            ),
        )
        .await
        .expect("GetSecrets did not return in time");

        assert_error_name_contains(&result, "NoSecrets");
    }

    // -- 3. non-wireless setting → NoSecrets ----------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn non_wireless_setting_is_rejected() {
        let guard = ephemeral_bus().await;
        let (agent, _prompts, _waiters) = fresh_agent();
        let (_server, proxy) = mount_and_proxy(&guard, agent).await;

        let conn = wpa_connection(b"FRITZ!Box", "wpa-psk");
        let result: Result<ConnectionDict, zbus::Error> = tokio::time::timeout(
            DBUS_REPLY_BUDGET,
            proxy.call(
                "GetSecrets",
                &(
                    conn,
                    OwnedObjectPath::try_from("/org/freedesktop/NetworkManager/Connection/1")
                        .unwrap(),
                    "ipv4".to_string(),
                    Vec::<String>::new(),
                    FLAG_ALLOW_INTERACTION,
                ),
            ),
        )
        .await
        .expect("GetSecrets did not return in time");

        assert_error_name_contains(&result, "NoSecrets");
    }

    // -- 4. CancelGetSecrets → UserCanceled -----------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn cancel_resolves_with_user_canceled() {
        // This drives the *real* `CancelGetSecrets` D-Bus method (not the
        // waiter-drop shortcut): we start an interactive GetSecrets, wait for
        // the prompt, then call CancelGetSecrets over the wire. The agent drains
        // its waiters with Err, so the in-flight GetSecrets resolves to the
        // UserCanceled error name.
        let guard = ephemeral_bus().await;
        let (agent, prompts, _waiters) = fresh_agent();
        let (_server, proxy) = mount_and_proxy(&guard, agent).await;
        let proxy_for_call = proxy.clone();

        let conn = wpa_connection(b"FRITZ!Box", "wpa-psk");
        let call: tokio::task::JoinHandle<Result<ConnectionDict, zbus::Error>> =
            tokio::spawn(async move {
                proxy_for_call
                    .call(
                        "GetSecrets",
                        &(
                            conn,
                            OwnedObjectPath::try_from(
                                "/org/freedesktop/NetworkManager/Connection/1",
                            )
                            .unwrap(),
                            "802-11-wireless-security".to_string(),
                            vec!["psk".to_string()],
                            FLAG_ALLOW_INTERACTION,
                        ),
                    )
                    .await
            });

        // Wait until the agent is parked on the oneshot.
        let _req = await_prompt(&prompts, DBUS_REPLY_BUDGET).await;

        // Cancel over the wire.
        let cancel: Result<(), zbus::Error> = tokio::time::timeout(
            DBUS_REPLY_BUDGET,
            proxy.call(
                "CancelGetSecrets",
                &(
                    OwnedObjectPath::try_from("/org/freedesktop/NetworkManager/Connection/1")
                        .unwrap(),
                    "802-11-wireless-security".to_string(),
                ),
            ),
        )
        .await
        .expect("CancelGetSecrets did not return in time");
        cancel.expect("CancelGetSecrets returned a D-Bus error");

        let result = tokio::time::timeout(DBUS_REPLY_BUDGET, call)
            .await
            .expect("GetSecrets did not resolve after cancel")
            .expect("GetSecrets task panicked");

        assert_error_name_contains(&result, "UserCanceled");
        assert!(
            prompts.get_cloned().is_none(),
            "prompt should be cleared after cancel"
        );
    }

    // -- 4b. CancelGetSecrets is per request ----------------------------------

    /// Two requests in flight — a Wi-Fi join, then a VPN whose prompt replaces
    /// it on screen — and NM cancels only the first, over the wire. The first
    /// must resolve `UserCanceled`; the second must keep its waiter **and its
    /// prompt**, and still complete with the user's secret.
    ///
    /// Before the fix the cancel drained every waiter and cleared the slot:
    /// the VPN request failed `UserCanceled` too and its prompt vanished.
    /// Falsify by restoring `waiters.drain()` in `cancel_get_secrets`: the
    /// VPN's waiter is gone and the `contains_key` assertion fails.
    #[tokio::test(flavor = "multi_thread")]
    async fn cancel_takes_only_the_request_it_names() {
        let guard = ephemeral_bus().await;
        let (agent, prompts, waiters) = fresh_agent();
        let (_server, proxy) = mount_and_proxy(&guard, agent).await;
        let wifi_path = "/org/freedesktop/NetworkManager/Settings/1";
        let vpn_path = "/org/freedesktop/NetworkManager/Settings/2";

        let wifi_call: tokio::task::JoinHandle<Result<ConnectionDict, zbus::Error>> = {
            let proxy = proxy.clone();
            let conn = wpa_connection(b"FRITZ!Box", "wpa-psk");
            tokio::spawn(async move {
                proxy
                    .call(
                        "GetSecrets",
                        &(
                            conn,
                            OwnedObjectPath::try_from(wifi_path).unwrap(),
                            WIRELESS_SECURITY_SETTING.to_string(),
                            vec!["psk".to_string()],
                            FLAG_ALLOW_INTERACTION,
                        ),
                    )
                    .await
            })
        };
        let wifi_req = await_prompt(&prompts, DBUS_REPLY_BUDGET).await;

        let vpn_call: tokio::task::JoinHandle<Result<ConnectionDict, zbus::Error>> = {
            let proxy = proxy.clone();
            let conn = vpn_connection_dict("Work VPN", "org.freedesktop.NetworkManager.openvpn");
            tokio::spawn(async move {
                proxy
                    .call(
                        "GetSecrets",
                        &(
                            conn,
                            OwnedObjectPath::try_from(vpn_path).unwrap(),
                            VPN_SETTING.to_string(),
                            vec!["password".to_string()],
                            FLAG_ALLOW_INTERACTION,
                        ),
                    )
                    .await
            })
        };
        // The VPN prompt replaces the Wi-Fi one on screen (one slot).
        let end = tokio::time::Instant::now() + DBUS_REPLY_BUDGET;
        let vpn_req = loop {
            if let Some(req) = prompts.get_cloned().filter(|req| req.id != wifi_req.id) {
                break req;
            }
            assert!(
                tokio::time::Instant::now() < end,
                "the VPN prompt never surfaced"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(vpn_req.kind, PromptKind::VpnSecret);

        // NM cancels the Wi-Fi request — and only that one.
        let cancel: Result<(), zbus::Error> = tokio::time::timeout(
            DBUS_REPLY_BUDGET,
            proxy.call(
                "CancelGetSecrets",
                &(
                    OwnedObjectPath::try_from(wifi_path).unwrap(),
                    WIRELESS_SECURITY_SETTING.to_string(),
                ),
            ),
        )
        .await
        .expect("CancelGetSecrets did not return in time");
        cancel.expect("CancelGetSecrets returned a D-Bus error");

        let wifi_result = tokio::time::timeout(DBUS_REPLY_BUDGET, wifi_call)
            .await
            .expect("the cancelled GetSecrets did not resolve")
            .expect("GetSecrets task panicked");
        assert_error_name_contains(&wifi_result, "UserCanceled");

        assert!(
            waiters.lock().await.contains_key(&vpn_req.id),
            "a cancel naming the Wi-Fi connection must leave the VPN request's waiter alive"
        );
        assert_eq!(
            prompts.get_cloned().map(|req| req.id),
            Some(vpn_req.id),
            "the cancelled request must not take another request's prompt off the screen"
        );

        // The VPN request still completes normally.
        waiters
            .lock()
            .await
            .remove(&vpn_req.id)
            .expect("VPN waiter registered")
            .send(Ok(vec!["vpnpass".to_string()]))
            .expect("send VPN secret to waiter");
        let vpn_reply = tokio::time::timeout(DBUS_REPLY_BUDGET, vpn_call)
            .await
            .expect("the VPN GetSecrets did not return in time")
            .expect("GetSecrets task panicked")
            .expect("the VPN GetSecrets returned a D-Bus error");
        assert!(vpn_reply.contains_key(VPN_SETTING));
        assert!(
            prompts.get_cloned().is_none(),
            "the VPN request takes its own prompt down when it completes"
        );
    }

    // -- 4c. only NetworkManager is answered ----------------------------------
    //
    // The agent is reachable by any peer that can address our unique name.
    // These call it from a peer that does not own `NM_BUS_NAME` and from one
    // that does — the `mount_and_proxy` client, which every test above uses —
    // on the same agent.

    /// The exact name NM registers for `NM_SECRET_AGENT_ERROR_PERMISSION_DENIED`
    /// (see `errors_carry_the_names_nm_registers`).
    const PERMISSION_DENIED: &str = "org.freedesktop.NetworkManager.SecretAgent.PermissionDenied";

    /// The `GetSecrets` arguments of an interactive WPA-PSK request for
    /// `path`.
    fn psk_request(path: &str) -> (ConnectionDict, OwnedObjectPath, String, Vec<String>, u32) {
        (
            wpa_connection(b"FRITZ!Box", "wpa-psk"),
            OwnedObjectPath::try_from(path).unwrap(),
            WIRELESS_SECURITY_SETTING.to_string(),
            vec!["psk".to_string()],
            FLAG_ALLOW_INTERACTION,
        )
    }

    /// A `GetSecrets` from a peer that is not NM is refused with
    /// `PermissionDenied`, raises no prompt and parks no waiter. NM's own
    /// request on the same agent is still served.
    ///
    /// **Falsification:** drop the `admit` call from `get_secrets` and the
    /// intruder's request raises a prompt and waits on it, so the
    /// "returns at once" expectation times out.
    #[tokio::test(flavor = "multi_thread")]
    async fn get_secrets_from_a_peer_that_is_not_nm_is_refused_and_raises_no_prompt() {
        let guard = ephemeral_bus().await;
        let (agent, prompts, waiters) = fresh_agent();
        let (server, nm) = mount_and_proxy(&guard, agent).await;
        let intruder = agent_proxy(&guard, &server, None).await;

        let refused: Result<ConnectionDict, zbus::Error> = tokio::time::timeout(
            DBUS_REPLY_BUDGET,
            intruder.call(
                "GetSecrets",
                &psk_request("/org/freedesktop/NetworkManager/Settings/1"),
            ),
        )
        .await
        .expect("a refused GetSecrets returns at once instead of waiting on a prompt");
        assert_error_name_is(&refused, PERMISSION_DENIED);
        assert!(
            prompts.get_cloned().is_none(),
            "a refused request must not raise a prompt"
        );
        assert!(
            waiters.lock().await.is_empty(),
            "a refused request must not park a waiter"
        );

        // NM, on the same agent, is answered as before.
        let call: tokio::task::JoinHandle<Result<ConnectionDict, zbus::Error>> =
            tokio::spawn(async move {
                nm.call(
                    "GetSecrets",
                    &psk_request("/org/freedesktop/NetworkManager/Settings/1"),
                )
                .await
            });
        let req = await_prompt(&prompts, DBUS_REPLY_BUDGET).await;
        waiters
            .lock()
            .await
            .remove(&req.id)
            .expect("NM's request parked a waiter")
            .send(Ok(vec!["hunter2".to_string()]))
            .expect("send passphrase to waiter");
        let reply = tokio::time::timeout(DBUS_REPLY_BUDGET, call)
            .await
            .expect("NM's GetSecrets did not return in time")
            .expect("GetSecrets task panicked")
            .expect("NM's GetSecrets returned a D-Bus error");
        assert!(reply.contains_key(WIRELESS_SECURITY_SETTING));
    }

    /// A `CancelGetSecrets` from a peer that is not NM is refused and cancels
    /// nothing: NM's request for the very pair it names keeps its waiter and
    /// its prompt, and still completes with the user's answer.
    ///
    /// **Falsification:** drop the `admit` call from `cancel_get_secrets` and
    /// the intruder's cancel succeeds, failing NM's request with
    /// `UserCanceled`, so the refusal assertion fails.
    #[tokio::test(flavor = "multi_thread")]
    async fn cancel_from_a_peer_that_is_not_nm_leaves_the_request_pending() {
        let guard = ephemeral_bus().await;
        let (agent, prompts, waiters) = fresh_agent();
        let (server, nm) = mount_and_proxy(&guard, agent).await;
        let intruder = agent_proxy(&guard, &server, None).await;
        let path = "/org/freedesktop/NetworkManager/Settings/1";

        let call: tokio::task::JoinHandle<Result<ConnectionDict, zbus::Error>> =
            tokio::spawn(async move { nm.call("GetSecrets", &psk_request(path)).await });
        let req = await_prompt(&prompts, DBUS_REPLY_BUDGET).await;

        let cancel: Result<(), zbus::Error> = tokio::time::timeout(
            DBUS_REPLY_BUDGET,
            intruder.call(
                "CancelGetSecrets",
                &(
                    OwnedObjectPath::try_from(path).unwrap(),
                    WIRELESS_SECURITY_SETTING.to_string(),
                ),
            ),
        )
        .await
        .expect("CancelGetSecrets did not return in time");
        assert_error_name_is(&cancel, PERMISSION_DENIED);

        assert!(
            waiters.lock().await.contains_key(&req.id),
            "a refused cancel must leave NM's request waiting"
        );
        assert_eq!(
            prompts.get_cloned().map(|shown| shown.id),
            Some(req.id),
            "a refused cancel must leave NM's prompt on screen"
        );
        assert!(!call.is_finished(), "NM's request is still pending");

        waiters
            .lock()
            .await
            .remove(&req.id)
            .expect("NM's waiter is still registered")
            .send(Ok(vec!["hunter2".to_string()]))
            .expect("send passphrase to waiter");
        let reply = tokio::time::timeout(DBUS_REPLY_BUDGET, call)
            .await
            .expect("NM's GetSecrets did not return in time")
            .expect("GetSecrets task panicked")
            .expect("NM's GetSecrets returned a D-Bus error");
        assert!(reply.contains_key(WIRELESS_SECURITY_SETTING));
    }

    /// The two no-op methods are checked too: NM gets its empty reply, anyone
    /// else `PermissionDenied`.
    #[tokio::test(flavor = "multi_thread")]
    async fn save_and_delete_answer_only_nm() {
        let guard = ephemeral_bus().await;
        let (agent, _prompts, _waiters) = fresh_agent();
        let (server, nm) = mount_and_proxy(&guard, agent).await;
        let intruder = agent_proxy(&guard, &server, None).await;
        let args = (
            wpa_connection(b"FRITZ!Box", "wpa-psk"),
            OwnedObjectPath::try_from("/org/freedesktop/NetworkManager/Settings/1").unwrap(),
        );

        for method in ["SaveSecrets", "DeleteSecrets"] {
            let from_nm: Result<(), zbus::Error> =
                tokio::time::timeout(DBUS_REPLY_BUDGET, nm.call(method, &args))
                    .await
                    .expect("the call did not return in time");
            from_nm.unwrap_or_else(|e| panic!("NM's {method} was refused: {e}"));

            let from_intruder: Result<(), zbus::Error> =
                tokio::time::timeout(DBUS_REPLY_BUDGET, intruder.call(method, &args))
                    .await
                    .expect("the call did not return in time");
            assert_error_name_is(&from_intruder, PERMISSION_DENIED);
        }
    }

    // -- 5. staying registered: NM restarts, late NM, a reconnect -------------
    //
    // The agent only hears `GetSecrets` while NM holds a registration for it,
    // and that registration lives in NM's memory, keyed to our unique name.
    // These drive the real registration path — `wifi::DaemonChange` over a
    // real `NameOwnerChanged` stream, the `nm_registrar` loop, and
    // `wifi_nm::ensure_nm_agent_registered_via`'s wire calls — against a fake
    // `AgentManager` that keeps NM's rules. What they do not drive is the
    // `wifi` service's own glue (`watch_for_daemon_changes` → `recheck` →
    // `renew_nm_registration`), which needs the host's system bus for its
    // re-probe; `forward_renewals` below is that glue's renewal half, one line.

    /// Where NM serves its `AgentManager`; the fake answers at the same path.
    const AGENT_MANAGER_PATH: &str = "/org/freedesktop/NetworkManager/AgentManager";

    /// The settle the registrar waits before each attempt — the production
    /// 500 ms is there for a re-mount these tests do not have.
    const TEST_SETTLE: Duration = Duration::from_millis(20);

    /// A ramp fast enough that a retry-driven convergence costs milliseconds.
    const FAST_RETRY: crate::retry::Policy = crate::retry::Policy {
        max_attempts: None,
        initial: Duration::from_millis(50),
        max_backoff: Duration::from_millis(200),
    };

    /// A ramp whose first retry is an hour away, so a registration that lands
    /// within a test's budget was caused by a renewal, not by the backoff.
    const GLACIAL_RETRY: crate::retry::Policy = crate::retry::Policy {
        max_attempts: None,
        initial: Duration::from_hours(1),
        max_backoff: Duration::from_hours(1),
    };

    /// A fake `org.freedesktop.NetworkManager.AgentManager` that keeps the two
    /// rules of NM's (1.56, `nm-agent-manager.c`) these tests depend on: **one
    /// agent per identifier** for the (single) uid on a test bus, a second
    /// registration refused rather than replacing the first; and `Unregister`
    /// removes only the *caller's* agent. Dropping an agent whose unique name
    /// left the bus — NM's third rule — is [`drop_agents_of_vanished_names`].
    #[derive(Clone, Default)]
    struct FakeAgentManager {
        /// identifier → the unique name holding it.
        agents: Arc<AsyncMutex<HashMap<String, String>>>,
        /// Every registration accepted, in order: its sender and the
        /// capabilities it advertised.
        accepted: Arc<AsyncMutex<Vec<(String, u32)>>>,
        /// How many registrations were refused as duplicates.
        refused: Arc<AtomicU32>,
    }

    impl FakeAgentManager {
        async fn holder(&self) -> Option<String> {
            self.agents.lock().await.get(NM_AGENT_IDENTIFIER).cloned()
        }

        /// The senders of every accepted registration, in order.
        async fn accepted_from(&self) -> Vec<String> {
            self.accepted
                .lock()
                .await
                .iter()
                .map(|(sender, _)| sender.clone())
                .collect()
        }

        fn refused(&self) -> u32 {
            self.refused.load(AtomicOrdering::SeqCst)
        }
    }

    /// The error names NM's `AgentManager` answers with.
    #[derive(Debug, zbus::DBusError)]
    #[zbus(prefix = "org.freedesktop.NetworkManager.AgentManager")]
    enum FakeAgentManagerError {
        #[zbus(error)]
        ZBus(zbus::Error),
        PermissionDenied(String),
        NotRegistered(String),
    }

    #[zbus::interface(name = "org.freedesktop.NetworkManager.AgentManager")]
    impl FakeAgentManager {
        async fn register_with_capabilities(
            &self,
            identifier: String,
            capabilities: u32,
            #[zbus(header)] header: zbus::message::Header<'_>,
        ) -> Result<(), FakeAgentManagerError> {
            let sender = header.sender().map(ToString::to_string).unwrap_or_default();
            let mut agents = self.agents.lock().await;
            if agents.contains_key(&identifier) {
                self.refused.fetch_add(1, AtomicOrdering::SeqCst);
                // NM's literal, spelled out rather than borrowed from
                // `wifi_nm`, so a change to the constant there cannot quietly
                // move the fake along with it.
                return Err(FakeAgentManagerError::PermissionDenied(
                    "An agent with this ID is already registered for this user.".into(),
                ));
            }
            agents.insert(identifier, sender.clone());
            self.accepted.lock().await.push((sender, capabilities));
            Ok(())
        }

        async fn unregister(
            &self,
            #[zbus(header)] header: zbus::message::Header<'_>,
        ) -> Result<(), FakeAgentManagerError> {
            let sender = header.sender().map(ToString::to_string).unwrap_or_default();
            let mut agents = self.agents.lock().await;
            let before = agents.len();
            agents.retain(|_, holder| *holder != sender);
            if agents.len() == before {
                return Err(FakeAgentManagerError::NotRegistered(
                    "Caller is not registered as an Agent".into(),
                ));
            }
            Ok(())
        }
    }

    /// Bring up a fake NM: a connection that serves `manager` and owns NM's
    /// bus name — which is what produces the `NameOwnerChanged` an NM start
    /// does. The interface is staged on the builder for #756's reason.
    async fn start_fake_nm(guard: &BusGuard, manager: FakeAgentManager) -> Connection {
        Builder::address(guard.address.as_str())
            .serve_at(AGENT_MANAGER_PATH, manager)
            .name(NM_BUS_NAME)
            .build()
            .await
            .expect("bring the fake NM up")
    }

    /// NM's third rule: an agent whose unique name leaves the bus is dropped
    /// ("agent unregistered or disappeared"). Subscribed before this returns,
    /// so no departure after it can be missed.
    async fn drop_agents_of_vanished_names(
        nm: &Connection,
        manager: &FakeAgentManager,
    ) -> tokio::task::JoinHandle<()> {
        let dbus = zbus::fdo::DBusProxy::new(nm)
            .await
            .expect("org.freedesktop.DBus proxy");
        let mut changes = dbus
            .receive_name_owner_changed()
            .await
            .expect("subscribe to NameOwnerChanged");
        let agents = manager.agents.clone();
        tokio::spawn(async move {
            while let Some(change) = changes.next().await {
                let Ok(args) = change.args() else { continue };
                if args.new_owner().is_none() {
                    let gone = args.name().to_string();
                    agents.lock().await.retain(|_, holder| *holder != gone);
                }
            }
        })
    }

    /// The shell's side: a production-shaped connection (`build_pooled`,
    /// through `test_support::connect`) wrapped the way `hytte_bus`'s pooled
    /// system connection is, plus its unique name.
    async fn shell_connection(guard: &BusGuard) -> (Connection, String) {
        let conn = hytte_bus::test_support::connect(guard.address.as_str())
            .await
            .expect("connect the shell to the ephemeral bus");
        let unique = conn
            .unique_name()
            .expect("a bus connection has a unique name")
            .to_string();
        (conn, unique)
    }

    /// The `NameOwnerChanged` subscription the `wifi` service holds, on
    /// `shared`, returned once it is demonstrably live: a throwaway
    /// connection's arrival has come through it. Without that wait, a fake NM
    /// started straight after could announce itself before the match rule
    /// exists, and the renewal under test would never be asked for.
    async fn live_name_owner_changed(
        guard: &BusGuard,
        shared: &SharedConnection,
    ) -> hytte_bus::SignalSubscription {
        let sub = hytte_bus::signals_with(shared, "org.freedesktop.DBus")
            .at_path("/org/freedesktop/DBus")
            .iface("org.freedesktop.DBus")
            .signal("NameOwnerChanged")
            .start();
        let mut probe = sub.items();
        let end = tokio::time::Instant::now() + DBUS_REPLY_BUDGET;
        while tokio::time::Instant::now() < end {
            let _throwaway = Builder::address(guard.address.as_str())
                .build()
                .await
                .expect("connect a throwaway client");
            if let Ok(Some(SignalItem::Event(_))) =
                tokio::time::timeout(Duration::from_millis(200), probe.next()).await
            {
                return sub;
            }
        }
        panic!("the NameOwnerChanged subscription never went live within {DBUS_REPLY_BUDGET:?}");
    }

    /// The renewal half of `wifi::watch_for_daemon_changes` with the rule in:
    /// every item that `DaemonChange` says may have cost the registration
    /// wakes the registrar for a renewal, as `wifi::follow_daemon_changes`
    /// does on a healthy bus.
    fn forward_renewals(
        sub: &hytte_bus::SignalSubscription,
        wake: Arc<Wake>,
    ) -> tokio::task::JoinHandle<()> {
        let mut items = sub.items();
        tokio::spawn(async move {
            while let Some(item) = items.next().await {
                if DaemonChange::of(&item).is_some_and(DaemonChange::renews_nm_registration) {
                    wake.ask(Ask::Renew);
                }
            }
        })
    }

    /// A registration attempt, boxed: the production future is unnameable, and
    /// a closure's return type cannot be `impl Future`.
    type Attempt = std::pin::Pin<Box<dyn Future<Output = Answer<hytte_bus::BusError>> + Send>>;

    /// The production attempt (`nm_registrar::attempt_via`: a renewal through
    /// `ensure_nm_agent_registered_via`, or a check) over `shared` instead of
    /// the pooled system connection, counting attempts as they *finish* — so
    /// a test can wait for one to have failed, not merely to have been sent.
    fn register_over(
        shared: &SharedConnection,
        finished: &Arc<AtomicU32>,
    ) -> impl Fn(Ask) -> Attempt + Send + use<> {
        let shared = shared.clone();
        let finished = finished.clone();
        move |how| {
            let shared = shared.clone();
            let finished = finished.clone();
            Box::pin(async move {
                let answer =
                    attempt_via(how, move || hytte_bus::call_with(&shared, NM_BUS_NAME)).await;
                finished.fetch_add(1, AtomicOrdering::SeqCst);
                answer
            })
        }
    }

    /// Wait until `check` holds, or fail naming `what`.
    async fn eventually(what: &str, check: impl AsyncFn() -> bool) {
        let end = tokio::time::Instant::now() + DBUS_REPLY_BUDGET;
        while tokio::time::Instant::now() < end {
            if check().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{what} did not happen within {DBUS_REPLY_BUDGET:?}");
    }

    /// The bug, end to end: the shell starts before NM (the one start-up
    /// attempt fails), NM comes up, NM restarts. The agent must end up
    /// registered with *each* NM instance, exactly once each.
    ///
    /// The ramp here is an hour, so every registration that lands was caused
    /// by NM's name gaining an owner, not by a retry. Falsify by renewing on
    /// nothing (the pre-fix behaviour): `accepted` on the first fake NM stays
    /// empty and the first `eventually` fails. Falsify the "exactly once" half
    /// by renewing on NM *losing* its name too: the extra attempt lands before
    /// the second fake exists, and the attempt count reads 4.
    #[tokio::test(flavor = "multi_thread")]
    async fn re_registers_when_nm_comes_up_and_again_when_it_restarts() {
        let guard = ephemeral_bus().await;
        let (conn, shell) = shell_connection(&guard).await;
        let shared = SharedConnection::for_test_system(conn);
        let sub = live_name_owner_changed(&guard, &shared).await;

        let wake = Arc::new(Wake::default());
        let attempts = Arc::new(AtomicU32::new(0));
        let forwarder = forward_renewals(&sub, wake.clone());
        let registrar = tokio::spawn(run_registrar(
            wake,
            register_over(&shared, &attempts),
            GLACIAL_RETRY,
            TEST_SETTLE,
        ));

        // No NM on the bus: the start-up attempt is made and fails, and the
        // ramp will not try again for an hour. Waiting for it to *finish*
        // matters — an attempt still in flight when the fake NM claims its
        // name could reach it, and then the renewal below would be a
        // duplicate.
        eventually("the start-up registration attempt", async || {
            attempts.load(AtomicOrdering::SeqCst) == 1
        })
        .await;

        // NM comes up late.
        let first = FakeAgentManager::default();
        let first_nm = start_fake_nm(&guard, first.clone()).await;
        eventually("registration with the NM that came up late", async || {
            first.holder().await.as_deref() == Some(shell.as_str())
        })
        .await;

        // `systemctl restart NetworkManager`: the name is lost, and the NM
        // that re-acquires it starts with an empty registry.
        first_nm.close().await.expect("close the first fake NM");
        let second = FakeAgentManager::default();
        let _second_nm = start_fake_nm(&guard, second.clone()).await;
        eventually("registration with the restarted NM", async || {
            second.holder().await.as_deref() == Some(shell.as_str())
        })
        .await;

        // Exactly once each — the lost name renewed nothing, and nothing
        // registered twice. Give a stray renewal time to show itself.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(first.accepted_from().await, vec![shell.clone()]);
        assert_eq!(second.accepted_from().await, vec![shell.clone()]);
        assert_eq!(second.refused(), 0);
        assert_eq!(
            attempts.load(AtomicOrdering::SeqCst),
            3,
            "one failed start-up attempt, one per NM instance, and no more"
        );
        // …and the renewal still asks for VPN hints
        // (`NM_SECRET_AGENT_CAPABILITY_VPN_HINTS`, bit 0).
        assert!(
            second
                .accepted
                .lock()
                .await
                .iter()
                .all(|(_, capabilities)| *capabilities == 0x1),
            "a renewal must advertise the same capabilities as the first registration"
        );

        registrar.abort();
        forwarder.abort();
    }

    /// The bus-reconnect case. A reconnect gives the shell a new unique name;
    /// NM drops the old name's agent once that name leaves the bus, and until
    /// it has, it refuses the new name's registration as a duplicate. The
    /// subscription's `Resubscribed` must renew, and the renewal must converge
    /// on the new name through that refusal — the withdraw-and-retry path in
    /// `ensure_nm_agent_registered_via` plus the registrar's ramp.
    ///
    /// The old connection is held open until the new one has been refused at
    /// least once, so the stale-holder window is exercised deterministically
    /// rather than hoped for. Falsify by reading `events()` instead of
    /// `items()` in `forward_renewals` (dropping the `Resubscribed` marker):
    /// nothing renews and no refusal is ever counted.
    #[tokio::test(flavor = "multi_thread")]
    async fn re_registers_from_the_new_unique_name_after_a_reconnect() {
        let guard = ephemeral_bus().await;
        let nm = FakeAgentManager::default();
        let nm_conn = start_fake_nm(&guard, nm.clone()).await;
        let _vanish = drop_agents_of_vanished_names(&nm_conn, &nm).await;

        let (before, old_name) = shell_connection(&guard).await;
        let shared = SharedConnection::for_test_system(before.clone());
        let sub = live_name_owner_changed(&guard, &shared).await;

        let wake = Arc::new(Wake::default());
        let attempts = Arc::new(AtomicU32::new(0));
        let forwarder = forward_renewals(&sub, wake.clone());
        let registrar = tokio::spawn(run_registrar(
            wake,
            register_over(&shared, &attempts),
            FAST_RETRY,
            TEST_SETTLE,
        ));
        eventually("the start-up registration", async || {
            nm.holder().await.as_deref() == Some(old_name.as_str())
        })
        .await;

        // The reconnect: the pooled connection is replaced, exactly as the
        // supervisor installs a fresh one (generation + epoch bump), which is
        // what makes the subscription re-subscribe and report it.
        let (after, new_name) = shell_connection(&guard).await;
        shared.install_fresh_connection_for_test(after).await;

        eventually(
            "the new name's registration being refused as a duplicate",
            async || nm.refused() >= 1,
        )
        .await;
        assert_eq!(
            nm.holder().await.as_deref(),
            Some(old_name.as_str()),
            "the withdraw step must not remove a registration that is not the caller's"
        );

        // The old connection finally goes away; NM drops its agent, and the
        // retry ramp registers the new name.
        before
            .close()
            .await
            .expect("close the pre-reconnect connection");
        eventually("registration from the new unique name", async || {
            nm.holder().await.as_deref() == Some(new_name.as_str())
        })
        .await;
        assert_eq!(nm.accepted_from().await, vec![old_name, new_name]);

        registrar.abort();
        forwarder.abort();
    }

    /// A renewal nobody needed — a `Lagged` hole with NM untouched, say — must
    /// converge, not spin. NM refuses the duplicate even from the connection
    /// that holds it, so a registrar that only retried would retry forever
    /// against a registration that is fine; `ensure_nm_agent_registered_via`
    /// withdraws this connection's own registration and makes it again.
    ///
    /// Falsify by deleting the withdraw-and-register arm (plain register
    /// only): `refused` keeps climbing on the 50–200 ms ramp, and the final
    /// assertion reads well above 1.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_needless_renewal_converges_instead_of_retrying_forever() {
        let guard = ephemeral_bus().await;
        let nm = FakeAgentManager::default();
        let _nm_conn = start_fake_nm(&guard, nm.clone()).await;

        let (conn, shell) = shell_connection(&guard).await;
        let shared = SharedConnection::for_test_system(conn);
        let wake = Arc::new(Wake::default());
        let attempts = Arc::new(AtomicU32::new(0));
        let registrar = tokio::spawn(run_registrar(
            wake.clone(),
            register_over(&shared, &attempts),
            FAST_RETRY,
            TEST_SETTLE,
        ));
        eventually("the start-up registration", async || {
            attempts.load(AtomicOrdering::SeqCst) == 1
        })
        .await;

        // What a `DaemonChange::Hole` does, with nothing actually lost.
        wake.ask(Ask::Renew);
        eventually("the renewal", async || {
            attempts.load(AtomicOrdering::SeqCst) == 2
        })
        .await;

        // Several ramp periods: a registrar stuck on the refusal would have
        // retried a handful of times by now.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(nm.holder().await.as_deref(), Some(shell.as_str()));
        assert_eq!(
            nm.refused(),
            1,
            "the renewal's first register is refused once, then withdraw-and-register succeeds"
        );
        assert_eq!(nm.accepted_from().await, vec![shell.clone(), shell]);
        assert_eq!(attempts.load(AtomicOrdering::SeqCst), 2);

        registrar.abort();
    }

    // -- helpers --------------------------------------------------------------

    /// Assert the result is a `MethodError` whose error name contains `needle`
    /// (e.g. `"NoSecrets"` / `"UserCanceled"`). The full name is
    /// `org.freedesktop.NetworkManager.SecretAgent.<variant>`, pinned as a
    /// literal by `errors_carry_the_names_nm_registers`.
    fn assert_error_name_contains(result: &Result<ConnectionDict, zbus::Error>, needle: &str) {
        match result {
            Err(zbus::Error::MethodError(name, _detail, _reply)) => {
                let name = name.as_str();
                assert!(
                    name.contains(needle),
                    "expected error name containing {needle:?}, got {name:?}"
                );
            }
            Err(other) => panic!("expected MethodError containing {needle:?}, got {other:?}"),
            Ok(dict) => panic!("expected MethodError containing {needle:?}, got Ok({dict:?})"),
        }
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
}
