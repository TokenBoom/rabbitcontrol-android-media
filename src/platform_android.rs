//! Registration of Android hardware backends into rabbitcontrol-core hooks.

use std::collections::VecDeque;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

use rc_audio::{AudioBackendProvider, AudioCapture, AudioPlayer};
use rc_capture::CaptureBackend;
use rc_client_core::net_iface::{InterfaceKind, RawNetworkInterface};
use rc_client_core::platform::{
    ClientPlatformHooks, HardwareRendererOutput, PlatformDisplayMode, PreallocatedRenderSurface,
};
use rc_client_core::proxy::{ProxyConfig, ProxyMode, ProxyProtocol};
use rc_decode::Decoder;
use rc_encode::Encoder;
use rc_pipeline::{
    ChromaSubsampling, CodecCapability, LatencyTier, PipelineConfig, PlatformMediaProvider,
};
use rc_render::Renderer;
use rc_session::ClipboardBackend;
use rc_types::{Resolution, Result};
use serde::Deserialize;

use crate::host_android::{
    self, AndroidCaptureBackend, AndroidInputInjector, AndroidPassthroughEncoder,
};
use crate::ndk_audio::AAudioPlayer;
use crate::ndk_media::{probed_decode_capabilities, AndroidSurfaceDecoder, AndroidSurfaceRenderer};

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

    // `supports_hevc()` gates host-side HEVC encoding in `host_bridge.rs`. Android's
    // `HostScreenEncoder` currently emits H.264 Annex-B only, whereas client-side HEVC/AV1
    // hardware decoding is advertised independently through `decode_capabilities()`.
    fn supports_hevc(&self) -> bool {
        false
    }

    fn encode_capabilities(&self) -> Vec<CodecCapability> {
        vec![CodecCapability {
            codec: rc_encode::Codec::H264,
            hardware: true,
            max_width: 3840,
            max_height: 2160,
            max_pixel_rate: 280_000_000,
            screen_content_tools: false,
            chroma: ChromaSubsampling::Yuv420,
            latency_tier: LatencyTier::UltraLow,
        }]
    }

    fn decode_capabilities(&self) -> Vec<CodecCapability> {
        probed_decode_capabilities()
    }

    fn create_capture(
        &self,
        cfg: &PipelineConfig,
    ) -> Result<(Box<dyn CaptureBackend>, &'static str)> {
        let cap = AndroidCaptureBackend::new(cfg);
        Ok((Box::new(cap), "mediaprojection"))
    }

    fn create_encoder(&self, cfg: &PipelineConfig) -> Result<(Box<dyn Encoder>, &'static str)> {
        if cfg.codec != rc_encode::Codec::H264 {
            return Err(rc_types::Error::InvalidConfig(format!(
                "Android HostScreenEncoder only supports H.264, requested {}",
                cfg.codec.as_str()
            )));
        }
        Ok((Box::new(AndroidPassthroughEncoder), "mediacodec-enc"))
    }

    fn create_decoder(&self, cfg: &PipelineConfig) -> Result<(Box<dyn Decoder>, &'static str)> {
        let dec =
            AndroidSurfaceDecoder::new(cfg.resolution.width, cfg.resolution.height, cfg.codec);
        Ok((Box::new(dec), "mediacodec"))
    }

    fn create_renderer(&self, _cfg: &PipelineConfig) -> Result<(Box<dyn Renderer>, &'static str)> {
        Ok((Box::new(AndroidSurfaceRenderer), "surfaceview"))
    }
}

struct AndroidPlatformHooks;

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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AndroidNetIfaceDto {
    name: String,
    #[serde(default)]
    index: Option<u32>,
    #[serde(default)]
    ipv4s: Vec<String>,
    #[serde(default)]
    global_ipv6s: Vec<String>,
    #[serde(default)]
    kind_hint: Option<String>,
}

fn parse_kind_hint(raw: &str) -> Option<InterfaceKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "physical" => Some(InterfaceKind::Physical),
        "overlay_vpn" | "overlayvpn" | "vpn" => Some(InterfaceKind::OverlayVpn),
        "proxy_fake_tun" | "proxyfaketun" => Some(InterfaceKind::ProxyFakeTun),
        "container_bridge" | "containerbridge" | "bridge" => Some(InterfaceKind::ContainerBridge),
        _ => None,
    }
}

fn parse_v4_str(raw: &str) -> Option<Ipv4Addr> {
    let tok = raw.trim().split('/').next()?.trim();
    tok.parse::<Ipv4Addr>().ok()
}

fn parse_v6_str(raw: &str) -> Option<Ipv6Addr> {
    let no_cidr = raw.trim().split('/').next()?.trim();
    let no_zone = no_cidr.split('%').next()?.trim();
    let unbracketed = no_zone.trim_start_matches('[').trim_end_matches(']');
    unbracketed.parse::<Ipv6Addr>().ok()
}

pub fn parse_network_interfaces_json(
    json: &str,
) -> std::result::Result<Vec<RawNetworkInterface>, String> {
    let items: Vec<AndroidNetIfaceDto> =
        serde_json::from_str(json).map_err(|e| format!("invalid network interfaces json: {e}"))?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let name = item.name.trim().to_string();
        if name.is_empty() {
            continue;
        }
        let ipv4s: Vec<Ipv4Addr> = item.ipv4s.iter().filter_map(|s| parse_v4_str(s)).collect();
        let global_ipv6s: Vec<Ipv6Addr> = item
            .global_ipv6s
            .iter()
            .filter_map(|s| parse_v6_str(s))
            .collect();
        let kind_hint = item.kind_hint.as_deref().and_then(parse_kind_hint);
        out.push(RawNetworkInterface {
            name,
            index: item.index.filter(|&n| n != 0),
            ipv4s,
            global_ipv6s,
            kind_hint,
        });
    }
    Ok(out)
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
    let _ = register_android_interface_discoverer();
    let mut guard = pushed_net_ifaces()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    *guard = Some(parsed);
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
    fn host_encode_is_h264_only_while_client_decode_advertises_hevc_and_av1() {
        let _guard = crate::ndk_media::media_test_lock();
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
            },
            CodecCandidate {
                codec: "hevc".to_string(),
                name: "c2.qti.hevc.decoder.low_latency".to_string(),
                hardware: true,
                low_latency: true,
                max_width: 4096,
                max_height: 2176,
            },
            CodecCandidate {
                codec: "h264".to_string(),
                name: "c2.qti.avc.decoder.low_latency".to_string(),
                hardware: true,
                low_latency: true,
                max_width: 4096,
                max_height: 2176,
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

        cfg.codec = Codec::Hevc;
        assert!(provider.create_encoder(&cfg).is_err());

        cfg.codec = Codec::Av1;
        assert!(provider.create_encoder(&cfg).is_err());

        let dec_codecs: Vec<Codec> = provider
            .decode_capabilities()
            .into_iter()
            .map(|c| c.codec)
            .collect();
        assert!(dec_codecs.contains(&Codec::Av1));
        assert!(dec_codecs.contains(&Codec::Hevc));
        assert!(dec_codecs.contains(&Codec::H264));
        crate::ndk_media::set_prefer_hardware_decode(prev_pref);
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
        let payload = r#"[
            {"name":"wlan0","index":15,"ipv4s":["192.168.50.77/24"],"globalIpv6s":["240e:1234::77"],"kindHint":"physical"},
            {"name":"tun0","index":22,"ipv4s":["100.64.0.9"],"kindHint":"overlay_vpn"},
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
}
