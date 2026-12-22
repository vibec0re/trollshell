//! `NetworkManager` Wi-Fi backend for the [`crate::wifi`] service.
//!
//! Populates the same [`crate::wifi::WifiHandles`] state that the iwd backend
//! fills — widgets are backend-agnostic. All D-Bus calls use
//! [`hytte_bus::call`] / [`hytte_bus::signals`] on the **system bus**.
//!
//! # Saved connections & forget
//!
//! NM has no per-network "known" flag; instead it stores connection *profiles*
//! under `Settings`. Each refresh tick enumerates them once
//! (`nm_saved_connections`) and matches by SSID, so visible networks report
//! `known: true` with their connection object path. `forget`
//! (`nm_forget`) deletes that profile via `Settings.Connection.Delete`.
//!
//! # Joining a network
//!
//! `nm_connect` branches on whether the target SSID already has a saved
//! profile (the `known` flag [`crate::wifi::connect_network`] threads down from
//! the scan snapshot):
//!
//! * **known** → `ActivateConnection` with `"/"` for the connection path, so NM
//!   auto-selects the best stored profile for the AP.
//! * **unknown** → `AddAndActivateConnection` with a freshly-built settings dict
//!   (`new_wifi_connection_settings`). `ActivateConnection` can only *select*
//!   an existing profile, so it can never join a never-before-seen network.
//!
//! Either way the dict/profile carries **no passphrase**: NM therefore asks the
//! registered secret agent (see `ensure_nm_agent_registered_via` and the
//! `wifi::nm_agent` module) for it via `GetSecrets`, which drives the same prompt
//! overlay the iwd backend uses.

use futures_signals::signal::Mutable;
use futures_util::StreamExt;
use hytte_bus::{BusKind, SignalItem};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio::sync::mpsc;
use zbus::{OwnedObjectPath, OwnedVariant, Variant};

use crate::wifi::{Adapter, Station, StationState, WifiNetwork};

const NM_NAME: &str = "org.freedesktop.NetworkManager";
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
const NM_IFACE: &str = "org.freedesktop.NetworkManager";
const NM_DEVICE_IFACE: &str = "org.freedesktop.NetworkManager.Device";
const NM_WIRELESS_IFACE: &str = "org.freedesktop.NetworkManager.Device.Wireless";
const NM_AP_IFACE: &str = "org.freedesktop.NetworkManager.AccessPoint";
const PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
const NM_AGENT_MANAGER_PATH: &str = "/org/freedesktop/NetworkManager/AgentManager";
const NM_AGENT_MANAGER_IFACE: &str = "org.freedesktop.NetworkManager.AgentManager";
const NM_SETTINGS_PATH: &str = "/org/freedesktop/NetworkManager/Settings";
const NM_SETTINGS_IFACE: &str = "org.freedesktop.NetworkManager.Settings";
const NM_SETTINGS_CONNECTION_IFACE: &str = "org.freedesktop.NetworkManager.Settings.Connection";
const NM_ACTIVE_CONNECTION_IFACE: &str = "org.freedesktop.NetworkManager.Connection.Active";

/// A connection settings dict: `a{sa{sv}}` — setting name → (key → value).
/// This is exactly the shape `Settings.Connection.GetSettings()` returns.
type ConnectionSettings = HashMap<String, HashMap<String, OwnedVariant>>;

/// A saved `NetworkManager` wired (ethernet) connection profile, surfaced to the
/// network panel so it can be activated / deactivated / forgotten.
///
/// Built once per refresh tick by `nm_wired_profiles` from the
/// `802-3-ethernet` saved connections, joined against NM's active connections
/// (for [`WiredProfile::active`]) and the ethernet devices (for
/// [`WiredProfile::device_path`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WiredProfile {
    /// Display name (the `connection.id` field of the saved profile).
    pub name: String,
    /// The saved-connection object path
    /// (e.g. `/org/freedesktop/NetworkManager/Settings/3`). `forget` deletes
    /// this; `activate` passes it to `ActivateConnection`.
    pub connection_path: String,
    /// The NM ethernet device this profile binds to, when one can be resolved
    /// (by `connection.interface-name` match, or by the device whose active
    /// connection references this profile). `activate`/`deactivate` need it.
    pub device_path: Option<String>,
    /// Whether this profile is currently active (an active connection references
    /// its settings path).
    pub active: bool,
}

/// A saved `NetworkManager` VPN connection profile, surfaced to the VPN panel
/// so it can be activated / deactivated.
///
/// Built once per refresh tick by `nm_vpn_profiles` from the `vpn` saved
/// connections, joined against NM's active connections. Unlike a wired profile,
/// a VPN does **not** bind to a device — it rides the primary connection — so
/// activation passes `"/"` for both the device and specific-object. Deactivation
/// targets the *active-connection* object path (not a device), captured here in
/// [`VpnProfile::active_connection_path`] when the profile is up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VpnProfile {
    /// Display name (the `connection.id` field of the saved profile).
    pub name: String,
    /// The saved-connection object path
    /// (e.g. `/org/freedesktop/NetworkManager/Settings/5`). `activate` passes
    /// this to `ActivateConnection`.
    pub connection_path: String,
    /// Whether this profile is currently active (an active connection references
    /// its settings path).
    pub active: bool,
    /// When [`VpnProfile::active`], the NM *active-connection* object path
    /// (e.g. `/org/freedesktop/NetworkManager/ActiveConnection/7`) that
    /// `DeactivateConnection` targets. `None` when inactive.
    pub active_connection_path: Option<String>,
}

/// Stable identifier for our secret agent. NM keys registered agents by this
/// reverse-DNS string; reusing it across restarts lets NM replace a stale
/// registration cleanly.
pub(crate) const NM_AGENT_IDENTIFIER: &str = "mov.vibec0re.trollshell";

/// Standard object path NM secret agents export their interface at.
/// (NM itself does not require a specific path — it records our unique name —
///  but a stable, conventional path keeps introspection tidy.)
pub(crate) const NM_AGENT_PATH: &str = "/org/freedesktop/NetworkManager/SecretAgent";

// ── Pure conversion helpers ───────────────────────────────────────────────────

/// Decode an NM `Ssid` byte array to a UTF-8 string, lossily.
fn ssid_bytes_to_string(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Extract the Wi-Fi SSID from a saved connection's settings dict
/// (`Settings.Connection.GetSettings() -> a{sa{sv}}`).
///
/// The SSID lives at `settings["802-11-wireless"]["ssid"]` as a byte array
/// (`ay`). Returns `None` for connections that aren't Wi-Fi (no
/// `802-11-wireless` setting), or whose SSID is missing/empty after trimming —
/// callers skip those, so they never end up keyed in the saved-connection map.
fn saved_connection_ssid(settings: &ConnectionSettings) -> Option<String> {
    let bytes = settings
        .get("802-11-wireless")?
        .get("ssid")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| <Vec<u8>>::try_from(v).ok())?;
    let ssid = ssid_bytes_to_string(&bytes).trim().to_string();
    if ssid.is_empty() { None } else { Some(ssid) }
}

/// Read a string field from the `connection` setting sub-dict
/// (e.g. `connection.id`, `connection.interface-name`).
///
/// Returns `None` if the `connection` setting or the key is absent, or the
/// value isn't a string.
fn connection_string_field(settings: &ConnectionSettings, key: &str) -> Option<String> {
    settings
        .get("connection")?
        .get(key)
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| String::try_from(v).ok())
}

/// Extract the wired-profile display name from a saved connection's settings
/// dict, or `None` if it isn't an ethernet (`802-3-ethernet`) profile.
///
/// A profile is wired iff it carries an `802-3-ethernet` setting. The display
/// name is `connection.id`; if that's missing or blank we fall back to
/// `"Wired connection"` so the row is never nameless. Wi-Fi / VPN / other
/// profiles return `None` and are skipped by [`nm_wired_profiles`].
fn wired_profile_name(settings: &ConnectionSettings) -> Option<String> {
    if !settings.contains_key("802-3-ethernet") {
        return None;
    }
    let name = connection_string_field(settings, "id")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Wired connection".to_string());
    Some(name)
}

/// Extract the VPN-profile display name from a saved connection's settings
/// dict, or `None` if it isn't a VPN profile.
///
/// A profile is a VPN iff it carries a top-level `vpn` setting **or** its
/// `connection.type` is `"vpn"` (NM always writes both for a real VPN, but we
/// accept either so a sparse dict still matches). The display name is
/// `connection.id`; if that's missing or blank we fall back to `"VPN
/// connection"` so the row is never nameless. Non-VPN profiles return `None`
/// and are skipped by [`nm_vpn_profiles`].
fn vpn_profile_name(settings: &ConnectionSettings) -> Option<String> {
    let has_vpn_setting = settings.contains_key("vpn");
    let is_vpn_type = connection_string_field(settings, "type").as_deref() == Some("vpn");
    if !has_vpn_setting && !is_vpn_type {
        return None;
    }
    let name = connection_string_field(settings, "id")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "VPN connection".to_string());
    Some(name)
}

/// Map an NM device state `u32` to a [`StationState`].
///
/// NM `NMDeviceState` values (from `libnm`):
/// * 100 (Activated) → [`StationState::Connected`]
/// * 110 (Deactivating) → [`StationState::Disconnecting`]
/// * 40–99 (Prepare / Config / `NeedAuth` / `IpConfig` / `IpCheck` / Secondaries) →
///   [`StationState::Connecting`]
/// * anything else (0–39, 120+) → [`StationState::Disconnected`]
fn nm_device_state_to_station_state(state: u32) -> StationState {
    match state {
        100 => StationState::Connected,
        110 => StationState::Disconnecting,
        40..=99 => StationState::Connecting,
        _ => StationState::Disconnected,
    }
}

/// `NM80211ApFlags` bit 0 — `PRIVACY`. Set when the AP requires *some* form of
/// encryption; with no WPA/RSN flags alongside it, that means legacy WEP.
const NM_AP_FLAGS_PRIVACY: u32 = 0x0000_0001;

/// `NM80211ApSecurityFlags` bit 8 — `KEY_MGMT_PSK` (WPA/WPA2 Personal).
const NM_AP_SEC_KEY_MGMT_PSK: u32 = 0x0000_0100;

/// `NM80211ApSecurityFlags` bit 9 — `KEY_MGMT_802_1X` (WPA/WPA2 Enterprise).
const NM_AP_SEC_KEY_MGMT_802_1X: u32 = 0x0000_0200;

/// `NM80211ApSecurityFlags` bit 10 — `KEY_MGMT_SAE` (WPA3 Personal).
const NM_AP_SEC_KEY_MGMT_SAE: u32 = 0x0000_0400;

/// `NM80211ApSecurityFlags` bit 11 — `KEY_MGMT_OWE` (Enhanced Open / WPA3 open).
const NM_AP_SEC_KEY_MGMT_OWE: u32 = 0x0000_0800;

/// `NM80211ApSecurityFlags` bit 13 — `KEY_MGMT_EAP_SUITE_B_192` (WPA3 Enterprise 192-bit).
const NM_AP_SEC_KEY_MGMT_EAP_SUITE_B_192: u32 = 0x0000_2000;

/// Whether the AP advertises an **enterprise** (802.1X/EAP) key management.
///
/// [`security_from_flags`] deliberately collapses these onto the `"psk"` chip
/// label, which is harmless for a label — but it must not carry over into
/// *profile creation*. An EAP profile needs an `eap` method, an identity,
/// phase-2 auth and usually a CA certificate; none of that is in the scan, and
/// none of it can come back from a passphrase prompt. Building a `wpa-psk`
/// profile for an enterprise AP would pop a dialog that cannot succeed and
/// leave a junk profile behind, so [`nm_add_and_activate`] refuses up front
/// instead — see the guard there.
fn is_enterprise_ap(wpa_flags: u32, rsn_flags: u32) -> bool {
    const EAP: u32 = NM_AP_SEC_KEY_MGMT_802_1X | NM_AP_SEC_KEY_MGMT_EAP_SUITE_B_192;
    ((wpa_flags | rsn_flags) & EAP) != 0
}

/// Derive a security string from NM access-point flags.
///
/// * `rsn_flags != 0` → `"psk"` (RSN/WPA2, or `"8021x"` if bit 9 is set but
///   we simplify to `"psk"` for this increment)
/// * `wpa_flags != 0` → `"psk"` (WPA1)
/// * `flags & 1` → `"wep"` (privacy bit, no RSN/WPA → legacy WEP)
/// * otherwise → `"open"`
fn security_from_flags(flags: u32, wpa_flags: u32, rsn_flags: u32) -> String {
    if rsn_flags != 0 || wpa_flags != 0 {
        "psk".to_string()
    } else if (flags & NM_AP_FLAGS_PRIVACY) != 0 {
        "wep".to_string()
    } else {
        "open".to_string()
    }
}

/// Pick the `802-11-wireless-security.key-mgmt` value for a *new* profile from
/// the very same AP flags the scan path feeds [`security_from_flags`], or
/// `None` for an open network (which gets no security setting at all).
///
/// * SAE advertised **and not** PSK (WPA3-only) → `"sae"`
/// * OWE (Enhanced Open) → `"owe"` — encrypted but credential-less, so this
///   still raises no prompt
/// * any other WPA/RSN AP → `"wpa-psk"`. WPA2/WPA3 *transition* APs advertise
///   both key-management types; `wpa-psk` is the compatible pick there, since it
///   works regardless of whether the radio supports SAE.
/// * privacy bit only (legacy WEP) → `"none"`, NM's static-WEP key management
/// * otherwise → `None` (open network)
///
/// Enterprise (802.1X/EAP) APs never reach here — [`nm_add_and_activate`]
/// rejects them via [`is_enterprise_ap`] before a dict is built, because the
/// `"wpa-psk"` fallback below would be actively wrong for them.
fn key_mgmt_from_flags(flags: u32, wpa_flags: u32, rsn_flags: u32) -> Option<&'static str> {
    let advertises = |bit: u32| ((wpa_flags | rsn_flags) & bit) != 0;
    if advertises(NM_AP_SEC_KEY_MGMT_SAE) && !advertises(NM_AP_SEC_KEY_MGMT_PSK) {
        Some("sae")
    } else if advertises(NM_AP_SEC_KEY_MGMT_OWE) {
        Some("owe")
    } else if rsn_flags != 0 || wpa_flags != 0 {
        Some("wpa-psk")
    } else if (flags & NM_AP_FLAGS_PRIVACY) != 0 {
        Some("none")
    } else {
        None
    }
}

