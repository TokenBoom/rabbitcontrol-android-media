//! Process-wide Android controller runtime bridging Auth, Signal, LAN Discovery, SessionHandle,
//! and File / Terminal / PortMap tool engines.

#![allow(clippy::result_large_err)]

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rc_client_core::app_prefs::{ConnectionMode, DEFAULT_BITRATE_BPS, DEFAULT_FPS};
use rc_client_core::auth_client::{save_auth_session, AuthSessionManager, StoredAuthSession};
use rc_client_core::cert_manager::CertManager;
#[cfg(test)]
use rc_client_core::codec_selector::{
    cached_or_platform_decode_caps, cached_or_platform_encode_caps,
};
use rc_client_core::codec_selector::{
    default_hardware_caps_cache_path, reload_default_hardware_caps_from_disk,
    save_hardware_caps_cache, trigger_default_hardware_caps_probe, HardwareCapsCacheEntry,
    HardwareCapsCacheKey,
};
use rc_client_core::config_paths::{acquire_file_lock, ENV_CONFIG_DIR};
use rc_client_core::host_bridge::HostHandle;
use rc_client_core::lan_discovery::{
    detect_local_interface_ips_for_targets, ExternalLanPeer, LanDiscoveryHandle,
};
use rc_client_core::proxy::{set_global_proxy_config, ProxyConfig};
use rc_client_core::server_config::{ServerConfig, ServerConnectionState, ServerStatusSnapshot};
use rc_client_core::session_bridge::SessionMtlsBundle;
use rc_client_core::signal_client::{
    DeviceStatusEvent, DeviceWolCapabilityEvent, SignalClientHandle, SignalClientOptions,
    TokenProvider, TokenRefresher,
};
use rc_client_core::ui_error::{codes, resolve_ui_error, ErrorPlatform, IntoUiError, UiError};
use rc_client_core::upnp::UpnpStatus;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[cfg(test)]
use crate::ndk_media::{prefer_hardware_decode, set_prefer_hardware_decode};
use crate::ndk_media::{set_codec_candidates, CodecCandidate};
use crate::platform_android::register_android_hooks;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenSessionRequest {
    /// 9-digit device code (raw `ip:port` is not supported).
    pub target: String,
    pub password: Option<String>,
    pub watch_only: bool,
    #[serde(default)]
    pub force_relay: bool,
    #[serde(default)]
    pub takeover: bool,
    /// Legacy compatibility field; mTLS 1.3 is always enforced unconditionally.
    #[serde(default = "default_true")]
    #[allow(dead_code)]
    pub encrypt_connection: bool,
    #[serde(default = "default_true")]
    pub audio_enabled: bool,
    #[serde(default = "default_true")]
    pub clipboard_enabled: bool,
    /// Optional explicit stream override; when 0, route-aware defaults are chosen.
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub fps: u32,
    #[serde(default)]
    pub bitrate_bps: u32,
    #[serde(default)]
    pub connection_mode: Option<String>,
    #[serde(default)]
    pub tools_only: bool,
    #[serde(default)]
    pub still_refinement_enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartHostRequest {
    #[serde(default)]
    pub allow_remote_assist: bool,
    #[serde(default = "default_true")]
    pub require_approval: bool,
    pub password: Option<String>,
    #[serde(default = "default_true")]
    pub allow_assist_file_transfer: bool,
    #[serde(default)]
    pub auto_rotate_password: Option<bool>,
    #[serde(default)]
    pub auth_mode: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum SignalUiEvent {
    Status(ServerStatusSnapshot),
    DeviceStatus(DeviceStatusEvent),
    DeviceWolStatus(DeviceWolCapabilityEvent),
    Kicked { reason: String },
}

#[derive(Default)]
pub(super) struct HostSlot {
    pub(super) handle: Option<HostHandle>,
    pub(super) epoch: u64,
    pub(super) requires_password: bool,
    pub(super) advertised_port: Option<u16>,
}

pub struct AndroidRuntime {
    pub(super) files_dir: PathBuf,
    pub(super) device_name: Mutex<String>,
    pub(super) device_key: String,
    pub(super) auth_path: PathBuf,
    pub auth: AuthSessionManager,
    pub(super) cert_mgr: Arc<CertManager>,
    pub(super) signal: Mutex<Option<Arc<SignalClientHandle>>>,
    pub(super) signal_events: Arc<Mutex<VecDeque<SignalUiEvent>>>,
    pub(super) signal_snapshot: Arc<Mutex<ServerStatusSnapshot>>,
    pub(super) signal_dirty: Arc<AtomicBool>,
    pub(super) last_reported_refresh: Mutex<String>,
    pub(super) last_lan_device_id: Mutex<Option<String>>,
    pub(super) lan: RwLock<Option<LanDiscoveryHandle>>,
    session: RwLock<SessionSlot>,
    pub(super) last_session_running: AtomicBool,
    pub(super) session_epoch: AtomicU64,
    pub(super) host: Mutex<HostSlot>,
    pub(super) last_host_running: AtomicBool,
    pub(super) host_allow_remote_assist: AtomicBool,
    pub(super) host_allow_assist_file_transfer: AtomicBool,
    pub(super) upnp_enabled: AtomicBool,
}

static RUNTIME: OnceLock<Arc<AndroidRuntime>> = OnceLock::new();
/// Serializes `init_runtime` cold-start and re-entrant updates so `CertManager::load_or_init`,
/// `ENV_CONFIG_DIR`, `CODEC_CANDIDATES`, `DEBUG_LOG_DIR_EXPLICIT`, and `RUNTIME.set` never race.
/// Lock order: `INIT_LOCK` -> (`CODEC_CANDIDATES` | `DEBUG_LOG_DIR_EXPLICIT` -> `DEBUG_LOG_DIR_OVERRIDE` | `rt.device_name`).
/// Never acquire `INIT_LOCK` from media hot paths or while holding any runtime/signal/host/lan/session lock.
static INIT_LOCK: Mutex<()> = Mutex::new(());
/// Leaf lock serializing `warm_hardware_caps_cache` snapshot -> save -> reload so concurrent
/// `setPreferHardwareDecode` / `initRuntime` calls never write a stale snapshot over a newer toggle.
/// Lock order: strictly below `INIT_LOCK`, never acquired while holding `AndroidRuntime::session`.
static WARM_CAPS_LOCK: Mutex<()> = Mutex::new(());
/// Leaf lock protecting the explicit debug-log directory flag and its sync into `core::debug_log`.
/// Never nest `RUNTIME`, `signal`, `host`, `lan`, or `session` locks inside this lock.
static DEBUG_LOG_DIR_EXPLICIT: Mutex<bool> = Mutex::new(false);

#[cfg(test)]
pub(crate) static GLOBAL_TEST_LOCK: Mutex<()> = Mutex::new(());

pub fn global_runtime() -> Option<Arc<AndroidRuntime>> {
    RUNTIME.get().cloned()
}

fn is_blank_or_nul_path(path: &Path) -> bool {
    if path.as_os_str().is_empty() {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        if path.as_os_str().as_bytes().contains(&0) {
            return true;
        }
    }
    path.to_str()
        .is_some_and(|s| s.trim().is_empty() || s.contains('\0'))
}

pub(crate) fn normalize_path_preserving_non_utf8(path: &Path) -> Option<PathBuf> {
    if is_blank_or_nul_path(path) {
        return None;
    }
    match path.to_str() {
        Some(s) => Some(PathBuf::from(s.trim())),
        None => Some(path.to_path_buf()),
    }
}

pub(crate) fn resolve_runtime_debug_log_dir(
    files_dir: &Path,
    explicit_already_set: bool,
) -> Option<PathBuf> {
    if explicit_already_set {
        return None;
    }
    normalize_path_preserving_non_utf8(files_dir).map(|p| p.join("logs"))
}

pub(crate) fn apply_runtime_debug_log_dir(files_dir: &Path) {
    let explicit = DEBUG_LOG_DIR_EXPLICIT
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(dir) = resolve_runtime_debug_log_dir(files_dir, *explicit) {
        rc_client_core::debug_log::set_debug_log_dir_override(Some(dir));
    }
}

pub(crate) fn set_explicit_debug_log_dir(dir: Option<PathBuf>) {
    let normalized = dir.and_then(|p| normalize_path_preserving_non_utf8(&p));
    let mut explicit = DEBUG_LOG_DIR_EXPLICIT
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let is_set = normalized.is_some();
    rc_client_core::debug_log::set_debug_log_dir_override(normalized);
    *explicit = is_set;
}

fn resolve_device_key(provided: Option<&str>, fallback_pubkey: &str) -> String {
    if let Some(raw) = provided {
        let trimmed = raw.trim();
        if !trimmed.is_empty()
            && trimmed.len() <= 128
            && trimmed
                .chars()
                .all(|c| !c.is_control() && !c.is_whitespace())
        {
            return trimmed.to_string();
        }
    }
    fallback_pubkey.to_string()
}

fn configure_rc_config_dir(files_dir: &Path) {
    let Some(clean_dir) = normalize_path_preserving_non_utf8(files_dir) else {
        return;
    };
    let _ = std::fs::create_dir_all(&clean_dir);
    let already_set =
        std::env::var_os(ENV_CONFIG_DIR).is_some_and(|v| !v.to_string_lossy().trim().is_empty());
    if !already_set {
        std::env::set_var(ENV_CONFIG_DIR, &clean_dir);
    }
}

/// Persists Android's already-probed MediaCodec encode/decode capabilities and evidence to
/// `hardware-caps-cache.json` under `files_dir` and synchronously reloads `PROCESS_HW_CAPS_STORE`
/// so both cold-start and active sessions immediately observe accurate capabilities after
/// `initRuntime` or `setPreferHardwareDecode`.
pub(super) fn warm_hardware_caps_cache(files_dir: &Path) {
    let _warm_guard = WARM_CAPS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    configure_rc_config_dir(files_dir);
    let enc = rc_pipeline::platform_encode_capabilities();
    let dec = rc_pipeline::platform_decode_capabilities();
    let evidence = rc_pipeline::platform_codec_evidence_snapshot_with_caps(&enc, &dec);
    let refinement = rc_pipeline::platform_refinement_capability();
    let entry = HardwareCapsCacheEntry::new_with_evidence(
        HardwareCapsCacheKey::current_default(),
        enc,
        dec,
        evidence.encode,
        evidence.decode,
        refinement,
    );
    let cache_path = default_hardware_caps_cache_path();
    let _ = save_hardware_caps_cache(&cache_path, &entry);
    // Reload from disk synchronously so PROCESS_HW_CAPS_STORE and its revision advance
    // immediately without waiting on an async probe thread; fall back to async probe if disk I/O failed.
    if !reload_default_hardware_caps_from_disk() {
        let _ = trigger_default_hardware_caps_probe();
    }
}

pub(super) fn build_android_runtime(
    files_dir: PathBuf,
    device_name: String,
    stable_device_key: Option<String>,
    codecs: Vec<CodecCandidate>,
) -> Result<Arc<AndroidRuntime>, UiError> {
    let clean_files_dir = normalize_path_preserving_non_utf8(&files_dir).ok_or_else(|| {
        resolve_ui_error(
            codes::VALIDATION_INVALID_INPUT,
            ErrorPlatform::Android,
            &[],
            None,
            Some("无效的 filesDir".to_string()),
        )
    })?;
    let certs_dir = clean_files_dir.join("certs");
    let cert_mgr = Arc::new(CertManager::load_or_init(certs_dir).map_err(|detail| {
        resolve_ui_error(
            codes::PKI_ERROR,
            ErrorPlatform::Android,
            &[],
            None,
            Some(detail),
        )
    })?);

    set_codec_candidates(codecs);
    warm_hardware_caps_cache(&clean_files_dir);
    apply_runtime_debug_log_dir(&clean_files_dir);

    let device_key =
        resolve_device_key(stable_device_key.as_deref(), &cert_mgr.device_pubkey_hex());
    let auth_path = clean_files_dir.join("auth.json");
    let auth = AuthSessionManager::new(
        ServerConfig::default(),
        auth_path.clone(),
        Arc::clone(&cert_mgr),
    );
    let instance_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1);
    let lan = LanDiscoveryHandle::spawn(instance_id, device_name.clone());

    Ok(Arc::new(AndroidRuntime {
        files_dir: clean_files_dir,
        device_name: Mutex::new(device_name),
        device_key,
        auth_path,
        auth,
        cert_mgr,
        signal: Mutex::new(None),
        signal_events: Arc::new(Mutex::new(VecDeque::with_capacity(64))),
        signal_snapshot: Arc::new(Mutex::new(ServerConfig::default().disabled_snapshot())),
        signal_dirty: Arc::new(AtomicBool::new(true)),
        last_reported_refresh: Mutex::new(String::new()),
        last_lan_device_id: Mutex::new(None),
        lan: RwLock::new(Some(lan)),
        session: RwLock::new(SessionSlot::default()),
        last_session_running: AtomicBool::new(false),
        session_epoch: AtomicU64::new(0),
        host: Mutex::new(HostSlot::default()),
        last_host_running: AtomicBool::new(false),
        host_allow_remote_assist: AtomicBool::new(false),
        host_allow_assist_file_transfer: AtomicBool::new(true),
        upnp_enabled: AtomicBool::new(false),
    }))
}

pub fn init_runtime(
    files_dir: PathBuf,
    device_name: String,
    stable_device_key: Option<String>,
    codecs: Vec<CodecCandidate>,
) -> Result<Arc<AndroidRuntime>, UiError> {
    let clean_files_dir = normalize_path_preserving_non_utf8(&files_dir).ok_or_else(|| {
        resolve_ui_error(
            codes::VALIDATION_INVALID_INPUT,
            ErrorPlatform::Android,
            &[],
            None,
            Some("无效的 filesDir".to_string()),
        )
    })?;
    register_android_hooks();
    let _init_guard = INIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(rt) = RUNTIME.get() {
        if !codecs.is_empty() {
            set_codec_candidates(codecs);
        }
        warm_hardware_caps_cache(&clean_files_dir);
        apply_runtime_debug_log_dir(&clean_files_dir);
        *rt.device_name.lock().unwrap_or_else(|e| e.into_inner()) = device_name;
        return Ok(Arc::clone(rt));
    }

    let rt = build_android_runtime(clean_files_dir, device_name, stable_device_key, codecs)?;
    let _ = RUNTIME.set(Arc::clone(&rt));
    Ok(RUNTIME.get().cloned().unwrap_or(rt))
}

fn resolve_connection_mode_and_relay(
    raw_mode: Option<&str>,
    req_force_relay: bool,
) -> (ConnectionMode, bool) {
    let mode = raw_mode
        .and_then(ConnectionMode::parse_lossy)
        .unwrap_or(if req_force_relay {
            ConnectionMode::TcpRelay
        } else {
            ConnectionMode::Auto
        });
    let force_relay = req_force_relay || mode == ConnectionMode::TcpRelay;
    (mode, force_relay)
}

/// Resolves initial stream parameters for `open_session`:
/// keeps `(0, 0)` when unspecified so the host retains its active display mode and auto-HiDPI,
/// and applies `core v0.2.12` defaults (`60fps`, `14 Mbps`) unless explicitly overridden.
fn resolve_initial_stream_params(
    req_width: u32,
    req_height: u32,
    req_fps: u32,
    req_bitrate_bps: u32,
) -> (u32, u32, u32, u32) {
    (
        if req_width > 0 { req_width } else { 0 },
        if req_height > 0 { req_height } else { 0 },
        if req_fps > 0 { req_fps } else { DEFAULT_FPS },
        if req_bitrate_bps > 0 {
            req_bitrate_bps
        } else {
            DEFAULT_BITRATE_BPS
        },
    )
}

fn parse_ipv6_with_optional_zone(raw: &str) -> Option<Ipv6Addr> {
    if raw.is_empty() || raw != raw.trim() {
        return None;
    }
    if let Some((addr_part, zone)) = raw.split_once('%') {
        if addr_part.is_empty()
            || addr_part != addr_part.trim()
            || zone.is_empty()
            || !zone
                .bytes()
                .all(|b| b.is_ascii_graphic() && !matches!(b, b'%' | b'[' | b']' | b':' | b'/'))
        {
            return None;
        }
        addr_part.parse::<Ipv6Addr>().ok()
    } else {
        raw.parse::<Ipv6Addr>().ok()
    }
}

fn canonical_sock_str(ip: IpAddr, port: u16) -> Option<String> {
    if port == 0 {
        return None;
    }
    let canon = match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => v6.to_canonical(),
    };
    Some(SocketAddr::new(canon, port).to_string())
}

