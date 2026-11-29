#![cfg_attr(not(target_os = "android"), allow(dead_code))]
//! Low-latency non-blocking AAudio PCM16 player for Android with disconnect recovery
//! and stream format validation.

use std::time::{Duration, Instant};

use rc_audio::{AudioPlayer, PcmFrame};

#[allow(dead_code)]
const AAUDIO_ERROR_DISCONNECTED: i32 = -899;
const MAX_REOPEN_BACKOFF: Duration = Duration::from_millis(1_000);
const BASE_REOPEN_BACKOFF_MS: u64 = 50;

#[cfg(target_os = "android")]
mod sys {
    use std::ffi::c_void;

    #[repr(C)]
    pub struct AAudioStreamBuilder {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct AAudioStream {
        _private: [u8; 0],
    }

    pub const AAUDIO_OK: i32 = 0;
    pub const AAUDIO_DIRECTION_OUTPUT: i32 = 0;
    pub const AAUDIO_FORMAT_PCM_I16: i32 = 1;
    pub const AAUDIO_SHARING_MODE_EXCLUSIVE: i32 = 0;
    pub const AAUDIO_SHARING_MODE_SHARED: i32 = 1;
    pub const AAUDIO_PERFORMANCE_MODE_LOW_LATENCY: i32 = 12;
    pub const AAUDIO_USAGE_GAME: i32 = 14;
    pub const AAUDIO_CONTENT_TYPE_MUSIC: i32 = 2;

    #[link(name = "aaudio")]
    extern "C" {
        pub fn AAudio_createStreamBuilder(builder: *mut *mut AAudioStreamBuilder) -> i32;
        pub fn AAudioStreamBuilder_delete(builder: *mut AAudioStreamBuilder) -> i32;
        pub fn AAudioStreamBuilder_setDirection(builder: *mut AAudioStreamBuilder, direction: i32);
        pub fn AAudioStreamBuilder_setSampleRate(
            builder: *mut AAudioStreamBuilder,
            sample_rate: i32,
        );
        pub fn AAudioStreamBuilder_setChannelCount(
            builder: *mut AAudioStreamBuilder,
            channel_count: i32,
        );
        pub fn AAudioStreamBuilder_setFormat(builder: *mut AAudioStreamBuilder, format: i32);
        pub fn AAudioStreamBuilder_setSharingMode(
            builder: *mut AAudioStreamBuilder,
            sharing_mode: i32,
        );
        pub fn AAudioStreamBuilder_setPerformanceMode(builder: *mut AAudioStreamBuilder, mode: i32);
        pub fn AAudioStreamBuilder_setUsage(builder: *mut AAudioStreamBuilder, usage: i32);
        pub fn AAudioStreamBuilder_setContentType(
            builder: *mut AAudioStreamBuilder,
            content_type: i32,
        );
        pub fn AAudioStreamBuilder_openStream(
            builder: *mut AAudioStreamBuilder,
            stream: *mut *mut AAudioStream,
        ) -> i32;
        pub fn AAudioStream_requestStart(stream: *mut AAudioStream) -> i32;
        pub fn AAudioStream_requestStop(stream: *mut AAudioStream) -> i32;
        pub fn AAudioStream_close(stream: *mut AAudioStream) -> i32;
        pub fn AAudioStream_write(
            stream: *mut AAudioStream,
            buffer: *const c_void,
            num_frames: i32,
            timeout_nanoseconds: i64,
        ) -> i32;
        pub fn AAudioStream_getSampleRate(stream: *mut AAudioStream) -> i32;
        pub fn AAudioStream_getChannelCount(stream: *mut AAudioStream) -> i32;
        pub fn AAudioStream_getFramesPerBurst(stream: *mut AAudioStream) -> i32;
        pub fn AAudioStream_setBufferSizeInFrames(
            stream: *mut AAudioStream,
            num_frames: i32,
        ) -> i32;
    }
}

struct OpenedStream<S> {
    stream: S,
    actual_sample_rate: i32,
    actual_channels: i32,
}

trait AudioStreamBackend: Send {
    type Stream: Send;