/// Build the minimal `a{sa{sv}}` settings dict for joining an AP that has **no
/// saved profile**, from the scanned AP's SSID bytes and security flags.
///
/// Shape (NM fills in everything else — uuid, autoconnect, IP methods — during
/// `AddAndActivateConnection`'s normalisation):
///
/// ```text
/// connection                { id: <SSID>, type: "802-11-wireless" }
/// 802-11-wireless           { ssid: <raw bytes>, mode: "infrastructure" }
/// 802-11-wireless-security  { key-mgmt: … }        // secured APs only
/// ```
///
/// The passphrase is **deliberately absent**. A secured profile with no `psk`
/// is exactly what makes NM call our registered secret agent's `GetSecrets`
/// (`crate::wifi::nm_agent`), which raises the existing prompt overlay — so
/// joining a new network needs no new UI. Open networks get no security setting
/// and therefore no prompt.
///
/// `ssid_bytes` is passed through byte-exact (SSIDs are not required to be
/// UTF-8); only the human-facing `connection.id` uses the lossy decode.
fn new_wifi_connection_settings(
    ssid_bytes: &[u8],
    flags: u32,
    wpa_flags: u32,
    rsn_flags: u32,
) -> ConnectionSettings {
    /// Wrap a value for the `sv` slot; the conversions here cannot fail for the
    /// concrete string/byte-array inputs this builder uses.
    fn v(value: impl Into<Variant<'static>>) -> OwnedVariant {
        value
            .into()
            .try_to_owned()
            .expect("string/byte-array to OwnedVariant is infallible")
    }

    let id = ssid_bytes_to_string(ssid_bytes).trim().to_string();
    // Never emit a blank `connection.id` — NM rejects a profile without one.
    let id = if id.is_empty() {
        "Wi-Fi".to_string()
    } else {
        id
    };

    let mut settings: ConnectionSettings = HashMap::new();
    settings.insert(
        "connection".to_string(),
        HashMap::from([
            ("id".to_string(), v(id)),
            ("type".to_string(), v("802-11-wireless".to_string())),
        ]),
    );
    settings.insert(
        "802-11-wireless".to_string(),
        HashMap::from([
            ("ssid".to_string(), v(ssid_bytes.to_vec())),
            ("mode".to_string(), v("infrastructure".to_string())),
        ]),
    );
    if let Some(key_mgmt) = key_mgmt_from_flags(flags, wpa_flags, rsn_flags) {
        settings.insert(
            "802-11-wireless-security".to_string(),
            HashMap::from([("key-mgmt".to_string(), v(key_mgmt.to_string()))]),
        );
    }
    settings
}

/// Convert an NM signal-strength percentage (0–100) to an approximate dBm value.
///
/// Maps linearly: 0 % → −100 dBm, 100 % → −50 dBm.
fn strength_to_dbm(strength: u8) -> i16 {
    -100 + i16::from(strength) / 2
}

// ── Generic D-Bus property helper ─────────────────────────────────────────────

fn property<T>(props: &HashMap<String, OwnedVariant>, key: &str) -> Option<T>
where
    T: TryFrom<OwnedVariant>,
{
    props
        .get(key)
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| T::try_from(v).ok())
}

fn prop_bytes(props: &HashMap<String, OwnedVariant>, key: &str) -> Option<Vec<u8>> {
    let v = props.get(key)?.try_clone().ok()?;
    <Vec<u8>>::try_from(v).ok()
}

// ── NM D-Bus calls ────────────────────────────────────────────────────────────

async fn get_devices() -> Result<Vec<OwnedObjectPath>, hytte_bus::BusError> {
    hytte_bus::call(BusKind::System, NM_NAME)
        .at_path(NM_PATH)
        .iface(NM_IFACE)
        .method("GetDevices")
        .args(())
        .send::<Vec<OwnedObjectPath>>()
        .await
}

async fn get_device_props(
    device: &str,
) -> Result<HashMap<String, OwnedVariant>, hytte_bus::BusError> {
    hytte_bus::call(BusKind::System, NM_NAME)
        .at_path(device.to_string())
        .iface(PROPS_IFACE)
        .method("GetAll")
        .args((NM_DEVICE_IFACE,))
        .send::<HashMap<String, OwnedVariant>>()
        .await
}

async fn get_wireless_props(
    device: &str,
) -> Result<HashMap<String, OwnedVariant>, hytte_bus::BusError> {
    hytte_bus::call(BusKind::System, NM_NAME)
        .at_path(device.to_string())
        .iface(PROPS_IFACE)
        .method("GetAll")
        .args((NM_WIRELESS_IFACE,))
        .send::<HashMap<String, OwnedVariant>>()
        .await
}

async fn get_manager_props() -> Result<HashMap<String, OwnedVariant>, hytte_bus::BusError> {
    hytte_bus::call(BusKind::System, NM_NAME)
        .at_path(NM_PATH)
        .iface(PROPS_IFACE)
        .method("GetAll")
        .args((NM_IFACE,))
        .send::<HashMap<String, OwnedVariant>>()
        .await
}

async fn get_ap_props(ap: &str) -> Result<HashMap<String, OwnedVariant>, hytte_bus::BusError> {
    hytte_bus::call(BusKind::System, NM_NAME)
        .at_path(ap.to_string())
        .iface(PROPS_IFACE)
        .method("GetAll")
        .args((NM_AP_IFACE,))
        .send::<HashMap<String, OwnedVariant>>()
        .await
}

async fn get_all_access_points(device: &str) -> Result<Vec<OwnedObjectPath>, hytte_bus::BusError> {
    hytte_bus::call(BusKind::System, NM_NAME)
        .at_path(device.to_string())
        .iface(NM_WIRELESS_IFACE)
        .method("GetAllAccessPoints")
        .args(())
        .send::<Vec<OwnedObjectPath>>()
        .await
}

async fn get_active_connection_props(
    active: &str,
) -> Result<HashMap<String, OwnedVariant>, hytte_bus::BusError> {
    hytte_bus::call(BusKind::System, NM_NAME)
        .at_path(active.to_string())
        .iface(PROPS_IFACE)
        .method("GetAll")
        .args((NM_ACTIVE_CONNECTION_IFACE,))
        .send::<HashMap<String, OwnedVariant>>()
        .await
}

// ── Wired (ethernet) enumeration ───────────────────────────────────────────────

/// Read an object-path property out of a props dict, normalising NM's `"/"`
/// (no-object) sentinel to `None`.
fn prop_object_path(props: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    let path = props
        .get(key)
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| OwnedObjectPath::try_from(v).ok())?;
    let s = path.as_str();
    if s == "/" { None } else { Some(s.to_string()) }
}

/// Collect the saved-connection settings paths of all *currently active*
/// connections (manager `ActiveConnections` → each active connection's
/// `Connection` property). Used to mark wired profiles active.
///
/// A failure on any single active connection is logged and skipped; a failure
/// to read the manager's `ActiveConnections` yields an empty set (every profile
/// reports inactive — the safe degraded state).
async fn active_connection_settings_paths() -> std::collections::HashSet<String> {
    let manager_props = match get_manager_props().await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "wifi_nm: manager GetAll (ActiveConnections) failed");
            return std::collections::HashSet::new();
        }
    };
    let actives: Vec<OwnedObjectPath> = manager_props
        .get("ActiveConnections")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| <Vec<OwnedObjectPath>>::try_from(v).ok())
        .unwrap_or_default();

    let mut paths = std::collections::HashSet::new();
    for active in actives {
        match get_active_connection_props(active.as_str()).await {
            Ok(props) => {
                if let Some(conn) = prop_object_path(&props, "Connection") {
                    paths.insert(conn);
                }
            }
            Err(e) => {
                tracing::debug!(path = active.as_str(), error = %e, "wifi_nm: active connection props read failed");
            }
        }
    }
    paths
}

/// Build a map **settings path → active-connection object path** over all
/// currently-active connections (manager `ActiveConnections` → each active
/// connection's `Connection` property).
///
/// Used to mark VPN profiles active *and* capture the active-connection object
/// path that `DeactivateConnection` needs. (Wired uses
/// [`active_connection_settings_paths`], which only needs the set of settings
/// paths; VPN additionally needs the active-connection path to deactivate, since
/// VPNs deactivate via `DeactivateConnection(active)`, not `Device.Disconnect`.)
///
/// A failure on any single active connection is logged and skipped; a failure to
/// read the manager's `ActiveConnections` yields an empty map (every profile
/// reports inactive — the safe degraded state).
async fn active_connection_map() -> HashMap<String, String> {
    let manager_props = match get_manager_props().await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "wifi_nm: manager GetAll (ActiveConnections, vpn) failed");
            return HashMap::new();
        }
    };
    let actives: Vec<OwnedObjectPath> = manager_props
        .get("ActiveConnections")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| <Vec<OwnedObjectPath>>::try_from(v).ok())
        .unwrap_or_default();

    let mut map = HashMap::new();
    for active in actives {
        let active_path = active.as_str().to_string();
        match get_active_connection_props(&active_path).await {
            Ok(props) => {
                if let Some(conn) = prop_object_path(&props, "Connection") {
                    // Last active wins on the rare duplicate; fine for this control.
                    map.insert(conn, active_path);
                }
            }
            Err(e) => {
                tracing::debug!(path = %active_path, error = %e, "wifi_nm: active connection props read failed (vpn)");
            }
        }
    }
    map
}

/// One discovered NM ethernet device: its object path and the interface name
/// (`Interface` property), used to bind saved profiles to a device.
struct EthernetDevice {
    path: String,
    interface: String,
    /// The settings path this device's active connection references, if any.
    active_connection_settings: Option<String>,
}

/// Enumerate all NM ethernet devices (`DeviceType == 1`), reading each one's
/// interface name and active-connection settings path. Returns an empty vec on
/// `GetDevices` failure (every wired profile then reports no device — degraded
/// but non-fatal).
async fn find_ethernet_devices() -> Vec<EthernetDevice> {
    let devices = match get_devices().await {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(error = %e, "wifi_nm: GetDevices (ethernet) failed");
            return Vec::new();
        }
    };

    let mut out = Vec::new();
    for dev in devices {
        let dev_str = dev.as_str();
        let props = match get_device_props(dev_str).await {
            Ok(p) => p,
            Err(e) => {
                tracing::debug!(path = dev_str, error = %e, "wifi_nm: ethernet device props read failed");
                continue;
            }
        };
        // DeviceType: 1 = Ethernet.
        if property::<u32>(&props, "DeviceType") != Some(1) {
            continue;
        }
        let interface = property::<String>(&props, "Interface").unwrap_or_default();
        // The device's ActiveConnection points at an active-connection object,
        // whose `Connection` property is the saved-settings path that's up.
        let active_connection_settings = match prop_object_path(&props, "ActiveConnection") {
            Some(active_path) => match get_active_connection_props(&active_path).await {
                Ok(ac_props) => prop_object_path(&ac_props, "Connection"),
                Err(e) => {
                    tracing::debug!(path = %active_path, error = %e, "wifi_nm: ethernet ActiveConnection read failed");
                    None
                }
            },
            None => None,
        };
        out.push(EthernetDevice {
            path: dev_str.to_string(),
            interface,
            active_connection_settings,
        });
    }
    out
}

/// Choose the device path a wired profile binds to.
///
/// Preference order: (1) the device whose active connection already references
/// this profile's settings path (so deactivate targets the right NIC even with
/// no interface-name pin); (2) a device whose `Interface` matches the profile's
/// `connection.interface-name`; (3) the sole ethernet device if there's exactly
/// one (the common single-NIC case, where unpinned profiles are ambiguous but
/// in practice apply to that one NIC); else `None`.
fn device_for_wired_profile<'a>(
    settings: &ConnectionSettings,
    connection_path: &str,
    devices: &'a [EthernetDevice],
) -> Option<&'a EthernetDevice> {
    if let Some(dev) = devices
        .iter()
        .find(|d| d.active_connection_settings.as_deref() == Some(connection_path))
    {
        return Some(dev);
    }
    if let Some(iface) = connection_string_field(settings, "interface-name") {
        let iface = iface.trim();
        if !iface.is_empty()
            && let Some(dev) = devices.iter().find(|d| d.interface == iface)
        {
            return Some(dev);
        }
    }
    if devices.len() == 1 {
        return devices.first();
    }
    None
}

/// Build the list of saved wired (ethernet) profiles for the panel.
///
/// Enumerates `Settings.ListConnections`, keeps `802-3-ethernet` profiles,
/// resolves each to a device (see [`device_for_wired_profile`]) and marks it
/// active if its settings path is in the active-connection set. A failure on a
/// single connection is logged and skipped; a `ListConnections` failure yields
/// an empty list. Profiles are sorted by name for a stable display order.
async fn nm_wired_profiles() -> Vec<WiredProfile> {
    let connections = match list_connections().await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "wifi_nm: Settings.ListConnections (wired) failed");
            return Vec::new();
        }
    };

    let devices = find_ethernet_devices().await;
    let active_paths = active_connection_settings_paths().await;

    let mut profiles = Vec::new();
    for conn in connections {
        let conn_str = conn.as_str();
        let settings = match get_connection_settings(conn_str).await {
            Ok(s) => s,
            Err(e) => {
                tracing::debug!(path = conn_str, error = %e, "wifi_nm: GetSettings (wired) failed");
                continue;
            }
        };
        let Some(name) = wired_profile_name(&settings) else {
            continue;
        };
        let device_path =
            device_for_wired_profile(&settings, conn_str, &devices).map(|d| d.path.clone());
        let active = active_paths.contains(conn_str);
        profiles.push(WiredProfile {
            name,
            connection_path: conn_str.to_string(),
            device_path,
            active,
        });
    }

    profiles.sort_by(|a, b| a.name.cmp(&b.name));
    profiles
}

/// Build the list of saved VPN profiles for the panel.
///
/// Enumerates `Settings.ListConnections`, keeps `vpn` profiles (see
/// [`vpn_profile_name`]), and marks each active if its settings path is in the
/// active-connection map — capturing the *active-connection object path* for the
/// active ones so [`crate::wifi::vpn_deactivate`] can `DeactivateConnection` it.
/// A failure on a single connection is logged and skipped; a `ListConnections`
/// failure yields an empty list. Profiles are sorted by name for a stable order.
async fn nm_vpn_profiles() -> Vec<VpnProfile> {
    let connections = match list_connections().await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "wifi_nm: Settings.ListConnections (vpn) failed");
            return Vec::new();
        }
    };

    let active_map = active_connection_map().await;

    let mut profiles = Vec::new();
    for conn in connections {
        let conn_str = conn.as_str();
        let settings = match get_connection_settings(conn_str).await {
            Ok(s) => s,
            Err(e) => {
                tracing::debug!(path = conn_str, error = %e, "wifi_nm: GetSettings (vpn) failed");
                continue;
            }
        };
        let Some(name) = vpn_profile_name(&settings) else {
            continue;
        };
        let active_connection_path = active_map.get(conn_str).cloned();
        let active = active_connection_path.is_some();
        profiles.push(VpnProfile {
            name,
            connection_path: conn_str.to_string(),
            active,
            active_connection_path,
        });
    }

    profiles.sort_by(|a, b| a.name.cmp(&b.name));
    profiles
}

// ── Saved-connection enumeration ───────────────────────────────────────────────

/// List all saved connection profiles (`Settings.ListConnections() -> ao`).
async fn list_connections() -> Result<Vec<OwnedObjectPath>, hytte_bus::BusError> {
    hytte_bus::call(BusKind::System, NM_NAME)
        .at_path(NM_SETTINGS_PATH)
        .iface(NM_SETTINGS_IFACE)
        .method("ListConnections")
        .args(())
        .send::<Vec<OwnedObjectPath>>()
        .await
}

/// Read one saved connection's settings (`Settings.Connection.GetSettings() ->
/// a{sa{sv}}`).
async fn get_connection_settings(
    connection_path: &str,
) -> Result<ConnectionSettings, hytte_bus::BusError> {
    hytte_bus::call(BusKind::System, NM_NAME)
        .at_path(connection_path.to_string())
        .iface(NM_SETTINGS_CONNECTION_IFACE)
        .method("GetSettings")
        .args(())
        .send::<ConnectionSettings>()
        .await
}

