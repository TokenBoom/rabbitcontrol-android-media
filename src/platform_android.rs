//! Registration of Android hardware backends into rabbitcontrol-core hooks.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

use rc_audio::{AudioBackendProvider, AudioCapture, AudioPlayer};
use rc_capture::CaptureBackend;
use rc_client_core::net_iface::{parse_raw_interfaces_json, RawNetworkInterface};
use rc_client_core::platform::{
    ClientPlatformHooks, DeviceHardwareInfo, HardwareRendererOutput, PlatformDisplayMode,
    PreallocatedRenderSurface,
};
use rc_client_core::proxy::{ProxyConfig, ProxyMode, ProxyProtocol};
use rc_decode::Decoder;
use rc_encode::Encoder;
use rc_pipeline::{
    CodecAccelerationEvidence, CodecAttemptPolicy, CodecCapability, CodecEvidenceSnapshot,
    CreatedDecoder, CreatedEncoder, PipelineConfig, PlatformMediaProvider,
};
use rc_render::Renderer;
use rc_session::ClipboardBackend;
use rc_types::{Resolution, Result};

use crate::host_android::{
    self, AndroidCaptureBackend, AndroidInputInjector, AndroidPassthroughEncoder,
};
use crate::ndk_audio::AAudioPlayer;
use crate::ndk_media::{
    current_codec_evidence_snapshot, get_codec_candidates, is_named_hardware,
    prefer_hardware_decode, probed_decode_capabilities, probed_encode_capabilities,
    select_decoder_candidates_for_attempt, supports_hardware_hevc_decoder,
    supports_hardware_hevc_encoder, AndroidSurfaceDecoder, AndroidSurfaceRenderer,
};

/// Maximum raw JPEG size accepted for host wallpaper previews.
///
/// Matches the controller-side wire gate in `rc-client-core/src/session_bridge/display_ctrl.rs`
/// (`data_base64.len() <= 90_000`), which corresponds to `floor(90_000 / 4) * 3 = 67_500` raw bytes.
pub const MAX_WIRE_WALLPAPER_BYTES: usize = 67_500;

static HOST_WALLPAPER_JPEG: OnceLock<RwLock<Option<Vec<u8>>>> = OnceLock::new();

fn host_wallpaper_jpeg() -> &'static RwLock<Option<Vec<u8>>> {
    HOST_WALLPAPER_JPEG.get_or_init(|| RwLock::new(None))
}

fn is_valid_wallpaper_jpeg(bytes: &[u8]) -> bool {
    (4..=MAX_WIRE_WALLPAPER_BYTES).contains(&bytes.len()) && bytes.starts_with(&[0xFF, 0xD8, 0xFF])
}

/// Caches or clears the low-resolution JPEG preview returned by `capture_wallpaper_jpeg`.
///
/// - `None` clears the cache and returns `true`.
/// - `Some(bytes)` validates non-empty JPEG magic and `<= MAX_WIRE_WALLPAPER_BYTES`; invalid
///   inputs return `false` without clobbering any previously cached preview.
pub fn set_host_wallpaper_jpeg(data: Option<Vec<u8>>) -> bool {
    match data {
        None => {
            *host_wallpaper_jpeg()
                .write()
                .unwrap_or_else(|e| e.into_inner()) = None;
            true
        }
        Some(bytes) => {
            if !is_valid_wallpaper_jpeg(&bytes) {
                return false;
            }
            *host_wallpaper_jpeg()
                .write()
                .unwrap_or_else(|e| e.into_inner()) = Some(bytes);
            true
        }
    }
}

/// Returns a clone of the cached Android host preview JPEG, if populated.
pub fn cached_host_wallpaper_jpeg() -> Option<Vec<u8>> {
    host_wallpaper_jpeg()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

#[derive(Default)]
struct ClipboardState {
    change_count: u64,
    outbound_text: Option<String>,
    inbound_queue: VecDeque<String>,
}

static CLIPBOARD_STATE: OnceLock<Mutex<ClipboardState>> = OnceLock::new();

fn clipboard_state() -> &'static Mutex<ClipboardState> {
    CLIPBOARD_STATE.get_or_init(|| Mutex::new(ClipboardState::default()))
}

/// Pushes text from Android's system ClipboardManager into Rust's ClipboardChannel.
pub fn push_local_clipboard_text(text: String) {
    let mut state = clipboard_state().lock().unwrap_or_else(|e| e.into_inner());
    state.outbound_text = Some(text);
    state.change_count = state.change_count.wrapping_add(1);
}

/// Pushes silent IME committed text (e.g. Chinese/Emoji phrase) into the remote clipboard channel
/// without touching Android's system clipboard.
pub fn push_silent_ime_text(text: String) {
    let mut state = clipboard_state().lock().unwrap_or_else(|e| e.into_inner());
    state.outbound_text = Some(text);
    state.change_count = state.change_count.wrapping_add(1);
}

/// Drains text received from the remote host so Android can write it to system ClipboardManager.
pub fn drain_inbound_clipboard_texts() -> Vec<String> {
    let mut state = clipboard_state().lock().unwrap_or_else(|e| e.into_inner());
    state.inbound_queue.drain(..).collect()
}

struct AndroidClipboardBackend;

impl ClipboardBackend for AndroidClipboardBackend {
    fn change_count(&mut self) -> Result<u64> {
        Ok(clipboard_state()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .change_count)
    }

    fn read_text(&mut self) -> Result<Option<String>> {
        Ok(clipboard_state()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .outbound_text
            .clone())
    }