/// Normalizes an externally injected LAN endpoint (`ip:port`, `[ipv6]:port`, `[ipv6%zone]:port`,
/// optional Java leading `/`, or bare/bracketed IP paired with `fallback_port`) into a canonical
/// `SocketAddr` string suitable for `ExternalLanPeer`.
pub(crate) fn normalize_external_lan_addr(raw: &str, fallback_port: Option<u16>) -> Option<String> {
    let trimmed = raw.trim();
    let s = trimmed.strip_prefix('/').unwrap_or(trimmed);
    if s.is_empty() {
        return None;
    }

    // Path A: standard `SocketAddr` (`192.168.1.30:9901`, `[240e::1]:9901`, `[fd00::1]:9901`).
    // Explicit port 0 returns `None` immediately and never falls back to `fallback_port`.
    if let Ok(sock) = s.parse::<SocketAddr>() {
        return canonical_sock_str(sock.ip(), sock.port());
    }

    // Path B: bracketed IPv6 with optional `%zone` and explicit `:port` (`[fd00::1%wlan0]:9901`).
    if let Some(rest) = s.strip_prefix('[') {
        if let Some((host_part, port_str)) = rest.rsplit_once("]:") {
            let v6 = parse_ipv6_with_optional_zone(host_part)?;
            if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let port: u16 = port_str.parse().ok()?;
            return canonical_sock_str(IpAddr::V6(v6), port);
        }
    }

    // Path C: bare IP or bracketed IPv6 without port, paired with a validated `fallback_port`.
    let port = fallback_port.filter(|&p| p > 0)?;
    if let Some(inner) = s.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
        if inner.contains('[') || inner.contains(']') {
            return None;
        }
        let v6 = parse_ipv6_with_optional_zone(inner)?;
        return canonical_sock_str(IpAddr::V6(v6), port);
    }
    if s.contains('[') || s.contains(']') {
        return None;
    }
    if s.contains(':') {
        let v6 = parse_ipv6_with_optional_zone(s)?;
        canonical_sock_str(IpAddr::V6(v6), port)
    } else {
        let v4 = s.parse::<Ipv4Addr>().ok()?;
        canonical_sock_str(IpAddr::V4(v4), port)
    }
}