    fn open_stream(
        &mut self,
        sample_rate: i32,
        channels: i32,
    ) -> Result<OpenedStream<Self::Stream>, String>;

    fn write_frames(&mut self, stream: &mut Self::Stream, samples: &[i16], num_frames: i32) -> i32;

    fn close_stream(&mut self, stream: Self::Stream);
}

fn adapt_pcm_into(
    src: &[i16],
    src_sr: u32,
    src_ch: u8,
    dst_sr: u32,
    dst_ch: u8,
    out: &mut Vec<i16>,
) {
    out.clear();
    let s_ch = usize::from(src_ch);
    let d_ch = usize::from(dst_ch);
    if s_ch == 0 || d_ch == 0 || src_sr == 0 || dst_sr == 0 {
        return;
    }
    let src_frames = src.len() / s_ch;
    if src_frames == 0 {
        return;
    }

    let sample_at = |frame_idx: usize, ch: usize| -> i16 {
        let base = frame_idx * s_ch;
        match (s_ch, d_ch, ch) {
            (1, 2, _) => src[base],
            (2, 1, _) => ((i32::from(src[base]) + i32::from(src[base + 1])) / 2) as i16,
            _ => src[base + ch.min(s_ch - 1)],
        }
    };

    if src_sr == dst_sr {
        out.reserve(src_frames * d_ch);
        for f in 0..src_frames {
            for c in 0..d_ch {
                out.push(sample_at(f, c));
            }
        }
        return;
    }

    let dst_frames =
        (((src_frames as u64) * u64::from(dst_sr)) / u64::from(src_sr)).max(1) as usize;
    out.reserve(dst_frames * d_ch);
    for df in 0..dst_frames {
        let pos = (df as f64) * (f64::from(src_sr) / f64::from(dst_sr));
        let idx0 = (pos as usize).min(src_frames - 1);
        let idx1 = (idx0 + 1).min(src_frames - 1);
        let frac = pos - (idx0 as f64);
        for c in 0..d_ch {
            let s0 = f64::from(sample_at(idx0, c));
            let s1 = f64::from(sample_at(idx1, c));
            let interp = s0 + (s1 - s0) * frac;
            out.push(
                interp
                    .round()
                    .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16,
            );
        }
    }
}

struct AAudioPlayerInner<B: AudioStreamBackend> {
    backend: B,
    stream: Option<B::Stream>,
    requested_sample_rate: u32,
    requested_channels: u8,
    stream_sample_rate: u32,
    stream_channels: u8,
    muted: bool,
    stopped: bool,
    reopen_attempts: u32,
    next_reopen_at: Option<Instant>,
    scratch: Vec<i16>,
}

impl<B: AudioStreamBackend> AAudioPlayerInner<B> {
    fn open_with_backend(mut backend: B, sample_rate: u32, channels: u8) -> Result<Self, String> {
        if !(8_000..=192_000).contains(&sample_rate) {
            return Err(format!("unsupported audio sample rate: {sample_rate}"));
        }
        if channels == 0 || channels > 2 {
            return Err(format!("unsupported audio channel count: {channels}"));
        }
        let safe_sr = i32::try_from(sample_rate)
            .map_err(|_| format!("invalid audio sample rate: {sample_rate}"))?;
        let safe_ch = i32::from(channels);

        let opened = backend.open_stream(safe_sr, safe_ch)?;
        if opened.actual_channels <= 0 || opened.actual_channels > 2 {
            backend.close_stream(opened.stream);
            return Err(format!(
                "AAudio opened with unsupported channel count: {}",
                opened.actual_channels
            ));
        }
        if opened.actual_sample_rate <= 0 {
            backend.close_stream(opened.stream);
            return Err(format!(
                "AAudio opened with invalid sample rate: {}",
                opened.actual_sample_rate
            ));
        }

        Ok(Self {
            backend,
            stream: Some(opened.stream),
            requested_sample_rate: sample_rate,
            requested_channels: channels,
            stream_sample_rate: opened.actual_sample_rate as u32,
            stream_channels: opened.actual_channels as u8,
            muted: false,
            stopped: false,
            reopen_attempts: 0,
            next_reopen_at: None,
            scratch: Vec::new(),
        })
    }

