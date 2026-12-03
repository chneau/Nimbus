use std::collections::VecDeque;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError};
use nimbus_media::audio::{CHANNELS, OpusDecoder, SAMPLE_RATE};
use nimbus_media::video::{VideoDecoder, VideoFrame};
use parking_lot::Mutex;
use xcloud::stream::{Command, EncodedAudioPacket, StreamEvent, VideoReceiver};

use crate::audio_out::{self, AudioOut, AudioStats};
use crate::shared::Shared;

pub use crate::audio_out::AudioStatsSnapshot;

const STALL_RESET: Duration = Duration::from_secs(3);
const TARGET_TOLERANCE: Duration = Duration::from_millis(2);

pub struct DecodedPicture {
    pub frame: VideoFrame,
    pub rtp_timestamp: u32,
    pub arrival: Instant,
    pub decode_start: Instant,
    pub decoded: Instant,
}

#[derive(Debug, Clone, Default)]
pub struct DecodeStats {
    pub backend: &'static str,
    pub decoded_frames: u64,
    pub skipped_frames: u64,
    pub dropped_for_keyframe: u64,
    pub decode_ms_avg: f32,
    pub decode_ms_max: f32,
    pub width: u32,
    pub height: u32,
    pub zero_copy: bool,
    pub stream_fps: f32,
    pub target_fps: u32,
    pub target_skipped: u64,
}

#[derive(Default)]
pub struct Mailbox {
    slot: Mutex<Option<DecodedPicture>>,
}

impl Mailbox {
    pub fn take(&self) -> Option<DecodedPicture> {
        self.slot.lock().take()
    }

    fn put(&self, p: DecodedPicture) -> bool {
        let mut slot = self.slot.lock();
        let Some(current) = slot.as_ref() else {
            *slot = Some(p);
            return false;
        };
        if p.rtp_timestamp.wrapping_sub(current.rtp_timestamp) as i32 <= 0 {
            return true;
        }
        *slot = Some(p);
        true
    }
}

pub struct VideoPipeline {
    pub mailbox: Arc<Mailbox>,
    pub stats: Arc<Mutex<DecodeStats>>,
    thread: Option<JoinHandle<()>>,
}

