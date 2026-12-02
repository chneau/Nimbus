use std::collections::VecDeque;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError};
use nimbus_media::audio::{CHANNELS, OpusDecoder, SAMPLE_RATE};
use nimbus_media::video::{VideoDecoder, VideoFrame};
use parking_lot::Mutex;
use xcloud::stream::{Command, EncodedAudioPacket, EncodedVideoFrame};

use crate::audio_out::{self, AudioOut};
use crate::shared::Shared;

const KEYFRAME_WAIT: Duration = Duration::from_millis(700);
const KEYFRAME_RETRY: Duration = Duration::from_millis(250);
const STALL_RESET: Duration = Duration::from_secs(3);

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
    pub source_fps: f32,
    pub duplicate_ratio: f32,
    pub dedup_skipped: u64,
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
        self.slot.lock().replace(p).is_some()
    }
}

pub struct VideoPipeline {
    pub mailbox: Arc<Mailbox>,
    pub stats: Arc<Mutex<DecodeStats>>,
    thread: Option<JoinHandle<()>>,
}

impl VideoPipeline {
    pub fn spawn(rx: Receiver<EncodedVideoFrame>, shared: Arc<Shared>, notify: Sender<()>) -> Self {
        let mailbox = Arc::new(Mailbox::default());
        let stats = Arc::new(Mutex::new(DecodeStats::default()));
        let thread = {
            let mailbox = mailbox.clone();
            let stats = stats.clone();
            std::thread::Builder::new()
                .name("video-decode".into())
                .spawn(move || video_thread(rx, shared, notify, mailbox, stats))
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

fn request_keyframe(shared: &Shared, last: &mut Option<Instant>, now: Instant) {
    if last.is_some_and(|t| now.duration_since(t) < KEYFRAME_RETRY) {
        return;
    }
    *last = Some(now);
    if let Some(h) = shared.stream.lock().clone() {
        h.send(Command::RequestKeyframe);
    }
}

fn open_decoder() -> Option<VideoDecoder> {
    match VideoDecoder::new() {
        Ok(d) => Some(d),
        Err(e) => {
            tracing::error!("cannot create video decoder: {e}");
            None
        }
    }
}

fn video_thread(
    rx: Receiver<EncodedVideoFrame>,
    shared: Arc<Shared>,
    notify: Sender<()>,
    mailbox: Arc<Mailbox>,
    stats: Arc<Mutex<DecodeStats>>,
) {
    raise_priority();
    let Some(mut dec) = open_decoder() else {
        return;
    };
    stats.lock().backend = dec.backend();

    let mut have_decoded = false;
    let mut waiting_for_keyframe: Option<Instant> = None;
    let mut last_keyframe_request: Option<Instant> = None;
    let mut last_output = Instant::now();
    let mut last_reset: Option<Instant> = None;
    let mut avg = 0f32;
    let mut last_fingerprint: Option<u64> = None;
    let mut samples: VecDeque<(Instant, bool)> = VecDeque::new();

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
                    let Some(next) = open_decoder() else {
                        break;
                    };
                    dec = next;
                    stats.lock().backend = dec.backend();
                    last_output = now;
                    last_reset = Some(now);
                    request_keyframe(&shared, &mut last_keyframe_request, now);
                    waiting_for_keyframe = Some(now);
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let now = Instant::now();
        if f.keyframe {
            if waiting_for_keyframe.take().is_some() {
                tracing::info!("video keyframe received; resuming");
            }
        } else if !f.contiguous && have_decoded && waiting_for_keyframe.is_none() {
            tracing::debug!("frame loss, waiting for keyframe");
            waiting_for_keyframe = Some(now);
            request_keyframe(&shared, &mut last_keyframe_request, now);
        }
        if let Some(since) = waiting_for_keyframe {
            if now.duration_since(since) < KEYFRAME_WAIT {
                request_keyframe(&shared, &mut last_keyframe_request, now);
                stats.lock().dropped_for_keyframe += 1;
                continue;
            }
            tracing::warn!(
                wait_ms = now.duration_since(since).as_millis(),
                "no keyframe; resuming decode"
            );
            waiting_for_keyframe = None;
        }

        let decode_start = Instant::now();
        match dec.decode(&f.data, f.rtp_timestamp as i64) {
            Ok(Some(frame)) => {
                have_decoded = true;
                let decoded = Instant::now();
                last_output = decoded;
                let ms = decoded.duration_since(decode_start).as_secs_f32() * 1000.0;
                avg = if avg == 0.0 {
                    ms
                } else {
                    avg * 0.95 + ms * 0.05
                };
                let fingerprint = frame.fingerprint();
                let duplicate = fingerprint.is_some() && fingerprint == last_fingerprint;
                last_fingerprint = fingerprint;
                samples.push_back((decoded, duplicate));
                let cutoff = decoded
                    .checked_sub(Duration::from_secs(2))
                    .unwrap_or(decoded);
                while samples.front().is_some_and(|(t, _)| *t < cutoff) {
                    samples.pop_front();
                }
                let sample_count = samples.len();
                let duplicates = samples.iter().filter(|(_, d)| *d).count();
                let stream_fps = if sample_count > 1 {
                    let first = samples.front().map(|(t, _)| *t).unwrap_or(decoded);
                    let secs = decoded.saturating_duration_since(first).as_secs_f32();
                    if secs > 0.0 {
                        sample_count as f32 / secs
                    } else {
                        0.0
                    }
                } else {
                    0.0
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
                    s.duplicate_ratio = if sample_count > 0 {
                        duplicates as f32 / sample_count as f32
                    } else {
                        0.0
                    };
                    s.source_fps = stream_fps * (1.0 - s.duplicate_ratio);
                    if duplicate && shared.dedup() {
                        s.dedup_skipped += 1;
                    }
                }
                if duplicate && shared.dedup() {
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
                match notify.try_send(()) {
                    Ok(()) | Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Disconnected(_)) => break,
                }
            }
            Ok(None) => {}
            Err(e) => {
                if !have_decoded {
                    continue;
                }
                tracing::warn!("decode error: {e}");
                request_keyframe(&shared, &mut last_keyframe_request, now);
                waiting_for_keyframe = Some(now);
                stats.lock().backend = dec.backend();
            }
        }
    }
    tracing::debug!("video decode thread exiting");
}

pub struct AudioPipeline {
    thread: Option<JoinHandle<()>>,
}

impl AudioPipeline {
    pub fn spawn(rx: Receiver<EncodedAudioPacket>, buffer_ms: u32) -> Self {
        let thread = std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || audio_thread(rx, buffer_ms))
            .expect("spawn audio thread");
        Self {
            thread: Some(thread),
        }
    }

    pub fn join(mut self) {
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn audio_thread(rx: Receiver<EncodedAudioPacket>, buffer_ms: u32) {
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
    if muted {
        tracing::info!("audio muted (automated run or NIMBUS_MUTE)");
    }
    let mut out: Option<AudioOut> = None;
    let mut retry_at = Instant::now();
    let mut pcm = Vec::with_capacity(4096);
    while let Ok(p) = rx.recv() {
        pcm.clear();
        if let Err(e) = dec.decode(&p.data, &mut pcm) {
            tracing::debug!("opus: {e}");
            continue;
        }
        if muted {
            continue;
        }
        if out.as_ref().is_some_and(AudioOut::failed) {
            out = None;
            retry_at = Instant::now() + Duration::from_millis(500);
        }
        if out.is_none() && Instant::now() >= retry_at {
            match AudioOut::open(SAMPLE_RATE, buffer_ms) {
                Ok(o) => out = Some(o),
                Err(e) => {
                    tracing::error!("cannot open audio output: {e:#}");
                    retry_at = Instant::now() + Duration::from_secs(2);
                }
            }
        }
        if let Some(o) = &mut out {
            o.push(&pcm);
        }
    }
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