/// Build a map **SSID → connection object path** over all saved Wi-Fi
/// connections.
///
/// Enumerates `Settings.ListConnections`, then `GetSettings` per profile,
/// keeping only `802-11-wireless` profiles with a non-empty SSID. Non-Wi-Fi
/// profiles (Ethernet, VPN, …) and SSID-less ones are skipped. A failure on a
/// single connection is logged and skipped so it can't abort the whole map.
///
/// If two saved profiles share an SSID (rare), the last one wins — `forget`
/// then removes that profile; any duplicate is left, which is acceptable for
/// this control. Failure of the top-level `ListConnections` yields an empty map
/// (every network reports `known: false`), which is the safe degraded state.
async fn nm_saved_connections() -> HashMap<String, String> {
    let connections = match list_connections().await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "wifi_nm: Settings.ListConnections failed");
            return HashMap::new();
        }
    };

    let mut by_ssid = HashMap::new();
    for conn in connections {
        let conn_str = conn.as_str();
        match get_connection_settings(conn_str).await {
            Ok(settings) => {
                if let Some(ssid) = saved_connection_ssid(&settings) {
                    by_ssid.insert(ssid, conn_str.to_string());
                }
            }
            Err(e) => {
                tracing::debug!(path = conn_str, error = %e, "wifi_nm: GetSettings failed");
            }
        }
    }
    by_ssid
}

// ── Device discovery ──────────────────────────────────────────────────────────

/// Find the first Wi-Fi device path from NM. Returns `None` on failure.
async fn find_wifi_device() -> Option<String> {
    let devices = match get_devices().await {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(error = %e, "wifi_nm: GetDevices failed");
            return None;
        }
    };

    for dev in devices {
        let dev_str = dev.as_str();
        let props = match get_device_props(dev_str).await {
            Ok(p) => p,
            Err(e) => {
                tracing::debug!(path = dev_str, error = %e, "wifi_nm: device props read failed");
                continue;
            }
        };
        // DeviceType: 2 = Wi-Fi
        if property::<u32>(&props, "DeviceType") == Some(2) {
            tracing::info!(path = dev_str, "wifi_nm: found Wi-Fi device");
            return Some(dev_str.to_string());
        }
    }

    tracing::debug!("wifi_nm: no Wi-Fi device found");
    None
}

// ── State refresh ─────────────────────────────────────────────────────────────

/// Build a [`WifiNetwork`] from a single NM AP's properties.
///
/// `saved` maps SSID → saved-connection object path (see
/// [`nm_saved_connections`]); a hit marks the network `known` and records the
/// connection path so [`crate::wifi::forget`] can `Delete` it.
fn wifi_network_from_ap_props(
    ap_path: &str,
    props: &HashMap<String, OwnedVariant>,
    active_ap_path: &str,
    saved: &HashMap<String, String>,
) -> Option<WifiNetwork> {
    let ssid_bytes = prop_bytes(props, "Ssid").unwrap_or_default();
    let ssid = ssid_bytes_to_string(&ssid_bytes);
    let ssid = ssid.trim().to_string();
    if ssid.is_empty() {
        return None;
    }
    let strength = property::<u8>(props, "Strength").unwrap_or(0);
    let wpa_flags = property::<u32>(props, "WpaFlags").unwrap_or(0);
    let rsn_flags = property::<u32>(props, "RsnFlags").unwrap_or(0);
    let flags = property::<u32>(props, "Flags").unwrap_or(0);
    let security = security_from_flags(flags, wpa_flags, rsn_flags);
    let connected = ap_path == active_ap_path;
    let signal_dbm = strength_to_dbm(strength);
    // A saved connection for this SSID makes it a "known" network; its object
    // path is what `forget()` deletes.
    let known_network_path = saved.get(&ssid).cloned();

    Some(WifiNetwork {
        path: ap_path.to_string(),
        ssid,
        security,
        known: known_network_path.is_some(),
        connected,
        signal_dbm,
        known_network_path,
        // One AP per row at this stage; `collapse_by_ssid` raises it when a
        // group merges.
        ap_count: 1,
        // Pre-merge, this AP *is* the whole row, so its own signal is the
        // associated one iff it is the active BSSID. `collapse_by_ssid`
        // carries the surviving `Some` onto the merged row, where it is the
        // only field still describing the AP we are actually on (#874).
        active_signal_dbm: connected.then_some(signal_dbm),
    })
}

/// Collapse a per-AP list into one row per SSID.
///
/// `NetworkManager` publishes one `AccessPoint` object per **BSSID**, so a mesh,
/// a repeater, or a plain dual-band router advertising one SSID on 2.4 and
/// 5 GHz gets a row per radio — the panel showed `WIFI@DB` three times and its
/// header counted APs rather than networks (#871). `wifiscan.rs`'s CLI path
/// already collapses by SSID (see its `by_ssid` map); this is the panel's
/// equivalent, with the extra per-field rules the panel's richer row needs.
///
/// Per SSID group:
///
/// * `path`, `security` — the **strongest** AP's. `path` is what
///   [`crate::wifi::connect_network`] associates to, so the merged row must
///   carry the radio you would actually want to join; per-AP security flags
///   could in principle differ within one SSID, so they follow the same
///   representative rather than being guessed.
/// * `signal_dbm` — the max across the group.
/// * `connected` — the **OR** across the group. `connected` is
///   `ap_path == active_ap_path`, true for exactly one BSSID, and that BSSID
///   is not necessarily the strongest one; the merged row must still read as
///   connected.
/// * `known` / `known_network_path` — already derived per-SSID from the
///   saved-connection map in [`wifi_network_from_ap_props`], so every member
///   of a group agrees and the first-seen value is correct.
/// * `ap_count` — the group size, which the panel renders as a badge once it
///   reaches 2.
///
/// Empty SSIDs are dropped upstream in [`wifi_network_from_ap_props`], so
/// hidden APs never all collapse into a single blank row.
///
/// Groups keep first-seen order; the caller re-sorts by signal afterwards.
fn collapse_by_ssid(networks: Vec<WifiNetwork>) -> Vec<WifiNetwork> {
    let mut merged: Vec<WifiNetwork> = Vec::with_capacity(networks.len());
    // SSID → index into `merged`.
    let mut index: HashMap<String, usize> = HashMap::new();

    for net in networks {
        if let Some(&i) = index.get(&net.ssid) {
            let row = &mut merged[i];
            row.ap_count += 1;
            row.connected |= net.connected;
            // At most one member of a group can be connected (`connected` is
            // `ap_path == active_ap_path`), so at most one carries a `Some`
            // here and `or` keeps it whichever order NM enumerated the group
            // in — deliberately *not* folded into the representative swap
            // below, since the associated AP is usually not the strongest one
            // (#874).
            row.active_signal_dbm = row.active_signal_dbm.or(net.active_signal_dbm);
            // Strictly greater, so the first-seen AP wins a tie and the result
            // is deterministic for a given NM enumeration order.
            if net.signal_dbm > row.signal_dbm {
                row.signal_dbm = net.signal_dbm;
                row.path = net.path;
                row.security = net.security;
            }
        } else {
            index.insert(net.ssid.clone(), merged.len());
            merged.push(net);
        }
    }

    merged
}

/// Read all APs for `device_path` and return the network list.
///
/// `saved` (SSID → connection path) is computed once per refresh tick and
/// passed in so we don't `GetSettings` per AP per second.
async fn read_nm_networks(
    device_path: &str,
    active_ap_path: &str,
    saved: &HashMap<String, String>,
) -> Vec<WifiNetwork> {
    let ap_paths = match get_all_access_points(device_path).await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "wifi_nm: GetAllAccessPoints failed");
            return Vec::new();
        }
    };

    let mut networks = Vec::with_capacity(ap_paths.len());
    for ap in ap_paths {
        let ap_str = ap.as_str();
        match get_ap_props(ap_str).await {
            Ok(props) => {
                if let Some(net) = wifi_network_from_ap_props(ap_str, &props, active_ap_path, saved)
                {
                    networks.push(net);
                }
            }
            Err(e) => {
                tracing::debug!(path = ap_str, error = %e, "wifi_nm: AP props read failed");
            }
        }
    }

    // One row per SSID, not per BSSID (#871).
    let mut networks = collapse_by_ssid(networks);

    // Sort by signal strength descending (strongest first).
    networks.sort_by_key(|n| Reverse(n.signal_dbm));
    networks
}

/// Snapshot the full device state and push it to the mutables.
///
/// Also re-enumerates saved wired (ethernet) and VPN profiles into `wired` /
/// `vpn` on the same tick (one extra `ListConnections`/`GetSettings` pass each)
/// so the network/VPN panels stay in sync without a second NM watcher.
async fn refresh_nm_state(
    device_path: &str,
    station: &Mutable<Option<Station>>,
    networks: &Mutable<Vec<WifiNetwork>>,
    adapter: &Mutable<Option<Adapter>>,
    wired: &Mutable<Vec<WiredProfile>>,
    vpn: &Mutable<Vec<VpnProfile>>,
) {
    // --- adapter (powered = WirelessEnabled on the manager) ---
    let manager_props = match get_manager_props().await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "wifi_nm: manager GetAll failed");
            return;
        }
    };
    let powered = property::<bool>(&manager_props, "WirelessEnabled").unwrap_or(false);
    adapter.set(Some(Adapter {
        path: device_path.to_string(),
        powered,
        name: "Wi-Fi".to_string(),
    }));

    // --- station state ---
    let device_props = match get_device_props(device_path).await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "wifi_nm: device GetAll failed");
            return;
        }
    };
    let dev_state = property::<u32>(&device_props, "State").unwrap_or(0);
    let station_state = nm_device_state_to_station_state(dev_state);

    // --- active AP ---
    let wireless_props = match get_wireless_props(device_path).await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "wifi_nm: wireless GetAll failed");
            return;
        }
    };
    let active_ap_path = wireless_props
        .get("ActiveAccessPoint")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| OwnedObjectPath::try_from(v).ok())
        .map(|p| p.as_str().to_string())
        .unwrap_or_default();
    let active_ap_path = if active_ap_path == "/" {
        String::new()
    } else {
        active_ap_path
    };

    // --- saved connections (once per tick) → mark known networks ---
    // Saved connections change rarely; computing this map once per refresh and
    // reusing it for every AP avoids a GetSettings storm (one per AP per second).
    let saved = nm_saved_connections().await;

    // --- network list ---
    let nets = read_nm_networks(device_path, &active_ap_path, &saved).await;

    let connected_ssid = if active_ap_path.is_empty() {
        None
    } else {
        nets.iter()
            .find(|n| n.path == active_ap_path)
            .map(|n| n.ssid.clone())
    };

    let connected_network = if active_ap_path.is_empty() {
        None
    } else {
        Some(active_ap_path)
    };

    station.set(Some(Station {
        path: device_path.to_string(),
        state: station_state,
        scanning: false,
        connected_network,
        connected_ssid,
    }));

    networks.set(nets);

    // --- saved wired (ethernet) + VPN profiles (same tick) ---
    refresh_wired_profiles(wired).await;
    refresh_vpn_profiles(vpn).await;
}

/// Re-enumerate saved wired (ethernet) profiles and publish them, but only set
/// the mutable when the list actually changed — so a per-tick refresh on an
/// unchanged set doesn't churn the panel's bind (drain-rebuild) needlessly.
async fn refresh_wired_profiles(wired: &Mutable<Vec<WiredProfile>>) {
    let profiles = nm_wired_profiles().await;
    if *wired.lock_ref() != profiles {
        wired.set(profiles);
    }
}

/// Re-enumerate saved VPN profiles and publish them, diffed-before-set (same
/// rationale as [`refresh_wired_profiles`]).
async fn refresh_vpn_profiles(vpn: &Mutable<Vec<VpnProfile>>) {
    let profiles = nm_vpn_profiles().await;
    if *vpn.lock_ref() != profiles {
        vpn.set(profiles);
    }
}

/// Depth of the queue carrying "re-read NM state" wakes to the watcher loop.
///
/// Small on purpose, for [`arm_refresh`]'s reason: every entry asks for the
/// same full re-read, so a full queue is not backpressure to wait on — it is
/// a refresh already pending, which will observe whatever the dropped wake
/// was about. Mirrors `networkd_nm`'s `DEVICE_WAKE_QUEUE` and bluetooth's
/// `RESYNC_WAKE_QUEUE`.
const REFRESH_WAKE_QUEUE: usize = 8;

/// Handle one item from `run_nm_wifi_watcher`'s four unconditional-refresh
/// subscriptions (device/manager `PropertiesChanged`, `AccessPointAdded`,
/// `AccessPointRemoved`): ask for a re-read of NM state for both an ordinary
/// emission and a `Resubscribed`/`Lagged` marker (#1201) — before #1201 these
/// were read via `events()`, which cannot represent either marker, so a
/// subscription that silently rebuilt mid-gap left the Wi-Fi panel stale with
/// nothing to notice it.
///
/// The ask goes through a wake channel rather than straight into
/// [`refresh_nm_state`] (#1201 review M3). A single system-bus reconnect
/// hands every subscription on the shared connection its own `Resubscribed`,
/// so all four of these fire at once — and `refresh_nm_state` is the most
/// expensive re-read in this crate: station properties, the AP list, a
/// `GetAll` per AP, saved connections, wired and VPN profiles. With thirty
/// APs in range that was four passes of well over a hundred round trips for
/// one blip, each producing the same answer. The loop drains the queue before
/// refreshing, so a burst costs one pass (plus one for whatever arrives while
/// it runs).
fn arm_refresh(item: &SignalItem, what: &'static str, wake: &mpsc::Sender<()>) {
    if matches!(item, SignalItem::Resubscribed | SignalItem::Lagged { .. }) {
        tracing::info!(what, "wifi_nm: resubscribed; refreshing state");
    } else {
        tracing::debug!(what, "wifi_nm: refreshing state");
    }
    if wake.try_send(()).is_err() {
        tracing::debug!(
            what,
            "wifi_nm: a refresh is already pending; dropping this wake"
        );
    }
}

/// One coalesced refresh: drain every wake queued behind the one just
/// received, then re-read once. See [`arm_refresh`] for what this bounds.
///
/// `refresh` is injectable so a test can count re-reads without NM.
async fn drain_and_refresh<F, Fut>(wake_rx: &mut mpsc::Receiver<()>, refresh: F)
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    while wake_rx.try_recv().is_ok() {}
    refresh().await;
}

/// Read a `GetDevices` reply as a liveness verdict for `device_path`.
///
/// Only an answer that *omits* the path means the device is gone. An `Err` is
/// a failed question, not a negative answer — the original
/// `get_devices().await.is_ok_and(…)` made an NM hiccup at reconnect mean
/// **removed**, so a device that was still there had its station, network list
/// and adapter cleared, the panel went blank for a discovery cycle, and the
/// log said "device removed" about a device that had not been (#1201 review
/// L8). Treating `Err` as "still present" costs nothing: the four refresh
/// subscriptions re-read NM anyway, and a genuine NM restart takes the whole
/// connection down, which is a reconnect rather than an `Err` here.
fn still_present(
    reply: &Result<Vec<OwnedObjectPath>, hytte_bus::BusError>,
    device_path: &str,
) -> bool {
    match reply {
        Ok(devices) => devices.iter().any(|p| p.as_str() == device_path),
        Err(e) => {
            tracing::debug!(
                error = %e,
                path = device_path,
                "wifi_nm: GetDevices failed while re-checking the device; assuming still present"
            );
            true
        }
    }
}