    fn write_text(&mut self, text: &str) -> Result<()> {
        let mut state = clipboard_state().lock().unwrap_or_else(|e| e.into_inner());
        state.outbound_text = Some(text.to_string());
        if state.inbound_queue.len() >= 16 {
            state.inbound_queue.pop_front();
        }
        state.inbound_queue.push_back(text.to_string());
        Ok(())
    }
}

struct AndroidMediaProvider;

impl PlatformMediaProvider for AndroidMediaProvider {
    fn host_clock_us(&self) -> Option<u64> {
        Some(host_android::host_clock_us())
    }

    // `supports_hevc()` gates host-side HEVC encoding in `host_bridge.rs`. Return `true` only when
    // the APK explicitly reported a hardware HEVC encoder candidate (`encoder: true && hardware: true`);
    // older decoder-only APKs automatically stay H.264-only.
    fn supports_hevc(&self) -> bool {
        supports_hardware_hevc_encoder()
    }

    fn supports_hevc_encode(&self) -> bool {
        supports_hardware_hevc_encoder()
    }

    fn supports_hevc_decode(&self) -> bool {
        supports_hardware_hevc_decoder()
    }

    fn encode_capabilities(&self) -> Vec<CodecCapability> {
        probed_encode_capabilities()
    }

    fn decode_capabilities(&self) -> Vec<CodecCapability> {
        probed_decode_capabilities()
    }

    fn codec_evidence_snapshot(&self) -> CodecEvidenceSnapshot {
        current_codec_evidence_snapshot()
    }

    fn codec_evidence_snapshot_with_caps(
        &self,
        _encode_caps: &[CodecCapability],
        _decode_caps: &[CodecCapability],
    ) -> CodecEvidenceSnapshot {
        current_codec_evidence_snapshot()
    }

    fn create_capture(
        &self,
        cfg: &PipelineConfig,
    ) -> Result<(Box<dyn CaptureBackend>, &'static str)> {
        if !host_codec_supported(cfg.codec) {
            return Err(rc_types::Error::InvalidConfig(format!(
                "Android HostScreenEncoder does not support requested codec {}",
                cfg.codec.as_str()
            )));
        }
        let cap = AndroidCaptureBackend::new(cfg);
        Ok((Box::new(cap), "mediaprojection"))
    }

    fn create_encoder(&self, cfg: &PipelineConfig) -> Result<(Box<dyn Encoder>, &'static str)> {
        let created = self.create_encoder_for_attempt(cfg, &CodecAttemptPolicy::auto(false))?;
        Ok((created.encoder, created.label))
    }

    fn create_encoder_for_attempt(
        &self,
        cfg: &PipelineConfig,
        policy: &CodecAttemptPolicy,
    ) -> Result<CreatedEncoder> {
        if !host_codec_supported(cfg.codec) {
            return Err(rc_types::Error::Encoder(format!(
                "Android HostScreenEncoder does not support requested codec {}",
                cfg.codec.as_str()
            )));
        }
        #[cfg(target_os = "android")]
        if crate::host_encoder::surface::is_native_host_encoder_enabled() {
            match crate::host_encoder::ndk::AndroidNdkHostEncoder::open_with_policy(
                cfg,
                policy.require_hardware,
            ) {
                Ok(enc) => {
                    let acceleration = enc.acceleration();
                    return Ok(CreatedEncoder {
                        encoder: Box::new(enc),
                        label: "mediacodec-ndk-enc",
                        acceleration,
                    });
                }
                Err(err) => {
                    // HEVC NDK failure or strict hardware policy returns Err immediately so
                    // `host_bridge` falls back cleanly instead of silently downgrading.
                    if cfg.codec != rc_encode::Codec::H264 || policy.require_hardware {
                        return Err(err);
                    }
                    // For H.264 on severely broken ROMs where every NDK tier fails, fall back
                    // smoothly to Kotlin passthrough instead of letting `pipeline_factory`
                    // degrade to a fake color-bar test pattern.
                    if rc_client_core::debug_log::is_debug_log_enabled() {
                        rc_client_core::debug_log::log_host_event(&format!(
                            "ndk_host_enc h264 open failed, falling back to kotlin passthrough: {err}"
                        ));
                    }
                    let even_w =
                        crate::host_encoder::config::align_even_dimension(cfg.resolution.width);
                    let even_h =
                        crate::host_encoder::config::align_even_dimension(cfg.resolution.height);
                    crate::host_encoder::surface::record_host_encoder_started(
                        "kotlin_passthrough_fallback",
                        cfg.codec.as_str(),
                        "mediacodec-enc",
                        "kotlin",
                        even_w,
                        even_h,
                        cfg.fps.clamp(10, 120),
                        0,
                        cfg.bitrate_bps,
                    );
                    return Ok(CreatedEncoder {
                        encoder: Box::new(AndroidPassthroughEncoder::new(cfg.codec)),
                        label: "mediacodec-enc",
                        acceleration: passthrough_encoder_acceleration(cfg.codec),
                    });
                }
            }
        }
        let acceleration = passthrough_encoder_acceleration(cfg.codec);
        if policy.require_hardware && acceleration == CodecAccelerationEvidence::Software {
            return Err(rc_types::Error::Encoder(format!(
                "hardware encoder required for {}, but only software Android encoder candidates exist",
                cfg.codec.as_str()
            )));
        }
        let even_w = crate::host_encoder::config::align_even_dimension(cfg.resolution.width);
        let even_h = crate::host_encoder::config::align_even_dimension(cfg.resolution.height);
        crate::host_encoder::surface::record_host_encoder_started(
            "kotlin_passthrough",
            cfg.codec.as_str(),
            "mediacodec-enc",
            "kotlin",
            even_w,
            even_h,
            cfg.fps.clamp(10, 120),
            0,
            cfg.bitrate_bps,
        );
        Ok(CreatedEncoder {
            encoder: Box::new(AndroidPassthroughEncoder::new(cfg.codec)),
            label: "mediacodec-enc",
            acceleration,
        })
    }