    fn close_stream_if_open(&mut self) {
        if let Some(stream) = self.stream.take() {
            self.backend.close_stream(stream);
        }
    }

    fn schedule_reopen_backoff(&mut self) {
        let shift = self.reopen_attempts.min(5);
        self.reopen_attempts = self.reopen_attempts.saturating_add(1);
        let delay = Duration::from_millis(BASE_REOPEN_BACKOFF_MS.saturating_mul(1u64 << shift))
            .min(MAX_REOPEN_BACKOFF);
        self.next_reopen_at = Some(Instant::now() + delay);
    }

    fn try_reopen(&mut self) -> Result<(), String> {
        self.close_stream_if_open();
        let sr = self.requested_sample_rate as i32;
        let ch = i32::from(self.requested_channels);
        match self.backend.open_stream(sr, ch) {
            Ok(opened) => {
                if opened.actual_channels <= 0
                    || opened.actual_channels > 2
                    || opened.actual_sample_rate <= 0
                {
                    self.backend.close_stream(opened.stream);
                    self.schedule_reopen_backoff();
                    return Err(format!(
                        "AAudio reopened with invalid format: {}Hz {}ch",
                        opened.actual_sample_rate, opened.actual_channels
                    ));
                }
                self.stream_sample_rate = opened.actual_sample_rate as u32;
                self.stream_channels = opened.actual_channels as u8;
                self.stream = Some(opened.stream);
                self.reopen_attempts = 0;
                self.next_reopen_at = None;
                Ok(())
            }
            Err(err) => {
                self.schedule_reopen_backoff();
                Err(err)
            }
        }
    }

    fn push_frame(&mut self, frame: &PcmFrame) -> Result<(), String> {
        if self.stopped {
            return Err("AAudioPlayer has been stopped".to_string());
        }
        if frame.channels == 0 || frame.channels > 2 || frame.sample_rate == 0 {
            return Err(format!(
                "unsupported audio frame format: {}Hz {}ch",
                frame.sample_rate, frame.channels
            ));
        }
        if self.muted || frame.samples.is_empty() {
            return Ok(());
        }

        if self.stream.is_none() {
            if let Some(deadline) = self.next_reopen_at {
                if Instant::now() < deadline {
                    return Err(
                        "AAudio stream disconnected; waiting for reopen backoff".to_string()
                    );
                }
            }
            self.try_reopen()?;
        }

        let stream_sr = self.stream_sample_rate;
        let stream_ch = self.stream_channels;
        let direct_match = frame.sample_rate == stream_sr && frame.channels == stream_ch;
        let samples: &[i16] = if direct_match {
            &frame.samples
        } else {
            adapt_pcm_into(
                &frame.samples,
                frame.sample_rate,
                frame.channels,
                stream_sr,
                stream_ch,
                &mut self.scratch,
            );
            &self.scratch
        };

        let ch = usize::from(stream_ch.max(1));
        let num_frames = (samples.len() / ch) as i32;
        if num_frames <= 0 {
            return Ok(());
        }

        let written = {
            let stream = self
                .stream
                .as_mut()
                .ok_or_else(|| "AAudio stream unavailable".to_string())?;
            self.backend.write_frames(stream, samples, num_frames)
        };

        if written >= 0 {
            self.reopen_attempts = 0;
            self.next_reopen_at = None;
            return Ok(());
        }

        // Write error (e.g. AAUDIO_ERROR_DISCONNECTED = -899): close dead stream and attempt reopen.
        self.close_stream_if_open();
        self.try_reopen().map_err(|reopen_err| {
            format!("AAudioStream_write failed (code={written}); reopen failed: {reopen_err}")
        })?;

        // Stream reopened (potentially with updated stream_sample_rate / stream_channels); retry write once.
        let retry_samples: &[i16] = if frame.sample_rate == self.stream_sample_rate
            && frame.channels == self.stream_channels
        {
            &frame.samples
        } else {
            adapt_pcm_into(
                &frame.samples,
                frame.sample_rate,
                frame.channels,
                self.stream_sample_rate,
                self.stream_channels,
                &mut self.scratch,
            );
            &self.scratch
        };
        let retry_ch = usize::from(self.stream_channels.max(1));
        let retry_frames = (retry_samples.len() / retry_ch) as i32;
        if retry_frames <= 0 {
            return Ok(());
        }
        let retry_written = {
            let stream = self
                .stream
                .as_mut()
                .ok_or_else(|| "AAudio stream missing after reopen".to_string())?;
            self.backend
                .write_frames(stream, retry_samples, retry_frames)
        };
        if retry_written < 0 {
            self.close_stream_if_open();
            self.schedule_reopen_backoff();
            return Err(format!(
                "AAudioStream_write failed after reopen (initial={written}, retry={retry_written})"
            ));
        }
        Ok(())
    }

    fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }

    fn is_muted(&self) -> bool {
        self.muted
    }

    fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.close_stream_if_open();
    }
}

impl<B: AudioStreamBackend> Drop for AAudioPlayerInner<B> {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(target_os = "android")]
struct NdkStreamHandle(*mut sys::AAudioStream);

#[cfg(target_os = "android")]
unsafe impl Send for NdkStreamHandle {}

#[cfg(target_os = "android")]
struct NdkAudioBackend;

#[cfg(target_os = "android")]
impl AudioStreamBackend for NdkAudioBackend {
    type Stream = NdkStreamHandle;

    fn open_stream(
        &mut self,
        sample_rate: i32,
        channels: i32,
    ) -> Result<OpenedStream<Self::Stream>, String> {
        let mut last_err = "AAudio failed to open output stream".to_string();
        for sharing_mode in [
            sys::AAUDIO_SHARING_MODE_EXCLUSIVE,
            sys::AAUDIO_SHARING_MODE_SHARED,
        ] {
            let mut builder: *mut sys::AAudioStreamBuilder = std::ptr::null_mut();
            let res = unsafe { sys::AAudio_createStreamBuilder(&mut builder) };
            if res != sys::AAUDIO_OK || builder.is_null() {
                return Err(format!("AAudio_createStreamBuilder failed: {res}"));
            }
            unsafe {
                sys::AAudioStreamBuilder_setDirection(builder, sys::AAUDIO_DIRECTION_OUTPUT);
                sys::AAudioStreamBuilder_setSampleRate(builder, sample_rate);
                sys::AAudioStreamBuilder_setChannelCount(builder, channels);
                sys::AAudioStreamBuilder_setFormat(builder, sys::AAUDIO_FORMAT_PCM_I16);
                sys::AAudioStreamBuilder_setSharingMode(builder, sharing_mode);
                sys::AAudioStreamBuilder_setPerformanceMode(
                    builder,
                    sys::AAUDIO_PERFORMANCE_MODE_LOW_LATENCY,
                );
                sys::AAudioStreamBuilder_setUsage(builder, sys::AAUDIO_USAGE_GAME);
                sys::AAudioStreamBuilder_setContentType(builder, sys::AAUDIO_CONTENT_TYPE_MUSIC);
            }
            let mut stream: *mut sys::AAudioStream = std::ptr::null_mut();
            let open_res = unsafe { sys::AAudioStreamBuilder_openStream(builder, &mut stream) };
            unsafe {
                sys::AAudioStreamBuilder_delete(builder);
            }
            if open_res != sys::AAUDIO_OK || stream.is_null() {
                last_err = format!("AAudioStreamBuilder_openStream failed: {open_res}");
                continue;
            }

            let actual_sr = unsafe { sys::AAudioStream_getSampleRate(stream) };
            let actual_ch = unsafe { sys::AAudioStream_getChannelCount(stream) };
            if actual_ch <= 0 || actual_ch > 2 || actual_sr <= 0 {
                unsafe {
                    let _ = sys::AAudioStream_close(stream);
                }
                last_err = format!(
                    "AAudio returned unsupported stream format: {actual_sr}Hz {actual_ch}ch"
                );
                continue;
            }

            unsafe {
                let burst = sys::AAudioStream_getFramesPerBurst(stream);
                if burst > 0 {
                    let _ = sys::AAudioStream_setBufferSizeInFrames(stream, burst * 2);
                }
                let start_res = sys::AAudioStream_requestStart(stream);
                if start_res != sys::AAUDIO_OK {
                    let _ = sys::AAudioStream_close(stream);
                    last_err = format!("AAudioStream_requestStart failed: {start_res}");
                    continue;
                }
            }
            return Ok(OpenedStream {
                stream: NdkStreamHandle(stream),
                actual_sample_rate: actual_sr,
                actual_channels: actual_ch,
            });
        }
        Err(last_err)
    }

