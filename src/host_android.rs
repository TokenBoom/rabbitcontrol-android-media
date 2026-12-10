//! Android Host-mode capture, passthrough H.264/HEVC hardware encoder bridge, and remote input queue.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rc_capture::{CaptureBackend, CapturedFrame, DisplayInfo, FrameTexture, InvalidationReason};
use rc_encode::{BitstreamFormat, Codec, EncodedFrame, Encoder, EncoderCaps};
use rc_input::{InputEvent, InputInjector, MouseButton};
use rc_pipeline::PipelineConfig;
use rc_types::{
    CaptureSeq, CpuFrame, DisplayId, FrameKind, PixelFormat, Resolution, Result, Timestamp,
};
use serde::Serialize;

const MAX_FRAME_QUEUE: usize = 16;
const MAX_CMD_QUEUE: usize = 32;
const MAX_INPUT_QUEUE: usize = 256;
const REQUEST_IDR_COOLDOWN: Duration = Duration::from_millis(350);
const MAX_PTS_LAG_US: i64 = 1_000_000;
/// Grace window after Kotlin polls `HostEncoderCommand::Start { codec: "hevc" }` before a
/// mismatched H.264 keyframe (with no matching HEVC keyframe) triggers non-fatal timeout fallback.
const CODEC_MISMATCH_GRACE: Duration = Duration::from_millis(1_400);
const PIXEL_SCROLL_STEP_PX: i32 = 24;
const WHEEL_ACCUM_RESET_TIMEOUT: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WheelAxis {
    Vertical,
    Horizontal,
}

#[derive(Debug, Default)]
struct WheelPixelAccumulator {
    accum_x: i32,
    accum_y: i32,
    last_axis: Option<WheelAxis>,
    last_at: Option<Instant>,
}

impl WheelPixelAccumulator {
    fn reset(&mut self) {
        self.accum_x = 0;
        self.accum_y = 0;
        self.last_axis = None;
        self.last_at = None;
    }

    fn step_axis(accum: &mut i32, delta_px: i16) -> i16 {
        let delta = i32::from(delta_px);
        if delta == 0 {
            return 0;
        }
        if *accum != 0 && (*accum > 0) != (delta > 0) {
            *accum = 0;
        }
        let total = accum.saturating_add(delta);
        let lines = total / PIXEL_SCROLL_STEP_PX;
        *accum = total % PIXEL_SCROLL_STEP_PX;
        i16::try_from(lines).unwrap_or(if lines < 0 { i16::MIN } else { i16::MAX })
    }

    /// Accumulates `MouseWheelPixel` sub-line deltas into discrete lines while suppressing
    /// cross-axis micro-jitter (at most 1 single-axis command per input event).
    ///
    /// Returns `(lines, horizontal)` where `lines` preserves the raw sign of the dominant pixel
    /// delta (`dy` for vertical, `dx` for horizontal).
    fn push_pixel(&mut self, dx: i16, dy: i16, now: Instant) -> Option<(i16, bool)> {
        if dx == 0 && dy == 0 {
            return None;
        }
        if let Some(prev) = self.last_at {
            if now.saturating_duration_since(prev) >= WHEEL_ACCUM_RESET_TIMEOUT {
                self.reset();
            }
        }
        self.last_at = Some(now);

        let abs_x = i32::from(dx).abs();
        let abs_y = i32::from(dy).abs();
        let axis = if abs_y > abs_x {
            WheelAxis::Vertical
        } else if abs_x > abs_y {
            WheelAxis::Horizontal
        } else {
            self.last_axis.unwrap_or(WheelAxis::Vertical)
        };

        if self.last_axis.is_none() {
            self.last_axis = Some(axis);
        }

        match axis {
            WheelAxis::Vertical => {
                let lines = Self::step_axis(&mut self.accum_y, dy);
                if lines != 0 {
                    self.accum_x = 0;
                    self.last_axis = Some(WheelAxis::Vertical);
                    Some((lines, false))
                } else {
                    None
                }
            }
            WheelAxis::Horizontal => {
                let lines = Self::step_axis(&mut self.accum_x, dx);
                if lines != 0 {
                    self.accum_y = 0;
                    self.last_axis = Some(WheelAxis::Horizontal);
                    Some((lines, true))
                } else {
                    None
                }
            }
        }
    }
}

struct InputQueueState {
    queue: VecDeque<HostInputCommand>,
    wheel_accum: WheelPixelAccumulator,
}

struct FrameQueueState {
    packets: VecDeque<AndroidEncodedPacket>,
    /// 一旦因队满丢弃过非关键帧（或新会话刚启动等待首个 IDR），置为 `true`：
    /// 丢弃所有后续非关键帧，直到真正 `is_keyframe == true` 的关键帧到达才清除并恢复入队。
    drop_until_keyframe: bool,
    expected_codec: Codec,
    start_epoch: u64,
    start_drained_at: Option<Instant>,
    saw_mismatched_keyframe: bool,
    saw_matched_keyframe: bool,
    /// Mid-session codec mismatch start timestamp (active session OEM HEVC->H.264 downgrade).
    mismatched_since: Option<Instant>,
    /// Active NDK surface encoder generation owning this queue, or `None` in Kotlin passthrough mode.
    native_generation: Option<u64>,
    /// Set by `rc-host-ndk-enc` when the native `AMediaCodec` hits a fatal output error or unexpected EOS.
    native_encoder_failed: bool,
}

struct EncoderCmdState {
    queue: VecDeque<HostEncoderCommand>,
    last_idr_requested_at: Option<Instant>,
    idr_deferred: bool,
    idr_deferred_at: Option<Instant>,
    pending_start_epoch: Option<u64>,
}