    fn create_decoder(&self, cfg: &PipelineConfig) -> Result<(Box<dyn Decoder>, &'static str)> {
        let created = self.create_decoder_for_attempt(cfg, &CodecAttemptPolicy::auto(false))?;
        Ok((created.decoder, created.label))
    }

    fn create_decoder_for_attempt(
        &self,
        cfg: &PipelineConfig,
        policy: &CodecAttemptPolicy,
    ) -> Result<CreatedDecoder> {
        let prefer_hw = cfg.prefer_hardware && prefer_hardware_decode();
        let all = get_codec_candidates();
        let candidates = select_decoder_candidates_for_attempt(
            cfg.codec,
            &all,
            prefer_hw,
            policy.require_hardware,
        );
        let has_any_decoder_probe = all.iter().any(|c| !c.encoder);
        if policy.require_hardware && candidates.is_empty() {
            return Err(rc_types::Error::Decoder(format!(
                "hardware decoder required for {}, but no Android hardware MediaCodec candidate is available",
                cfg.codec.as_str()
            )));
        }
        if !policy.require_hardware && has_any_decoder_probe && candidates.is_empty() {
            return Err(rc_types::Error::Decoder(format!(
                "no Android MediaCodec decoder candidate available for {}",
                cfg.codec.as_str()
            )));
        }
        let acceleration = if let Some(first) = candidates.first() {
            if is_named_hardware(first) {
                CodecAccelerationEvidence::DeclaredHardware
            } else {
                CodecAccelerationEvidence::Software
            }
        } else {
            CodecAccelerationEvidence::Unverified
        };
        let dec = AndroidSurfaceDecoder::new_with_policy(
            cfg.resolution.width,
            cfg.resolution.height,
            cfg.codec,
            policy.require_hardware,
        );
        Ok(CreatedDecoder {
            decoder: Box::new(dec),
            label: "mediacodec",
            acceleration,
        })
    }

    fn create_renderer(&self, _cfg: &PipelineConfig) -> Result<(Box<dyn Renderer>, &'static str)> {
        Ok((Box::new(AndroidSurfaceRenderer), "surfaceview"))
    }

    fn supports_host_clock_wrap(&self) -> bool {
        true
    }

    fn supports_client_clock_wrap(&self) -> bool {
        true
    }

    fn hardware_cache_fingerprint(&self) -> Option<(String, String)> {
        DEVICE_HARDWARE_INFO
            .get()
            .and_then(hardware_cache_fingerprint_from_info)
    }
}

fn hardware_cache_fingerprint_from_info(info: &DeviceHardwareInfo) -> Option<(String, String)> {
    let gpu = info.gpu_model.trim();
    let cpu = info.cpu_model.trim();
    let os = info.os_version.trim();
    if os.is_empty() {
        return None;
    }
    let device_part = match (!gpu.is_empty(), !cpu.is_empty()) {
        (true, true) => format!("{gpu}|{cpu}"),
        (true, false) => gpu.to_string(),
        (false, true) => cpu.to_string(),
        (false, false) => return None,
    };
    Some((device_part, os.to_string()))
}

struct AndroidPlatformHooks;

static DEVICE_HARDWARE_INFO: OnceLock<DeviceHardwareInfo> = OnceLock::new();

pub fn set_device_hardware_info(info: DeviceHardwareInfo) {
    let _ = DEVICE_HARDWARE_INFO.set(info.sanitized());
}

impl ClientPlatformHooks for AndroidPlatformHooks {
    fn main_display_logical_resolution(&self) -> Option<Resolution> {
        Some(host_android::current_screen_resolution())
    }

    fn main_display_backing_resolution(&self) -> Option<Resolution> {
        Some(host_android::current_screen_resolution())
    }

    fn list_main_display_modes(&self) -> Vec<PlatformDisplayMode> {
        let res = host_android::current_screen_resolution();
        let mut modes = vec![PlatformDisplayMode {
            width: res.width,
            height: res.height,
            is_hidpi: true,
        }];
        if res.width > 800 {
            let scaled_w = 720u32;
            let scaled_h = (((u64::from(res.height) * u64::from(scaled_w)) / u64::from(res.width))
                as u32)
                .max(2)
                & !1;
            modes.push(PlatformDisplayMode {
                width: scaled_w,
                height: scaled_h,
                is_hidpi: false,
            });
        }
        modes
    }

    fn lock_screen_now(&self) -> bool {
        host_android::push_lock_screen();
        true
    }

    fn create_main_display_injector(&self) -> Option<Box<dyn rc_input::InputInjector>> {
        Some(Box::new(AndroidInputInjector))
    }

    fn create_hardware_renderer(
        &self,
        _width: u32,
        _height: u32,
        _session_start: Instant,
        _preallocated: Option<&PreallocatedRenderSurface>,
    ) -> std::result::Result<HardwareRendererOutput, String> {
        Ok(HardwareRendererOutput {
            renderer: Box::new(AndroidSurfaceRenderer),
            layer_addr: 0,
            label: "surfaceview",
        })
    }

    fn resolve_system_proxy(&self) -> Option<ProxyConfig> {
        read_android_proxy_via_jni()
    }

    fn device_hardware_info(&self) -> DeviceHardwareInfo {
        DEVICE_HARDWARE_INFO.get().cloned().unwrap_or_default()
    }