fn parse_optional_lan_port(val: Option<&Value>) -> Option<u16> {
    let v = val?;
    if let Some(u) = v.as_u64() {
        return (1..=u64::from(u16::MAX)).contains(&u).then_some(u as u16);
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return trimmed.parse::<u16>().ok().filter(|&p| p > 0);
        }
    }
    None
}

/// Collects deduplicated dual-stack local LAN candidate IPs (IPv4 -> GUA IPv6 -> ULA IPv6)
/// for initial signaling registration, using the Android-registered interface discoverer.
pub(crate) fn collect_signal_lan_addrs(preferred: &[SocketAddr]) -> Vec<String> {
    let ips = detect_local_interface_ips_for_targets(preferred);
    let mut out =
        Vec::with_capacity(ips.ipv4s.len() + ips.global_ipv6s.len() + ips.ula_ipv6s.len());
    for ip in ips
        .ipv4s
        .into_iter()
        .map(IpAddr::V4)
        .chain(ips.global_ipv6s.into_iter().map(IpAddr::V6))
        .chain(ips.ula_ipv6s.into_iter().map(IpAddr::V6))
    {
        let formatted = ip.to_string();
        if !out.contains(&formatted) {
            out.push(formatted);
        }
    }
    out
}

mod active_session;
mod host;
mod session;
pub(crate) mod unlock;
pub(crate) mod window_drop;
use active_session::SessionSlot;
pub use session::decode_mouse_button;
#[cfg(test)]
mod debug_log_tests;
#[cfg(test)]
mod ipv6_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod unlock_tests;