/// Handle one item from the manager's `DeviceRemoved` subscription for
/// `device_path`: on an ordinary emission, reset only when the removed path
/// matches ours (byte-identical to before #1201). On a `Resubscribed`/
/// `Lagged` marker, a removal notice for exactly this device may have been
/// lost while the subscription was down, so re-check liveness directly with
/// `still_present` instead of waiting on an emission that will never come.
/// Returns `true` when the caller should clear state and re-discover.
/// `still_present` is injectable so a test can stand in for the real
/// `GetDevices` round trip with a counter.
async fn device_removed_should_reset<StillPresent, Fut>(
    item: SignalItem,
    device_path: &str,
    still_present: StillPresent,
) -> bool
where
    StillPresent: FnOnce() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    match item {
        SignalItem::Event(evt) => {
            // The DeviceRemoved signal body is a single object path `o`.
            // Accept any decode failure gracefully and always re-discover —
            // re-discovery is cheap and idempotent.
            let removed_path = evt
                .body
                .body()
                .deserialize::<zbus::OwnedObjectPath>()
                .ok()
                .map(|p| p.as_str().to_string())
                .unwrap_or_default();
            removed_path.is_empty() || removed_path == device_path
        }
        SignalItem::Resubscribed | SignalItem::Lagged { .. } => {
            tracing::info!(
                path = device_path,
                "wifi_nm: DeviceRemoved resubscribed; re-checking whether the device is still present"
            );
            !still_present().await
        }
    }
}

// ── Main watcher task ─────────────────────────────────────────────────────────

/// Main NM watcher loop. Discovers the first Wi-Fi device, reads initial state,
/// then watches `PropertiesChanged` on the device and manager for updates.
///
/// The function runs forever (until the runtime is shut down).
pub(crate) async fn run_nm_wifi_watcher(
    station: Mutable<Option<Station>>,
    networks: Mutable<Vec<WifiNetwork>>,
    adapter: Mutable<Option<Adapter>>,
    wired: Mutable<Vec<WiredProfile>>,
    vpn: Mutable<Vec<VpnProfile>>,
    device_path_store: Arc<RwLock<String>>,
) {
    loop {
        // Retry discovery every 5 s if NM isn't ready yet. Wired/VPN profiles are
        // independent of the Wi-Fi device (a desktop may have ethernet/VPN but no
        // radio), so keep them refreshed even while no Wi-Fi device exists —
        // otherwise those cards would never populate on such machines.
        let Some(device_path) = find_wifi_device().await else {
            refresh_wired_profiles(&wired).await;
            refresh_vpn_profiles(&vpn).await;
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            continue;
        };

        // Publish device path for command helpers.
        *device_path_store.write().await = device_path.clone();

        // Initial full refresh.
        refresh_nm_state(&device_path, &station, &networks, &adapter, &wired, &vpn).await;

        // Subscribe to PropertiesChanged on the device and on the manager.
        let device_sub = hytte_bus::signals(BusKind::System, NM_NAME)
            .at_path(device_path.clone())
            .iface(PROPS_IFACE)
            .signal("PropertiesChanged")
            .start();

        let manager_sub = hytte_bus::signals(BusKind::System, NM_NAME)
            .at_path(NM_PATH)
            .iface(PROPS_IFACE)
            .signal("PropertiesChanged")
            .start();

        // Also watch AccessPointAdded / AccessPointRemoved on the device.
        let ap_added_sub = hytte_bus::signals(BusKind::System, NM_NAME)
            .at_path(device_path.clone())
            .iface(NM_WIRELESS_IFACE)
            .signal("AccessPointAdded")
            .start();

        let ap_removed_sub = hytte_bus::signals(BusKind::System, NM_NAME)
            .at_path(device_path.clone())
            .iface(NM_WIRELESS_IFACE)
            .signal("AccessPointRemoved")
            .start();

        // Watch the manager's DeviceRemoved signal so we can re-discover when
        // the Wi-Fi device is unplugged (USB dongle) or otherwise unregistered
        // by NM.  The signal carries a single object-path argument.
        let device_removed_sub = hytte_bus::signals(BusKind::System, NM_NAME)
            .at_path(NM_PATH)
            .iface(NM_IFACE)
            .signal("DeviceRemoved")
            .start();

        let mut device_items = device_sub.items();
        let mut manager_items = manager_sub.items();
        let mut ap_added_items = ap_added_sub.items();
        let mut ap_removed_items = ap_removed_sub.items();
        let mut device_removed_items = device_removed_sub.items();

        // The four refresh subscriptions above all ask for the same full
        // re-read, so they ask through one wake the loop drains — see
        // `arm_refresh`. This loop owns the sender, so the receiver never
        // closes while it lives.
        let (refresh_tx, mut refresh_rx) = mpsc::channel::<()>(REFRESH_WAKE_QUEUE);

        tracing::info!(path = %device_path, "wifi_nm: watching device");

        loop {
            tokio::select! {
                Some(item) = device_items.next() => {
                    arm_refresh(&item, "device PropertiesChanged", &refresh_tx);
                }
                Some(item) = manager_items.next() => {
                    arm_refresh(&item, "manager PropertiesChanged", &refresh_tx);
                }
                Some(item) = ap_added_items.next() => {
                    arm_refresh(&item, "AccessPointAdded", &refresh_tx);
                }
                Some(item) = ap_removed_items.next() => {
                    arm_refresh(&item, "AccessPointRemoved", &refresh_tx);
                }
                Some(()) = refresh_rx.recv() => {
                    drain_and_refresh(&mut refresh_rx, || {
                        refresh_nm_state(&device_path, &station, &networks, &adapter, &wired, &vpn)
                    }).await;
                }
                Some(item) = device_removed_items.next() => {
                    let should_reset = device_removed_should_reset(item, &device_path, || async {
                        still_present(&get_devices().await, &device_path)
                    }).await;
                    if should_reset {
                        tracing::warn!(
                            path = %device_path,
                            "wifi_nm: device removed — clearing state and re-discovering"
                        );
                        station.set(None);
                        networks.set(Vec::new());
                        adapter.set(None);
                        *device_path_store.write().await = String::new();
                        break;
                    }
                }
            }
        }
    }
}

// ── Command helpers ───────────────────────────────────────────────────────────

/// Trigger a Wi-Fi scan on the NM device.
///
/// # Errors
///
/// Returns a [`hytte_bus::BusError`] if the D-Bus call fails (e.g. NM is rate-limiting scans).
pub(crate) async fn nm_scan(device_path: &str) -> Result<(), hytte_bus::BusError> {
    let options: HashMap<String, Variant<'static>> = HashMap::new();
    hytte_bus::call(BusKind::System, NM_NAME)
        .at_path(device_path.to_string())
        .iface(NM_WIRELESS_IFACE)
        .method("RequestScan")
        .args((options,))
        .send::<()>()
        .await
}

/// Connect to the AP at `ap_path`, creating a profile first when the network
/// has never been joined before.
///
/// `known` comes from [`WifiNetwork::known`] on the scan snapshot the user
/// clicked (threaded down by [`crate::wifi::connect_network`]) and selects the
/// NM API:
///
/// * `true` → `ActivateConnection` with `"/"` for the connection path, letting
///   NM auto-select the best stored profile for this AP.
/// * `false` → [`nm_add_and_activate`], because `ActivateConnection` can only
///   *select* an existing profile — with nothing saved for the SSID there is
///   nothing for NM to pick and the call just errors out.
///
/// A stale `known` can only be wrong in the window between a refresh tick and
/// the click; the worst case is a second profile for an already-saved SSID,
/// which NM accepts.
///
/// # Errors
///
/// Returns a [`hytte_bus::BusError`] if the D-Bus call fails.
pub(crate) async fn nm_connect(
    device_path: &str,
    ap_path: &str,
    known: bool,
) -> Result<(), hytte_bus::BusError> {
    if !known {
        return nm_add_and_activate(device_path, ap_path).await;
    }
    let connection_path = owned_object_path("/", "connection path")?;
    let device_obj_path = owned_object_path(device_path, "device path")?;
    let ap_obj_path = owned_object_path(ap_path, "AP path")?;
    hytte_bus::call(BusKind::System, NM_NAME)
        .at_path(NM_PATH)
        .iface(NM_IFACE)
        .method("ActivateConnection")
        .args((connection_path, device_obj_path, ap_obj_path))
        .send::<OwnedObjectPath>()
        .await
        .map(|_| ())
}

/// Create a profile for a never-before-joined AP and bring it up in one call,
/// via `AddAndActivateConnection(settings, device, specific_object)`.
///
/// Re-reads the AP's properties so the profile carries the **byte-exact** SSID
/// and the real security flags (the `WifiNetwork` snapshot only keeps a lossy,
/// trimmed SSID string and a collapsed `"psk"`/`"wep"`/`"open"` label, neither
/// of which is enough to write a correct profile). The dict itself comes from
/// [`new_wifi_connection_settings`] and carries no passphrase, so NM asks our
/// secret agent for it.
///
/// Enterprise (802.1X/EAP) APs are rejected here rather than profiled — see
/// [`is_enterprise_ap`].
///
/// # Errors
///
/// Returns a [`hytte_bus::BusError`] if the AP properties can't be read, the AP
/// is enterprise-secured or hides its SSID, either object path is malformed, or
/// the D-Bus call fails.
async fn nm_add_and_activate(device_path: &str, ap_path: &str) -> Result<(), hytte_bus::BusError> {
    let props = get_ap_props(ap_path).await?;
    let ssid_bytes = prop_bytes(&props, "Ssid").unwrap_or_default();
    if ssid_bytes.is_empty() {
        // A hidden AP beacons an empty SSID. Joining one needs the user to type
        // the name plus `802-11-wireless.hidden = true` on the profile, which
        // this path has no way to supply — and NM would reject a profile with a
        // blank ssid anyway, with a much less obvious message than this one.
        return Err(hytte_bus::BusError::Permanent {
            reason: "this network does not broadcast its name — hidden networks have to be added \
                     in NetworkManager first"
                .to_string(),
            dbus_name: None,
        });
    }
    let flags = property::<u32>(&props, "Flags").unwrap_or(0);
    let wpa_flags = property::<u32>(&props, "WpaFlags").unwrap_or(0);
    let rsn_flags = property::<u32>(&props, "RsnFlags").unwrap_or(0);
    if is_enterprise_ap(wpa_flags, rsn_flags) {
        // Refusing beats a passphrase prompt that cannot possibly succeed: the
        // existing failure toast in `crate::wifi::connect_network` renders this
        // reason, so the user is told where to go instead of being asked for
        // the wrong secret. See `is_enterprise_ap`.
        return Err(hytte_bus::BusError::Permanent {
            reason: "enterprise (802.1X) networks need an EAP profile — set this one up in \
                     NetworkManager first, then it will connect from here"
                .to_string(),
            dbus_name: None,
        });
    }
    let settings = new_wifi_connection_settings(&ssid_bytes, flags, wpa_flags, rsn_flags);

    let device_obj_path = owned_object_path(device_path, "device path")?;
    let ap_obj_path = owned_object_path(ap_path, "AP path")?;
    tracing::info!(
        ap = ap_path,
        secured = settings.contains_key("802-11-wireless-security"),
        "wifi_nm: no saved profile — AddAndActivateConnection",
    );
    hytte_bus::call(BusKind::System, NM_NAME)
        .at_path(NM_PATH)
        .iface(NM_IFACE)
        .method("AddAndActivateConnection")
        .args((settings, device_obj_path, ap_obj_path))
        .send::<(OwnedObjectPath, OwnedObjectPath)>()
        .await
        .map(|_| ())
}

/// Parse a string into an owned D-Bus `ObjectPath`, mapping a bad path to a
/// permanent [`hytte_bus::BusError`] (so callers `?`-propagate it).
fn owned_object_path(path: &str, what: &str) -> Result<zbus::OwnedObjectPath, hytte_bus::BusError> {
    Ok(zbus::ObjectPath::try_from(path)
        .map_err(|e| hytte_bus::BusError::Permanent {
            reason: format!("invalid {what}: {e}"),
            dbus_name: None,
        })?
        .to_owned()
        .into())
}

/// Activate a saved connection profile on a specific device via
/// `ActivateConnection(connection, device, specific_object="/")`.
///
/// Unlike [`nm_connect`] (which passes `"/"` for the connection so NM
/// auto-selects), this passes the *real* saved-connection object path and a
/// `"/"` specific-object — exactly the call needed to bring up a wired
/// (ethernet) profile on its NIC. NM consults the secret agent only if the
/// profile is missing stored secrets (ethernet profiles normally aren't).
///
/// # Errors
///
/// Returns a [`hytte_bus::BusError`] if either path is malformed or the D-Bus
/// call fails (e.g. policy denies activation).
pub(crate) async fn nm_activate_connection(
    connection_path: &str,
    device_path: &str,
) -> Result<(), hytte_bus::BusError> {
    let connection_obj_path = owned_object_path(connection_path, "connection path")?;
    let device_obj_path = owned_object_path(device_path, "device path")?;
    let specific_object = owned_object_path("/", "specific object")?;
    hytte_bus::call(BusKind::System, NM_NAME)
        .at_path(NM_PATH)
        .iface(NM_IFACE)
        .method("ActivateConnection")
        .args((connection_obj_path, device_obj_path, specific_object))
        .send::<OwnedObjectPath>()
        .await
        .map(|_| ())
}

/// Activate a saved VPN connection profile via
/// `ActivateConnection(connection, device="/", specific_object="/")`.
///
/// A VPN rides the primary (default) connection rather than binding to a
/// specific device, so we pass NM's `"/"` no-object sentinel for **both** the
/// device and the specific-object (unlike [`nm_activate_connection`], which
/// targets a real ethernet device). NM resolves the base device itself and, if
/// the profile is missing stored secrets, asks the registered secret agent
/// (our `wifi::nm_agent`) for them via the prompt overlay.
///
/// # Errors
///
/// Returns a [`hytte_bus::BusError`] if the connection path is malformed or the
/// D-Bus call fails (e.g. policy denies activation).
pub(crate) async fn nm_activate_vpn(connection_path: &str) -> Result<(), hytte_bus::BusError> {
    let connection_obj_path = owned_object_path(connection_path, "connection path")?;
    let device_obj_path = owned_object_path("/", "device")?;
    let specific_object = owned_object_path("/", "specific object")?;
    hytte_bus::call(BusKind::System, NM_NAME)
        .at_path(NM_PATH)
        .iface(NM_IFACE)
        .method("ActivateConnection")
        .args((connection_obj_path, device_obj_path, specific_object))
        .send::<OwnedObjectPath>()
        .await
        .map(|_| ())
}