/// Marker attached to a sentinel `CapturedFrame` when Kotlin's encoder silently fell back from
/// HEVC to H.264 so `AndroidPassthroughEncoder::encode` returns a non-fatal `Error::Timeout`
/// that trips `host_bridge::check_encode_overload_fallback()`.
struct CodecMismatchSentinel;

/// Marker attached to a sentinel `CapturedFrame` when the Rust NDK `AMediaCodec` host encoder
/// hits a fatal output error or unexpected HAL EOS:
/// - HEVC `AndroidNdkHostEncoder::encode()` returns non-fatal `Error::Timeout` (15 paced ticks -> H.264).
/// - H.264 `AndroidNdkHostEncoder::encode()` returns fatal `Error::Encoder` (clean pipeline teardown).
pub(crate) struct NativeEncoderFailedSentinel;

static CLOCK_ORIGIN: OnceLock<Instant> = OnceLock::new();
static NEXT_START_EPOCH: AtomicU64 = AtomicU64::new(1);
static SCREEN_METRICS: OnceLock<Mutex<(u32, u32)>> = OnceLock::new();
static FRAME_QUEUE: OnceLock<(Mutex<FrameQueueState>, Condvar)> = OnceLock::new();
static ENCODER_CMDS: OnceLock<Mutex<EncoderCmdState>> = OnceLock::new();
static INPUT_EVENTS: OnceLock<Mutex<InputQueueState>> = OnceLock::new();

#[derive(Debug, Clone)]
pub struct AndroidEncodedPacket {
    pub data: Vec<u8>,
    pub is_keyframe: bool,
    pub timestamp_us: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostEncoderCommand {
    Start {
        width: u32,
        height: u32,
        fps: u32,
        bitrate_bps: u32,
        codec: &'static str,
    },
    Stop,
    SetBitrate {
        bps: u32,
    },
    RequestIdr,
    /// Native NDK surface handoff mode: instructs Kotlin to call `Core.acquireHostInputSurface(surface_generation)`
    /// and bind the returned Java `Surface` to its reusable `VirtualDisplay` at `width x height`.
    AttachSurface {
        width: u32,
        height: u32,
        surface_generation: u64,
        codec: &'static str,
    },
    /// Native NDK surface handoff mode: monotonic watermark detach command.
    /// Instructs Kotlin to detach `VirtualDisplay.surface = null` and release any Java `Surface`
    /// whose `active_generation <= surface_generation` (ignoring only `active_generation > surface_generation`),
    /// and MUST NOT block on synchronous wallpaper preview capture.
    DetachSurface {
        surface_generation: u64,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostInputCommand {
    MouseMove {
        x: u16,
        y: u16,
    },
    MouseButton {
        button: u8,
        pressed: bool,
    },
    /// Android touchscreen swipe scroll command consumed by `RabbitAccessibilityService.doMouseWheel`
    /// (`ex = sx + step`, `ey = sy + step`):
    /// - `horizontal == false`: `delta > 0` swipes down (scrolls viewport up), `delta < 0` swipes up (scrolls viewport down).
    /// - `horizontal == true`: `delta > 0` swipes right (scrolls viewport left), `delta < 0` swipes left (scrolls viewport right).
    MouseWheel {
        delta: i16,
        horizontal: bool,
    },
    Key {
        scancode: u16,
        pressed: bool,
        modifiers: u8,
    },
    LockScreen,
}

fn frame_queue() -> &'static (Mutex<FrameQueueState>, Condvar) {
    FRAME_QUEUE.get_or_init(|| {
        (
            Mutex::new(FrameQueueState {
                packets: VecDeque::with_capacity(MAX_FRAME_QUEUE),
                drop_until_keyframe: false,
                expected_codec: Codec::H264,
                start_epoch: 0,
                start_drained_at: None,
                saw_mismatched_keyframe: false,
                saw_matched_keyframe: false,
                mismatched_since: None,
                native_generation: None,
                native_encoder_failed: false,
            }),
            Condvar::new(),
        )
    })
}

fn encoder_cmds() -> &'static Mutex<EncoderCmdState> {
    ENCODER_CMDS.get_or_init(|| {
        Mutex::new(EncoderCmdState {
            queue: VecDeque::with_capacity(MAX_CMD_QUEUE),
            last_idr_requested_at: None,
            idr_deferred: false,
            idr_deferred_at: None,
            pending_start_epoch: None,
        })
    })
}

fn input_events() -> &'static Mutex<InputQueueState> {
    INPUT_EVENTS.get_or_init(|| {
        Mutex::new(InputQueueState {
            queue: VecDeque::with_capacity(MAX_INPUT_QUEUE),
            wheel_accum: WheelPixelAccumulator::default(),
        })
    })
}

pub fn host_clock_us() -> u64 {
    let origin = CLOCK_ORIGIN.get_or_init(Instant::now);
    origin.elapsed().as_micros() as u64
}

pub fn set_host_screen_metrics(width: u32, height: u32) {
    let w = (width.max(2)) & !1;
    let h = (height.max(2)) & !1;
    let lock = SCREEN_METRICS.get_or_init(|| Mutex::new((1080, 2400)));
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = (w, h);
}

pub fn current_screen_resolution() -> Resolution {
    let lock = SCREEN_METRICS.get_or_init(|| Mutex::new((1080, 2400)));
    let (w, h) = *lock.lock().unwrap_or_else(|e| e.into_inner());
    Resolution::new(w.max(2), h.max(2))
}