    // Served from the JPEG preview cached by Kotlin's `HostWallpaperCapture` (system wallpaper,
    // disk cache, or MediaProjection first-frame fallback). Note: on Android 13+ cold starts with
    // no disk cache, if a controller connects before `onMediaProjectionReady` finishes capturing
    // its first preview (400-900ms), this single-shot hook returns `None` for that first connect
    // and succeeds on subsequent reconnects/sessions.
    fn capture_wallpaper_jpeg(&self, _max_width: u32, _max_height: u32) -> Option<Vec<u8>> {
        cached_host_wallpaper_jpeg()
    }
}

fn host_codec_supported(codec: rc_encode::Codec) -> bool {
    match codec {
        rc_encode::Codec::H264 => true,
        rc_encode::Codec::Hevc => supports_hardware_hevc_encoder(),
        rc_encode::Codec::Av1 => false,
    }
}

fn passthrough_encoder_acceleration(codec: rc_encode::Codec) -> CodecAccelerationEvidence {
    let all = get_codec_candidates();
    let has_hw = all.iter().any(|c| {
        c.encoder && is_named_hardware(c) && rc_encode::Codec::parse_lossy(&c.codec) == Some(codec)
    });
    if has_hw {
        return CodecAccelerationEvidence::DeclaredHardware;
    }
    let has_sw = all.iter().any(|c| {
        c.encoder && !is_named_hardware(c) && rc_encode::Codec::parse_lossy(&c.codec) == Some(codec)
    });
    if has_sw {
        CodecAccelerationEvidence::Software
    } else {
        CodecAccelerationEvidence::Unverified
    }
}

struct AndroidAudioProvider;

impl AudioBackendProvider for AndroidAudioProvider {
    fn create_system_audio_capture(&self) -> std::result::Result<Box<dyn AudioCapture>, String> {
        Err("audio capture is not supported on Android controller".to_string())
    }

    fn create_audio_player(
        &self,
        sample_rate: u32,
        channels: u8,
    ) -> std::result::Result<Box<dyn AudioPlayer>, String> {
        let player = AAudioPlayer::open(sample_rate, channels)?;
        Ok(Box::new(player))
    }
}

static REGISTERED: OnceLock<()> = OnceLock::new();
static JAVA_VM: OnceLock<jni::JavaVM> = OnceLock::new();

pub(crate) fn cache_java_vm(env: &jni::JNIEnv) {
    if JAVA_VM.get().is_none() {
        if let Ok(vm) = env.get_java_vm() {
            let _ = JAVA_VM.set(vm);
        }
    }
}

#[cfg(target_os = "android")]
pub(crate) fn set_cached_java_vm(vm: jni::JavaVM) {
    let _ = JAVA_VM.set(vm);
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn parse_proxy_port(raw: Option<String>, default_port: u16) -> Option<u16> {
    let Some(s) = raw else {
        return Some(default_port);
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Some(default_port);
    }
    let port: i32 = trimmed.parse().ok()?;
    if (1..=65_535).contains(&port) {
        Some(port as u16)
    } else {
        None
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn normalize_proxy_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let unbracketed = if let Some(inner) = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    {
        inner.trim()
    } else {
        trimmed
    };
    if unbracketed.is_empty() {
        None
    } else {
        Some(unbracketed.to_string())
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn parse_android_proxy_properties<F>(mut get_prop: F) -> Option<ProxyConfig>
where
    F: FnMut(&str) -> Option<String>,
{
    const CANDIDATES: [(&str, &str, ProxyProtocol, u16); 3] = [
        (
            "https.proxyHost",
            "https.proxyPort",
            ProxyProtocol::Http,
            8080,
        ),
        (
            "http.proxyHost",
            "http.proxyPort",
            ProxyProtocol::Http,
            8080,
        ),
        (
            "socksProxyHost",
            "socksProxyPort",
            ProxyProtocol::Socks5,
            1080,
        ),
    ];

    for (host_key, port_key, protocol, default_port) in CANDIDATES {
        let Some(raw_host) = get_prop(host_key) else {
            continue;
        };
        let Some(host) = normalize_proxy_host(&raw_host) else {
            continue;
        };
        let Some(port) = parse_proxy_port(get_prop(port_key), default_port) else {
            continue;
        };
        let cfg = ProxyConfig {
            mode: ProxyMode::Manual,
            protocol: Some(protocol),
            host,
            port,
            username: None,
            password: None,
        };
        if cfg.validate().is_ok() {
            return Some(cfg);
        }
    }
    None
}

#[cfg(target_os = "android")]
fn read_java_system_property<'local>(
    env: &mut jni::JNIEnv<'local>,
    system_cls: &jni::objects::JClass<'local>,
    key: &str,
) -> Option<String> {
    use jni::objects::{JString, JValue};

    let jkey = match env.new_string(key) {
        Ok(s) => s,
        Err(_) => {
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
            }
            return None;
        }
    };
    let res = env.call_static_method(
        system_cls,
        "getProperty",
        "(Ljava/lang/String;)Ljava/lang/String;",
        &[JValue::Object(&jkey)],
    );
    let val = match res {
        Ok(v) => v,
        Err(_) => {
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
            }
            return None;
        }
    };
    let obj = val.l().ok()?;
    if obj.is_null() {
        return None;
    }
    let jstr = JString::from(obj);
    let out = env.get_string(&jstr).ok().map(String::from);
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
    out
}

#[cfg(target_os = "android")]
fn read_android_proxy_via_jni() -> Option<ProxyConfig> {
    let vm = JAVA_VM.get()?;
    let mut env = vm.attach_current_thread().ok()?;
    env.with_local_frame(16, |env| -> jni::errors::Result<Option<ProxyConfig>> {
        let system_cls = match env.find_class("java/lang/System") {
            Ok(cls) => cls,
            Err(_) => {
                if env.exception_check().unwrap_or(false) {
                    let _ = env.exception_clear();
                }
                return Ok(None);
            }
        };
        Ok(parse_android_proxy_properties(|key| {
            read_java_system_property(env, &system_cls, key)
        }))
    })
    .ok()
    .flatten()
}

#[cfg(not(target_os = "android"))]
fn read_android_proxy_via_jni() -> Option<ProxyConfig> {
    let _ = JAVA_VM.get();
    None
}

static PUSHED_NET_IFACES: OnceLock<RwLock<Option<Vec<RawNetworkInterface>>>> = OnceLock::new();

fn pushed_net_ifaces() -> &'static RwLock<Option<Vec<RawNetworkInterface>>> {
    PUSHED_NET_IFACES.get_or_init(|| RwLock::new(None))
}