/// Deactivate an active connection via `Manager.DeactivateConnection(active)`.
///
/// `active_conn_path` is an *active-connection* object path (e.g.
/// `/org/freedesktop/NetworkManager/ActiveConnection/7`), as captured in
/// [`VpnProfile::active_connection_path`]. This is the correct teardown for a
/// VPN — VPNs are **not** disconnected via `Device.Disconnect` (they have no
/// device of their own), so [`nm_disconnect`] would be wrong here.
///
/// # Errors
///
/// Returns a [`hytte_bus::BusError`] if the path is malformed or the D-Bus call
/// fails (e.g. the connection was already torn down, or policy denies it).
pub(crate) async fn nm_deactivate_connection(
    active_conn_path: &str,
) -> Result<(), hytte_bus::BusError> {
    let active_obj_path = owned_object_path(active_conn_path, "active connection path")?;
    hytte_bus::call(BusKind::System, NM_NAME)
        .at_path(NM_PATH)
        .iface(NM_IFACE)
        .method("DeactivateConnection")
        .args((active_obj_path,))
        .send::<()>()
        .await
}

/// Disconnect the NM device.
///
/// # Errors
///
/// Returns a [`hytte_bus::BusError`] if the D-Bus call fails.
pub(crate) async fn nm_disconnect(device_path: &str) -> Result<(), hytte_bus::BusError> {
    hytte_bus::call(BusKind::System, NM_NAME)
        .at_path(device_path.to_string())
        .iface(NM_DEVICE_IFACE)
        .method("Disconnect")
        .args(())
        .send::<()>()
        .await
}

/// Forget (delete) a saved connection profile via
/// `Settings.Connection.Delete()`.
///
/// `connection_path` is a saved-connection object path (e.g.
/// `/org/freedesktop/NetworkManager/Settings/3`), as recorded in
/// [`WifiNetwork::known_network_path`] by [`nm_saved_connections`]. NM removes
/// the profile and emits `Settings.Connection.Removed`, after which the next
/// refresh tick reports the network as no longer `known`.
///
/// # Errors
///
/// Returns a [`hytte_bus::BusError`] if the D-Bus call fails (e.g. the profile
/// was already removed, or policy denies the delete).
pub(crate) async fn nm_forget(connection_path: &str) -> Result<(), hytte_bus::BusError> {
    hytte_bus::call(BusKind::System, NM_NAME)
        .at_path(connection_path.to_string())
        .iface(NM_SETTINGS_CONNECTION_IFACE)
        .method("Delete")
        .args(())
        .send::<()>()
        .await
}

/// Set NM's `WirelessEnabled` property via `org.freedesktop.DBus.Properties.Set`.
///
/// # Errors
///
/// Returns a [`hytte_bus::BusError`] if the D-Bus call fails.
pub(crate) async fn nm_set_powered(on: bool) -> Result<(), hytte_bus::BusError> {
    let value =
        zbus::Variant::from(on)
            .try_to_owned()
            .map_err(|e| hytte_bus::BusError::Permanent {
                reason: e.to_string(),
                dbus_name: None,
            })?;
    hytte_bus::call(BusKind::System, NM_NAME)
        .at_path(NM_PATH)
        .iface(PROPS_IFACE)
        .method("Set")
        .args((NM_IFACE, "WirelessEnabled", value))
        .send::<()>()
        .await
}

/// `NMSecretAgentCapabilities` bit 0 — `VPN_HINTS`. Advertises that the agent
/// understands the VPN service-type / per-secret hints NM passes alongside a
/// `vpn` `GetSecrets` request, so NM includes them. (An agent receives `vpn`
/// `GetSecrets` callbacks regardless of this bit; setting it only enables the
/// hints — we use the first usable hint to pick which secret key to prompt for.)
const NM_SECRET_AGENT_CAPABILITY_VPN_HINTS: u32 = 0x1;

/// The D-Bus error `AgentManager` answers a registration with when it already
/// holds an agent under the same identifier for the caller's uid.
///
/// NM allows **one agent per identifier per user** and refuses a second rather
/// than replacing the first — including a second `RegisterWithCapabilities`
/// from the very connection that made the first, so registering is *not*
/// idempotent. Measured against the `NetworkManager` 1.56 daemon this tree's
/// nixpkgs ships: `nm-agent-manager.c` carries the literal
/// [`NM_ALREADY_REGISTERED_MESSAGE`] beside `NM_AGENT_MANAGER_ERROR_PERMISSION_DENIED`,
/// whose D-Bus name this is. The same name is also used for an unrelated
/// refusal (`"Unable to determine request UID."`), which is why
/// [`is_already_registered`] reads the message too.
const NM_AGENT_MANAGER_PERMISSION_DENIED: &str =
    "org.freedesktop.NetworkManager.AgentManager.PermissionDenied";

/// The message NM attaches to the duplicate-identifier refusal — see
/// [`NM_AGENT_MANAGER_PERMISSION_DENIED`]. NM does not translate D-Bus error
/// messages, so matching on it is stable across locales.
const NM_ALREADY_REGISTERED_MESSAGE: &str =
    "An agent with this ID is already registered for this user.";

/// Whether `err` is NM refusing a registration because an agent with our
/// identifier is already registered for this user.
///
/// That refusal is ambiguous on its own, and [`ensure_nm_agent_registered_via`]
/// is what resolves it: the holder may be *this* connection (a renewal nobody
/// needed), a stale registration from this process's previous unique name
/// that NM has not dropped yet (the window right after a bus reconnect), or a
/// different process entirely (a second shell for the same user). A check
/// ([`check_nm_agent_registered_via`]) never escalates it: the `wifi`
/// registrar classifies it too, as held, and reads it as this shell's only
/// once this connection has registered, and as another holder's to keep
/// checking for before that.
pub(crate) fn is_already_registered(err: &hytte_bus::BusError) -> bool {
    matches!(
        err,
        hytte_bus::BusError::Permanent { reason, dbus_name: Some(name) }
            if name == NM_AGENT_MANAGER_PERMISSION_DENIED
                && reason.contains(NM_ALREADY_REGISTERED_MESSAGE)
    )
}

/// A call to NM's `AgentManager` on the pooled system connection — the one the
/// secret agent is exported on, so NM records the unique name that serves it.
/// The `wifi` registrar's production manager, and [`unregister_nm_agent`]'s.
pub(crate) fn agent_manager() -> hytte_bus::CallBuilder<()> {
    hytte_bus::call(BusKind::System, NM_NAME)
}

/// `RegisterWithCapabilities` on `manager`.
///
/// Uses `capabilities = NM_SECRET_AGENT_CAPABILITY_VPN_HINTS` so NM passes the
/// VPN service-type / secret-name hints with `vpn` `GetSecrets` requests. NM
/// records the *unique* name of the connection this call arrives on and issues
/// `GetSecrets` callbacks back on it, so the agent object must already be
/// exported on the same connection before calling this (it is — both go
/// through `hytte_bus`'s pooled system connection).
///
/// Takes the call builder rather than building it, so the `nm_agent` system
/// tests can drive this exact wire body against a fake `AgentManager` on a
/// throwaway bus; production reaches it only through
/// [`ensure_nm_agent_registered_via`] and [`check_nm_agent_registered_via`].
async fn register_nm_agent_via(
    manager: hytte_bus::CallBuilder<()>,
) -> Result<(), hytte_bus::BusError> {
    let capabilities: u32 = NM_SECRET_AGENT_CAPABILITY_VPN_HINTS;
    manager
        .at_path(NM_AGENT_MANAGER_PATH)
        .iface(NM_AGENT_MANAGER_IFACE)
        .method("RegisterWithCapabilities")
        .args((NM_AGENT_IDENTIFIER, capabilities))
        .send::<()>()
        .await
}

/// Register our secret agent with NM's `AgentManager` (`manager` builds each
/// call), converging on "the registration NM holds is this connection's"
/// whatever it held before.
///
/// Called by the `wifi` service's registrar on start-up and again on every
/// renewal (NM restarted, the system bus reconnected, a hole in the
/// name-ownership stream). A plain `RegisterWithCapabilities` is not enough
/// for that, because NM refuses a duplicate rather than replacing it (see
/// [`NM_AGENT_MANAGER_PERMISSION_DENIED`]). So on that refusal this withdraws
/// whatever *this connection* holds and registers once more:
///
/// - **The holder was us.** `Unregister` succeeds and the second register
///   succeeds. The renewal was unnecessary, and it is not free: NM drops any
///   `GetSecrets` it had in flight with the agent it just removed. That is why
///   the registrar renews only on events that usually mean the registration
///   is already gone (see `wifi::DaemonChange`), and only checks
///   ([`check_nm_agent_registered_via`]) where it may well still be held.
/// - **The holder was our previous unique name** — NM has not yet processed
///   its disappearance after a reconnect. `Unregister` answers `NotRegistered`
///   (it only ever removes the *caller's* agent), the second register is
///   refused the same way, and the error goes back to the registrar's retry
///   ramp. NM drops the stale entry as soon as it sees the old name go, and
///   the next attempt succeeds.
/// - **The holder is another process** (a second shell for this user). Same
///   as above, except it never clears: the registrar keeps retrying at its
///   capped backoff, quietly, and takes over the moment the other one exits.
///   A check that finds it so before this connection has registered does
///   the same without the `Unregister` (#1746 review, LOW-1).
///
/// `manager` is the seam [`register_nm_agent_via`] describes, and is called
/// once per D-Bus call made, because a [`hytte_bus::CallBuilder`] is consumed
/// by `send`. Production passes [`agent_manager`].
///
/// # Errors
///
/// Returns a [`hytte_bus::BusError`] if the registration fails — NM is not
/// running, policy refuses the agent, or the identifier is still held by
/// someone other than this connection.
pub(crate) async fn ensure_nm_agent_registered_via(
    manager: impl Fn() -> hytte_bus::CallBuilder<()>,
) -> Result<(), hytte_bus::BusError> {
    match register_nm_agent_via(manager()).await {
        Err(e) if is_already_registered(&e) => {
            tracing::debug!(
                "wifi_nm: NM already holds a secret agent under our identifier; withdrawing \
                 whatever this connection holds and registering again"
            );
            if let Err(e) = unregister_nm_agent_via(manager()).await {
                // Expected when the holder is not this connection: NM's
                // `Unregister` only ever removes the caller's own agent.
                tracing::debug!(
                    error = %e,
                    "wifi_nm: the existing registration is not this connection's"
                );
            }
            register_nm_agent_via(manager()).await
        }
        other => other,
    }
}

/// One `RegisterWithCapabilities` on `manager`, with **no escalation**: the
/// `wifi` registrar's check (#1743), for where NM may well hold this
/// connection's registration already.
///
/// NM refuses a second registration under the same identifier for the same
/// user harmlessly, before it creates anything (`PermissionDenied` "An agent
/// with this ID is already registered for this user.", `NetworkManager`
/// 1.58.1's `nm-agent-manager.c:474-481`), and [`is_already_registered`]
/// matches that answer. The damage a renewal can do is
/// [`ensure_nm_agent_registered_via`]'s escalation of it: NM's `Unregister`
/// sends the removed agent `CancelGetSecrets`, and fails a secrets request
/// with no other agent to move on to with `NoSecrets`, so a passphrase prompt
/// open at that moment closes. This makes the one attempt and hands NM's
/// answer back for the registrar to read; it never sends `Unregister`.
///
/// Sent `no_auto_start()`: the registrar sends a check on a timer of its
/// own, and one that lands just after NM has stopped must not start it again
/// (#1551). A stopped NM answers the bus's `NameHasNoOwner`.
///
/// # Errors
///
/// NM's or the bus's answer, unread: see the registrar for what each means.
pub(crate) async fn check_nm_agent_registered_via(
    manager: hytte_bus::CallBuilder<()>,
) -> Result<(), hytte_bus::BusError> {
    register_nm_agent_via(manager.no_auto_start()).await
}

/// `Unregister` on `manager` — the seam [`register_nm_agent_via`] describes.
async fn unregister_nm_agent_via(
    manager: hytte_bus::CallBuilder<()>,
) -> Result<(), hytte_bus::BusError> {
    manager
        .at_path(NM_AGENT_MANAGER_PATH)
        .iface(NM_AGENT_MANAGER_IFACE)
        .method("Unregister")
        .args(())
        .send::<()>()
        .await
}

/// Withdraw our secret-agent registration from NM's `AgentManager`.
///
/// The counterpart to [`ensure_nm_agent_registered_via`], and necessary because
/// the two halves of an agent have different lifetimes. Dropping the
/// [`hytte_bus::ExportHandle`] unmounts the object, but NM does not track the
/// object — it recorded the *unique connection name* the registration arrived
/// on, and that is `hytte_bus`'s pooled system connection, which outlives any
/// one backend. Unmounting without unregistering therefore leaves NM issuing
/// `GetSecrets` at a connection that no longer serves the interface, so
/// passphrase prompts stop appearing with nothing but a failed method call to
/// show for it.
///
/// Called on the #633 backend-switch teardown path, before the export is
/// dropped and after the registrar has been stopped, so no registration can
/// land behind it.
///
/// # Errors
///
/// Returns a [`hytte_bus::BusError`] if the D-Bus call fails — including the
/// benign case where NM has already gone away, which is often exactly why the
/// switch is happening.
pub(crate) async fn unregister_nm_agent() -> Result<(), hytte_bus::BusError> {
    unregister_nm_agent_via(agent_manager()).await
}

// ── Integration-test probe ─────────────────────────────────────────────────────

/// Machine-readable snapshot returned by [`probe_snapshot`].
pub struct ProbeSnapshot {
    /// NM device object path (e.g. `/org/freedesktop/NetworkManager/Devices/2`).
    pub device_path: String,
    /// Whether the Wi-Fi radio is enabled (`WirelessEnabled` on the NM manager).
    pub powered: bool,
    /// Station state as a debug string (e.g. `"Disconnected"`).
    pub station_state: String,
    /// Whether the scan call succeeded.
    pub scan_ok: bool,
    /// Number of visible networks after the scan.
    pub network_count: usize,
}