pub fn reset_host_queues() {
    {
        let mut fq = frame_queue().0.lock().unwrap_or_else(|e| e.into_inner());
        fq.packets.clear();
        fq.drop_until_keyframe = false;
        fq.expected_codec = Codec::H264;
        fq.start_epoch = 0;
        fq.start_drained_at = None;
        fq.saw_mismatched_keyframe = false;
        fq.saw_matched_keyframe = false;
        fq.mismatched_since = None;
        fq.native_generation = None;
        fq.native_encoder_failed = false;
    }
    {
        let mut cmds = encoder_cmds().lock().unwrap_or_else(|e| e.into_inner());
        cmds.queue.clear();
        cmds.last_idr_requested_at = None;
        cmds.idr_deferred = false;
        cmds.idr_deferred_at = None;
        cmds.pending_start_epoch = None;
    }
    {
        let mut input = input_events().lock().unwrap_or_else(|e| e.into_inner());
        input.queue.clear();
        input.wheel_accum.reset();
    }
    crate::host_encoder::surface::clear_all_native_surface();
    crate::host_encoder::surface::reset_host_encoder_diagnostics();
}

fn enqueue_cmd_bounded(queue: &mut VecDeque<HostEncoderCommand>, cmd: HostEncoderCommand) {
    while queue.len() >= MAX_CMD_QUEUE {
        // 尽量避免淘汰 Start/Stop 生命周期控制命令，优先淘汰较旧的 SetBitrate/RequestIdr。
        if let Some(pos) = queue.iter().position(|c| {
            matches!(
                c,
                HostEncoderCommand::SetBitrate { .. } | HostEncoderCommand::RequestIdr
            )
        }) {
            queue.remove(pos);
        } else {
            queue.pop_front();
        }
    }
    queue.push_back(cmd);
}

fn push_encoder_command(cmd: HostEncoderCommand) {
    push_encoder_command_with_epoch(cmd, None, Instant::now());
}

pub(crate) fn push_detach_surface_command(surface_generation: u64) {
    push_encoder_command(HostEncoderCommand::DetachSurface { surface_generation });
}

pub(crate) fn push_encoder_command_at(cmd: HostEncoderCommand, now: Instant) {
    push_encoder_command_with_epoch(cmd, None, now);
}

pub(crate) fn push_encoder_command_with_epoch(
    cmd: HostEncoderCommand,
    start_epoch: Option<u64>,
    now: Instant,
) {
    let mut state = encoder_cmds().lock().unwrap_or_else(|e| e.into_inner());
    match cmd {
        HostEncoderCommand::RequestIdr => {
            if state
                .queue
                .iter()
                .any(|c| matches!(c, HostEncoderCommand::RequestIdr))
            {
                return;
            }
            if state
                .last_idr_requested_at
                .is_some_and(|prev| now.saturating_duration_since(prev) < REQUEST_IDR_COOLDOWN)
            {
                // 冷却期内绝不静默丢弃请求：标记延迟补发，由 1–4ms 轮询的
                // `drain_host_encoder_commands` 到点刷出，杜绝静屏 60s 冻屏。
                state.idr_deferred = true;
                state.idr_deferred_at = Some(now);
                return;
            }
            state.idr_deferred = false;
            state.idr_deferred_at = None;
            state.last_idr_requested_at = Some(now);
            enqueue_cmd_bounded(&mut state.queue, HostEncoderCommand::RequestIdr);
        }
        HostEncoderCommand::Start { codec, .. } => {
            // Start 本身会启动新编码器或立刻在 Kotlin 侧触发 IDR，移除冗余前置 RequestIdr 并重置冷却。
            state
                .queue
                .retain(|c| !matches!(c, HostEncoderCommand::RequestIdr));
            // 切换到非 H.264（HEVC）时折叠同批未消费的前置 Stop，避免 Kotlin `HostManager`
            // 收到 Stop 后触发异步 `captureScreenPreviewJpeg` 持锁阻塞 900ms；
            // 回退到 H.264 时保留前置 Stop，确保在 Kotlin 静默回退后强制重建编码器并重绑 Surface 立即出首帧 IDR。
            if codec != "h264" {
                state
                    .queue
                    .retain(|c| !matches!(c, HostEncoderCommand::Stop));
            }
            state.last_idr_requested_at = Some(now);
            state.idr_deferred = false;
            state.idr_deferred_at = None;
            state.pending_start_epoch = start_epoch;
            enqueue_cmd_bounded(&mut state.queue, cmd);
        }
        HostEncoderCommand::Stop => {
            state.last_idr_requested_at = None;
            state.idr_deferred = false;
            state.idr_deferred_at = None;
            state.pending_start_epoch = None;
            enqueue_cmd_bounded(&mut state.queue, cmd);
        }
        HostEncoderCommand::SetBitrate { bps } => {
            if let Some(HostEncoderCommand::SetBitrate { bps: last_bps }) = state.queue.back_mut() {
                *last_bps = bps;
                return;
            }
            enqueue_cmd_bounded(&mut state.queue, HostEncoderCommand::SetBitrate { bps });
        }
        HostEncoderCommand::AttachSurface {
            surface_generation, ..
        } => {
            // 严格单调世代守卫：若队列中已有更新世代的 AttachSurface 或 >= 当前世代的 DetachSurface，忽略过期 Attach。
            if state.queue.iter().any(|c| {
                matches!(
                    c,
                    HostEncoderCommand::AttachSurface {
                        surface_generation: g,
                        ..
                    } if *g > surface_generation
                ) || matches!(
                    c,
                    HostEncoderCommand::DetachSurface {
                        surface_generation: g
                    } if *g >= surface_generation
                )
            }) {
                return;
            }
            // 折叠同批未消费的旧 AttachSurface / DetachSurface 及透传控制命令，
            // 避免切分辨率或切编解码时让 Kotlin 侧先解绑再重绑。
            // 注：DetachSurface 采用单调水位线语义（active_gen <= detach_gen），因此折叠旧 Detach 绝不漏解绑。
            state.queue.retain(|c| {
                !matches!(
                    c,
                    HostEncoderCommand::AttachSurface { .. }
                        | HostEncoderCommand::DetachSurface { .. }
                        | HostEncoderCommand::RequestIdr
                        | HostEncoderCommand::SetBitrate { .. }
                )
            });
            state.last_idr_requested_at = None;
            state.idr_deferred = false;
            state.idr_deferred_at = None;
            state.pending_start_epoch = None;
            enqueue_cmd_bounded(&mut state.queue, cmd);
        }
        HostEncoderCommand::DetachSurface { surface_generation } => {
            // 若队列中已有更新世代的 AttachSurface 或 >= 当前世代的 DetachSurface，当前旧世代 DetachSurface 已过时，直接忽略。
            if state.queue.iter().any(|c| {
                matches!(
                    c,
                    HostEncoderCommand::AttachSurface {
                        surface_generation: g,
                        ..
                    } if *g > surface_generation
                ) || matches!(
                    c,
                    HostEncoderCommand::DetachSurface {
                        surface_generation: g
                    } if *g >= surface_generation
                )
            }) {
                return;
            }
            // 移除尚未消费的同代/旧代 AttachSurface 以及更旧世代的 DetachSurface，收敛为单一单调水位线。
            state.queue.retain(|c| {
                !matches!(
                    c,
                    HostEncoderCommand::AttachSurface {
                        surface_generation: g,
                        ..
                    } if *g <= surface_generation
                ) && !matches!(
                    c,
                    HostEncoderCommand::DetachSurface {
                        surface_generation: g
                    } if *g < surface_generation
                )
            });
            state.last_idr_requested_at = None;
            state.idr_deferred = false;
            state.idr_deferred_at = None;
            state.pending_start_epoch = None;
            enqueue_cmd_bounded(&mut state.queue, cmd);
        }
    }
}