    fn write_frames(&mut self, stream: &mut Self::Stream, samples: &[i16], num_frames: i32) -> i32 {
        unsafe {
            sys::AAudioStream_write(
                stream.0,
                samples.as_ptr() as *const std::ffi::c_void,
                num_frames,
                0,
            )
        }
    }

    fn close_stream(&mut self, stream: Self::Stream) {
        if !stream.0.is_null() {
            unsafe {
                let _ = sys::AAudioStream_requestStop(stream.0);
                let _ = sys::AAudioStream_close(stream.0);
            }
        }
    }
}

#[cfg(target_os = "android")]
pub struct AAudioPlayer {
    inner: AAudioPlayerInner<NdkAudioBackend>,
}

#[cfg(target_os = "android")]
impl AAudioPlayer {
    pub fn open(sample_rate: u32, channels: u8) -> Result<Self, String> {
        let inner = AAudioPlayerInner::open_with_backend(NdkAudioBackend, sample_rate, channels)?;
        Ok(Self { inner })
    }
}

#[cfg(target_os = "android")]
impl AudioPlayer for AAudioPlayer {
    fn push_frame(&mut self, frame: &PcmFrame) -> Result<(), String> {
        self.inner.push_frame(frame)
    }

    fn set_muted(&mut self, muted: bool) {
        self.inner.set_muted(muted);
    }

    fn is_muted(&self) -> bool {
        self.inner.is_muted()
    }

    fn stop(&mut self) {
        self.inner.stop();
    }
}

#[cfg(not(target_os = "android"))]
pub struct AAudioPlayer;

#[cfg(not(target_os = "android"))]
impl AAudioPlayer {
    pub fn open(_sample_rate: u32, _channels: u8) -> Result<Self, String> {
        Err("AAudio is only available on Android".to_string())
    }
}