/// Probe snapshot for the `NixOS` integration test (`checks.wifi-nm-nixos-test`).
///
/// Confirms the NM backend is reachable, finds the Wi-Fi device, reads
/// initial state, triggers a scan, waits briefly, refreshes state, and
/// returns a machine-readable snapshot. Drives the real `wifi_nm` code
/// paths against a live `NetworkManager` end-to-end.
///
/// # Errors
///
/// Returns a string describing the failure if NM is unreachable, if the
/// backend probe could not be completed at all, or if no Wi-Fi device is
/// found. The first two are reported distinctly (#607).
pub async fn probe_snapshot() -> Result<ProbeSnapshot, String> {
    use crate::wifi_backend::{BackendChoice, probe_backend};

    // Verify NM is the chosen backend on the bus. A failed probe is reported
    // distinctly from a probe that answered "not NM" (#607) — as a diagnostic
    // this is where the difference between "NM is genuinely absent" and "the
    // bus could not be asked" most needs to be visible.
    match probe_backend().await {
        Ok(BackendChoice::NetworkManager) => {}
        Ok(other) => return Err(format!("backend is not NetworkManager: {other:?}")),
        Err(e) => {
            return Err(format!(
                "Wi-Fi backend probe was inconclusive, so NetworkManager's absence is \
                 unproven: {e}"
            ));
        }
    }

    // Find the Wi-Fi device.
    let device_path = find_wifi_device()
        .await
        .ok_or_else(|| "no Wi-Fi device found".to_string())?;

    // Temporary mutables standing in for the service handles.
    let station_m: Mutable<Option<Station>> = Mutable::new(None);
    let networks_m: Mutable<Vec<WifiNetwork>> = Mutable::new(Vec::new());
    let adapter_m: Mutable<Option<Adapter>> = Mutable::new(None);
    let wired_m: Mutable<Vec<WiredProfile>> = Mutable::new(Vec::new());
    let vpn_m: Mutable<Vec<VpnProfile>> = Mutable::new(Vec::new());

    // Initial refresh.
    refresh_nm_state(
        &device_path,
        &station_m,
        &networks_m,
        &adapter_m,
        &wired_m,
        &vpn_m,
    )
    .await;

    let powered = adapter_m.get_cloned().is_some_and(|a: Adapter| a.powered);
    let station_state = station_m
        .get_cloned()
        .map_or_else(|| "None".to_string(), |s: Station| format!("{:?}", s.state));

    // Trigger a scan.
    let scan_ok = nm_scan(&device_path).await.is_ok();

    // Wait for scan results to populate (NM takes a couple of seconds minimum).
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;

    // Refresh after the scan.
    refresh_nm_state(
        &device_path,
        &station_m,
        &networks_m,
        &adapter_m,
        &wired_m,
        &vpn_m,
    )
    .await;

    let network_count = networks_m.lock_ref().len();

    Ok(ProbeSnapshot {
        device_path,
        powered,
        station_state,
        scan_ok,
        network_count,
    })
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // -- ssid_bytes_to_string -------------------------------------------------

    #[test]
    fn ssid_bytes_valid_utf8() {
        assert_eq!(ssid_bytes_to_string(b"FRITZ!Box"), "FRITZ!Box");
    }

    #[test]
    fn ssid_bytes_empty() {
        assert_eq!(ssid_bytes_to_string(b""), "");
    }

    #[test]
    fn ssid_bytes_non_utf8_does_not_panic() {
        let result = ssid_bytes_to_string(&[0xff, 0xfe]);
        assert!(
            !result.is_empty(),
            "lossy decode should produce replacement chars"
        );
    }

    #[test]
    fn ssid_bytes_with_spaces() {
        assert_eq!(ssid_bytes_to_string(b"My Home Network"), "My Home Network");
    }

    // -- nm_device_state_to_station_state -------------------------------------
    //
    // NMDeviceState values from libnm:
    //   0   Unknown
    //   10  Unmanaged
    //   20  Unavailable
    //   30  Disconnected
    //   40  Prepare
    //   50  Config
    //   60  NeedAuth
    //   70  IpConfig
    //   80  IpCheck
    //   90  Secondaries
    //   100 Activated  (← Connected)
    //   110 Deactivating
    //   120 Failed

    #[test]
    fn nm_state_activated_100_is_connected() {
        assert_eq!(
            nm_device_state_to_station_state(100),
            StationState::Connected,
        );
    }

    #[test]
    fn nm_state_deactivating_110_is_disconnecting() {
        assert_eq!(
            nm_device_state_to_station_state(110),
            StationState::Disconnecting,
        );
    }

    #[test]
    fn nm_state_prepare_40_is_connecting() {
        assert_eq!(
            nm_device_state_to_station_state(40),
            StationState::Connecting,
        );
    }

    #[test]
    fn nm_state_need_auth_60_is_connecting() {
        assert_eq!(
            nm_device_state_to_station_state(60),
            StationState::Connecting,
        );
    }

    #[test]
    fn nm_state_ip_config_70_is_connecting() {
        assert_eq!(
            nm_device_state_to_station_state(70),
            StationState::Connecting,
        );
    }

    #[test]
    fn nm_state_disconnected_30_is_disconnected() {
        assert_eq!(
            nm_device_state_to_station_state(30),
            StationState::Disconnected,
        );
    }

    #[test]
    fn nm_state_failed_120_is_disconnected() {
        assert_eq!(
            nm_device_state_to_station_state(120),
            StationState::Disconnected,
        );
    }

    #[test]
    fn nm_state_zero_is_disconnected() {
        assert_eq!(
            nm_device_state_to_station_state(0),
            StationState::Disconnected,
        );
    }

    // -- security_from_flags --------------------------------------------------

    #[test]
    fn security_rsn_is_psk() {
        assert_eq!(security_from_flags(0, 0, 0x01), "psk");
    }

    #[test]
    fn security_wpa_is_psk() {
        assert_eq!(security_from_flags(0, 0x01, 0), "psk");
    }

    #[test]
    fn security_wep_privacy_only() {
        assert_eq!(security_from_flags(1, 0, 0), "wep");
    }

    #[test]
    fn security_open() {
        assert_eq!(security_from_flags(0, 0, 0), "open");
    }

    #[test]
    fn security_rsn_takes_priority_over_privacy_bit() {
        assert_eq!(security_from_flags(1, 0, 0x01), "psk");
    }

    // -- strength_to_dbm ------------------------------------------------------

    #[test]
    fn strength_zero_is_minus_100() {
        assert_eq!(strength_to_dbm(0), -100);
    }

    #[test]
    fn strength_100_is_minus_50() {
        assert_eq!(strength_to_dbm(100), -50);
    }

    #[test]
    fn strength_50_is_midpoint() {
        assert_eq!(strength_to_dbm(50), -75);
    }

    // -- saved_connection_ssid -----------------------------------------------
    //
    // Builds `a{sa{sv}}` connection-settings dicts (the GetSettings shape) and
    // checks the SSID-extraction / known-network-matching logic the watcher
    // relies on. Mirrors the OwnedVariant-dict construction in nm_agent.rs tests.

    /// Wrap a value into an `OwnedVariant`.
    fn val(v: impl Into<Variant<'static>>) -> OwnedVariant {
        v.into().try_to_owned().expect("to OwnedVariant")
    }

    /// Build one setting sub-dict from `(key, value)` pairs.
    fn setting(pairs: Vec<(&str, OwnedVariant)>) -> HashMap<String, OwnedVariant> {
        pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    }

    #[test]
    fn ssid_from_wireless_ssid_bytes() {
        let mut conn: ConnectionSettings = HashMap::new();
        conn.insert(
            "802-11-wireless".to_string(),
            setting(vec![("ssid", val(b"FRITZ!Box".to_vec()))]),
        );
        assert_eq!(saved_connection_ssid(&conn).as_deref(), Some("FRITZ!Box"));
    }

    #[test]
    fn ssid_trims_surrounding_whitespace() {
        let mut conn: ConnectionSettings = HashMap::new();
        conn.insert(
            "802-11-wireless".to_string(),
            setting(vec![("ssid", val(b"  My Home Net  ".to_vec()))]),
        );
        assert_eq!(saved_connection_ssid(&conn).as_deref(), Some("My Home Net"));
    }

    #[test]
    fn ssid_none_for_non_wifi_connection() {
        // Ethernet / VPN profiles have no `802-11-wireless` setting → skipped.
        let mut conn: ConnectionSettings = HashMap::new();
        conn.insert(
            "connection".to_string(),
            setting(vec![("id", val("Wired connection 1"))]),
        );
        conn.insert("802-3-ethernet".to_string(), HashMap::new());
        assert_eq!(saved_connection_ssid(&conn), None);
    }

    #[test]
    fn ssid_none_when_wireless_setting_lacks_ssid() {
        let mut conn: ConnectionSettings = HashMap::new();
        conn.insert("802-11-wireless".to_string(), HashMap::new());
        assert_eq!(saved_connection_ssid(&conn), None);
    }

    #[test]
    fn ssid_none_for_empty_ssid_bytes() {
        let mut conn: ConnectionSettings = HashMap::new();
        conn.insert(
            "802-11-wireless".to_string(),
            setting(vec![("ssid", val(Vec::<u8>::new()))]),
        );
        assert_eq!(saved_connection_ssid(&conn), None);
    }

    #[test]
    fn ssid_none_for_whitespace_only_ssid() {
        let mut conn: ConnectionSettings = HashMap::new();
        conn.insert(
            "802-11-wireless".to_string(),
            setting(vec![("ssid", val(b"   ".to_vec()))]),
        );
        assert_eq!(saved_connection_ssid(&conn), None);
    }

    // -- wifi_network_from_ap_props: known-network matching -------------------

    /// Minimal AP props dict with just an SSID; enough to exercise the
    /// saved-connection lookup that decides `known` / `known_network_path`.
    fn ap_props_with_ssid(ssid: &[u8]) -> HashMap<String, OwnedVariant> {
        let mut props = HashMap::new();
        props.insert("Ssid".to_string(), val(ssid.to_vec()));
        props
    }

    #[test]
    fn ap_marked_known_when_saved_connection_matches() {
        let props = ap_props_with_ssid(b"FRITZ!Box");
        let mut saved = HashMap::new();
        saved.insert(
            "FRITZ!Box".to_string(),
            "/org/freedesktop/NetworkManager/Settings/3".to_string(),
        );
        let net = wifi_network_from_ap_props("/ap/0", &props, "", &saved)
            .expect("non-empty SSID yields a network");
        assert!(net.known);
        assert_eq!(
            net.known_network_path.as_deref(),
            Some("/org/freedesktop/NetworkManager/Settings/3"),
        );
    }

    #[test]
    fn ap_not_known_when_no_saved_connection() {
        let props = ap_props_with_ssid(b"FRITZ!Box");
        let saved: HashMap<String, String> = HashMap::new();
        let net = wifi_network_from_ap_props("/ap/0", &props, "", &saved)
            .expect("non-empty SSID yields a network");
        assert!(!net.known);
        assert_eq!(net.known_network_path, None);
    }

    #[test]
    fn ap_known_match_is_exact_on_ssid() {
        // A saved connection for a *different* SSID must not mark this AP known.
        let props = ap_props_with_ssid(b"FRITZ!Box");
        let mut saved = HashMap::new();
        saved.insert(
            "Other Net".to_string(),
            "/org/freedesktop/NetworkManager/Settings/9".to_string(),
        );
        let net = wifi_network_from_ap_props("/ap/0", &props, "", &saved)
            .expect("non-empty SSID yields a network");
        assert!(!net.known);
        assert_eq!(net.known_network_path, None);
    }

    #[test]
    fn active_signal_is_populated_only_for_the_active_bssid() {
        // The pre-merge half of #874: `collapse_by_ssid` can only carry a value
        // that was set here, so the invariant "`Some` exactly when `connected`"
        // starts at this call site.
        let mut props = ap_props_with_ssid(b"FRITZ!Box");
        props.insert("Strength".to_string(), val(60u8));
        let saved: HashMap<String, String> = HashMap::new();

        let active = wifi_network_from_ap_props("/ap/0", &props, "/ap/0", &saved)
            .expect("non-empty SSID yields a network");
        assert!(active.connected);
        assert_eq!(active.signal_dbm, -70);
        assert_eq!(
            active.active_signal_dbm,
            Some(-70),
            "the active BSSID must carry its own signal for the connected readout",
        );

        let idle = wifi_network_from_ap_props("/ap/1", &props, "/ap/0", &saved)
            .expect("non-empty SSID yields a network");
        assert!(!idle.connected);
        assert_eq!(
            idle.active_signal_dbm, None,
            "a non-active AP must not claim to be the associated one",
        );
    }

    // -- collapse_by_ssid: one row per SSID, not per BSSID (#871) -------------

    /// A pre-merge row as `wifi_network_from_ap_props` would have produced it:
    /// one AP, `known` already resolved per-SSID upstream.
    fn ap_row(path: &str, ssid: &str, signal_dbm: i16, connected: bool) -> WifiNetwork {
        WifiNetwork {
            path: path.to_string(),
            ssid: ssid.to_string(),
            security: "psk".to_string(),
            known: false,
            connected,
            signal_dbm,
            known_network_path: None,
            ap_count: 1,
            // Mirrors `wifi_network_from_ap_props`: pre-merge, an AP's own
            // signal is the associated one iff it is the active BSSID.
            active_signal_dbm: connected.then_some(signal_dbm),
        }
    }

    #[test]
    fn mesh_collapses_to_one_row_with_the_strongest_ap() {
        // The reporter's case: one SSID, three APs (a train mesh).
        let merged = collapse_by_ssid(vec![
            ap_row("/ap/0", "WIFI@DB", -55, false),
            ap_row("/ap/1", "WIFI@DB", -53, false),
            ap_row("/ap/2", "WIFI@DB", -74, false),
        ]);
        assert_eq!(merged.len(), 1, "one row per SSID");
        assert_eq!(merged[0].signal_dbm, -53, "max signal across the group");
        assert_eq!(
            merged[0].path, "/ap/1",
            "path must be the strongest AP's — connect_network() associates to it",
        );
        assert_eq!(merged[0].ap_count, 3);
    }

    // `connected` is `ap_path == active_ap_path`, true for exactly one BSSID —
    // and a roaming client is not always on the loudest radio, so the merged
    // row must stay connected while its `path` points at the strongest AP.
    //
    // Both enumeration orders matter and each kills a different bug, so they
    // are two tests: with the connected AP seen *first* the OR is trivially
    // satisfied by the base row (that ordering alone lets a missing `|=` pass),
    // and with it seen *last* the first-seen row alone would read disconnected.

    #[test]
    fn connected_survives_when_the_weaker_active_ap_is_seen_last() {
        // Strongest first, connected-but-weaker second: only the OR can carry
        // `connected` onto the already-established row.
        let merged = collapse_by_ssid(vec![
            ap_row("/ap/0", "WIFI@DB", -50, false),
            ap_row("/ap/1", "WIFI@DB", -70, true),
        ]);
        assert_eq!(merged.len(), 1);
        assert!(
            merged[0].connected,
            "connected must OR across the group, not stay at the first AP's value",
        );
        assert_eq!(merged[0].path, "/ap/0", "still the strongest AP's path");
        assert_eq!(merged[0].signal_dbm, -50);
        assert_eq!(merged[0].ap_count, 2);
    }

    #[test]
    fn connected_survives_when_the_weaker_active_ap_is_seen_first() {
        // Connected-but-weaker first, strongest second: taking the stronger AP
        // as the representative must not overwrite `connected` along with the
        // path/signal it legitimately replaces.
        let merged = collapse_by_ssid(vec![
            ap_row("/ap/0", "WIFI@DB", -70, true),
            ap_row("/ap/1", "WIFI@DB", -50, false),
        ]);
        assert_eq!(merged.len(), 1);
        assert!(
            merged[0].connected,
            "the representative swap must not clear connected",
        );
        assert_eq!(merged[0].path, "/ap/1", "still the strongest AP's path");
        assert_eq!(merged[0].signal_dbm, -50);
        assert_eq!(merged[0].ap_count, 2);
    }

    #[test]
    fn distinct_ssids_do_not_merge() {
        let merged = collapse_by_ssid(vec![
            ap_row("/ap/0", "FRITZ!Box", -40, false),
            ap_row("/ap/1", "WIFI@DB", -60, false),
        ]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].ssid, "FRITZ!Box");
        assert_eq!(merged[1].ssid, "WIFI@DB");
        assert!(
            merged.iter().all(|n| n.ap_count == 1),
            "a lone AP stays at ap_count 1 so the panel hides the badge",
        );
    }

    #[test]
    fn ap_count_tracks_group_size() {
        let merged = collapse_by_ssid(vec![
            ap_row("/ap/0", "Mesh", -60, false),
            ap_row("/ap/1", "Solo", -65, false),
            ap_row("/ap/2", "Mesh", -55, false),
            ap_row("/ap/3", "Mesh", -80, false),
        ]);
        let mesh = merged
            .iter()
            .find(|n| n.ssid == "Mesh")
            .expect("Mesh row present");
        let solo = merged
            .iter()
            .find(|n| n.ssid == "Solo")
            .expect("Solo row present");
        assert_eq!(mesh.ap_count, 3);
        assert_eq!(solo.ap_count, 1);
    }

    #[test]
    fn security_follows_the_strongest_ap() {
        // Per-AP flags could in principle differ within one SSID; the merged
        // row must describe the radio its `path` points at.
        let mut weak = ap_row("/ap/0", "Mixed", -70, false);
        weak.security = "open".to_string();
        let strong = ap_row("/ap/1", "Mixed", -45, false);
        let merged = collapse_by_ssid(vec![weak, strong]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].path, "/ap/1");
        assert_eq!(merged[0].security, "psk");
    }

    #[test]
    fn empty_input_collapses_to_nothing() {
        assert!(collapse_by_ssid(Vec::new()).is_empty());
    }

    // -- active_signal_dbm: the associated AP, alongside the max (#874) -------
    //
    // `signal_dbm` stays the group max (sort position + icon + subtitle agree
    // on it); `active_signal_dbm` is the one field that describes the radio we
    // are actually associated to, so the card's readout can stop claiming a
    // strength that belongs to a different AP.
    //
    // Both enumeration orders are separate tests for the same reason #873 split
    // its `connected` pair: with the connected AP seen *first* the merged row
    // already holds the value, so a dropped merge survives that ordering, and
    // with it seen *last* an overwriting merge survives instead. Neither order
    // alone pins the rule.

    #[test]
    fn active_signal_is_the_associated_ap_when_it_is_seen_last() {
        // The reporter's train mesh: associated to the -74 dBm carriage AP
        // while a -53 dBm one is further down the train, strongest enumerated
        // first.
        let merged = collapse_by_ssid(vec![
            ap_row("/ap/0", "WIFI@DB", -53, false),
            ap_row("/ap/1", "WIFI@DB", -74, true),
        ]);
        assert_eq!(merged.len(), 1);
        assert_eq!(
            merged[0].signal_dbm, -53,
            "the row itself still carries the group max — it sorts and draws its icon on this",
        );
        assert_eq!(
            merged[0].active_signal_dbm,
            Some(-74),
            "the associated AP's own signal must survive the merge, not the max",
        );
    }

    #[test]
    fn active_signal_is_the_associated_ap_when_it_is_seen_first() {
        // Same group, opposite enumeration order: the representative swap to
        // the stronger AP must not drag `active_signal_dbm` along with the
        // path/signal it legitimately replaces.
        let merged = collapse_by_ssid(vec![
            ap_row("/ap/0", "WIFI@DB", -74, true),
            ap_row("/ap/1", "WIFI@DB", -53, false),
        ]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].signal_dbm, -53, "still the group max");
        assert_eq!(
            merged[0].active_signal_dbm,
            Some(-74),
            "the stronger representative must not overwrite the associated AP's signal",
        );
    }

    #[test]
    fn active_signal_equals_the_max_when_the_associated_ap_is_strongest() {
        // The ordinary case — the two meanings coincide, and the readout is
        // unchanged from pre-#871 behaviour. Still worth pinning: it is the
        // half of the rule that says the field is *populated at all* on a
        // connected row rather than only when it differs.
        let merged = collapse_by_ssid(vec![
            ap_row("/ap/0", "WIFI@DB", -45, true),
            ap_row("/ap/1", "WIFI@DB", -70, false),
        ]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].signal_dbm, -45);
        assert_eq!(merged[0].active_signal_dbm, Some(-45));
    }

    #[test]
    fn active_signal_stays_none_when_no_member_is_connected() {
        // A group we are not on has no associated AP, so the field must stay
        // absent — the card's readout only ever reads the connected row, and
        // the fallback to `signal_dbm` must not be triggered by a stale value.
        let merged = collapse_by_ssid(vec![
            ap_row("/ap/0", "WIFI@DB", -53, false),
            ap_row("/ap/1", "WIFI@DB", -74, false),
        ]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].active_signal_dbm, None);
    }

    // -- new_wifi_connection_settings -----------------------------------------
    //
    // The dict handed to AddAndActivateConnection when the clicked AP has no
    // saved profile. NM AP flag values (NM80211ApFlags / NM80211ApSecurityFlags):
    //   Flags:    0x1 PRIVACY
    //   Wpa/Rsn:  0x8 PAIR_CCMP, 0x80 GROUP_CCMP, 0x100 KEY_MGMT_PSK,
    //             0x400 KEY_MGMT_SAE

    /// WPA2-Personal RSN flags: CCMP pairwise + group, PSK key management.
    const RSN_WPA2_PSK: u32 = 0x0000_0188;
    /// WPA3-Personal RSN flags: CCMP pairwise + group, SAE key management.
    const RSN_WPA3_SAE: u32 = 0x0000_0488;
    /// WPA2/WPA3 transition-mode RSN flags: both PSK and SAE advertised.
    const RSN_TRANSITION: u32 = 0x0000_0588;

    /// Read a string field out of a built settings dict.
    fn dict_str(settings: &ConnectionSettings, setting: &str, key: &str) -> Option<String> {
        settings
            .get(setting)?
            .get(key)
            .and_then(|v| v.try_clone().ok())
            .and_then(|v| String::try_from(v).ok())
    }

    /// Read a byte-array field out of a built settings dict.
    fn dict_bytes(settings: &ConnectionSettings, setting: &str, key: &str) -> Option<Vec<u8>> {
        settings
            .get(setting)?
            .get(key)
            .and_then(|v| v.try_clone().ok())
            .and_then(|v| <Vec<u8>>::try_from(v).ok())
    }

    #[test]
    fn new_profile_names_ssid_and_wireless_type() {
        let settings = new_wifi_connection_settings(b"FRITZ!Box", 0, 0, 0);
        assert_eq!(
            dict_str(&settings, "connection", "id").as_deref(),
            Some("FRITZ!Box"),
        );
        assert_eq!(
            dict_str(&settings, "connection", "type").as_deref(),
            Some("802-11-wireless"),
        );
        assert_eq!(
            dict_bytes(&settings, "802-11-wireless", "ssid").as_deref(),
            Some(&b"FRITZ!Box"[..]),
        );
        assert_eq!(
            dict_str(&settings, "802-11-wireless", "mode").as_deref(),
            Some("infrastructure"),
        );
    }

    #[test]
    fn new_profile_open_ap_has_no_security_setting() {
        let settings = new_wifi_connection_settings(b"Cafe WiFi", 0, 0, 0);
        assert!(
            !settings.contains_key("802-11-wireless-security"),
            "an open AP must not get a security setting — it would prompt for a passphrase",
        );
    }

    #[test]
    fn new_profile_wpa2_psk_uses_wpa_psk_key_mgmt() {
        let settings = new_wifi_connection_settings(b"FRITZ!Box", 1, 0, RSN_WPA2_PSK);
        assert_eq!(
            dict_str(&settings, "802-11-wireless-security", "key-mgmt").as_deref(),
            Some("wpa-psk"),
        );
    }

    #[test]
    fn new_profile_wpa3_sae_uses_sae_key_mgmt() {
        let settings = new_wifi_connection_settings(b"FRITZ!Box", 1, 0, RSN_WPA3_SAE);
        assert_eq!(
            dict_str(&settings, "802-11-wireless-security", "key-mgmt").as_deref(),
            Some("sae"),
        );
    }

    #[test]
    fn new_profile_wpa2_wpa3_transition_prefers_wpa_psk() {
        // Both key-management types advertised: wpa-psk works whether or not the
        // radio supports SAE, so it's the compatible pick.
        let settings = new_wifi_connection_settings(b"FRITZ!Box", 1, 0, RSN_TRANSITION);
        assert_eq!(
            dict_str(&settings, "802-11-wireless-security", "key-mgmt").as_deref(),
            Some("wpa-psk"),
        );
    }

    #[test]
    fn new_profile_wpa1_only_uses_wpa_psk_key_mgmt() {
        let settings = new_wifi_connection_settings(b"Old Router", 1, 0x0000_0144, 0);
        assert_eq!(
            dict_str(&settings, "802-11-wireless-security", "key-mgmt").as_deref(),
            Some("wpa-psk"),
        );
    }

    #[test]
    fn new_profile_wep_uses_static_key_mgmt() {
        // Privacy bit with no WPA/RSN flags → legacy WEP, NM's `none`.
        let settings = new_wifi_connection_settings(b"Ancient", 1, 0, 0);
        assert_eq!(
            dict_str(&settings, "802-11-wireless-security", "key-mgmt").as_deref(),
            Some("none"),
        );
    }

    #[test]
    fn new_profile_never_carries_a_passphrase() {
        // The whole point: an incomplete secured profile is what makes NM ask our
        // secret agent for the passphrase instead of failing.
        for rsn in [RSN_WPA2_PSK, RSN_WPA3_SAE, RSN_TRANSITION] {
            let settings = new_wifi_connection_settings(b"FRITZ!Box", 1, 0, rsn);
            let security = settings
                .get("802-11-wireless-security")
                .expect("secured AP gets a security setting");
            assert!(!security.contains_key("psk"), "psk must not be pre-filled");
            assert!(
                !security.contains_key("wep-key0"),
                "wep-key0 must not be pre-filled",
            );
            assert_eq!(security.len(), 1, "only key-mgmt belongs in the dict");
        }
    }

    #[test]
    fn new_profile_ssid_bytes_survive_non_utf8() {
        // SSIDs are arbitrary bytes; the profile must carry them verbatim even
        // though the display id goes through a lossy decode.
        let raw = [0x46, 0xff, 0x42];
        let settings = new_wifi_connection_settings(&raw, 0, 0, 0);
        assert_eq!(
            dict_bytes(&settings, "802-11-wireless", "ssid").as_deref(),
            Some(&raw[..]),
        );
    }

    /// WPA2-Enterprise RSN flags: CCMP pairwise + group, 802.1X key management.
    const RSN_WPA2_ENTERPRISE: u32 = 0x0000_0288;
    /// OWE (Enhanced Open) RSN flags: CCMP pairwise + group, OWE key management.
    const RSN_OWE: u32 = 0x0000_0888;

    #[test]
    fn enterprise_ap_is_refused_not_profiled() {
        // The `wpa-psk` fallback would be actively wrong here: NM would build a
        // PSK profile, our agent would prompt for a passphrase that cannot work,
        // and a junk profile would be left behind. `nm_add_and_activate` bails
        // on this predicate before any dict is built.
        assert!(is_enterprise_ap(0, RSN_WPA2_ENTERPRISE));
        assert!(is_enterprise_ap(0, NM_AP_SEC_KEY_MGMT_EAP_SUITE_B_192));
        assert!(!is_enterprise_ap(0, RSN_WPA2_PSK));
        assert!(!is_enterprise_ap(0, RSN_WPA3_SAE));
        assert!(!is_enterprise_ap(0, RSN_OWE));
        assert!(!is_enterprise_ap(0, 0));
    }

    #[test]
    fn new_profile_owe_uses_owe_key_mgmt() {
        // Enhanced Open is encrypted but credential-less — it must not fall
        // through to `wpa-psk`, which would prompt for a passphrase that the
        // network does not have.
        let settings = new_wifi_connection_settings(b"Cafe Secure", 1, 0, RSN_OWE);
        assert_eq!(
            dict_str(&settings, "802-11-wireless-security", "key-mgmt").as_deref(),
            Some("owe"),
        );
    }

    #[test]
    fn new_profile_id_falls_back_when_ssid_is_blank() {
        // NM rejects a profile with an empty connection.id.
        let settings = new_wifi_connection_settings(b"   ", 0, 0, 0);
        assert_eq!(
            dict_str(&settings, "connection", "id").as_deref(),
            Some("Wi-Fi"),
        );
    }

    // -- wired_profile_name ---------------------------------------------------
    //
    // Same `a{sa{sv}}` GetSettings shape, exercising the ethernet-profile
    // recogniser the wired card relies on.

    /// Build a minimal ethernet `connection`-settings dict.
    fn ethernet_conn(id: Option<&str>, iface: Option<&str>) -> ConnectionSettings {
        let mut conn: ConnectionSettings = HashMap::new();
        let mut connection = vec![("type", val("802-3-ethernet".to_string()))];
        if let Some(id) = id {
            connection.push(("id", val(id.to_string())));
        }
        if let Some(iface) = iface {
            connection.push(("interface-name", val(iface.to_string())));
        }
        conn.insert("connection".to_string(), setting(connection));
        conn.insert("802-3-ethernet".to_string(), HashMap::new());
        conn
    }

    #[test]
    fn ethernet_name_from_connection_id() {
        let conn = ethernet_conn(Some("Wired connection 1"), Some("enp3s0"));
        assert_eq!(
            wired_profile_name(&conn).as_deref(),
            Some("Wired connection 1"),
        );
    }

    #[test]
    fn ethernet_name_trims_whitespace() {
        let conn = ethernet_conn(Some("  Office LAN  "), None);
        assert_eq!(wired_profile_name(&conn).as_deref(), Some("Office LAN"));
    }

    #[test]
    fn ethernet_name_falls_back_when_id_missing() {
        let conn = ethernet_conn(None, Some("enp3s0"));
        assert_eq!(
            wired_profile_name(&conn).as_deref(),
            Some("Wired connection")
        );
    }

    #[test]
    fn ethernet_name_falls_back_when_id_blank() {
        let conn = ethernet_conn(Some("   "), None);
        assert_eq!(
            wired_profile_name(&conn).as_deref(),
            Some("Wired connection")
        );
    }

    #[test]
    fn none_for_wifi_connection() {
        // A Wi-Fi profile (no `802-3-ethernet` setting) is not a wired profile.
        let mut conn: ConnectionSettings = HashMap::new();
        conn.insert(
            "connection".to_string(),
            setting(vec![
                ("id", val("FRITZ!Box")),
                ("type", val("802-11-wireless")),
            ]),
        );
        conn.insert(
            "802-11-wireless".to_string(),
            setting(vec![("ssid", val(b"FRITZ!Box".to_vec()))]),
        );
        assert_eq!(wired_profile_name(&conn), None);
    }

    #[test]
    fn none_for_vpn_connection() {
        // A VPN profile (no `802-3-ethernet` setting) is not a wired profile.
        let mut conn: ConnectionSettings = HashMap::new();
        conn.insert(
            "connection".to_string(),
            setting(vec![("id", val("Work VPN")), ("type", val("vpn"))]),
        );
        conn.insert("vpn".to_string(), HashMap::new());
        assert_eq!(wired_profile_name(&conn), None);
    }

    // -- vpn_profile_name -----------------------------------------------------
    //
    // Same `a{sa{sv}}` GetSettings shape, exercising the VPN-profile recogniser
    // the VPN panel relies on.

    /// Build a minimal VPN `connection`-settings dict. `with_vpn_setting`
    /// controls whether a top-level `vpn` setting is present; `kind` sets
    /// `connection.type`.
    fn vpn_conn(
        id: Option<&str>,
        kind: Option<&str>,
        with_vpn_setting: bool,
    ) -> ConnectionSettings {
        let mut conn: ConnectionSettings = HashMap::new();
        let mut connection = Vec::new();
        if let Some(id) = id {
            connection.push(("id", val(id.to_string())));
        }
        if let Some(kind) = kind {
            connection.push(("type", val(kind.to_string())));
        }
        conn.insert("connection".to_string(), setting(connection));
        if with_vpn_setting {
            conn.insert("vpn".to_string(), HashMap::new());
        }
        conn
    }

    #[test]
    fn vpn_name_from_connection_id() {
        let conn = vpn_conn(Some("Work VPN"), Some("vpn"), true);
        assert_eq!(vpn_profile_name(&conn).as_deref(), Some("Work VPN"));
    }

    #[test]
    fn vpn_name_matches_on_type_without_vpn_setting() {
        // `connection.type == "vpn"` alone is enough to recognise a VPN.
        let conn = vpn_conn(Some("Sparse VPN"), Some("vpn"), false);
        assert_eq!(vpn_profile_name(&conn).as_deref(), Some("Sparse VPN"));
    }

    #[test]
    fn vpn_name_matches_on_vpn_setting_without_type() {
        // A top-level `vpn` setting alone is enough, even with no type.
        let conn = vpn_conn(Some("Settingful VPN"), None, true);
        assert_eq!(vpn_profile_name(&conn).as_deref(), Some("Settingful VPN"));
    }

    #[test]
    fn vpn_name_trims_whitespace() {
        let conn = vpn_conn(Some("  Office VPN  "), Some("vpn"), true);
        assert_eq!(vpn_profile_name(&conn).as_deref(), Some("Office VPN"));
    }

    #[test]
    fn vpn_name_falls_back_when_id_missing() {
        let conn = vpn_conn(None, Some("vpn"), true);
        assert_eq!(vpn_profile_name(&conn).as_deref(), Some("VPN connection"));
    }

    #[test]
    fn vpn_name_falls_back_when_id_blank() {
        let conn = vpn_conn(Some("   "), None, true);
        assert_eq!(vpn_profile_name(&conn).as_deref(), Some("VPN connection"));
    }

    #[test]
    fn vpn_name_none_for_ethernet() {
        let conn = ethernet_conn(Some("Wired connection 1"), Some("enp3s0"));
        assert_eq!(vpn_profile_name(&conn), None);
    }

    #[test]
    fn vpn_name_none_for_wifi() {
        // A Wi-Fi profile (no `vpn` setting, type != "vpn") is not a VPN.
        let mut conn: ConnectionSettings = HashMap::new();
        conn.insert(
            "connection".to_string(),
            setting(vec![
                ("id", val("FRITZ!Box")),
                ("type", val("802-11-wireless")),
            ]),
        );
        conn.insert(
            "802-11-wireless".to_string(),
            setting(vec![("ssid", val(b"FRITZ!Box".to_vec()))]),
        );
        assert_eq!(vpn_profile_name(&conn), None);
    }

    // -- connection_string_field ----------------------------------------------

    #[test]
    fn interface_name_read_from_connection_setting() {
        let conn = ethernet_conn(Some("LAN"), Some("enp3s0"));
        assert_eq!(
            connection_string_field(&conn, "interface-name").as_deref(),
            Some("enp3s0"),
        );
    }

    #[test]
    fn connection_field_none_when_absent() {
        let conn = ethernet_conn(Some("LAN"), None);
        assert_eq!(connection_string_field(&conn, "interface-name"), None);
    }

    // -- device_for_wired_profile ---------------------------------------------

    fn eth_device(path: &str, iface: &str, active_for: Option<&str>) -> EthernetDevice {
        EthernetDevice {
            path: path.to_string(),
            interface: iface.to_string(),
            active_connection_settings: active_for.map(ToString::to_string),
        }
    }

    #[test]
    fn device_match_prefers_active_connection() {
        // The device already running this profile wins, even if another device's
        // interface name would also match.
        let conn = ethernet_conn(Some("LAN"), Some("enp3s0"));
        let devices = vec![
            eth_device("/dev/0", "enp3s0", None),
            eth_device("/dev/1", "enp4s0", Some("/settings/7")),
        ];
        let dev = device_for_wired_profile(&conn, "/settings/7", &devices)
            .expect("active-connection match");
        assert_eq!(dev.path, "/dev/1");
    }

    #[test]
    fn device_match_by_interface_name() {
        let conn = ethernet_conn(Some("LAN"), Some("enp4s0"));
        let devices = vec![
            eth_device("/dev/0", "enp3s0", None),
            eth_device("/dev/1", "enp4s0", None),
        ];
        let dev =
            device_for_wired_profile(&conn, "/settings/7", &devices).expect("interface-name match");
        assert_eq!(dev.path, "/dev/1");
    }

    #[test]
    fn device_match_falls_back_to_sole_device() {
        // Unpinned profile (no interface-name) on a single-NIC machine binds to
        // that one ethernet device.
        let conn = ethernet_conn(Some("LAN"), None);
        let devices = vec![eth_device("/dev/0", "enp3s0", None)];
        let dev =
            device_for_wired_profile(&conn, "/settings/7", &devices).expect("sole-device fallback");
        assert_eq!(dev.path, "/dev/0");
    }

    #[test]
    fn device_match_none_when_ambiguous() {
        // Unpinned profile with multiple NICs and no active match → ambiguous.
        let conn = ethernet_conn(Some("LAN"), None);
        let devices = vec![
            eth_device("/dev/0", "enp3s0", None),
            eth_device("/dev/1", "enp4s0", None),
        ];
        assert!(device_for_wired_profile(&conn, "/settings/7", &devices).is_none());
    }

    // -- prop_object_path -----------------------------------------------------

    #[test]
    fn object_path_slash_sentinel_is_none() {
        let mut props = HashMap::new();
        props.insert(
            "Connection".to_string(),
            val(OwnedObjectPath::try_from("/").expect("valid path")),
        );
        assert_eq!(prop_object_path(&props, "Connection"), None);
    }

    #[test]
    fn object_path_real_path_read() {
        let mut props = HashMap::new();
        props.insert(
            "Connection".to_string(),
            val(OwnedObjectPath::try_from("/org/fd/NM/Settings/3").expect("valid path")),
        );
        assert_eq!(
            prop_object_path(&props, "Connection").as_deref(),
            Some("/org/fd/NM/Settings/3"),
        );
    }

    // ── #1201: the four refresh subscriptions and DeviceRemoved react to
    //    Resubscribed/Lagged, not just to an ordinary emission ─────────────

    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Before #1201, `run_nm_wifi_watcher`'s device/manager `PropertiesChanged`
    /// and `AccessPoint{Added,Removed}` subscriptions were read via `events()`,
    /// which cannot represent either marker, so a subscription that silently
    /// rebuilt mid-gap left the Wi-Fi panel stale with nothing to notice it.
    /// Pushing one marker through `arm_refresh` must ask for exactly one
    /// re-read — for both `Resubscribed` and a broadcast `Lagged`.
    ///
    /// Falsifiable: reverting to an `events()`-shaped filter (only refreshing
    /// on `SignalItem::Event`) leaves the wake queue empty.
    #[tokio::test(flavor = "current_thread")]
    async fn refresh_item_reacts_to_marker_exactly_once() {
        for item in [SignalItem::Resubscribed, SignalItem::Lagged { skipped: 3 }] {
            let (tx, mut rx) = mpsc::channel::<()>(REFRESH_WAKE_QUEUE);
            arm_refresh(&item, "test", &tx);
            assert!(rx.try_recv().is_ok(), "a marker must ask for a re-read");
            assert!(rx.try_recv().is_err(), "exactly one, not two");
        }
    }

    /// An ordinary emission asks for the same re-read (byte-identical to
    /// before #1201) — the marker arms are additions, not a replacement.
    #[tokio::test(flavor = "current_thread")]
    async fn refresh_item_reacts_to_an_ordinary_emission_too() {
        let body = zbus::Message::signal("/t", "t.I", "Ping")
            .build(&42u32)
            .expect("build signal message");
        let item = SignalItem::Event(hytte_bus::SignalEvent {
            body,
            sender: None,
            timestamp: std::time::SystemTime::now(),
        });
        let (tx, mut rx) = mpsc::channel::<()>(REFRESH_WAKE_QUEUE);
        arm_refresh(&item, "test", &tx);
        assert!(rx.try_recv().is_ok());
    }

    // ── #1201 review L8: an unanswered GetDevices is not a removal ──────────

    /// A `GetDevices` that failed says nothing about the device, so it must not
    /// blank the panel and log a removal for a device that is still there.
    /// Only an answer that omits our path is a removal.
    ///
    /// Falsifiable: `get_devices().await.is_ok_and(…)` — the original — reads
    /// the `Err` case as `false`, so the first assertion flips.
    #[test]
    fn a_failed_getdevices_is_not_a_removal() {
        let transient = Err(hytte_bus::BusError::Transient {
            source: zbus::Error::FDO(Box::new(zbus::fdo::Error::Disconnected(
                "bus mid-reconnect".to_owned(),
            ))),
        });
        assert!(
            still_present(&transient, "/org/fd/NM/Devices/2"),
            "NM not answering must mean 'still there', not 'removed'"
        );

        let present = Ok(vec![
            OwnedObjectPath::try_from("/org/fd/NM/Devices/1").expect("valid path"),
            OwnedObjectPath::try_from("/org/fd/NM/Devices/2").expect("valid path"),
        ]);
        assert!(still_present(&present, "/org/fd/NM/Devices/2"));

        let gone = Ok(vec![
            OwnedObjectPath::try_from("/org/fd/NM/Devices/1").expect("valid path"),
        ]);
        assert!(
            !still_present(&gone, "/org/fd/NM/Devices/2"),
            "an answer that omits the device is the one thing that means removed"
        );
    }

    // ── #1201 review M3: one re-read per burst, not one per subscription ────

    /// One system-bus reconnect gives each of the four refresh subscriptions
    /// its own `Resubscribed`, and `refresh_nm_state` is the most expensive
    /// re-read in this crate (station + AP list + a `GetAll` per AP + saved
    /// connections + wired + VPN). The wake arm must collapse that burst into
    /// one pass.
    ///
    /// Falsifiable: deleting the `while wake_rx.try_recv().is_ok() {}` drain
    /// in `drain_and_refresh` leaves the other three wakes queued, so the
    /// "nothing left to re-read" assertion fails.
    #[tokio::test(flavor = "current_thread")]
    async fn a_burst_of_markers_costs_one_refresh() {
        let (tx, mut rx) = mpsc::channel::<()>(REFRESH_WAKE_QUEUE);
        for what in [
            "device PropertiesChanged",
            "manager PropertiesChanged",
            "AccessPointAdded",
            "AccessPointRemoved",
        ] {
            arm_refresh(&SignalItem::Resubscribed, "test", &tx);
            assert!(!tx.is_closed(), "{what} armed a wake");
        }

        let reads = Arc::new(AtomicUsize::new(0));
        rx.recv().await.expect("a wake is queued");
        {
            let reads = reads.clone();
            drain_and_refresh(&mut rx, || async move {
                reads.fetch_add(1, Ordering::SeqCst);
            })
            .await;
        }

        assert_eq!(
            reads.load(Ordering::SeqCst),
            1,
            "four markers must cost one refresh_nm_state pass, not four"
        );
        assert!(
            rx.try_recv().is_err(),
            "and leave nothing queued to re-read again"
        );
    }

    /// `DeviceRemoved`'s marker branch re-checks liveness directly instead of
    /// waiting on an emission that a lost subscription will never deliver
    /// (#1201): a still-present device must not reset, and a gone one must —
    /// each re-checked exactly once, whichever marker fired.
    ///
    /// Falsifiable: making the `Resubscribed | Lagged { .. }` arm always
    /// return `false` (never resets) or dropping the `still_present` call
    /// reds this test.
    #[tokio::test(flavor = "current_thread")]
    async fn device_removed_rechecks_liveness_exactly_once_per_marker() {
        let checks = Arc::new(AtomicUsize::new(0));
        {
            let checks = checks.clone();
            let reset =
                device_removed_should_reset(SignalItem::Resubscribed, "/dev/x", move || {
                    let checks = checks.clone();
                    async move {
                        checks.fetch_add(1, Ordering::SeqCst);
                        true // still present
                    }
                })
                .await;
            assert!(!reset, "a still-present device must not reset");
        }
        assert_eq!(
            checks.load(Ordering::SeqCst),
            1,
            "Resubscribed must re-check presence exactly once"
        );

        let checks = Arc::new(AtomicUsize::new(0));
        {
            let checks = checks.clone();
            let reset = device_removed_should_reset(
                SignalItem::Lagged { skipped: 2 },
                "/dev/x",
                move || {
                    let checks = checks.clone();
                    async move {
                        checks.fetch_add(1, Ordering::SeqCst);
                        false // gone
                    }
                },
            )
            .await;
            assert!(reset, "a gone device must reset");
        }
        assert_eq!(
            checks.load(Ordering::SeqCst),
            1,
            "Lagged must re-check presence exactly once"
        );
    }

    // -- is_already_registered ------------------------------------------------

    /// NM's refusal of a duplicate registration, exactly as `BusError::from_zbus`
    /// renders the reply: the D-Bus name in `dbus_name`, NM's message in
    /// `reason`.
    fn refusal(dbus_name: &str, reason: &str) -> hytte_bus::BusError {
        hytte_bus::BusError::Permanent {
            reason: reason.to_string(),
            dbus_name: Some(dbus_name.to_string()),
        }
    }

    /// The one refusal `ensure_nm_agent_registered_via` resolves by withdrawing
    /// and registering again.
    #[test]
    fn nm_s_duplicate_identifier_refusal_is_already_registered() {
        assert!(is_already_registered(&refusal(
            NM_AGENT_MANAGER_PERMISSION_DENIED,
            NM_ALREADY_REGISTERED_MESSAGE,
        )));
    }

    /// `PermissionDenied` is also how NM refuses a caller whose uid it cannot
    /// determine. Withdrawing and re-registering cannot fix that, so it must
    /// stay an ordinary failure for the retry ramp rather than trigger the
    /// unregister dance.
    #[test]
    fn other_permission_denied_refusals_are_not_already_registered() {
        assert!(!is_already_registered(&refusal(
            NM_AGENT_MANAGER_PERMISSION_DENIED,
            "Unable to determine request UID.",
        )));
    }

    /// The message alone is not enough either: a different error name carrying
    /// the same words is not NM's refusal.
    #[test]
    fn the_message_under_another_error_name_is_not_already_registered() {
        assert!(!is_already_registered(&refusal(
            "org.freedesktop.DBus.Error.AccessDenied",
            NM_ALREADY_REGISTERED_MESSAGE,
        )));
        assert!(!is_already_registered(&hytte_bus::BusError::Permanent {
            reason: NM_ALREADY_REGISTERED_MESSAGE.to_string(),
            dbus_name: None,
        }));
    }

    /// NM not running at all is the start-up race the registrar's retry exists
    /// for; it must reach the ramp as a plain failure.
    #[test]
    fn nm_not_on_the_bus_is_not_already_registered() {
        assert!(!is_already_registered(&refusal(
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "The name org.freedesktop.NetworkManager was not provided by any .service files",
        )));
    }
}