fn merge_optional_ula_ipv6s_into_json(json: &str) -> std::result::Result<String, String> {
    let mut value: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("invalid network interfaces json: {e}"))?;
    let Some(items) = value.as_array_mut() else {
        return Ok(json.to_string());
    };
    let mut mutated = false;
    for item in items {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        let mut extracted: Vec<serde_json::Value> = Vec::new();
        for key in ["ulaIpv6s", "ula_ipv6s"] {
            if let Some(arr) = obj.get(key).and_then(serde_json::Value::as_array) {
                for entry in arr {
                    if let Some(s) = entry.as_str() {
                        extracted.push(serde_json::Value::String(s.to_string()));
                    }
                }
            }
        }
        if extracted.is_empty() {
            continue;
        }
        match obj.get_mut("globalIpv6s") {
            Some(serde_json::Value::Array(arr)) => {
                arr.extend(extracted);
                mutated = true;
            }
            Some(slot @ serde_json::Value::Null) => {
                *slot = serde_json::Value::Array(extracted);
                mutated = true;
            }
            None => {
                obj.insert(
                    "globalIpv6s".to_string(),
                    serde_json::Value::Array(extracted),
                );
                mutated = true;
            }
            // Leave non-array, non-null `globalIpv6s` intact so core rejects invalid JSON schema.
            Some(_) => {}
        }
    }
    if !mutated {
        return Ok(json.to_string());
    }
    serde_json::to_string(&value).map_err(|e| format!("invalid network interfaces json: {e}"))
}

pub fn parse_network_interfaces_json(
    json: &str,
) -> std::result::Result<Vec<RawNetworkInterface>, String> {
    let normalized = merge_optional_ula_ipv6s_into_json(json)?;
    parse_raw_interfaces_json(&normalized)
}

pub fn register_android_interface_discoverer() -> bool {
    rc_client_core::platform::register_interface_discoverer(Arc::new(|| {
        pushed_net_ifaces()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_default()
    }))
}

pub fn set_network_interfaces_snapshot_json(json: &str) -> std::result::Result<usize, String> {
    let parsed = parse_network_interfaces_json(json)?;
    let count = parsed.len();
    {
        let mut guard = pushed_net_ifaces()
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(parsed);
    }
    let _ = register_android_interface_discoverer();
    Ok(count)
}

pub fn clear_network_interfaces_snapshot() {
    let mut guard = pushed_net_ifaces()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    *guard = None;
}

