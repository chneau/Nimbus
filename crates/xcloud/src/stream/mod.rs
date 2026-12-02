pub mod rtc;
pub mod session;

use std::sync::Arc;
use std::time::Instant;

use crossbeam_channel::Sender;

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

#[derive(Clone)]
pub struct StreamSinks {
    pub video: Sender<EncodedVideoFrame>,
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