fn clear_deferred_idr_at(arrival: Instant) {
    let mut state = encoder_cmds().lock().unwrap_or_else(|e| e.into_inner());
    if state.idr_deferred && state.idr_deferred_at.is_none_or(|t| t <= arrival) {
        state.idr_deferred = false;
        state.idr_deferred_at = None;
    }
}

pub fn drain_host_encoder_commands() -> Vec<HostEncoderCommand> {
    drain_host_encoder_commands_at(Instant::now())
}

pub(crate) fn drain_host_encoder_commands_at(now: Instant) -> Vec<HostEncoderCommand> {
    let (cmds, drained_epoch) = {
        let mut state = encoder_cmds().lock().unwrap_or_else(|e| e.into_inner());
        if state.idr_deferred
            && state
                .last_idr_requested_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= REQUEST_IDR_COOLDOWN)
        {
            state.idr_deferred = false;
            state.idr_deferred_at = None;
            state.last_idr_requested_at = Some(now);
            if !state
                .queue
                .iter()
                .any(|c| matches!(c, HostEncoderCommand::RequestIdr))
            {
                enqueue_cmd_bounded(&mut state.queue, HostEncoderCommand::RequestIdr);
            }
        }
        let cmds: Vec<HostEncoderCommand> = state.queue.drain(..).collect();
        let last_lifecycle_is_start = cmds
            .iter()
            .rev()
            .find(|c| {
                matches!(
                    c,
                    HostEncoderCommand::Start { .. }
                        | HostEncoderCommand::Stop
                        | HostEncoderCommand::AttachSurface { .. }
                        | HostEncoderCommand::DetachSurface { .. }
                )
            })
            .is_some_and(|c| matches!(c, HostEncoderCommand::Start { .. }));
        let drained_epoch = if last_lifecycle_is_start {
            state.pending_start_epoch.take()
        } else {
            None
        };
        (cmds, drained_epoch)
    };
    // 严格在释放 ENCODER_CMDS 锁之后更新 FRAME_QUEUE，保持全局零嵌套锁，并按 epoch 防过期覆盖。
    if let Some(ep) = drained_epoch {
        let mut fq = frame_queue().0.lock().unwrap_or_else(|e| e.into_inner());
        if fq.start_epoch == ep {
            fq.start_drained_at = Some(now);
        }
    }
    cmds
}

pub fn drain_host_input_events() -> Vec<HostInputCommand> {
    input_events()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .queue
        .drain(..)
        .collect()
}

fn enqueue_input_cmd(queue: &mut VecDeque<HostInputCommand>, cmd: HostInputCommand) {
    match cmd {
        HostInputCommand::MouseMove { x, y } => {
            if let Some(HostInputCommand::MouseMove {
                x: last_x,
                y: last_y,
            }) = queue.back_mut()
            {
                *last_x = x;
                *last_y = y;
                return;
            }
        }
        HostInputCommand::MouseWheel { delta, horizontal } => {
            if delta == 0 {
                return;
            }
            if let Some(HostInputCommand::MouseWheel {
                delta: last_delta,
                horizontal: last_horiz,
            }) = queue.back_mut()
            {
                if *last_horiz == horizontal {
                    let merged = last_delta.saturating_add(delta);
                    if merged == 0 {
                        queue.pop_back();
                    } else {
                        *last_delta = merged;
                    }
                    return;
                }
            }
        }
        HostInputCommand::MouseButton { .. }
        | HostInputCommand::Key { .. }
        | HostInputCommand::LockScreen => {}
    }

    while queue.len() >= MAX_INPUT_QUEUE {
        queue.pop_front();
    }
    queue.push_back(cmd);
}

pub fn push_lock_screen() {
    let mut state = input_events().lock().unwrap_or_else(|e| e.into_inner());
    state.wheel_accum.reset();
    enqueue_input_cmd(&mut state.queue, HostInputCommand::LockScreen);
}