impl VideoPipeline {
    pub fn spawn(
        rx: VideoReceiver,
        shared: Arc<Shared>,
        notify: Sender<()>,
        events: Sender<StreamEvent>,
        software_decode: bool,
        width: u32,
        height: u32,
    ) -> Self {
        let mailbox = Arc::new(Mailbox::default());
        let stats = Arc::new(Mutex::new(DecodeStats::default()));
        let thread = {
            let mailbox = mailbox.clone();
            let stats = stats.clone();
            std::thread::Builder::new()
                .name("video-decode".into())
                .spawn(move || {
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        video_thread(
                            rx,
                            shared,
                            notify,
                            mailbox,
                            stats,
                            software_decode,
                            (width, height),
                        )
                    }));
                    if let Err(payload) = outcome {
                        let message = crate::diagnostics::panic_payload(&payload);
                        tracing::error!("video thread stopped: {message}");
                        if events
                            .send(StreamEvent::Disconnected(
                                "The video decoder stopped unexpectedly.".into(),
                            ))
                            .is_err()
                        {
                            tracing::warn!("stream event channel already closed");
                        }
                    }
                })
                .expect("spawn video thread")
        };
        Self {
            mailbox,
            stats,
            thread: Some(thread),
        }
    }

    pub fn join(mut self) {
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn request_keyframe(shared: &Shared) {
    if let Some(h) = shared.stream.lock().clone() {
        h.send(Command::RequestKeyframe);
    }
}

fn open_decoder(software: bool, width: u32, height: u32) -> Option<VideoDecoder> {
    let opened = {
        #[cfg(target_os = "linux")]
        {
            let _ = (width, height);
            if software {
                VideoDecoder::new_software()
            } else {
                VideoDecoder::new()
            }
        }
        #[cfg(target_os = "windows")]
        {
            VideoDecoder::new(width, height, software)
        }
        #[cfg(target_os = "macos")]
        {
            let _ = (software, width, height);
            VideoDecoder::new()
        }
    };
    match opened {
        Ok(d) => Some(d),
        Err(e) => {
            tracing::error!("cannot create video decoder: {e}");
            None
        }
    }
}

fn video_thread(
    rx: VideoReceiver,
    shared: Arc<Shared>,
    notify: Sender<()>,
    mailbox: Arc<Mailbox>,
    stats: Arc<Mutex<DecodeStats>>,
    software_decode: bool,
    size: (u32, u32),
) {
    let (width, height) = size;
    raise_priority();
    let Some(mut dec) = open_decoder(software_decode, width, height) else {
        return;
    };
    stats.lock().backend = dec.backend();
    let mut have_decoded = false;
    let mut waiting_for_keyframe = true;
    let mut last_output = Instant::now();
    let mut last_reset: Option<Instant> = None;
    let mut avg = 0f32;
    let mut last_slow_stage = Instant::now();
    let mut samples: VecDeque<Instant> = VecDeque::new();
    let mut target_next: Option<Instant> = None;
    let mut target_fps = 0u32;

    loop {
        let f = match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(f) => f,
            Err(RecvTimeoutError::Timeout) => {
                let now = Instant::now();
                if have_decoded
                    && now.duration_since(last_output) >= STALL_RESET
                    && last_reset.is_none_or(|t| now.duration_since(t) >= STALL_RESET * 2)
                {
                    tracing::warn!("video decoder stalled; resetting");
                    let Some(next) = open_decoder(software_decode, width, height) else {
                        break;
                    };
                    dec = next;
                    stats.lock().backend = dec.backend();
                    last_output = now;
                    last_reset = Some(now);
                    request_keyframe(&shared);
                    waiting_for_keyframe = true;
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if !f.contiguous && !f.keyframe && !waiting_for_keyframe {
            tracing::debug!("video frame loss; waiting for keyframe");
            waiting_for_keyframe = true;
        }
        if f.needs_keyframe && !f.keyframe && !waiting_for_keyframe {
            waiting_for_keyframe = true;
            request_keyframe(&shared);
        }
        if f.keyframe {
            if waiting_for_keyframe {
                tracing::info!("video keyframe received; resuming");
            }
            waiting_for_keyframe = false;
        }
        if waiting_for_keyframe {
            stats.lock().dropped_for_keyframe += 1;
            continue;
        }

        let decode_start = Instant::now();
        match dec.decode(&f.data, f.rtp_timestamp as i64, f.keyframe) {
            Ok(Some(frame)) => {
                have_decoded = true;
                let decoded = Instant::now();
                last_output = decoded;
                let ms = decoded.duration_since(decode_start).as_secs_f32() * 1000.0;
                if ms >= 25.0 && decoded.duration_since(last_slow_stage) >= Duration::from_secs(1) {
                    tracing::warn!(
                        stage = "avcodec_send/receive",
                        ms,
                        width = frame.width,
                        height = frame.height,
                        backend = dec.backend(),
                        "video consumer stage slow"
                    );
                    last_slow_stage = decoded;
                }
                avg = if avg == 0.0 {
                    ms
                } else {
                    avg * 0.95 + ms * 0.05
                };
                samples.push_back(decoded);
                let cutoff = decoded
                    .checked_sub(Duration::from_secs(2))
                    .unwrap_or(decoded);
                while samples.front().is_some_and(|t| *t < cutoff) {
                    samples.pop_front();
                }
                let sample_count = samples.len();
                let stream_fps = if sample_count > 1 {
                    let first = samples.front().copied().unwrap_or(decoded);
                    let secs = decoded.saturating_duration_since(first).as_secs_f32();
                    if secs > 0.0 {
                        sample_count as f32 / secs
                    } else {
                        0.0
                    }
                } else {
                    0.0
                };
                let present_target = shared.present_fps();
                if target_fps != present_target {
                    target_fps = present_target;
                    target_next = None;
                }
                let target_skipped = if target_fps > 0 && target_fps as f32 + 1.0 < stream_fps {
                    let interval = Duration::from_secs_f64(1.0 / target_fps as f64);
                    let mut next = target_next.unwrap_or(decoded);
                    if decoded + TARGET_TOLERANCE < next {
                        true
                    } else {
                        while next <= decoded + TARGET_TOLERANCE {
                            next += interval;
                        }
                        target_next = Some(next);
                        false
                    }
                } else {
                    target_next = None;
                    false
                };
                {
                    let mut s = stats.lock();
                    s.decoded_frames += 1;
                    s.decode_ms_avg = avg;
                    s.decode_ms_max = s.decode_ms_max.max(ms) * 0.999;
                    s.width = frame.width;
                    s.height = frame.height;
                    s.zero_copy = frame.is_zero_copy();
                    s.stream_fps = stream_fps;
                    s.target_fps = target_fps;
                    if target_skipped {
                        s.target_skipped += 1;
                    }
                }
                if target_skipped {
                    continue;
                }
                let replaced = mailbox.put(DecodedPicture {
                    frame,
                    rtp_timestamp: f.rtp_timestamp,
                    arrival: f.arrival,
                    decode_start,
                    decoded,
                });
                if replaced {
                    stats.lock().skipped_frames += 1;
                }
                if !shared.menu_open() {
                    match notify.try_send(()) {
                        Ok(()) | Err(TrySendError::Full(_)) => {}
                        Err(TrySendError::Disconnected(_)) => break,
                    }
                }
            }
            Ok(None) => {}
            Err(e) => {
                if !have_decoded {
                    continue;
                }
                tracing::warn!("decode error: {e}");
                if !waiting_for_keyframe {
                    waiting_for_keyframe = true;
                    request_keyframe(&shared);
                }
                stats.lock().backend = dec.backend();
            }
        }
    }
    tracing::debug!("video decode thread exiting");
}

pub struct AudioPipeline {
    thread: Option<JoinHandle<()>>,
    stats: Arc<AudioStats>,
}

impl AudioPipeline {
    pub fn spawn(
        rx: Receiver<EncodedAudioPacket>,
        buffer_ms: u32,
        events: Sender<StreamEvent>,
    ) -> Self {
        let stats = Arc::new(AudioStats::default());
        let thread_stats = stats.clone();
        let thread = std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    audio_thread(rx, buffer_ms, thread_stats)
                }));
                if let Err(payload) = outcome {
                    let message = crate::diagnostics::panic_payload(&payload);
                    tracing::error!("audio thread stopped: {message}");
                    if events
                        .send(StreamEvent::Disconnected(
                            "The audio decoder stopped unexpectedly.".into(),
                        ))
                        .is_err()
                    {
                        tracing::warn!("stream event channel already closed");
                    }
                }
            })
            .expect("spawn audio thread");
        Self {
            thread: Some(thread),
            stats,
        }
    }

    pub fn stats(&self) -> AudioStatsSnapshot {
        self.stats.snapshot()
    }

    pub fn join(mut self) {
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn audio_thread(rx: Receiver<EncodedAudioPacket>, buffer_ms: u32, stats: Arc<AudioStats>) {
    debug_assert_eq!(CHANNELS, 2);
    let mut dec = match OpusDecoder::new() {
        Ok(d) => d,
        Err(e) => {
            tracing::error!("opus decoder: {e}");
            while rx.recv().is_ok() {}
            return;
        }
    };
    let muted = audio_out::muted();
    stats.muted(muted);
    if muted {
        tracing::info!("audio muted (automated run or NIMBUS_MUTE)");
    }
    let mut out: Option<AudioOut> = None;
    let mut retry_at = Instant::now();
    let mut pcm = Vec::with_capacity(4096);
    while let Ok(p) = rx.recv() {
        if muted {
            continue;
        }
        pcm.clear();
        if let Err(e) = dec.decode(&p.data, &mut pcm) {
            stats.decode_error();
            tracing::debug!("opus: {e}");
            continue;
        }
        stats.decoded();
        if out.as_ref().is_some_and(AudioOut::failed) {
            stats.closed();
            out = None;
            retry_at = Instant::now() + Duration::from_millis(500);
        }
        if out.is_none() && Instant::now() >= retry_at {
            match AudioOut::open(SAMPLE_RATE, buffer_ms, stats.clone()) {
                Ok(o) => out = Some(o),
                Err(e) => {
                    stats.open_failed();
                    tracing::error!("cannot open audio output: {e:#}");
                    retry_at = Instant::now() + Duration::from_secs(2);
                }
            }
        }
        if let Some(o) = &mut out {
            o.push(&pcm);
        }
    }
    stats.closed();
    tracing::debug!("audio thread exiting");
}

fn raise_priority() {
    #[cfg(target_os = "macos")]
    unsafe {
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(qos: u32, rel: i32) -> i32;
        }
        pthread_set_qos_class_self_np(0x21, 0);
    }
}
