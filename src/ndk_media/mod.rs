#![cfg_attr(not(target_os = "android"), allow(dead_code))]
//! Zero-copy Android NDK AMediaCodec + ANativeWindow decoder and surface renderer
//! with a dedicated low-latency output-drain worker thread.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use rc_capture::FrameTexture;
use rc_decode::{DecodeOutput, DecodedFrame, Decoder};
use rc_encode::Codec;
use rc_pipeline::{CodecCapability, CodecEvidenceSnapshot};
use rc_render::Renderer;
#[cfg(target_os = "android")]
use rc_types::Error;
use rc_types::{CpuFrame, FrameKind, PixelFormat, Result, Timestamp};

fn default_h264_codec() -> String {
    "h264".to_string()
}

fn default_max_width() -> u32 {
    3840
}

fn default_max_height() -> u32 {
    2160
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CodecCandidate {
    #[serde(default = "default_h264_codec")]
    pub codec: String,
    pub name: String,
    pub hardware: bool,
    pub low_latency: bool,
    #[serde(default = "default_max_width")]
    pub max_width: u32,
    #[serde(default = "default_max_height")]
    pub max_height: u32,
    #[serde(default)]
    pub encoder: bool,
    #[serde(default = "default_true")]
    pub supports_vbr: bool,
    #[serde(default = "default_true")]
    pub supports_cbr: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaDiagnostics {
    pub stream_codec: String,
    pub codec_name: String,
    pub hardware: bool,
    pub low_latency: bool,
    pub decoded_frames: u64,
    pub rendered_frames: u64,
    pub dropped_frames: u64,
    pub surface_attached: bool,
    pub input_dequeue_retries: u64,
    pub input_dequeue_timeouts: u64,
    pub input_dequeue_errors: u64,
    pub input_buffer_too_small: u64,
    pub need_keyframe_returns: u64,
    pub input_dequeue_max_us: u64,
    pub decode_max_us: u64,
}

static CODEC_CANDIDATES: OnceLock<Mutex<Vec<CodecCandidate>>> = OnceLock::new();
static DIAG_STREAM_CODEC: OnceLock<Mutex<String>> = OnceLock::new();
static DIAG_CODEC_NAME: OnceLock<Mutex<String>> = OnceLock::new();
static DIAG_HARDWARE: AtomicBool = AtomicBool::new(false);
static DIAG_LOW_LATENCY: AtomicBool = AtomicBool::new(false);
static DIAG_DECODED: AtomicU64 = AtomicU64::new(0);
static DIAG_RENDERED: AtomicU64 = AtomicU64::new(0);
static DIAG_DROPPED: AtomicU64 = AtomicU64::new(0);
static FIRST_FRAME_REPORTED: AtomicBool = AtomicBool::new(false);
static FORCE_KEYFRAME: AtomicBool = AtomicBool::new(false);
static PREFER_HARDWARE_DECODE: AtomicBool = AtomicBool::new(true);
static DECODE_PREF_GEN: AtomicU64 = AtomicU64::new(0);

/// Frame counters for one decoder: the desktop stream feeds the global HUD diagnostics while
/// single-app window streams keep private counters so they never skew the desktop numbers.
#[derive(Clone)]
pub(crate) enum DecoderCounters {
    Main,
    Window(Arc<WindowDecoderCounters>),
}

#[derive(Default)]
pub(crate) struct WindowDecoderCounters {
    pub decoded: AtomicU64,
    pub rendered: AtomicU64,
    pub dropped: AtomicU64,
}

impl DecoderCounters {
    fn cells(&self) -> (&AtomicU64, &AtomicU64, &AtomicU64) {
        match self {
            Self::Main => (&DIAG_DECODED, &DIAG_RENDERED, &DIAG_DROPPED),
            Self::Window(c) => (&c.decoded, &c.rendered, &c.dropped),
        }
    }

    pub(crate) fn add_decoded(&self) {
        self.cells().0.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn add_rendered(&self) {
        self.cells().1.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn add_dropped(&self, n: u64) {
        self.cells().2.fetch_add(n, Ordering::Relaxed);
    }

    pub(crate) fn decoded(&self) -> u64 {
        self.cells().0.load(Ordering::Relaxed)
    }

    pub(crate) fn rendered(&self) -> u64 {
        self.cells().1.load(Ordering::Acquire)
    }

    pub(crate) fn dropped(&self) -> u64 {
        self.cells().2.load(Ordering::Relaxed)
    }
}

pub fn prefer_hardware_decode() -> bool {
    PREFER_HARDWARE_DECODE.load(Ordering::Acquire)
}

pub fn set_prefer_hardware_decode(prefer_hardware: bool) {
    let prev = PREFER_HARDWARE_DECODE.swap(prefer_hardware, Ordering::AcqRel);
    if prev != prefer_hardware {
        DECODE_PREF_GEN.fetch_add(1, Ordering::AcqRel);
        FORCE_KEYFRAME.store(true, Ordering::Release);
    }
}

mod capabilities;
pub(crate) use capabilities::is_named_hardware;
use capabilities::supports_hardware_hevc_encoder_for;
pub use capabilities::{
    classify_codec_name_is_software, select_decoder_candidates_for_attempt,
    supports_hardware_hevc_decoder_for,
};
#[cfg(test)]
use capabilities::{
    probed_codec_evidence_snapshot, probed_decode_capabilities_for, probed_encode_capabilities_for,
    select_decoder_candidates,
};

pub fn set_codec_candidates(candidates: Vec<CodecCandidate>) {
    let lock = CODEC_CANDIDATES.get_or_init(|| Mutex::new(Vec::new()));
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = candidates;
    DECODE_PREF_GEN.fetch_add(1, Ordering::AcqRel);
}

pub(crate) fn get_codec_candidates() -> Vec<CodecCandidate> {
    CODEC_CANDIDATES
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub fn supports_hardware_hevc_encoder() -> bool {
    supports_hardware_hevc_encoder_for(&get_codec_candidates())
}

pub fn supports_hardware_hevc_decoder() -> bool {
    prefer_hardware_decode() && supports_hardware_hevc_decoder_for(&get_codec_candidates())
}

pub fn probed_encode_capabilities() -> Vec<CodecCapability> {
    capabilities::probed_encode_capabilities_for(&get_codec_candidates())
}

pub fn probed_decode_capabilities() -> Vec<CodecCapability> {
    capabilities::probed_decode_capabilities_for(&get_codec_candidates(), prefer_hardware_decode())
}

pub fn current_codec_evidence_snapshot() -> CodecEvidenceSnapshot {
    let rev = DECODE_PREF_GEN.load(Ordering::Acquire).saturating_add(1);
    capabilities::probed_codec_evidence_snapshot(
        &get_codec_candidates(),
        prefer_hardware_decode(),
        rev,
    )
}

pub fn request_keyframe() {
    FORCE_KEYFRAME.store(true, Ordering::Release);
}

pub fn reset_media_diagnostics() {
    if let Some(m) = DIAG_STREAM_CODEC.get() {
        *m.lock().unwrap_or_else(|e| e.into_inner()) = String::new();
    }
    if let Some(m) = DIAG_CODEC_NAME.get() {
        *m.lock().unwrap_or_else(|e| e.into_inner()) = String::new();
    }
    DIAG_HARDWARE.store(false, Ordering::Release);
    DIAG_LOW_LATENCY.store(false, Ordering::Release);
    DIAG_DECODED.store(0, Ordering::Release);
    DIAG_RENDERED.store(0, Ordering::Release);
    DIAG_DROPPED.store(0, Ordering::Release);
    FIRST_FRAME_REPORTED.store(false, Ordering::Release);
    input_policy::reset_input_diagnostics();
}

/// Returns true exactly once per session when the first decoded frame is rendered onto SurfaceView.
pub fn check_unreported_first_frame() -> bool {
    DIAG_RENDERED.load(Ordering::Acquire) > 0 && !FIRST_FRAME_REPORTED.swap(true, Ordering::AcqRel)
}

pub fn media_diagnostics() -> MediaDiagnostics {
    let rendered = DIAG_RENDERED.load(Ordering::Acquire);
    if rendered > 0 {
        FIRST_FRAME_REPORTED.store(true, Ordering::Release);
    }
    let stream_codec = DIAG_STREAM_CODEC
        .get_or_init(|| Mutex::new(String::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let codec_name = DIAG_CODEC_NAME
        .get_or_init(|| Mutex::new(String::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let input_diag = input_policy::input_diag_snapshot();
    MediaDiagnostics {
        stream_codec,
        codec_name,
        hardware: DIAG_HARDWARE.load(Ordering::Acquire),
        low_latency: DIAG_LOW_LATENCY.load(Ordering::Acquire),
        decoded_frames: DIAG_DECODED.load(Ordering::Acquire),
        rendered_frames: rendered,
        dropped_frames: DIAG_DROPPED.load(Ordering::Acquire),
        surface_attached: has_attached_surface(),
        input_dequeue_retries: input_diag.input_dequeue_retries,
        input_dequeue_timeouts: input_diag.input_dequeue_timeouts,
        input_dequeue_errors: input_diag.input_dequeue_errors,
        input_buffer_too_small: input_diag.input_buffer_too_small,
        need_keyframe_returns: input_diag.need_keyframe_returns,
        input_dequeue_max_us: input_diag.input_dequeue_max_us,
        decode_max_us: input_diag.decode_max_us,
    }
}

fn set_diag_stream_codec(stream_codec: &str) {
    let lock = DIAG_STREAM_CODEC.get_or_init(|| Mutex::new(String::new()));
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = stream_codec.to_string();
}

fn set_diag_codec(stream_codec: &str, name: String, hardware: bool, low_latency: bool) {
    set_diag_stream_codec(stream_codec);
    let lock = DIAG_CODEC_NAME.get_or_init(|| Mutex::new(String::new()));
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = name;
    DIAG_HARDWARE.store(hardware, Ordering::Release);
    DIAG_LOW_LATENCY.store(low_latency, Ordering::Release);
}

#[cfg(target_os = "android")]
pub(crate) mod sys {
    use std::ffi::{c_char, c_void};

    #[repr(C)]
    pub struct ANativeWindow {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct AMediaCodec {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct AMediaFormat {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct AMediaCrypto {
        _private: [u8; 0],
    }

    #[repr(C)]
    #[derive(Debug, Clone, Copy, Default)]
    pub struct AMediaCodecBufferInfo {
        pub offset: i32,
        pub size: i32,
        pub presentation_time_us: i64,
        pub flags: u32,
    }

    pub const AMEDIA_OK: i32 = 0;
    pub const AMEDIACODEC_INFO_TRY_AGAIN_LATER: isize = -1;
    pub const AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED: isize = -2;
    pub const AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED: isize = -3;
    pub const AMEDIACODEC_CONFIGURE_FLAG_ENCODE: u32 = 1;
    pub const AMEDIACODEC_BUFFER_FLAG_KEY_FRAME: u32 = 1;
    pub const AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG: u32 = 2;
    pub const AMEDIACODEC_BUFFER_FLAG_END_OF_STREAM: u32 = 4;
    pub const COLOR_FORMAT_SURFACE: i32 = 0x7F00_0789;
    pub const CLOCK_MONOTONIC: std::ffi::c_int = 1;

    #[repr(C)]
    #[derive(Debug, Clone, Copy, Default)]
    pub struct Timespec {
        pub tv_sec: std::ffi::c_long,
        pub tv_nsec: std::ffi::c_long,
    }

    extern "C" {
        pub fn android_get_device_api_level() -> std::ffi::c_int;
        pub fn clock_gettime(clk_id: std::ffi::c_int, tp: *mut Timespec) -> std::ffi::c_int;
    }

    #[link(name = "android")]
    extern "C" {
        pub fn ANativeWindow_fromSurface(
            env: *mut jni::sys::JNIEnv,
            surface: jni::sys::jobject,
        ) -> *mut ANativeWindow;
        pub fn ANativeWindow_toSurface(
            env: *mut jni::sys::JNIEnv,
            window: *mut ANativeWindow,
        ) -> jni::sys::jobject;
        pub fn ANativeWindow_acquire(window: *mut ANativeWindow);
        pub fn ANativeWindow_release(window: *mut ANativeWindow);
    }

    #[link(name = "mediandk")]
    extern "C" {
        pub fn AMediaCodec_createCodecByName(name: *const c_char) -> *mut AMediaCodec;
        pub fn AMediaCodec_createDecoderByType(mime_type: *const c_char) -> *mut AMediaCodec;
        pub fn AMediaCodec_createEncoderByType(mime_type: *const c_char) -> *mut AMediaCodec;
        pub fn AMediaCodec_delete(codec: *mut AMediaCodec) -> i32;
        pub fn AMediaCodec_configure(
            codec: *mut AMediaCodec,
            format: *const AMediaFormat,
            surface: *mut ANativeWindow,
            crypto: *mut AMediaCrypto,
            flags: u32,
        ) -> i32;
        pub fn AMediaCodec_createInputSurface(
            codec: *mut AMediaCodec,
            surface: *mut *mut ANativeWindow,
        ) -> i32;
        pub fn AMediaCodec_setParameters(
            codec: *mut AMediaCodec,
            params: *const AMediaFormat,
        ) -> i32;
        pub fn AMediaCodec_start(codec: *mut AMediaCodec) -> i32;
        pub fn AMediaCodec_stop(codec: *mut AMediaCodec) -> i32;
        pub fn AMediaCodec_flush(codec: *mut AMediaCodec) -> i32;
        pub fn AMediaCodec_getInputBuffer(
            codec: *mut AMediaCodec,
            idx: usize,
            out_size: *mut usize,
        ) -> *mut u8;
        pub fn AMediaCodec_getOutputBuffer(
            codec: *mut AMediaCodec,
            idx: usize,
            out_size: *mut usize,
        ) -> *mut u8;
        pub fn AMediaCodec_dequeueInputBuffer(codec: *mut AMediaCodec, timeout_us: i64) -> isize;
        pub fn AMediaCodec_queueInputBuffer(
            codec: *mut AMediaCodec,
            idx: usize,
            offset: std::os::raw::c_long,
            size: usize,
            time: u64,
            flags: u32,
        ) -> i32;
        pub fn AMediaCodec_dequeueOutputBuffer(
            codec: *mut AMediaCodec,
            info: *mut AMediaCodecBufferInfo,
            timeout_us: i64,
        ) -> isize;
        pub fn AMediaCodec_releaseOutputBuffer(
            codec: *mut AMediaCodec,
            idx: usize,
            render: bool,
        ) -> i32;
        pub fn AMediaCodec_getName(codec: *mut AMediaCodec, out_name: *mut *mut c_char) -> i32;
        pub fn AMediaCodec_releaseName(codec: *mut AMediaCodec, name: *mut c_char);
        pub fn AMediaCodec_getOutputFormat(codec: *mut AMediaCodec) -> *mut AMediaFormat;

        pub fn AMediaFormat_new() -> *mut AMediaFormat;
        pub fn AMediaFormat_delete(format: *mut AMediaFormat) -> i32;
        pub fn AMediaFormat_getInt32(
            format: *mut AMediaFormat,
            name: *const c_char,
            out: *mut i32,
        ) -> bool;
        pub fn AMediaFormat_setString(
            format: *mut AMediaFormat,
            name: *const c_char,
            value: *const c_char,
        );
        pub fn AMediaFormat_setInt32(format: *mut AMediaFormat, name: *const c_char, value: i32);
        pub fn AMediaFormat_setBuffer(
            format: *mut AMediaFormat,
            name: *const c_char,
            data: *const c_void,
            size: usize,
        );
    }
}

#[cfg(target_os = "android")]
struct SurfaceState {
    window: usize, // *mut sys::ANativeWindow
    generation: u64,
}

#[cfg(target_os = "android")]
static SURFACE_SLOT: OnceLock<Mutex<SurfaceState>> = OnceLock::new();

#[cfg(target_os = "android")]
fn surface_slot() -> &'static Mutex<SurfaceState> {
    SURFACE_SLOT.get_or_init(|| {
        Mutex::new(SurfaceState {
            window: 0,
            generation: 0,
        })
    })
}

#[cfg(target_os = "android")]
pub fn attach_surface(env: &mut jni::JNIEnv, surface: jni::objects::JObject) {
    let win = unsafe { sys::ANativeWindow_fromSurface(env.get_raw(), surface.as_raw()) };
    let mut slot = surface_slot().lock().unwrap_or_else(|e| e.into_inner());
    if slot.window != 0 {
        unsafe {
            sys::ANativeWindow_release(slot.window as *mut sys::ANativeWindow);
        }
        slot.window = 0;
    }
    if !win.is_null() {
        slot.window = win as usize;
        slot.generation = slot.generation.wrapping_add(1);
        FORCE_KEYFRAME.store(true, Ordering::Release);
    }
}

#[cfg(target_os = "android")]
pub fn detach_surface() {
    let mut slot = surface_slot().lock().unwrap_or_else(|e| e.into_inner());
    if slot.window != 0 {
        unsafe {
            sys::ANativeWindow_release(slot.window as *mut sys::ANativeWindow);
        }
        slot.window = 0;
        slot.generation = slot.generation.wrapping_add(1);
    }
}

#[cfg(target_os = "android")]
pub fn has_attached_surface() -> bool {
    surface_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .window
        != 0
}

/// Single-owner RAII wrapper around an acquired `ANativeWindow` reference.
/// Dropping releases the reference via `ANativeWindow_release` if non-null.
#[cfg(target_os = "android")]
pub(crate) struct AcquiredWindow(*mut sys::ANativeWindow);

#[cfg(target_os = "android")]
// SAFETY: this owns exactly one NDK reference. Moving it transfers ownership,
// and the recipient can release it independently of the acquiring JNI thread.
unsafe impl Send for AcquiredWindow {}

#[cfg(target_os = "android")]
impl AcquiredWindow {
    fn from_raw(ptr: *mut sys::ANativeWindow) -> Option<Self> {
        (!ptr.is_null()).then_some(Self(ptr))
    }

    fn into_raw(self) -> *mut sys::ANativeWindow {
        let ptr = self.0;
        std::mem::forget(self);
        ptr
    }
}

#[cfg(target_os = "android")]
impl Drop for AcquiredWindow {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                sys::ANativeWindow_release(self.0);
            }
        }
    }
}

/// Output surface for one single-app window stream (`stream_id` 1..=255).
#[cfg(target_os = "android")]
pub(crate) struct WindowSurfaceCell {
    state: Mutex<SurfaceState>,
}

#[cfg(target_os = "android")]
impl WindowSurfaceCell {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(SurfaceState {
                window: 0,
                generation: 0,
            }),
        }
    }

    /// Replaces the bound window (`None` detaches) while holding the cell lock only to swap
    /// pointers and increment the generation; returns any previous owned reference so the caller
    /// releases it outside all locks.
    #[must_use]
    pub(crate) fn replace(&self, win: Option<AcquiredWindow>) -> Option<AcquiredWindow> {
        let next = win.map_or(0usize, |w| w.into_raw() as usize);
        let prev = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let old = st.window;
            st.window = next;
            st.generation = st.generation.wrapping_add(1);
            old
        };
        AcquiredWindow::from_raw(prev as *mut sys::ANativeWindow)
    }

    pub(crate) fn has_window(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).window != 0
    }
}

#[cfg(target_os = "android")]
impl Drop for WindowSurfaceCell {
    fn drop(&mut self) {
        drop(self.replace(None));
    }
}

#[cfg(target_os = "android")]
unsafe impl Send for WindowSurfaceCell {}
#[cfg(target_os = "android")]
unsafe impl Sync for WindowSurfaceCell {}

#[cfg(target_os = "android")]
pub(crate) fn window_from_surface(
    env: &mut jni::JNIEnv,
    surface: &jni::objects::JObject,
) -> Option<AcquiredWindow> {
    let ptr = unsafe { sys::ANativeWindow_fromSurface(env.get_raw(), surface.as_raw()) };
    AcquiredWindow::from_raw(ptr)
}

#[cfg(target_os = "android")]
enum DecoderTarget {
    Main,
    Window(Arc<WindowSurfaceCell>),
}

#[cfg(not(target_os = "android"))]
pub fn detach_surface() {}

#[cfg(not(target_os = "android"))]
pub fn has_attached_surface() -> bool {
    false
}

#[cfg(target_os = "android")]
mod decoder_ops;
mod input_policy;
mod stream;
#[cfg(target_os = "android")]
use stream::{CodecOutputDrainer, DecoderStreamState};

#[cfg(target_os = "android")]
pub struct AndroidSurfaceDecoder {
    stream: DecoderStreamState,
    target: DecoderTarget,
    counters: DecoderCounters,
    codec: *mut sys::AMediaCodec,
    drainer: Option<CodecOutputDrainer>,
    active_generation: u64,
    active_pref_gen: u64,
    needs_keyframe: bool,
    pts_counter: u64,
    min_input_buffer_bytes: usize,
    require_hardware: bool,
    has_rendered_frame: bool,
    rendered_baseline: u64,
    consecutive_codec_errors: u8,
}

#[cfg(target_os = "android")]
unsafe impl Send for AndroidSurfaceDecoder {}

#[cfg(target_os = "android")]
impl AndroidSurfaceDecoder {
    pub fn new_with_policy(
        width: u32,
        height: u32,
        codec_kind: Codec,
        require_hardware: bool,
    ) -> Self {
        set_diag_stream_codec(codec_kind.as_str());
        Self::with_target(
            width,
            height,
            codec_kind,
            DecoderTarget::Main,
            DecoderCounters::Main,
            require_hardware,
        )
    }

    /// Decoder for a single-app window stream rendering onto its own surface with private counters.
    pub(crate) fn new_for_window(
        width: u32,
        height: u32,
        codec_kind: Codec,
        surface: Arc<WindowSurfaceCell>,
        counters: Arc<WindowDecoderCounters>,
    ) -> Self {
        Self::with_target(
            width,
            height,
            codec_kind,
            DecoderTarget::Window(surface),
            DecoderCounters::Window(counters),
            false,
        )
    }

    fn with_target(
        width: u32,
        height: u32,
        codec_kind: Codec,
        target: DecoderTarget,
        counters: DecoderCounters,
        require_hardware: bool,
    ) -> Self {
        Self {
            stream: DecoderStreamState::new(width, height, codec_kind),
            target,
            counters,
            codec: std::ptr::null_mut(),
            drainer: None,
            active_generation: 0,
            active_pref_gen: DECODE_PREF_GEN.load(Ordering::Acquire),
            needs_keyframe: true,
            pts_counter: 0,
            min_input_buffer_bytes: 0,
            require_hardware,
            has_rendered_frame: false,
            rendered_baseline: 0,
            consecutive_codec_errors: 0,
        }
    }

    pub(super) fn surface_changed_or_detached(&self) -> bool {
        let slot = match &self.target {
            DecoderTarget::Main => surface_slot().lock().unwrap_or_else(|e| e.into_inner()),
            DecoderTarget::Window(cell) => cell.state.lock().unwrap_or_else(|e| e.into_inner()),
        };
        slot.window == 0 || slot.generation != self.active_generation
    }

    pub(super) fn handle_runtime_codec_error(&mut self, msg: String) -> Result<DecodeOutput> {
        let surface_transition = self.surface_changed_or_detached();
        self.release_codec();
        self.needs_keyframe = true;
        if surface_transition {
            self.consecutive_codec_errors = 0;
            return Ok(DecodeOutput::Nothing);
        }
        self.consecutive_codec_errors = self.consecutive_codec_errors.saturating_add(1);
        if self.consecutive_codec_errors >= 2 {
            Err(Error::Decoder(msg))
        } else {
            self.return_need_keyframe()
        }
    }

    fn release_codec(&mut self) {
        self.has_rendered_frame = false;
        if let Some(mut d) = self.drainer.take() {
            d.stop_and_join();
        }
        if !self.codec.is_null() {
            unsafe {
                let _ = sys::AMediaCodec_stop(self.codec);
                let _ = sys::AMediaCodec_delete(self.codec);
            }
            self.codec = std::ptr::null_mut();
        }
    }

    fn configure_codec(
        &mut self,
        window: *mut sys::ANativeWindow,
        csd0: Option<&[u8]>,
        csd1: Option<&[u8]>,
    ) -> std::result::Result<(), String> {
        use std::ffi::{CStr, CString};

        self.release_codec();
        let mime_str = match self.stream.codec_kind {
            Codec::H264 => "video/avc",
            Codec::Hevc => "video/hevc",
            Codec::Av1 => "video/av01",
        };
        let mime = CString::new(mime_str).unwrap();
        let prefer_hw = prefer_hardware_decode();
        let all_candidates = get_codec_candidates();
        let mut candidates: Vec<CodecCandidate> = select_decoder_candidates_for_attempt(
            self.stream.codec_kind,
            &all_candidates,
            prefer_hw,
            self.require_hardware,
        );
        if candidates.is_empty() {
            if self.require_hardware {
                return Err(format!(
                    "no hardware {} decoder candidate available",
                    self.stream.codec_kind.as_str()
                ));
            }
            candidates.push(CodecCandidate {
                codec: self.stream.codec_kind.as_str().to_string(),
                name: String::new(),
                hardware: false,
                low_latency: prefer_hw,
                max_width: 3840,
                max_height: 2160,
                encoder: false,
                supports_vbr: true,
                supports_cbr: true,
            });
        }

        let mut last_err = format!("no compatible {} decoder", self.stream.codec_kind.as_str());
        for cand in candidates {
            let try_modes = input_policy::build_configure_try_modes(
                cand.low_latency,
                self.min_input_buffer_bytes,
            );

            for (low_lat, vendor_keys, apply_max_input_size) in try_modes {
                let codec = if cand.name.is_empty() {
                    unsafe { sys::AMediaCodec_createDecoderByType(mime.as_ptr()) }
                } else {
                    let cname = CString::new(cand.name.as_str()).unwrap();
                    unsafe { sys::AMediaCodec_createCodecByName(cname.as_ptr()) }
                };
                if codec.is_null() {
                    continue;
                }

                let fmt = unsafe { sys::AMediaFormat_new() };
                if fmt.is_null() {
                    unsafe {
                        let _ = sys::AMediaCodec_delete(codec);
                    }
                    continue;
                }

                unsafe {
                    let k_mime = CString::new("mime").unwrap();
                    let k_w = CString::new("width").unwrap();
                    let k_h = CString::new("height").unwrap();
                    let k_max_w = CString::new("max-width").unwrap();
                    let k_max_h = CString::new("max-height").unwrap();
                    sys::AMediaFormat_setString(fmt, k_mime.as_ptr(), mime.as_ptr());
                    sys::AMediaFormat_setInt32(fmt, k_w.as_ptr(), self.stream.width as i32);
                    sys::AMediaFormat_setInt32(fmt, k_h.as_ptr(), self.stream.height as i32);
                    sys::AMediaFormat_setInt32(
                        fmt,
                        k_max_w.as_ptr(),
                        self.stream.width.max(cand.max_width).max(3840) as i32,
                    );
                    sys::AMediaFormat_setInt32(
                        fmt,
                        k_max_h.as_ptr(),
                        self.stream.height.max(cand.max_height).max(2160) as i32,
                    );
                    if apply_max_input_size && self.min_input_buffer_bytes > 0 {
                        let k_max_in = CString::new("max-input-size").unwrap();
                        sys::AMediaFormat_setInt32(
                            fmt,
                            k_max_in.as_ptr(),
                            self.min_input_buffer_bytes.min(i32::MAX as usize) as i32,
                        );
                    }
                    if let Some(c0) = csd0 {
                        let k_csd0 = CString::new("csd-0").unwrap();
                        sys::AMediaFormat_setBuffer(
                            fmt,
                            k_csd0.as_ptr(),
                            c0.as_ptr() as *const _,
                            c0.len(),
                        );
                    }
                    if let Some(c1) = csd1 {
                        let k_csd1 = CString::new("csd-1").unwrap();
                        sys::AMediaFormat_setBuffer(
                            fmt,
                            k_csd1.as_ptr(),
                            c1.as_ptr() as *const _,
                            c1.len(),
                        );
                    }

                    if low_lat {
                        let k_low = CString::new("low-latency").unwrap();
                        let k_prio = CString::new("priority").unwrap();
                        let k_rate = CString::new("operating-rate").unwrap();
                        sys::AMediaFormat_setInt32(fmt, k_low.as_ptr(), 1);
                        sys::AMediaFormat_setInt32(fmt, k_prio.as_ptr(), 0);
                        sys::AMediaFormat_setInt32(fmt, k_rate.as_ptr(), 120);
                        if vendor_keys {
                            for key_str in [
                                "vendor.qti-ext-dec-low-latency.enable",
                                "vendor.mtk-ext-dec-low-latency.enable",
                                "vendor.rtc-ext-dec-low-latency.enable",
                                "vendor.low-latency.enable",
                                "vendor.hisi-ext-low-latency-video-dec.video-scene-for-low-latency-req",
                            ] {
                                let k = CString::new(key_str).unwrap();
                                sys::AMediaFormat_setInt32(fmt, k.as_ptr(), 1);
                            }
                        }
                    }
                }

                let cfg_res = unsafe {
                    sys::AMediaCodec_configure(codec, fmt, window, std::ptr::null_mut(), 0)
                };
                unsafe {
                    let _ = sys::AMediaFormat_delete(fmt);
                }
                if cfg_res != sys::AMEDIA_OK {
                    last_err = format!("AMediaCodec_configure({}): {cfg_res}", cand.name);
                    unsafe {
                        let _ = sys::AMediaCodec_delete(codec);
                    }
                    continue;
                }

                let start_res = unsafe { sys::AMediaCodec_start(codec) };
                if start_res != sys::AMEDIA_OK {
                    last_err = format!("AMediaCodec_start({}): {start_res}", cand.name);
                    unsafe {
                        let _ = sys::AMediaCodec_delete(codec);
                    }
                    continue;
                }

                let actual_name = if cand.name.is_empty() {
                    let mut raw_name: *mut std::ffi::c_char = std::ptr::null_mut();
                    let name_res = unsafe { sys::AMediaCodec_getName(codec, &mut raw_name) };
                    if name_res == sys::AMEDIA_OK && !raw_name.is_null() {
                        let s = unsafe { CStr::from_ptr(raw_name).to_string_lossy().into_owned() };
                        unsafe { sys::AMediaCodec_releaseName(codec, raw_name) };
                        s
                    } else {
                        "AMediaCodec".to_string()
                    }
                } else {
                    cand.name.clone()
                };
                let actual_is_hw = cand.hardware && !classify_codec_name_is_software(&actual_name);
                if self.require_hardware && !actual_is_hw {
                    last_err = format!(
                        "decoder {actual_name} is software, rejected by require_hardware policy"
                    );
                    unsafe {
                        let _ = sys::AMediaCodec_stop(codec);
                        let _ = sys::AMediaCodec_delete(codec);
                    }
                    break;
                }

                self.codec = codec;
                self.has_rendered_frame = false;
                self.rendered_baseline = self.counters.rendered();
                self.drainer = Some(CodecOutputDrainer::spawn(codec, self.counters.clone()));
                self.active_pref_gen = DECODE_PREF_GEN.load(Ordering::Acquire);
                if matches!(self.target, DecoderTarget::Main) {
                    set_diag_codec(
                        self.stream.codec_kind.as_str(),
                        actual_name,
                        actual_is_hw,
                        low_lat,
                    );
                }
                return Ok(());
            }
        }
        Err(last_err)
    }

    #[inline]
    fn dummy_frame(&self, decode_done_ts: Timestamp) -> DecodedFrame {
        DecodedFrame {
            texture: FrameTexture::Cpu(CpuFrame {
                width: 0,
                height: 0,
                format: PixelFormat::Bgra8,
                stride: 0,
                data: Vec::new(), // Zero heap allocation
            }),
            decode_done_ts,
            width: self.stream.width,
            height: self.stream.height,
        }
    }
}

#[cfg(target_os = "android")]
impl Drop for AndroidSurfaceDecoder {
    fn drop(&mut self) {
        self.release_codec();
    }
}

#[cfg(target_os = "android")]
impl Decoder for AndroidSurfaceDecoder {
    fn decode(
        &mut self,
        data: &[u8],
        kind: FrameKind,
        deadline_ts: Timestamp,
    ) -> Result<DecodeOutput> {
        let _decode_timer = input_policy::DecodeDurationGuard::start();
        let (window_guard, generation) = {
            let slot = match &self.target {
                DecoderTarget::Main => surface_slot().lock().unwrap_or_else(|e| e.into_inner()),
                DecoderTarget::Window(cell) => cell.state.lock().unwrap_or_else(|e| e.into_inner()),
            };
            let ptr = slot.window as *mut sys::ANativeWindow;
            if !ptr.is_null() {
                unsafe {
                    sys::ANativeWindow_acquire(ptr);
                }
            }
            (AcquiredWindow(ptr), slot.generation)
        };
        let window_ptr = window_guard.0;

        if window_ptr.is_null() {
            if !self.codec.is_null() {
                self.release_codec();
            }
            self.active_generation = generation;
            self.consecutive_codec_errors = 0;
            self.needs_keyframe = true;
            // Surface 未绑定时不伪造解码成功帧，避免误触发 codec_choice_v1 二阶段 IDR 确认。
            return Ok(DecodeOutput::Nothing);
        }

        if self.active_generation != generation {
            self.release_codec();
            self.active_generation = generation;
            self.consecutive_codec_errors = 0;
            self.needs_keyframe = true;
        }

        let pref_gen = DECODE_PREF_GEN.load(Ordering::Acquire);
        if self.active_pref_gen != pref_gen {
            self.release_codec();
            self.active_pref_gen = pref_gen;
            self.consecutive_codec_errors = 0;
            self.needs_keyframe = true;
        }

        if let Some(ref d) = self.drainer {
            if let Some(rc) = d.take_fatal_error() {
                let codec_str = self.stream.codec_kind.as_str();
                return self.handle_runtime_codec_error(format!(
                    "AMediaCodec output dequeue error {rc} for {codec_str}"
                ));
            }
            self.stream.apply_output_format_packed(d.take_output_size());
        }

        let parsed = self.stream.inspect_packet(data, kind);
        if !parsed.has_payload {
            self.needs_keyframe = true;
            return Ok(DecodeOutput::Nothing);
        }
        let is_idr = parsed.is_idr;
        let h264_csd = parsed.h264_csd;
        let hevc_csd0 = parsed.hevc_csd0;
        let csd_changed = parsed.csd_changed;

        let is_main = matches!(self.target, DecoderTarget::Main);
        if is_main && FORCE_KEYFRAME.swap(false, Ordering::AcqRel) {
            self.needs_keyframe = true;
        }

        if self.codec.is_null() || (is_idr && csd_changed) {
            match self.configure_with_csd(window_ptr, h264_csd.as_ref(), hevc_csd0.as_deref()) {
                Ok(true) => {}
                Ok(false) => {
                    self.needs_keyframe = true;
                    return self.return_need_keyframe();
                }
                Err(err) => return Err(Error::Decoder(err)),
            }
        }

        if self.needs_keyframe && !is_idr {
            return self.return_need_keyframe();
        }

        self.submit_packet_to_codec(
            window_ptr,
            data,
            is_idr,
            h264_csd.as_ref(),
            hevc_csd0.as_deref(),
            deadline_ts,
        )
    }

    fn needs_keyframe(&self) -> bool {
        self.needs_keyframe
            || (matches!(self.target, DecoderTarget::Main)
                && FORCE_KEYFRAME.load(Ordering::Acquire))
    }

    fn flush(&mut self) -> Result<()> {
        let _ = self.flush_codec_internal();
        Ok(())
    }
}

#[cfg(not(target_os = "android"))]
pub struct AndroidSurfaceDecoder {
    width: u32,
    height: u32,
}

#[cfg(not(target_os = "android"))]
impl AndroidSurfaceDecoder {
    pub fn new_with_policy(width: u32, height: u32, codec: Codec, _require_hardware: bool) -> Self {
        set_diag_stream_codec(codec.as_str());
        Self { width, height }
    }
}

#[cfg(not(target_os = "android"))]
impl Decoder for AndroidSurfaceDecoder {
    fn decode(
        &mut self,
        _data: &[u8],
        _kind: FrameKind,
        deadline_ts: Timestamp,
    ) -> Result<DecodeOutput> {
        Ok(DecodeOutput::Frame(DecodedFrame {
            texture: FrameTexture::Cpu(CpuFrame {
                width: 0,
                height: 0,
                format: PixelFormat::Bgra8,
                stride: 0,
                data: Vec::new(),
            }),
            decode_done_ts: deadline_ts,
            width: self.width,
            height: self.height,
        }))
    }
    fn needs_keyframe(&self) -> bool {
        false
    }
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Zero-copy pass-through renderer: AMediaCodec already queued the decoded buffer
/// directly onto the Android SurfaceView ANativeWindow.
pub struct AndroidSurfaceRenderer;

impl Renderer for AndroidSurfaceRenderer {
    fn present(&mut self, frame: DecodedFrame) -> Result<Timestamp> {
        Ok(frame.decode_done_ts)
    }

    fn resize(&mut self, _size: (u32, u32)) -> Result<()> {
        Ok(())
    }

    fn set_vsync(&mut self, _on: bool) {}

    fn set_cursor(&mut self, _pos: (i32, i32), _visible: bool) {}
}

#[cfg(test)]
pub(crate) fn media_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests;
