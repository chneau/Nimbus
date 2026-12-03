pub mod rtc;
pub mod session;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{RecvTimeoutError, Sender};

pub use session::{CodecPreference, SessionProgress, StreamConfig, StreamSession, start_stream};

use crate::protocol::input::{FrameMetadata, GamepadState, KeyEvent};
use crate::protocol::messages::Dialog;

#[derive(Clone)]
pub struct EncodedVideoFrame {
    pub data: Arc<[u8]>,
    pub rtp_timestamp: u32,
    pub arrival: Instant,
    pub keyframe: bool,
    pub contiguous: bool,
    pub needs_keyframe: bool,
}

#[derive(Clone)]
pub struct EncodedAudioPacket {
    pub data: Arc<[u8]>,
    pub rtp_timestamp: u32,
    pub arrival: Instant,
}

#[derive(Debug, Clone, Default)]
pub struct NetworkStats {
    pub rtt_ms: Option<f32>,
    pub video_kbps: f32,
    pub audio_kbps: f32,
    pub loss_percent: f32,
    pub packets_lost_total: u64,
    pub nacks_total: u64,
    pub plis_total: u64,
    pub jitter_ms: f32,
    pub buffer_ms: f32,
    pub input_latency_ms: f32,
    pub input_latency_avg_ms: f32,
    pub input_latency_max_ms: f32,
    pub input_samples: u64,
    pub input_coalesced: u64,
    pub input_dropped: u64,
    pub video_queue_high_water: usize,
    pub video_queue_full_events: u64,
    pub video_queue_stalls: u64,
    pub video_queue_keyframe_requests: u64,
    pub keyframe_requests: u64,
    pub candidate: Option<String>,
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    Connected,
    Ready,
    Disconnected(String),
    VideoSize { width: u32, height: u32 },
    Dialog(Dialog),
    TitleInfo(serde_json::Value),
    Stats(NetworkStats),
}

#[derive(Debug, Clone)]
pub enum Command {
    Gamepad(u8, GamepadState),
    GamepadAt {
        index: u8,
        state: GamepadState,
        at: Instant,
    },
    GamepadConnected(u8, bool),
    FrameMetadata(FrameMetadata),
    Keys(Vec<KeyEvent>),
    RequestKeyframe,
    SetPlayout(u32),
    DialogResult {
        transaction_id: String,
        result: u32,
    },
    Shutdown,
}

struct VideoQueue {
    frames: Mutex<VecDeque<EncodedVideoFrame>>,
    ready: Condvar,
    capacity: usize,
    senders: AtomicUsize,
    closed: Mutex<bool>,
}

pub struct VideoSink {
    queue: Arc<VideoQueue>,
}

pub struct VideoReceiver {
    queue: Arc<VideoQueue>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoPush {
    Queued,
    Dropped,
    Closed,
}

pub fn video_channel(capacity: usize) -> (VideoSink, VideoReceiver) {
    let queue = Arc::new(VideoQueue {
        frames: Mutex::new(VecDeque::with_capacity(capacity)),
        ready: Condvar::new(),
        capacity,
        senders: AtomicUsize::new(1),
        closed: Mutex::new(false),
    });
    (
        VideoSink {
            queue: queue.clone(),
        },
        VideoReceiver { queue },
    )
}

impl Clone for VideoSink {
    fn clone(&self) -> Self {
        self.queue.senders.fetch_add(1, Ordering::Relaxed);
        Self {
            queue: self.queue.clone(),
        }
    }
}

impl Drop for VideoSink {
    fn drop(&mut self) {
        if self.queue.senders.fetch_sub(1, Ordering::AcqRel) == 1 {
            *self
                .queue
                .closed
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = true;
            self.queue.ready.notify_all();
        }
    }
}

impl VideoSink {
    pub fn push(&self, mut frame: EncodedVideoFrame) -> VideoPush {
        if *self
            .queue
            .closed
            .lock()
            .unwrap_or_else(|error| error.into_inner())
        {
            return VideoPush::Closed;
        }
        let mut frames = self
            .queue
            .frames
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let dropped = frames.len() >= self.queue.capacity;
        if dropped {
            frames.pop_front();
            if let Some(next) = frames.front_mut() {
                next.needs_keyframe = true;
            }
        }
        if dropped && frames.is_empty() && !frame.keyframe {
            frame.needs_keyframe = true;
        }
        frames.push_back(frame);
        self.queue.ready.notify_one();
        if dropped {
            VideoPush::Dropped
        } else {
            VideoPush::Queued
        }
    }

    pub fn len(&self) -> usize {
        self.queue
            .frames
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn capacity(&self) -> usize {
        self.queue.capacity
    }
}

impl Drop for VideoReceiver {
    fn drop(&mut self) {
        *self
            .queue
            .closed
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = true;
        self.queue.ready.notify_all();
    }
}

impl VideoReceiver {
    pub fn recv_timeout(&self, timeout: Duration) -> Result<EncodedVideoFrame, RecvTimeoutError> {
        let mut frames = self
            .queue
            .frames
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if frames.is_empty() {
            let (next, _) = self
                .queue
                .ready
                .wait_timeout(frames, timeout)
                .unwrap_or_else(|error| error.into_inner());
            frames = next;
        }
        if let Some(frame) = frames.pop_front() {
            return Ok(frame);
        }
        if *self
            .queue
            .closed
            .lock()
            .unwrap_or_else(|error| error.into_inner())
        {
            Err(RecvTimeoutError::Disconnected)
        } else {
            Err(RecvTimeoutError::Timeout)
        }
    }
}

#[derive(Clone)]
pub struct StreamSinks {
    pub video: VideoSink,
    pub audio: Sender<EncodedAudioPacket>,
    pub events: Sender<StreamEvent>,
}

#[derive(Clone)]
pub struct StreamHandle {
    tx: Sender<Command>,
    waker: Arc<mio::Waker>,
    epoch: Instant,
}

impl StreamHandle {
    pub fn send(&self, cmd: Command) {
        if self.tx.send(cmd).is_ok() {
            let _ = self.waker.wake();
        }
    }

    pub fn gamepad(&self, index: u8, state: GamepadState) {
        self.send(Command::Gamepad(index, state));
    }

    pub fn gamepad_at(&self, index: u8, state: GamepadState, at: Instant) {
        self.send(Command::GamepadAt { index, state, at });
    }

    pub fn epoch(&self) -> Instant {
        self.epoch
    }

    pub fn ms(&self, t: Instant) -> u32 {
        t.saturating_duration_since(self.epoch).as_millis() as u32
    }
}