pub fn register_android_hooks() {
    REGISTERED.get_or_init(|| {
        let _ = rc_pipeline::register_platform_provider(Arc::new(AndroidMediaProvider));
        let _ = rc_client_core::platform::register_platform_hooks(Arc::new(AndroidPlatformHooks));
        let _ = register_android_interface_discoverer();
        let _ = rc_audio::register_audio_provider(Arc::new(AndroidAudioProvider));
        let _ = rc_session::register_clipboard_provider(Arc::new(|| {
            Ok(Box::new(AndroidClipboardBackend))
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ndk_media::{set_codec_candidates, CodecCandidate};
    use rc_encode::Codec;

    #[test]
    fn android_hardware_info_is_available_to_core() {
        let _global = crate::runtime::GLOBAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert_eq!(AndroidMediaProvider.hardware_cache_fingerprint(), None);

        set_device_hardware_info(DeviceHardwareInfo {
            cpu_model: "  Qualcomm SM8650  ".into(),
            total_memory_mb: 16384,
            os_version: "Android 15 (API 35)".into(),
            gpu_model: "Adreno (TM) 750".into(),
            ..DeviceHardwareInfo::default()
        });
        register_android_hooks();

        let reported = rc_client_core::platform::device_hardware_info();
        assert_eq!(reported.cpu_model, "Qualcomm SM8650");
        assert_eq!(reported.total_memory_mb, 16384);
        assert_eq!(reported.os_version, "Android 15 (API 35)");
        assert_eq!(reported.gpu_model, "Adreno (TM) 750");
        assert!(reported.mac_address.is_empty());
        assert_eq!(
            rc_pipeline::platform_hardware_cache_fingerprint(),
            Some((
                "Adreno (TM) 750|Qualcomm SM8650".to_string(),
                "Android 15 (API 35)".to_string(),
            ))
        );
    }

    #[test]
    fn host_encode_is_h264_only_while_client_decode_advertises_hevc_and_av1() {
        let _guard = crate::ndk_media::media_test_lock();
        let _queue_guard = crate::host_android::host_queue_test_lock();
        let prev_cands = crate::ndk_media::get_codec_candidates();
        let prev_pref = crate::ndk_media::prefer_hardware_decode();
        crate::ndk_media::set_prefer_hardware_decode(true);
        set_codec_candidates(vec![
            CodecCandidate {
                codec: "av1".to_string(),
                name: "c2.qti.av1.decoder.low_latency".to_string(),
                hardware: true,
                low_latency: true,
                max_width: 4096,
                max_height: 2176,
                encoder: false,
                supports_vbr: true,
                supports_cbr: true,
            },
            CodecCandidate {
                codec: "hevc".to_string(),
                name: "c2.qti.hevc.decoder.low_latency".to_string(),
                hardware: true,
                low_latency: true,
                max_width: 4096,
                max_height: 2176,
                encoder: false,
                supports_vbr: true,
                supports_cbr: true,
            },
            CodecCandidate {
                codec: "h264".to_string(),
                name: "c2.qti.avc.decoder.low_latency".to_string(),
                hardware: true,
                low_latency: true,
                max_width: 4096,
                max_height: 2176,
                encoder: false,
                supports_vbr: true,
                supports_cbr: true,
            },
        ]);

        let provider = AndroidMediaProvider;
        assert!(!provider.supports_hevc());
        let enc_caps = provider.encode_capabilities();
        assert_eq!(enc_caps.len(), 1);
        assert_eq!(enc_caps[0].codec, Codec::H264);

        let mut cfg = PipelineConfig {
            codec: Codec::H264,
            ..Default::default()
        };
        assert!(provider.create_encoder(&cfg).is_ok());
        assert!(provider.create_capture(&cfg).is_ok());

        cfg.codec = Codec::Hevc;
        assert!(provider.create_encoder(&cfg).is_err());
        assert!(provider.create_capture(&cfg).is_err());

        cfg.codec = Codec::Av1;
        assert!(provider.create_encoder(&cfg).is_err());
        assert!(provider.create_capture(&cfg).is_err());

        let dec_codecs: Vec<Codec> = provider
            .decode_capabilities()
            .into_iter()
            .map(|c| c.codec)
            .collect();
        assert!(dec_codecs.contains(&Codec::Av1));
        assert!(dec_codecs.contains(&Codec::Hevc));
        assert!(dec_codecs.contains(&Codec::H264));

        crate::ndk_media::set_prefer_hardware_decode(prev_pref);
        set_codec_candidates(prev_cands);
    }

    #[test]
    fn host_encode_enables_hevc_when_hw_encoder_present_and_rejects_av1_and_sw_hevc() {
        let _guard = crate::ndk_media::media_test_lock();
        let _queue_guard = crate::host_android::host_queue_test_lock();
        let prev_cands = crate::ndk_media::get_codec_candidates();

        // Software HEVC encoder only -> stays H.264-only
        set_codec_candidates(vec![CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.android.hevc.encoder".to_string(),
            hardware: false,
            low_latency: false,
            max_width: 3840,
            max_height: 2160,
            encoder: true,
            supports_vbr: true,
            supports_cbr: true,
        }]);
        let provider = AndroidMediaProvider;
        assert!(!provider.supports_hevc());
        assert_eq!(provider.encode_capabilities().len(), 1);
        assert_eq!(provider.encode_capabilities()[0].codec, Codec::H264);

        // Hardware HEVC + AV1 + H.264 encoders -> enables HEVC + H.264, rejects AV1
        set_codec_candidates(vec![
            CodecCandidate {
                codec: "av1".to_string(),
                name: "c2.qti.av1.encoder".to_string(),
                hardware: true,
                low_latency: true,
                max_width: 3840,
                max_height: 2160,
                encoder: true,
                supports_vbr: true,
                supports_cbr: true,
            },
            CodecCandidate {
                codec: "hevc".to_string(),
                name: "c2.qti.hevc.encoder".to_string(),
                hardware: true,
                low_latency: false,
                max_width: 4096,
                max_height: 2176,
                encoder: true,
                supports_vbr: true,
                supports_cbr: true,
            },
            CodecCandidate {
                codec: "h264".to_string(),
                name: "c2.qti.avc.encoder".to_string(),
                hardware: true,
                low_latency: false,
                max_width: 3840,
                max_height: 2160,
                encoder: true,
                supports_vbr: true,
                supports_cbr: true,
            },
        ]);
        assert!(provider.supports_hevc());
        let enc_caps = provider.encode_capabilities();
        assert!(enc_caps
            .iter()
            .any(|c| c.codec == Codec::Hevc && c.hardware));
        assert!(enc_caps
            .iter()
            .any(|c| c.codec == Codec::H264 && c.hardware));
        assert!(!enc_caps.iter().any(|c| c.codec == Codec::Av1));

        let hevc_cfg = PipelineConfig {
            codec: Codec::Hevc,
            ..Default::default()
        };
        let (enc, label) = provider.create_encoder(&hevc_cfg).expect("hevc encoder ok");
        assert_eq!(label, "mediacodec-enc");
        assert_eq!(enc.capabilities().codec, Codec::Hevc);
        assert_eq!(enc.capabilities().profiles, &[1]);
        assert!(provider.create_capture(&hevc_cfg).is_ok());

        let av1_cfg = PipelineConfig {
            codec: Codec::Av1,
            ..Default::default()
        };
        assert!(provider.create_encoder(&av1_cfg).is_err());
        assert!(provider.create_capture(&av1_cfg).is_err());

        set_codec_candidates(prev_cands);
    }

    #[test]
    fn hevc_role_capabilities_distinguish_encode_and_decode() {
        let _global = crate::runtime::GLOBAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _media_guard = crate::ndk_media::media_test_lock();

        struct RestoreMediaState {
            prev_cands: Vec<CodecCandidate>,
            prev_pref: bool,
        }
        impl Drop for RestoreMediaState {
            fn drop(&mut self) {
                crate::ndk_media::set_prefer_hardware_decode(self.prev_pref);
                set_codec_candidates(std::mem::take(&mut self.prev_cands));
            }
        }
        let _restore = RestoreMediaState {
            prev_cands: crate::ndk_media::get_codec_candidates(),
            prev_pref: crate::ndk_media::prefer_hardware_decode(),
        };

        register_android_hooks();
        let provider = AndroidMediaProvider;

        let hw_hevc_dec = CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.qti.hevc.decoder.low_latency".to_string(),
            hardware: true,
            low_latency: true,
            max_width: 4096,
            max_height: 2176,
            encoder: false,
            supports_vbr: true,
            supports_cbr: true,
        };
        let hw_hevc_enc = CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.qti.hevc.encoder".to_string(),
            hardware: true,
            low_latency: false,
            max_width: 4096,
            max_height: 2176,
            encoder: true,
            supports_vbr: true,
            supports_cbr: true,
        };
        let sw_hevc_dec = CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.android.hevc.decoder".to_string(),
            hardware: false,
            low_latency: false,
            max_width: 3840,
            max_height: 2160,
            encoder: false,
            supports_vbr: true,
            supports_cbr: true,
        };
        let sw_hevc_enc = CodecCandidate {
            codec: "hevc".to_string(),
            name: "c2.android.hevc.encoder".to_string(),
            hardware: false,
            low_latency: false,
            max_width: 3840,
            max_height: 2160,
            encoder: true,
            supports_vbr: true,
            supports_cbr: true,
        };

        // 1. Decode-only HW HEVC device: decode true (when HW decode preferred), encode false.
        crate::ndk_media::set_prefer_hardware_decode(true);
        set_codec_candidates(vec![hw_hevc_dec.clone()]);
        assert!(!provider.supports_hevc());
        assert!(!provider.supports_hevc_encode());
        assert!(provider.supports_hevc_decode());
        assert!(!rc_pipeline::platform_supports_hevc());
        assert!(!rc_pipeline::platform_supports_hevc_encode());
        assert!(rc_pipeline::platform_supports_hevc_decode());

        // Disabling hardware decode preference turns off HEVC hardware decode capability.
        crate::ndk_media::set_prefer_hardware_decode(false);
        assert!(!provider.supports_hevc_decode());
        assert!(!rc_pipeline::platform_supports_hevc_decode());

        // 2. Encode-only HW HEVC device: encode true, decode false.
        crate::ndk_media::set_prefer_hardware_decode(true);
        set_codec_candidates(vec![hw_hevc_enc.clone()]);
        assert!(provider.supports_hevc());
        assert!(provider.supports_hevc_encode());
        assert!(!provider.supports_hevc_decode());
        assert!(rc_pipeline::platform_supports_hevc());
        assert!(rc_pipeline::platform_supports_hevc_encode());
        assert!(!rc_pipeline::platform_supports_hevc_decode());

        // 3. Software-only HEVC encoder & decoder: both roles stay false.
        set_codec_candidates(vec![sw_hevc_dec, sw_hevc_enc]);
        assert!(!provider.supports_hevc());
        assert!(!provider.supports_hevc_encode());
        assert!(!provider.supports_hevc_decode());
        assert!(!rc_pipeline::platform_supports_hevc_encode());
        assert!(!rc_pipeline::platform_supports_hevc_decode());

        // 4. Both HW HEVC encoder and decoder: both roles true.
        set_codec_candidates(vec![hw_hevc_dec, hw_hevc_enc]);
        assert!(provider.supports_hevc());
        assert!(provider.supports_hevc_encode());
        assert!(provider.supports_hevc_decode());
        assert!(rc_pipeline::platform_supports_hevc_encode());
        assert!(rc_pipeline::platform_supports_hevc_decode());
    }

    #[test]
    fn host_wallpaper_jpeg_validates_wire_limit_and_survives_reset_host_queues() {
        let _guard = crate::ndk_media::media_test_lock();
        let _queue_guard = crate::host_android::host_queue_test_lock();
        assert!(set_host_wallpaper_jpeg(None));
        assert!(AndroidPlatformHooks
            .capture_wallpaper_jpeg(640, 400)
            .is_none());

        // Exact wire limit (67,500 B -> 90,000 base64 chars) is accepted
        let mut max_ok = vec![0x00u8; MAX_WIRE_WALLPAPER_BYTES];
        max_ok[0] = 0xFF;
        max_ok[1] = 0xD8;
        max_ok[2] = 0xFF;
        max_ok[3] = 0xE0;
        assert!(set_host_wallpaper_jpeg(Some(max_ok.clone())));
        assert_eq!(
            AndroidPlatformHooks.capture_wallpaper_jpeg(640, 400),
            Some(max_ok.clone())
        );

        // Oversized (67,501 B), empty, short, and non-JPEG are rejected without clobbering cache
        let mut oversized = vec![0x00u8; MAX_WIRE_WALLPAPER_BYTES + 1];
        oversized[0] = 0xFF;
        oversized[1] = 0xD8;
        oversized[2] = 0xFF;
        assert!(!set_host_wallpaper_jpeg(Some(oversized)));
        assert!(!set_host_wallpaper_jpeg(Some(Vec::new())));
        assert!(!set_host_wallpaper_jpeg(Some(vec![0xFF, 0xD8, 0xFF])));
        assert!(!set_host_wallpaper_jpeg(Some(vec![0x89, b'P', b'N', b'G'])));
        assert_eq!(
            AndroidPlatformHooks.capture_wallpaper_jpeg(640, 400),
            Some(max_ok.clone())
        );

        // `reset_host_queues()` (called by `start_host` after Kotlin `prewarm`) must NOT clear wallpaper
        host_android::reset_host_queues();
        assert_eq!(
            AndroidPlatformHooks.capture_wallpaper_jpeg(640, 400),
            Some(max_ok)
        );

        // Explicit `None` clears the cache
        assert!(set_host_wallpaper_jpeg(None));
        assert!(AndroidPlatformHooks
            .capture_wallpaper_jpeg(640, 400)
            .is_none());
    }

    #[test]
    fn resolve_system_proxy_parses_jvm_properties_and_rejects_invalid_ports() {
        use std::collections::HashMap;

        let map: HashMap<&str, &str> = [
            ("http.proxyHost", "192.168.1.50"),
            ("http.proxyPort", "8888"),
        ]
        .into_iter()
        .collect();
        let cfg = parse_android_proxy_properties(|k| map.get(k).map(|v| (*v).to_string()))
            .expect("http proxy");
        assert_eq!(cfg.mode, ProxyMode::Manual);
        assert_eq!(cfg.protocol, Some(ProxyProtocol::Http));
        assert_eq!(cfg.host, "192.168.1.50");
        assert_eq!(cfg.port, 8888);

        // https takes precedence when present; -1 / 0 ports are rejected cleanly.
        let map2: HashMap<&str, &str> = [
            ("https.proxyHost", "bad.proxy"),
            ("https.proxyPort", "-1"),
            ("http.proxyHost", " "),
            ("socksProxyHost", "[::1]"),
            ("socksProxyPort", "1080"),
        ]
        .into_iter()
        .collect();
        let cfg2 = parse_android_proxy_properties(|k| map2.get(k).map(|v| (*v).to_string()))
            .expect("socks fallback");
        assert_eq!(cfg2.protocol, Some(ProxyProtocol::Socks5));
        assert_eq!(cfg2.host, "::1");
        assert_eq!(cfg2.port, 1080);

        // Non-Android host test returns None cleanly without panicking.
        assert!(AndroidPlatformHooks.resolve_system_proxy().is_none());
    }

    #[test]
    fn android_network_interfaces_snapshot_json_roundtrip() {
        use rc_client_core::net_iface::InterfaceKind;
        let _global = crate::runtime::GLOBAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        struct ClearIfacesGuard;
        impl Drop for ClearIfacesGuard {
            fn drop(&mut self) {
                clear_network_interfaces_snapshot();
            }
        }
        let _clear = ClearIfacesGuard;

        let payload = r#"[
            {"name":"wlan0","index":15,"ipv4s":["/192.168.50.77/24"],"globalIpv6s":null,"kindHint":"physical"},
            {"name":"tun0","index":22,"ipv4s":["100.64.0.9"],"globalIpv6s":["/240e:1234::77"],"kindHint":"overlay_vpn"},
            {"name":"tun1","index":23,"ipv4s":["198.18.0.1"],"kindHint":"physical"}
        ]"#;
        let count = set_network_interfaces_snapshot_json(payload).expect("valid json");
        assert_eq!(count, 3);
        let snap = rc_client_core::net_iface::discover_interfaces();
        assert_eq!(snap.interfaces.len(), 3);
        assert_eq!(snap.interfaces[0].name, "wlan0");
        assert_eq!(snap.interfaces[0].index, Some(15));
        assert_eq!(snap.interfaces[0].kind, InterfaceKind::Physical);
        assert_eq!(snap.interfaces[1].kind, InterfaceKind::OverlayVpn);
        assert_eq!(snap.interfaces[2].kind, InterfaceKind::ProxyFakeTun);

        clear_network_interfaces_snapshot();
        assert!(set_network_interfaces_snapshot_json("not-json").is_err());
    }

    #[test]
    fn hardware_cache_fingerprint_uses_device_and_os_fields_and_skips_incomplete() {
        let full = DeviceHardwareInfo {
            cpu_model: "Snapdragon 8 Gen 3".into(),
            gpu_model: "Adreno (TM) 750".into(),
            os_version: "Android 15 (API 35)".into(),
            ..Default::default()
        };
        assert_eq!(
            hardware_cache_fingerprint_from_info(&full),
            Some((
                "Adreno (TM) 750|Snapdragon 8 Gen 3".to_string(),
                "Android 15 (API 35)".to_string()
            ))
        );

        let gpu_only = DeviceHardwareInfo {
            gpu_model: "Mali-G715".into(),
            os_version: "Android 14 (API 34)".into(),
            ..Default::default()
        };
        assert_eq!(
            hardware_cache_fingerprint_from_info(&gpu_only),
            Some(("Mali-G715".to_string(), "Android 14 (API 34)".to_string()))
        );

        let cpu_only = DeviceHardwareInfo {
            cpu_model: "Dimensity 9300".into(),
            os_version: "Android 15 (API 35)".into(),
            ..Default::default()
        };
        assert_eq!(
            hardware_cache_fingerprint_from_info(&cpu_only),
            Some((
                "Dimensity 9300".to_string(),
                "Android 15 (API 35)".to_string()
            ))
        );

        let padded_cpu_only = DeviceHardwareInfo {
            gpu_model: "  \t ".into(),
            cpu_model: "  Dimensity 9300  ".into(),
            os_version: " Android 15 ".into(),
            ..Default::default()
        };
        assert_eq!(
            hardware_cache_fingerprint_from_info(&padded_cpu_only),
            Some(("Dimensity 9300".to_string(), "Android 15".to_string()))
        );

        let missing_os = DeviceHardwareInfo {
            gpu_model: "Adreno 750".into(),
            os_version: "   ".into(),
            ..Default::default()
        };
        assert_eq!(hardware_cache_fingerprint_from_info(&missing_os), None);

        let missing_hw = DeviceHardwareInfo {
            os_version: "Android 15".into(),
            ..Default::default()
        };
        assert_eq!(hardware_cache_fingerprint_from_info(&missing_hw), None);
    }
}