enum FramePushPostAction {
    None,
    RequestIdr,
    ClearDeferredIdr,
}

pub fn push_host_encoded_frame(data: Vec<u8>, is_keyframe: bool) {
    push_host_encoded_frame_with_timestamp(data, is_keyframe, 0);
}

pub fn push_host_encoded_frame_with_timestamp(
    data: Vec<u8>,
    is_keyframe: bool,
    timestamp_delta_us: i64,
) {
    push_host_encoded_frame_with_timestamp_at(
        data,
        is_keyframe,
        timestamp_delta_us,
        host_clock_us(),
        Instant::now(),
    );
}

#[cfg(test)]
pub(crate) fn push_host_encoded_frame_at(data: Vec<u8>, is_keyframe: bool, now: Instant) {
    push_host_encoded_frame_with_timestamp_at(data, is_keyframe, 0, host_clock_us(), now);
}

pub(crate) fn push_host_encoded_frame_with_timestamp_at(
    data: Vec<u8>,
    is_keyframe: bool,
    timestamp_delta_us: i64,
    clock_us: u64,
    now: Instant,
) {
    if data.is_empty() {
        return;
    }
    let detected_codec = if is_keyframe {
        crate::annexb::detect_keyframe_codec(&data)
    } else {
        None
    };
    let lag_us: u64 = if (-MAX_PTS_LAG_US..=0).contains(&timestamp_delta_us) {
        timestamp_delta_us.unsigned_abs()
    } else {
        0
    };
    let pkt = AndroidEncodedPacket {
        data,
        is_keyframe,
        timestamp_us: clock_us.saturating_sub(lag_us),
    };
    let post_action = {
        let (lock, cvar) = frame_queue();
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.native_generation.is_some() {
            // Native NDK surface encoder owns this queue; drop late Kotlin passthrough frames.
            FramePushPostAction::None
        } else if is_keyframe {
            if detected_codec.is_some_and(|actual| actual != state.expected_codec) {
                // 拦截跨编解码切换瞬间残留的旧编解码器关键帧，或 Kotlin 运行时静默回退产生的错配帧。
                // 仅在 Kotlin 已领走最新 Start 命令后才标记 `saw_mismatched_keyframe`，避免旧编码器尾帧误触发熔断。
                state.packets.clear();
                state.drop_until_keyframe = true;
                if state.start_drained_at.is_some() {
                    state.saw_mismatched_keyframe = true;
                    if state.saw_matched_keyframe && state.mismatched_since.is_none() {
                        // 活跃会话中途遇 OEM MediaCodec ERROR_RECLAIMED 静默降级为 H.264：
                        // 记录首次错配时刻并发出 1 次节流 RequestIdr 探测；若健康编码器恢复发回
                        // 匹配关键帧则清零，否则过 CODEC_MISMATCH_GRACE 后自动降级熔断。
                        state.mismatched_since = Some(now);
                        FramePushPostAction::RequestIdr
                    } else {
                        FramePushPostAction::None
                    }
                } else {
                    FramePushPostAction::None
                }
            } else {
                if state.drop_until_keyframe || state.packets.len() >= MAX_FRAME_QUEUE {
                    state.packets.clear();
                }
                state.drop_until_keyframe = false;
                state.saw_matched_keyframe = true;
                state.saw_mismatched_keyframe = false;
                state.mismatched_since = None;
                state.packets.push_back(pkt);
                cvar.notify_one();
                FramePushPostAction::ClearDeferredIdr
            }
        } else if state.drop_until_keyframe {
            // 已在进入 drop_until_keyframe 的跃迁时刻（或 Start 时）触发过 IDR 请求，
            // 等待期间不再以 60Hz 重复争用 ENCODER_CMDS 锁与覆写 idr_deferred_at。
            FramePushPostAction::None
        } else if state.packets.len() >= MAX_FRAME_QUEUE {
            // 若队列尾部已存在更新的完整 GOP 起点（kf_idx > 0），仅裁剪其前的过时 GOP，
            // 保留完整新 GOP 并直接入队当前 P 帧，零断链、无需额外 RequestIdr。
            if let Some(kf_idx) = state
                .packets
                .iter()
                .rposition(|p| p.is_keyframe)
                .filter(|&idx| idx > 0)
            {
                state.packets.drain(..kf_idx);
                state.packets.push_back(pkt);
                cvar.notify_one();
                FramePushPostAction::None
            } else {
                // 队列同属单一在途 GOP：严禁切掉中间 P 帧；仅保留队首关键帧（若有），
                // 清空全部非关键帧并置位 `drop_until_keyframe = true`，等待新 IDR 完整恢复。
                let front_kf = if state.packets.front().is_some_and(|p| p.is_keyframe) {
                    state.packets.pop_front()
                } else {
                    None
                };
                state.packets.clear();
                if let Some(kf) = front_kf {
                    state.packets.push_back(kf);
                }
                state.drop_until_keyframe = true;
                FramePushPostAction::RequestIdr
            }
        } else {
            state.packets.push_back(pkt);
            cvar.notify_one();
            FramePushPostAction::None
        }
    };
    // 严格先释放 FRAME_QUEUE 锁再操作 ENCODER_CMDS，杜绝嵌套锁竞争/死锁。
    match post_action {
        FramePushPostAction::None => {}
        FramePushPostAction::RequestIdr => {
            push_encoder_command_at(HostEncoderCommand::RequestIdr, now);
        }
        FramePushPostAction::ClearDeferredIdr => {
            clear_deferred_idr_at(now);
        }
    }
}