impl AndroidRuntime {
    pub fn cert_manager(&self) -> Arc<CertManager> {
        Arc::clone(&self.cert_mgr)
    }

    pub fn device_name(&self) -> String {
        self.device_name
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Stable device key (anchored to Android SSAID when provided, falling back to device Ed25519 pubkey).
    pub fn device_key(&self) -> String {
        self.device_key.clone()
    }

    pub fn current_device_id(&self) -> Option<String> {
        self.signal_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .device_id
            .clone()
            .or_else(|| self.auth.server_config().cached_device_id)
    }

    /// Synchronizes local 9-digit device ID into LAN discovery only when the value actually changes.
    pub(super) fn sync_lan_device_id(&self, device_id: Option<String>) {
        let normalized = device_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let mut last = self
            .last_lan_device_id
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *last == normalized {
            return;
        }
        *last = normalized.clone();
        // Hold `last_lan_device_id` across pure in-memory `lan.read()` (`last_lan_device_id -> lan.read()`,
        // disjoint from `host -> lan.read()`, zero deadlock risk) to eliminate concurrent login/logout reorder.
        if let Some(lan) = self.lan.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
            lan.set_local_device_id(normalized);
        }
    }

    /// Injects or refreshes an externally discovered LAN peer (e.g. Android `NsdManager` Bonjour/mDNS).
    ///
    /// Tolerates `snake_case` & `camelCase` field names, `"addrs": null`, and `instance_id` encoded as
    /// unsigned `u64`, signed JVM `Long` (`i64`, bit-preserving `as u64`), or 16-hex/decimal string.
    pub fn upsert_external_lan_peer_json(&self, peer_json: &str) -> bool {
        let Ok(raw) = serde_json::from_str::<Value>(peer_json) else {
            return false;
        };
        let Some(obj) = raw.as_object() else {
            return false;
        };
        let id_val = obj.get("instance_id").or_else(|| obj.get("instanceId"));
        let Some(instance_id) = id_val.and_then(|v| {
            if let Some(u) = v.as_u64() {
                Some(u)
            } else if let Some(i) = v.as_i64() {
                Some(i as u64)
            } else if let Some(s) = v.as_str() {
                let raw_s = s.trim();
                if let Some(hex) = raw_s
                    .strip_prefix("0x")
                    .or_else(|| raw_s.strip_prefix("0X"))
                {
                    u64::from_str_radix(hex, 16).ok()
                } else if raw_s.len() == 16 && raw_s.bytes().all(|b| b.is_ascii_hexdigit()) {
                    u64::from_str_radix(raw_s, 16).ok()
                } else {
                    raw_s
                        .parse::<u64>()
                        .ok()
                        .or_else(|| raw_s.parse::<i64>().ok().map(|i| i as u64))
                }
            } else {
                None
            }
        }) else {
            return false;
        };
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let raw_addr = obj.get("addr").and_then(Value::as_str);
        let raw_addrs: Vec<&str> = obj
            .get("addrs")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let explicit_port = parse_optional_lan_port(obj.get("port"));
        let fallback_port = explicit_port.or_else(|| {
            raw_addr
                .into_iter()
                .chain(raw_addrs.iter().copied())
                .find_map(|raw| {
                    normalize_external_lan_addr(raw, None)
                        .and_then(|s| s.parse::<SocketAddr>().ok())
                        .map(|sock| sock.port())
                        .filter(|&p| p > 0)
                })
        });
        let addr = raw_addr.and_then(|raw| normalize_external_lan_addr(raw, fallback_port));
        let addrs: Vec<String> = raw_addrs
            .into_iter()
            .filter_map(|raw| normalize_external_lan_addr(raw, fallback_port))
            .collect();
        let requires_password = obj
            .get("requires_password")
            .or_else(|| obj.get("requiresPassword"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let device_id = obj
            .get("device_id")
            .or_else(|| obj.get("deviceId"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let peer = ExternalLanPeer {
            instance_id,
            name,
            addr,
            addrs,
            requires_password,
            device_id,
        };
        let guard = self.lan.read().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .is_some_and(|lan| lan.upsert_external_peer(peer))
    }

    /// Removes an externally discovered LAN peer by `instance_id`.
    pub fn remove_external_lan_peer(&self, instance_id: u64) {
        let guard = self.lan.read().unwrap_or_else(|e| e.into_inner());
        if let Some(lan) = guard.as_ref() {
            lan.remove_external_peer(instance_id);
        }
    }

    /// Returns the merged online LAN peer snapshot as JSON array.
    pub fn lan_peers_json(&self) -> String {
        let peers = {
            let guard = self.lan.read().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().map(|lan| lan.peers()).unwrap_or_default()
        };
        serde_json::to_string(&peers).unwrap_or_else(|_| "[]".to_string())
    }

    /// Looks up all ranked LAN direct addresses (`["ip:port", ...]`) for a 9-digit device code.
    pub fn lookup_lan_addrs_json(&self, device_id: &str) -> String {
        let addrs: Vec<String> = {
            let guard = self.lan.read().unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .map(|lan| {
                    lan.lookup_lan_addrs(device_id)
                        .into_iter()
                        .map(|a| a.to_string())
                        .collect()
                })
                .unwrap_or_default()
        };
        serde_json::to_string(&addrs).unwrap_or_else(|_| "[]".to_string())
    }

    /// Persists an externally obtained/restored session to `auth.json` and updates in-memory state
    /// so `AuthSessionManager::ensure_valid_access_token()` can safely refresh tokens on Android.
    pub fn apply_and_persist_session(&self, stored: StoredAuthSession) {
        let _file_lock = acquire_file_lock(&self.auth_path, Duration::from_secs(5));
        let _ = save_auth_session(&self.auth_path, &stored);
        self.auth.apply_external_session(stored);
        self.signal_dirty.store(true, Ordering::Release);
    }

    pub(super) fn build_signal_client_options(
        &self,
        token_provider: Option<TokenProvider>,
        token_refresher: Option<TokenRefresher>,
    ) -> SignalClientOptions {
        SignalClientOptions {
            token_provider,
            token_refresher,
            device_pubkey: Some(self.cert_mgr.device_pubkey_hex()),
            allow_remote_assist: self.host_allow_remote_assist.load(Ordering::Acquire),
            allow_remote_control: Some(self.last_host_running.load(Ordering::Acquire)),
            dynamic_lan_discovery: true,
            upnp_enabled: self.upnp_enabled.load(Ordering::Acquire),
        }
    }

    /// Synchronizes the active signal handle into any running `HostHandle`.
    /// Callers MUST NOT hold `self.signal` when calling this to preserve lock ordering.
    pub(super) fn sync_host_signal_client(&self, signal: Option<Arc<SignalClientHandle>>) {
        if let Some(host) = self
            .host
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .handle
            .as_ref()
        {
            host.set_signal_client(signal);
        }
    }

    pub fn ensure_signal_started(&self) {
        let cfg = self.auth.server_config();
        if !cfg.is_configured() {
            return;
        }
        let Some(sess) = self.auth.current_session() else {
            return;
        };
        if sess.must_change_password {
            return;
        }

        let mut active_sig: Option<Arc<SignalClientHandle>> = None;
        let mut spawned = false;
        {
            let mut sig_guard = self.signal.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = sig_guard.as_ref() {
                let st = existing.status();
                if st.enabled
                    && st.server_host == cfg.server_host
                    && st.signal_port == cfg.signal_port
                    && st.relay_port == cfg.relay_port
                    && matches!(
                        st.state,
                        ServerConnectionState::Connected | ServerConnectionState::Connecting
                    )
                {
                    active_sig = Some(Arc::clone(existing));
                }
            }

            if active_sig.is_none() {
                if let Some(old) = sig_guard.take() {
                    old.request_stop();
                }

                let preferred: Vec<SocketAddr> = cfg
                    .signal_addr()
                    .and_then(|s| s.parse::<SocketAddr>().ok())
                    .into_iter()
                    .collect();
                let lan_addrs = collect_signal_lan_addrs(&preferred);

                // Clone an Arc-backed token provider that queries the singleton runtime.
                let token_provider: TokenProvider = Arc::new(|| {
                    let rt = global_runtime().ok_or_else(|| "runtime uninitialized".to_string())?;
                    rt.auth
                        .ensure_valid_access_token()
                        .map_err(|e| e.to_string())
                });
                let token_refresher: TokenRefresher = Arc::new(|failed_token: &str| {
                    let rt = global_runtime().ok_or_else(|| "runtime uninitialized".to_string())?;
                    rt.auth
                        .refresh_after_unauthorized(failed_token)
                        .map_err(|e| e.to_string())
                });

                let opts =
                    self.build_signal_client_options(Some(token_provider), Some(token_refresher));

                let events_tx = Arc::clone(&self.signal_events);
                let snap_store = Arc::clone(&self.signal_snapshot);
                let dirty_flag = Arc::clone(&self.signal_dirty);
                let handle = Arc::new(SignalClientHandle::spawn_with_options(
                    cfg,
                    self.device_name(),
                    lan_addrs,
                    opts,
                    move |snapshot| {
                        *snap_store.lock().unwrap_or_else(|e| e.into_inner()) = snapshot.clone();
                        dirty_flag.store(true, Ordering::Release);
                        if snapshot.state == ServerConnectionState::Connected {
                            if let Some(ref did) = snapshot.device_id {
                                let did_bg = did.clone();
                                let _ = std::thread::Builder::new()
                                    .name("rc-cert-ensure".to_string())
                                    .spawn(move || {
                                        if let Some(rt) = global_runtime() {
                                            let _ = rt.auth.ensure_device_cert(&did_bg);
                                        }
                                    });
                            }
                        }
                        let mut q = events_tx.lock().unwrap_or_else(|e| e.into_inner());
                        if q.len() >= 128 {
                            q.pop_front();
                        }
                        q.push_back(SignalUiEvent::Status(snapshot));
                    },
                ));
                *sig_guard = Some(Arc::clone(&handle));
                active_sig = Some(handle);
                spawned = true;
            }
        }
        if spawned {
            self.signal_dirty.store(true, Ordering::Release);
        }
        if active_sig.is_some() {
            self.sync_host_signal_client(active_sig);
        }
    }

    pub fn stop_signal_and_session(&self) {
        self.stop_host();
        self.disconnect_session(false);
        let old = self.signal.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(old) = old {
            old.request_stop();
        }
        *self
            .signal_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = ServerConfig::default().disabled_snapshot();
        self.signal_dirty.store(true, Ordering::Release);
        self.sync_lan_device_id(None);
        self.sync_host_signal_client(None);
    }

    pub(super) fn pump_incoming_relay(&self) {
        let mut incoming_list = Vec::new();
        {
            let sig_guard = self.signal.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(sig) = sig_guard.as_ref() {
                while let Some(inc) = sig.try_recv_incoming() {
                    incoming_list.push(inc);
                }
            }
        }
        if incoming_list.is_empty() {
            return;
        }
        let host_guard = self.host.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(host) = host_guard.handle.as_ref() {
            for inc in incoming_list {
                host.offer_relay_incoming(inc);
            }
        } else {
            drop(host_guard);
            for inc in incoming_list {
                let _ = std::thread::Builder::new()
                    .name("rc-relay-reject".to_string())
                    .spawn(move || {
                        rc_client_core::relay_transport::reject_relay_incoming_fast(inc, None);
                    });
            }
        }
    }

    pub fn poll_signal_events(&self) -> Option<Value> {
        self.pump_incoming_relay();
        let mut out = Vec::new();
        {
            let mut q = self.signal_events.lock().unwrap_or_else(|e| e.into_inner());
            while let Some(ev) = q.pop_front() {
                out.push(ev);
            }
        }
        let wol_capable_map = {
            let sig_guard = self.signal.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(sig) = sig_guard.as_ref() {
                while let Some(dev) = sig.try_recv_device_status() {
                    out.push(SignalUiEvent::DeviceStatus(dev));
                }
                while let Some(wol) = sig.try_recv_device_wol_status() {
                    out.push(SignalUiEvent::DeviceWolStatus(wol));
                }
                if let Some(kicked) = sig.try_recv_kicked_reason() {
                    out.push(SignalUiEvent::Kicked { reason: kicked });
                }
                Some(sig.device_wol_capable_snapshot())
            } else {
                None
            }
        };

        let cur_session = self.auth.current_session();
        let cur_refresh = cur_session
            .as_ref()
            .map(|s| s.refresh_token.as_str())
            .unwrap_or("");
        let refresh_changed = {
            let mut last_ref = self
                .last_reported_refresh
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if last_ref.as_str() != cur_refresh {
                *last_ref = cur_refresh.to_string();
                true
            } else {
                false
            }
        };

        let dirty = self.signal_dirty.swap(false, Ordering::AcqRel);
        if !dirty && out.is_empty() && !refresh_changed {
            return None;
        }

        let snapshot = self
            .signal_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if snapshot.device_id.is_some() {
            self.sync_lan_device_id(snapshot.device_id.clone());
        }
        let session_tokens = cur_session.map(|s| {
            json!({
                "access_token": s.access_token,
                "refresh_token": s.refresh_token,
                "access_expires_at_unix_sec": s.access_expires_at_unix_sec,
                "user": {
                    "id": s.user_id,
                    "email": s.email,
                    "display_name": s.display_name,
                    "role": s.role,
                    "must_change_password": s.must_change_password,
                }
            })
        });
        Some(json!({
            "snapshot": snapshot,
            "events": out,
            "sessionTokens": session_tokens,
            "wolCapableMap": wol_capable_map,
        }))
    }

    pub(super) fn build_mtls_bundle(
        &self,
        expected_peer_device_id: Option<String>,
        expected_peer_user_id: Option<String>,
    ) -> Option<SessionMtlsBundle> {
        let cfg = self.auth.server_config();
        let ca_cert_pem = cfg.ca_cert_pem?;
        let current_uid = self.auth.current_session()?.user_id;
        let (cert_pem, meta) = self.cert_mgr.load_device_cert()?;
        if !meta.user_id.eq_ignore_ascii_case(current_uid.trim()) {
            return None;
        }
        let key_pem = self.cert_mgr.tls_key_pem().ok()?;
        Some(SessionMtlsBundle {
            ca_cert_pem,
            cert_pem,
            key_pem,
            local_user_id: meta.user_id,
            expected_peer_device_id,
            expected_peer_user_id,
        })
    }

    pub fn upnp_status_payload(&self) -> Value {
        let enabled = self.upnp_enabled.load(Ordering::Acquire);
        let status = if !enabled {
            UpnpStatus::Disabled
        } else {
            let sig_guard = self.signal.lock().unwrap_or_else(|e| e.into_inner());
            match sig_guard.as_ref() {
                Some(sig) => sig.upnp_status(),
                None => UpnpStatus::Unavailable {
                    reason: "信令服务器未连接".to_string(),
                },
            }
        };
        json!({
            "enabled": enabled,
            "status": status,
        })
    }

    pub fn set_upnp_enabled(&self, enabled: bool) -> Value {
        self.upnp_enabled.store(enabled, Ordering::Release);
        if let Some(sig) = self
            .signal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            sig.set_upnp_enabled(enabled);
        }
        self.upnp_status_payload()
    }

    pub fn set_proxy_config(&self, cfg: ProxyConfig) -> Result<Value, UiError> {
        cfg.validate()
            .map_err(|e| e.to_ui_error(ErrorPlatform::Android))?;
        set_global_proxy_config(cfg.clone());
        if let Some(sig) = self
            .signal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            sig.set_proxy_config(Some(cfg));
        }
        Ok(json!({ "ok": true }))
    }

    pub fn request_wol(&self, device_id: &str) -> Result<Value, UiError> {
        self.ensure_signal_started();
        let sig_clone = {
            let g = self.signal.lock().unwrap_or_else(|e| e.into_inner());
            g.clone()
        };
        let sig = sig_clone.ok_or_else(|| {
            resolve_ui_error(
                codes::SIGNAL_NOT_STARTED,
                ErrorPlatform::Android,
                &[],
                None,
                Some("信令尚未连接，请先登录并等待服务器连接就绪".to_string()),
            )
        })?;
        let ack = sig.request_wol(device_id, Duration::from_secs(10))?;
        serde_json::to_value(ack).map_err(|e| {
            resolve_ui_error(
                codes::VALIDATION_INVALID_JSON,
                ErrorPlatform::Android,
                &[],
                None,
                Some(e.to_string()),
            )
        })
    }
}