#[cfg(not(target_os = "android"))]
impl AudioPlayer for AAudioPlayer {
    fn push_frame(&mut self, _frame: &PcmFrame) -> Result<(), String> {
        Ok(())
    }
    fn set_muted(&mut self, _muted: bool) {}
    fn is_muted(&self) -> bool {
        false
    }
    fn stop(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct MockState {
        open_results: VecDeque<Result<(i32, i32), String>>,
        write_results: VecDeque<i32>,
        written_samples: Vec<Vec<i16>>,
        open_count: usize,
        close_count: usize,
    }

    struct MockAudioBackend {
        state: Arc<Mutex<MockState>>,
    }

    impl AudioStreamBackend for MockAudioBackend {
        type Stream = usize;

        fn open_stream(
            &mut self,
            sample_rate: i32,
            channels: i32,
        ) -> Result<OpenedStream<Self::Stream>, String> {
            let mut st = self.state.lock().unwrap();
            st.open_count += 1;
            let id = st.open_count;
            if let Some(next) = st.open_results.pop_front() {
                let (actual_sr, actual_ch) = next?;
                return Ok(OpenedStream {
                    stream: id,
                    actual_sample_rate: actual_sr,
                    actual_channels: actual_ch,
                });
            }
            Ok(OpenedStream {
                stream: id,
                actual_sample_rate: sample_rate,
                actual_channels: channels,
            })
        }

        fn write_frames(
            &mut self,
            _stream: &mut Self::Stream,
            samples: &[i16],
            num_frames: i32,
        ) -> i32 {
            let mut st = self.state.lock().unwrap();
            if let Some(res) = st.write_results.pop_front() {
                if res >= 0 {
                    st.written_samples.push(samples.to_vec());
                }
                return res;
            }
            st.written_samples.push(samples.to_vec());
            num_frames
        }

        fn close_stream(&mut self, _stream: Self::Stream) {
            self.state.lock().unwrap().close_count += 1;
        }
    }

    #[test]
    fn rejects_invalid_requested_or_readback_channel_counts() {
        let state = Arc::new(Mutex::new(MockState::default()));
        assert!(AAudioPlayerInner::open_with_backend(
            MockAudioBackend {
                state: Arc::clone(&state),
            },
            48_000,
            0,
        )
        .is_err());
        assert!(AAudioPlayerInner::open_with_backend(
            MockAudioBackend {
                state: Arc::clone(&state),
            },
            48_000,
            6,
        )
        .is_err());

        // Readback channel count == 0 or > 2 must close stream and return Err.
        {
            let mut st = state.lock().unwrap();
            st.open_results.push_back(Ok((48_000, 0)));
            st.open_results.push_back(Ok((48_000, 4)));
        }
        assert!(AAudioPlayerInner::open_with_backend(
            MockAudioBackend {
                state: Arc::clone(&state),
            },
            48_000,
            2,
        )
        .is_err());
        assert!(AAudioPlayerInner::open_with_backend(
            MockAudioBackend {
                state: Arc::clone(&state),
            },
            48_000,
            2,
        )
        .is_err());
        assert_eq!(state.lock().unwrap().close_count, 2);
    }

    #[test]
    fn recovers_from_aaudio_disconnected_and_applies_backoff_on_reopen_failure() {
        let state = Arc::new(Mutex::new(MockState::default()));
        let mut player = AAudioPlayerInner::open_with_backend(
            MockAudioBackend {
                state: Arc::clone(&state),
            },
            48_000,
            2,
        )
        .expect("open");

        let frame = PcmFrame {
            sample_rate: 48_000,
            channels: 2,
            timestamp_us: 0,
            samples: vec![100, -100, 200, -200],
        };

        // First write hits AAUDIO_ERROR_DISCONNECTED (-899); reopen succeeds and retry writes cleanly.
        state
            .lock()
            .unwrap()
            .write_results
            .push_back(AAUDIO_ERROR_DISCONNECTED);
        player
            .push_frame(&frame)
            .expect("disconnect should recover via reopen");
        {
            let st = state.lock().unwrap();
            assert_eq!(st.open_count, 2);
            assert_eq!(st.close_count, 1);
            assert_eq!(st.written_samples.len(), 1);
        }

        // Second disconnect where reopen fails: returns Err (not silent Ok) and enters bounded backoff.
        {
            let mut st = state.lock().unwrap();
            st.write_results.push_back(AAUDIO_ERROR_DISCONNECTED);
            st.open_results
                .push_back(Err("device disconnected".to_string()));
        }
        assert!(player.push_frame(&frame).is_err());
        assert!(player.next_reopen_at.is_some());
        // Immediate subsequent push within backoff window returns Err instead of silently dropping.
        assert!(player.push_frame(&frame).is_err());
        assert_eq!(state.lock().unwrap().open_count, 3);

        player.set_muted(true);
        assert!(player.is_muted());
        player.set_muted(false);
        assert!(!player.is_muted());
    }

    #[test]
    fn adapts_when_aaudio_grants_different_sample_rate_or_channels() {
        let state = Arc::new(Mutex::new(MockState::default()));
        state
            .lock()
            .unwrap()
            .open_results
            .push_back(Ok((48_000, 2)));
        let mut player = AAudioPlayerInner::open_with_backend(
            MockAudioBackend {
                state: Arc::clone(&state),
            },
            44_100,
            1,
        )
        .expect("open");

        let mono_frame = PcmFrame {
            sample_rate: 44_100,
            channels: 1,
            timestamp_us: 0,
            samples: vec![1000; 441],
        };
        player
            .push_frame(&mono_frame)
            .expect("adapted frame should play instead of silently dropping");
        let st = state.lock().unwrap();
        assert_eq!(st.written_samples.len(), 1);
        // 441 mono samples @ 44.1kHz -> ~480 stereo frames (960 i16 samples) @ 48kHz
        assert_eq!(st.written_samples[0].len(), 480 * 2);
    }
}