/// Pushes an encoded frame directly from the Rust NDK `rc-host-ndk-enc` worker thread into
/// `FRAME_QUEUE` without crossing JNI or touching `ENCODER_CMDS`.
///
/// - Rejects stale/cross-generation packets when `fq.native_generation != Some(generation)`.
/// - Returns `true` iff a queue-overflow GOP drop occurred and the worker should request an IDR
///   through its local [`crate::host_encoder::surface::IdrThrottleState`].
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn push_native_host_encoded_frame(
    generation: u64,
    data: Vec<u8>,
    is_keyframe: bool,
    timestamp_delta_us: i64,
) -> bool {
    push_native_host_encoded_frame_at(
        generation,
        data,
        is_keyframe,
        timestamp_delta_us,
        host_clock_us(),
    )
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn push_native_host_encoded_frame_at(
    generation: u64,
    data: Vec<u8>,
    is_keyframe: bool,
    timestamp_delta_us: i64,
    clock_us: u64,
) -> bool {
    if data.is_empty() || generation == 0 {
        return false;
    }
    let lag_us: u64 = if (-MAX_PTS_LAG_US..=0).contains(&timestamp_delta_us) {
        timestamp_delta_us.unsigned_abs()
    } else {
        0
    };
    let pkt = AndroidEncodedPacket {
        data,
        is_keyframe,
        timestamp_us: clock_us.saturating_sub(lag_us),
    };
    let (lock, cvar) = frame_queue();
    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
    if state.native_generation != Some(generation) {
        return false;
    }
    if is_keyframe {
        if state.drop_until_keyframe || state.packets.len() >= MAX_FRAME_QUEUE {
            state.packets.clear();
        }
        state.drop_until_keyframe = false;
        state.saw_matched_keyframe = true;
        state.saw_mismatched_keyframe = false;
        state.mismatched_since = None;
        state.packets.push_back(pkt);
        cvar.notify_one();
        false
    } else if state.drop_until_keyframe {
        crate::host_encoder::surface::record_host_encoder_drop();
        false
    } else if state.packets.len() >= MAX_FRAME_QUEUE {
        if let Some(kf_idx) = state
            .packets
            .iter()
            .rposition(|p| p.is_keyframe)
            .filter(|&idx| idx > 0)
        {
            state.packets.drain(..kf_idx);
            state.packets.push_back(pkt);
            cvar.notify_one();
            false
        } else {
            let front_kf = if state.packets.front().is_some_and(|p| p.is_keyframe) {
                state.packets.pop_front()
            } else {
                None
            };
            state.packets.clear();
            if let Some(kf) = front_kf {
                state.packets.push_back(kf);
            }
            state.drop_until_keyframe = true;
            crate::host_encoder::surface::record_host_encoder_drop();
            true
        }
    } else {
        state.packets.push_back(pkt);
        cvar.notify_one();
        false
    }
}

/// Marks the active native NDK encoder generation as fatally failed so `AndroidCaptureBackend`
/// emits paced [`NativeEncoderFailedSentinel`] frames on its normal `timeout` cadence (0% CPU spin).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn signal_native_encoder_failed(generation: u64) {
    if generation == 0 {
        return;
    }
    let mut state = frame_queue().0.lock().unwrap_or_else(|e| e.into_inner());
    if state.native_generation == Some(generation) {
        state.native_encoder_failed = true;
    }
}

/// Host capture backend fed by Android MediaProjection + hardware MediaCodec H.264/HEVC encoder.
pub struct AndroidCaptureBackend {
    resolution: Resolution,
    codec: Codec,
    clock_origin_us: u64,
    last_rel_us: u64,
    seq: u64,
    native_surface_generation: Option<u64>,
}

impl AndroidCaptureBackend {
    pub fn new(cfg: &PipelineConfig) -> Self {
        Self::new_at(cfg, Instant::now())
    }

    pub(crate) fn new_at(cfg: &PipelineConfig, now: Instant) -> Self {
        let epoch = NEXT_START_EPOCH.fetch_add(1, Ordering::Relaxed);
        // Step 1 (leaf lock NATIVE_HOST_SURFACE): atomically claim any matching NDK encoder surface.
        let native_attach = crate::host_encoder::surface::claim_pending_native_attach(cfg.codec);
        let native_generation = native_attach.as_ref().map(|a| a.generation);

        // Step 2 (leaf lock FRAME_QUEUE): reset queue and bind generation before exposing surface/Start.
        // Reading `control.is_failed()` AFTER binding `fq.native_generation` closes the startup window
        // where `rc-host-ndk-enc` fails before `create_capture` runs (happens-before via FRAME_QUEUE).
        {
            let mut fq = frame_queue().0.lock().unwrap_or_else(|e| e.into_inner());
            fq.packets.clear();
            // 新管线启动等待首个真 IDR，拦截旧编码器在 Start/AttachSurface 生效前残留的尾 P 帧与旧 codec 帧。
            fq.drop_until_keyframe = true;
            fq.expected_codec = cfg.codec;
            fq.start_epoch = epoch;
            fq.start_drained_at = None;
            fq.saw_mismatched_keyframe = false;
            fq.saw_matched_keyframe = false;
            fq.mismatched_since = None;
            fq.native_generation = native_generation;
            fq.native_encoder_failed = native_attach
                .as_ref()
                .is_some_and(|a| a.control.is_failed());
        }

        // Step 3 (leaf lock ENCODER_CMDS): emit AttachSurface (native NDK) or Start (legacy passthrough).
        if let Some(attach) = native_attach {
            push_encoder_command_with_epoch(
                HostEncoderCommand::AttachSurface {
                    width: attach.width,
                    height: attach.height,
                    surface_generation: attach.generation,
                    codec: cfg.codec.as_str(),
                },
                None,
                now,
            );
        } else {
            push_encoder_command_with_epoch(
                HostEncoderCommand::Start {
                    width: cfg.resolution.width.max(2),
                    height: cfg.resolution.height.max(2),
                    fps: cfg.fps.clamp(1, 120),
                    bitrate_bps: cfg.bitrate_bps.max(500_000),
                    codec: cfg.codec.as_str(),
                },
                Some(epoch),
                now,
            );
        }
        Self {
            resolution: cfg.resolution,
            codec: cfg.codec,
            clock_origin_us: cfg.clock_origin_us.unwrap_or_else(host_clock_us),
            last_rel_us: 0,
            seq: 0,
            native_surface_generation: native_generation,
        }
    }

    pub(crate) fn next_frame_at(
        &mut self,
        timeout: Duration,
        now: Instant,
    ) -> Result<Option<CapturedFrame>> {
        let (lock, cvar) = frame_queue();
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (mut guard, _) = cvar
            .wait_timeout_while(guard, timeout, |s| s.packets.is_empty())
            .unwrap_or_else(|e| e.into_inner());
        if let Some(pkt) = guard.packets.pop_front() {
            drop(guard);

            let raw_rel = pkt.timestamp_us.saturating_sub(self.clock_origin_us);
            let rel_us = if self.seq == 0 {
                raw_rel
            } else {
                raw_rel.max(self.last_rel_us.saturating_add(1))
            };
            self.last_rel_us = rel_us;
            self.seq = self.seq.saturating_add(1);

            let ts = Timestamp(u32::try_from(rel_us).unwrap_or(u32::MAX));
            return Ok(Some(CapturedFrame {
                texture: FrameTexture::Cpu(CpuFrame {
                    width: 1,
                    height: 1,
                    format: PixelFormat::Bgra8,
                    stride: 4,
                    data: vec![0; 4],
                }),
                timestamp: ts,
                dirty: None,
                seq: CaptureSeq(self.seq),
                is_repeat: false,
                resource_guard: Some(Arc::new(pkt)),
            }));
        }

        let emit_native_failed = self.native_surface_generation.is_some()
            && guard.native_generation == self.native_surface_generation
            && guard.native_encoder_failed;
        let passthrough_mode =
            self.native_surface_generation.is_none() && guard.native_generation.is_none();
        let startup_mismatch = !guard.saw_matched_keyframe
            && guard.saw_mismatched_keyframe
            && guard
                .start_drained_at
                .is_some_and(|t| now.saturating_duration_since(t) >= CODEC_MISMATCH_GRACE);
        let mid_session_mismatch = guard.saw_matched_keyframe
            && guard.start_drained_at.is_some()
            && guard
                .mismatched_since
                .is_some_and(|t| now.saturating_duration_since(t) >= CODEC_MISMATCH_GRACE);
        let emit_mismatch = passthrough_mode
            && self.codec != Codec::H264
            && guard.expected_codec == self.codec
            && (startup_mismatch || mid_session_mismatch);
        drop(guard);

        if emit_native_failed {
            self.seq = self.seq.saturating_add(1);
            let ts = Timestamp(u32::try_from(self.last_rel_us).unwrap_or(u32::MAX));
            return Ok(Some(CapturedFrame {
                texture: FrameTexture::Cpu(CpuFrame {
                    width: 1,
                    height: 1,
                    format: PixelFormat::Bgra8,
                    stride: 4,
                    data: vec![0; 4],
                }),
                timestamp: ts,
                dirty: None,
                seq: CaptureSeq(self.seq),
                is_repeat: false,
                resource_guard: Some(Arc::new(NativeEncoderFailedSentinel)),
            }));
        }

        if emit_mismatch {
            // 不推进 `self.last_rel_us`，避免干扰后续正常帧的单调时间戳基线。
            self.seq = self.seq.saturating_add(1);
            let ts = Timestamp(u32::try_from(self.last_rel_us).unwrap_or(u32::MAX));
            return Ok(Some(CapturedFrame {
                texture: FrameTexture::Cpu(CpuFrame {
                    width: 1,
                    height: 1,
                    format: PixelFormat::Bgra8,
                    stride: 4,
                    data: vec![0; 4],
                }),
                timestamp: ts,
                dirty: None,
                seq: CaptureSeq(self.seq),
                is_repeat: false,
                resource_guard: Some(Arc::new(CodecMismatchSentinel)),
            }));
        }
        Ok(None)
    }
}

impl Drop for AndroidCaptureBackend {
    fn drop(&mut self) {
        if let Some(gen) = self.native_surface_generation {
            if crate::host_encoder::surface::mark_surface_detached(gen) {
                push_detach_surface_command(gen);
            }
        } else {
            push_encoder_command(HostEncoderCommand::Stop);
        }
    }
}

impl CaptureBackend for AndroidCaptureBackend {
    fn next_frame(&mut self, timeout: Duration) -> Result<Option<CapturedFrame>> {
        self.next_frame_at(timeout, Instant::now())
    }

    fn poll_invalidation(&mut self) -> Option<InvalidationReason> {
        None
    }

    fn rebuild(&mut self) -> Result<()> {
        if let Some(gen) = self.native_surface_generation {
            let _ = crate::host_encoder::surface::request_active_native_idr(Some(gen));
        } else {
            push_encoder_command(HostEncoderCommand::RequestIdr);
        }
        Ok(())
    }

    fn display_info(&self) -> DisplayInfo {
        DisplayInfo {
            id: DisplayId(0),
            resolution: self.resolution,
            scale: 1.0,
            hdr: false,
        }
    }
}

/// Zero-copy pass-through encoder: Android MediaCodec Surface already emitted Annex-B H.264/HEVC.
pub struct AndroidPassthroughEncoder {
    codec: Codec,
}

impl AndroidPassthroughEncoder {
    pub fn new(codec: Codec) -> Self {
        Self { codec }
    }
}

impl Encoder for AndroidPassthroughEncoder {
    fn is_pre_encoded_passthrough(&self) -> bool {
        true
    }

    fn encode(
        &mut self,
        frame: &CapturedFrame,
        _force_idr: bool,
        _deadline_ts: Timestamp,
    ) -> Result<EncodedFrame> {
        if frame
            .resource_guard
            .as_ref()
            .is_some_and(|g| g.is::<CodecMismatchSentinel>())
        {
            // 返回非致命 `Error::Timeout`（`is_fatal() == false`），使 `HostPipeline` 累加
            // `consecutive_encode_overloads` 并由 `host_bridge::check_encode_overload_fallback`
            // 熔断 HEVC 自动切回 H.264，而非致命终止整条管线。
            return Err(rc_types::Error::Timeout(Duration::from_millis(16)));
        }
        let Some(pkt) = frame
            .resource_guard
            .as_ref()
            .and_then(|g| g.downcast_ref::<AndroidEncodedPacket>())
        else {
            return Err(rc_types::Error::Encoder(
                "missing AndroidEncodedPacket on host frame".to_string(),
            ));
        };
        // 预编码透传模式的所有关键帧请求均通过 `Encoder::request_idr()` 单一入口节流派发，
        // 严禁在此按每帧 `force_idr` 重复触发，杜绝绕过 `deferred_idr_request` 的双 IDR 碰撞与 350ms 风暴。
        Ok(EncodedFrame {
            data: pkt.data.clone(),
            kind: if pkt.is_keyframe {
                FrameKind::Idr
            } else {
                FrameKind::P
            },
            is_keyframe: pkt.is_keyframe,
            encode_done_ts: frame.timestamp,
        })
    }

    fn capabilities(&self) -> EncoderCaps {
        let profiles: &'static [u8] = match self.codec {
            Codec::Hevc => &[1],
            _ => &[66, 77, 100],
        };
        EncoderCaps {
            codec: self.codec,
            hardware: true,
            max_resolution: Resolution::new(3840, 2160),
            bitstream_format: BitstreamFormat::AnnexB,
            profiles,
        }
    }

    fn set_bitrate(&mut self, bps: u32) -> Result<()> {
        if bps == 0 {
            return Err(rc_types::Error::InvalidConfig(
                "bitrate must be > 0".to_string(),
            ));
        }
        push_encoder_command(HostEncoderCommand::SetBitrate { bps });
        Ok(())
    }

    fn request_idr(&mut self) {
        push_encoder_command(HostEncoderCommand::RequestIdr);
    }

    fn flush(&mut self) -> Result<Vec<EncodedFrame>> {
        Ok(Vec::new())
    }
}

pub struct AndroidInputInjector;

pub(crate) fn inject_input_events_at(events: &[InputEvent], now: Instant) {
    let mut state = input_events().lock().unwrap_or_else(|e| e.into_inner());
    for ev in events {
        match *ev {
            InputEvent::MouseMove { x, y } => {
                enqueue_input_cmd(&mut state.queue, HostInputCommand::MouseMove { x, y });
            }
            InputEvent::MouseButton { button, pressed } => {
                state.wheel_accum.reset();
                let code = match button {
                    MouseButton::Left => 0,
                    MouseButton::Right => 1,
                    MouseButton::Middle => 2,
                    MouseButton::X1 => 3,
                    MouseButton::X2 => 4,
                };
                enqueue_input_cmd(
                    &mut state.queue,
                    HostInputCommand::MouseButton {
                        button: code,
                        pressed,
                    },
                );
            }
            InputEvent::MouseWheel { delta, horizontal } => {
                if delta != 0 {
                    state.wheel_accum.reset();
                    // `rc-input` defines horizontal `delta > 0` as scrolling the viewport right,
                    // which requires swiping left (`sx + step < sx`, i.e., `delta < 0`) on Android.
                    let android_delta = if horizontal {
                        delta.saturating_neg()
                    } else {
                        delta
                    };
                    enqueue_input_cmd(
                        &mut state.queue,
                        HostInputCommand::MouseWheel {
                            delta: android_delta,
                            horizontal,
                        },
                    );
                }
            }
            InputEvent::MouseWheelPixel { dx, dy } => {
                // `MouseWheelPixel` uses CGEvent pixel direction (`dy > 0` = scroll viewport up / swipe down,
                // `dx > 0` = scroll viewport left / swipe right), which matches Android `sx + step` / `sy + step` directly.
                if let Some((delta, horizontal)) = state.wheel_accum.push_pixel(dx, dy, now) {
                    enqueue_input_cmd(
                        &mut state.queue,
                        HostInputCommand::MouseWheel { delta, horizontal },
                    );
                }
            }
            InputEvent::Key {
                scancode,
                pressed,
                modifiers,
            } => {
                state.wheel_accum.reset();
                enqueue_input_cmd(
                    &mut state.queue,
                    HostInputCommand::Key {
                        scancode,
                        pressed,
                        modifiers,
                    },
                );
            }
            InputEvent::Sync => {}
        }
    }
}

impl InputInjector for AndroidInputInjector {
    fn inject(&mut self, events: &[InputEvent]) -> Result<()> {
        inject_input_events_at(events, Instant::now());
        Ok(())
    }

    fn set_screen_size(&mut self, _w: u32, _h: u32) {}
}

#[cfg(test)]
pub(crate) fn host_queue_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static HOST_QUEUE_TEST_LOCK: Mutex<()> = Mutex::new(());
    HOST_QUEUE_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
#[path = "host_android_tests.rs"]
mod tests;
