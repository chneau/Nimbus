use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, TrySendError, unbounded};
use mio::net::UdpSocket;
use mio::{Events, Interest, Poll, Token, Waker};
use str0m::channel::ChannelId;
use str0m::media::{KeyframeRequestKind, MediaData, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};

use super::{
    Command, EncodedAudioPacket, EncodedVideoFrame, NetworkStats, StreamEvent, StreamHandle,
    StreamSinks,
};
use crate::error::{Error, Result};
use crate::protocol::input::{
    FrameMetadata, GamepadState, InputEncoder, KeyEvent, ServerInput, parse_server_packet,
};
use crate::protocol::messages::{self, MessageEvent};

const WAKER_TOKEN: Token = Token(usize::MAX);
const GAMEPAD_HEARTBEAT: Duration = Duration::from_millis(16);
const KEYFRAME_REQUEST_MIN_INTERVAL: Duration = Duration::from_millis(250);
const VIDEO_KEYFRAME_WAIT: Duration = Duration::from_millis(700);
const PLAYOUT_MAX: Duration = Duration::from_millis(150);
const PLAYOUT_STEP: Duration = Duration::from_millis(20);
const PLAYOUT_DECAY: Duration = Duration::from_millis(5);
const PLAYOUT_ADJUST_INTERVAL: Duration = Duration::from_millis(500);
const PLAYOUT_DECAY_INTERVAL: Duration = Duration::from_secs(2);
const PLAYOUT_MAX_FRAMES: usize = 60;
const RTP_HZ: f32 = 90_000.0;
const RTP_MAX_GAP: i32 = 270_000;
const STATS_INTERVAL: Duration = Duration::from_secs(1);
const MAX_GAMEPADS: usize = 4;
const ICE_DISCONNECT_GRACE: Duration = Duration::from_secs(10);
const MEDIA_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChannelKind {
    Chat,
    Control,
    Input,
    Message,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ChannelIds {
    pub chat: ChannelId,
    pub control: ChannelId,
    pub input: ChannelId,
    pub message: ChannelId,
}

impl ChannelIds {
    fn kind(&self, id: ChannelId) -> Option<ChannelKind> {
        if id == self.chat {
            Some(ChannelKind::Chat)
        } else if id == self.control {
            Some(ChannelKind::Control)
        } else if id == self.input {
            Some(ChannelKind::Input)
        } else if id == self.message {
            Some(ChannelKind::Message)
        } else {
            None
        }
    }

    fn id(&self, kind: ChannelKind) -> ChannelId {
        match kind {
            ChannelKind::Chat => self.chat,
            ChannelKind::Control => self.control,
            ChannelKind::Input => self.input,
            ChannelKind::Message => self.message,
        }
    }
}

pub(crate) struct BoundSocket {
    pub socket: UdpSocket,
    pub local: SocketAddr,
}

pub(crate) fn bind_sockets(addrs: &[IpAddr]) -> Vec<BoundSocket> {
    use socket2::{Domain, Socket, Type};
    let mut out = Vec::new();
    for ip in addrs {
        let domain = if ip.is_ipv4() {
            Domain::IPV4
        } else {
            Domain::IPV6
        };
        let result = (|| -> std::io::Result<BoundSocket> {
            let s = Socket::new(domain, Type::DGRAM, Some(socket2::Protocol::UDP))?;
            if ip.is_ipv6() {
                s.set_only_v6(true)?;
            }
            let _ = s.set_recv_buffer_size(8 * 1024 * 1024);
            let _ = s.set_send_buffer_size(1024 * 1024);
            s.set_nonblocking(true)?;
            s.bind(&SocketAddr::new(*ip, 0).into())?;
            let std_sock: std::net::UdpSocket = s.into();
            let local = std_sock.local_addr()?;
            Ok(BoundSocket {
                socket: UdpSocket::from_std(std_sock),
                local,
            })
        })();
        match result {
            Ok(b) => {
                tracing::debug!("bound UDP socket");
                out.push(b)
            }
            Err(e) => tracing::warn!("failed to bind UDP socket: {e}"),
        }
    }
    out
}

pub(crate) async fn stun_mappings(
    sockets: &[BoundSocket],
    timeout: Duration,
) -> Vec<(SocketAddr, SocketAddr)> {
    use crate::ice::stun;
    let servers: Vec<SocketAddr> = tokio::task::spawn_blocking(|| {
        use std::net::ToSocketAddrs;
        stun::SERVERS
            .iter()
            .filter_map(|s| s.to_socket_addrs().ok())
            .flat_map(|it| it.filter(|a| a.is_ipv4()).take(1))
            .collect()
    })
    .await
    .unwrap_or_default();
    if servers.is_empty() {
        return Vec::new();
    }
    let mut pending = Vec::new();
    for (i, s) in sockets
        .iter()
        .enumerate()
        .filter(|(_, s)| s.local.is_ipv4())
    {
        let tid: [u8; 12] = *uuid::Uuid::new_v4().as_bytes().first_chunk().unwrap();
        for server in &servers {
            let _ = s.socket.send_to(&stun::binding_request(tid), *server);
        }
        pending.push((i, tid));
    }
    let mut found = Vec::new();
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 1500];
    while !pending.is_empty() && Instant::now() < deadline {
        pending.retain(|(i, tid)| {
            let s = &sockets[*i];
            while let Ok((n, _)) = s.socket.recv_from(&mut buf) {
                if let Some(mapped) = stun::parse_response(&buf[..n], tid) {
                    found.push((mapped, s.local));
                    return false;
                }
            }
            true
        });
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    found
}

pub(crate) fn drain_setup(rtc: &mut Rtc, events: &mut Vec<Event>) -> Result<()> {
    loop {
        match rtc.poll_output()? {
            Output::Timeout(_) => return Ok(()),
            Output::Transmit(_) => {}
            Output::Event(e) => events.push(e),
        }
    }
}

pub(crate) struct DriverInit {
    pub rtc: Rtc,
    pub sockets: Vec<BoundSocket>,
    pub remote_candidates: Vec<Candidate>,
    pub channels: ChannelIds,
    pub audio_mid: Mid,
    pub video_mid: Mid,
    pub pending_events: Vec<Event>,
    pub sinks: StreamSinks,
    pub video_size: (u32, u32),
    pub input_version: u8,
    pub playout_ms: u32,
}

struct QueuedVideo {
    frame: EncodedVideoFrame,
    due: Instant,
}

struct PlayoutBuffer {
    queue: VecDeque<QueuedVideo>,
    target: Duration,
    floor: Duration,
    max: Duration,
    enabled: bool,
    base_ts: Option<u32>,
    base_at: Instant,
    last_ts: Option<u32>,
    last_arrival: Option<Instant>,
    jitter_ms: f32,
    last_adjust: Instant,
    last_decay: Instant,
    keyframe_needed: bool,
}

impl PlayoutBuffer {
    fn new(playout_ms: u32) -> Self {
        let target = Duration::from_millis(playout_ms as u64);
        let max = PLAYOUT_MAX.max(target);
        Self {
            queue: VecDeque::new(),
            target,
            floor: target,
            max,
            enabled: !target.is_zero(),
            base_ts: None,
            base_at: Instant::now(),
            last_ts: None,
            last_arrival: None,
            jitter_ms: 0.0,
            last_adjust: Instant::now(),
            last_decay: Instant::now(),
            keyframe_needed: false,
        }
    }

    fn buffer_ms(&self) -> f32 {
        if self.enabled {
            self.target.as_secs_f32() * 1000.0
        } else {
            0.0
        }
    }

    fn set_target(&mut self, playout_ms: u32, now: Instant) {
        let target = Duration::from_millis(playout_ms as u64);
        let was_enabled = self.enabled;
        if target.is_zero() {
            self.enabled = false;
            self.target = Duration::ZERO;
            self.floor = Duration::ZERO;
            for queued in &mut self.queue {
                queued.due = now;
            }
        } else {
            let old = self.target;
            self.enabled = true;
            self.target = target;
            self.floor = target;
            self.max = PLAYOUT_MAX.max(target);
            if target > old {
                let shift = target - old;
                for queued in &mut self.queue {
                    queued.due += shift;
                }
            } else if old > target {
                let shift = old - target;
                for queued in &mut self.queue {
                    queued.due = queued.due.checked_sub(shift).unwrap_or(now);
                }
            }
            if !was_enabled {
                self.base_ts = None;
            }
        }
        self.last_adjust = now;
        self.last_decay = now;
        tracing::info!(buffer_ms = self.buffer_ms(), "playout target changed");
    }

    fn next_due(&self) -> Option<Instant> {
        self.queue.front().map(|q| q.due)
    }

    fn pop_due(&mut self, now: Instant) -> Option<QueuedVideo> {
        if self.queue.front().is_some_and(|q| q.due <= now) {
            self.queue.pop_front()
        } else {
            None
        }
    }

    fn push_front(&mut self, queued: QueuedVideo) {
        self.queue.push_front(queued);
    }

    fn take_keyframe(&mut self) -> Option<QueuedVideo> {
        let index = self.queue.iter().position(|q| q.frame.keyframe)?;
        let mut keyframe = None;
        for _ in 0..=index {
            keyframe = self.queue.pop_front();
        }
        keyframe
    }

    fn take_keyframe_needed(&mut self) -> bool {
        std::mem::take(&mut self.keyframe_needed)
    }

    fn raise(&mut self, now: Instant) {
        if now.duration_since(self.last_adjust) < PLAYOUT_ADJUST_INTERVAL {
            return;
        }
        let next = (self.target + PLAYOUT_STEP).min(self.max);
        if next > self.target {
            self.target = next;
            self.last_adjust = now;
            tracing::debug!(
                buffer_ms = self.buffer_ms(),
                jitter_ms = self.jitter_ms,
                "playout delay increased"
            );
        }
    }

    fn decay(&mut self, now: Instant) {
        if self.jitter_ms > 10.0 || now.duration_since(self.last_decay) < PLAYOUT_DECAY_INTERVAL {
            return;
        }
        if let Some(next) = self
            .target
            .checked_sub(PLAYOUT_DECAY)
            .map(|d| d.max(self.floor))
            && next < self.target
        {
            self.target = next;
            self.last_decay = now;
            tracing::debug!(
                buffer_ms = self.buffer_ms(),
                jitter_ms = self.jitter_ms,
                "playout delay decreased"
            );
        }
    }

    fn push(&mut self, frame: EncodedVideoFrame, now: Instant, loss: bool) {
        if !self.enabled {
            self.queue.push_back(QueuedVideo { frame, due: now });
            while self.queue.len() > PLAYOUT_MAX_FRAMES {
                self.queue.pop_front();
                self.keyframe_needed = true;
            }
            return;
        }

        let gap = self
            .last_arrival
            .map(|t| now.duration_since(t))
            .unwrap_or_default();
        let rtp_delta = self
            .last_ts
            .map(|t| frame.rtp_timestamp.wrapping_sub(t) as i32);
        if let (Some(delta), Some(_)) = (rtp_delta, self.last_arrival)
            && delta > 0
            && delta < (RTP_HZ as i32 * 5)
        {
            let expected_ms = delta as f32 * 1000.0 / RTP_HZ;
            let actual_ms = gap.as_secs_f32() * 1000.0;
            let sample = (actual_ms - expected_ms).abs();
            self.jitter_ms = if self.jitter_ms == 0.0 {
                sample
            } else {
                self.jitter_ms * 0.9 + sample * 0.1
            };
        }
        if loss || self.jitter_ms > self.buffer_ms() * 0.5 {
            self.raise(now);
        }
        self.decay(now);

        let reset = self.base_ts.is_none()
            || gap > Duration::from_millis(500)
            || rtp_delta.is_some_and(|d| !(-90_000..=RTP_MAX_GAP).contains(&d))
            || self.base_ts.is_some_and(|base| {
                let d = frame.rtp_timestamp.wrapping_sub(base) as i32;
                !(-90_000..=RTP_MAX_GAP).contains(&d)
            });
        if reset {
            self.base_ts = Some(frame.rtp_timestamp);
            self.base_at = now;
        }
        self.last_ts = Some(frame.rtp_timestamp);
        self.last_arrival = Some(now);

        let base = self.base_ts.unwrap_or(frame.rtp_timestamp);
        let offset = frame.rtp_timestamp.wrapping_sub(base) as i32;
        let due = if offset >= 0 {
            self.base_at + self.target + Duration::from_secs_f32(offset as f32 / RTP_HZ)
        } else {
            (self.base_at + self.target)
                .checked_sub(Duration::from_secs_f32(-offset as f32 / RTP_HZ))
                .unwrap_or(now)
        }
        .max(now);

        while self.queue.len() >= PLAYOUT_MAX_FRAMES {
            if self.queue.pop_front().is_some() {
                self.keyframe_needed = true;
            }
        }
        let pos = self
            .queue
            .iter()
            .position(|q| q.due > due)
            .unwrap_or(self.queue.len());
        self.queue.insert(pos, QueuedVideo { frame, due });
    }
}

struct Driver {
    rtc: Rtc,
    poll: Poll,
    sockets: Vec<BoundSocket>,
    cmd_rx: Receiver<Command>,
    sinks: StreamSinks,
    channels: ChannelIds,
    audio_mid: Mid,
    video_mid: Mid,
    epoch: Instant,
    video_size: (u32, u32),

    open: Vec<ChannelKind>,
    outbox: VecDeque<(ChannelKind, bool, Vec<u8>)>,
    handshake_done: bool,
    shutdown: bool,
    ice_down_since: Option<Instant>,
    connected_at: Option<Instant>,
    last_video: Instant,
    video_waiting_keyframe: Option<Instant>,
    video_queue_blocked: bool,
    video_queue_needs_keyframe: bool,
    video_queue_keyframe_requested: bool,
    video_queue_stalled_at: Option<Instant>,
    playout: PlayoutBuffer,

    encoder: InputEncoder,
    pads: [Option<GamepadState>; MAX_GAMEPADS],
    pending_pad_at: [Option<Instant>; MAX_GAMEPADS],
    input_latency_sum_ms: f64,
    input_latency_samples: u64,
    pads_dirty: bool,
    last_gamepad_send: Instant,
    pending_metadata: Vec<FrameMetadata>,
    pending_keys: Vec<KeyEvent>,

    last_keyframe_request: Option<Instant>,

    stats: NetworkStats,
    last_video_stats: Option<(u64, Instant)>,
    last_audio_stats: Option<(u64, Instant)>,
    last_stats_emit: Instant,
    buf: Vec<u8>,
}

pub(crate) fn spawn(init: DriverInit) -> Result<(StreamHandle, std::thread::JoinHandle<()>)> {
    let poll = Poll::new()?;
    let waker = Arc::new(Waker::new(poll.registry(), WAKER_TOKEN)?);
    let (cmd_tx, cmd_rx) = unbounded();
    let epoch = Instant::now();

    let mut sockets = init.sockets;
    for (i, s) in sockets.iter_mut().enumerate() {
        poll.registry()
            .register(&mut s.socket, Token(i), Interest::READABLE)?;
    }

    let mut driver = Driver {
        rtc: init.rtc,
        poll,
        sockets,
        cmd_rx,
        sinks: init.sinks,
        channels: init.channels,
        audio_mid: init.audio_mid,
        video_mid: init.video_mid,
        epoch,
        video_size: init.video_size,
        open: Vec::new(),
        outbox: VecDeque::new(),
        handshake_done: false,
        shutdown: false,
        ice_down_since: None,
        connected_at: None,
        last_video: epoch,
        video_waiting_keyframe: None,
        video_queue_blocked: false,
        video_queue_needs_keyframe: false,
        video_queue_keyframe_requested: false,
        video_queue_stalled_at: None,
        playout: PlayoutBuffer::new(init.playout_ms),
        encoder: InputEncoder::with_version(init.input_version),
        pads: [None; MAX_GAMEPADS],
        pending_pad_at: [None; MAX_GAMEPADS],
        input_latency_sum_ms: 0.0,
        input_latency_samples: 0,
        pads_dirty: false,
        last_gamepad_send: epoch,
        pending_metadata: Vec::new(),
        pending_keys: Vec::new(),
        last_keyframe_request: None,
        stats: NetworkStats::default(),
        last_video_stats: None,
        last_audio_stats: None,
        last_stats_emit: epoch,
        buf: vec![0u8; 2048],
    };
    driver.pads[0] = Some(GamepadState::default());

    let handle = StreamHandle {
        tx: cmd_tx,
        waker,
        epoch,
    };

    let pending = init.pending_events;
    let remote = init.remote_candidates;
    let join = std::thread::Builder::new()
        .name("xcloud-net".into())
        .spawn(move || {
            raise_thread_priority();
            let events = driver.sinks.events.clone();
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                driver.run(pending, remote)
            }));
            match outcome {
                Ok(Ok(())) => {}
                Ok(Err(_)) => {
                    tracing::error!("network thread stopped");
                    if events
                        .send(StreamEvent::Disconnected(
                            "The streaming transport stopped.".into(),
                        ))
                        .is_err()
                    {
                        tracing::warn!("stream event channel already closed");
                    }
                }
                Err(_) => {
                    tracing::error!("network thread panicked");
                    if events
                        .send(StreamEvent::Disconnected(
                            "The streaming transport stopped.".into(),
                        ))
                        .is_err()
                    {
                        tracing::warn!("stream event channel already closed");
                    }
                }
            }
        })?;
    Ok((handle, join))
}

fn raise_thread_priority() {
    #[cfg(target_os = "macos")]
    unsafe {
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(qos: u32, rel: i32) -> i32;
        }
        pthread_set_qos_class_self_np(0x21, 0);
    }
}

impl Driver {
    fn ms(&self) -> f64 {
        self.epoch.elapsed().as_secs_f64() * 1000.0
    }

    fn fail(&mut self, reason: &str) {
        if !self.shutdown {
            let _ = self
                .sinks
                .events
                .send(StreamEvent::Disconnected(reason.into()));
            self.shutdown = true;
        }
    }

    fn run(&mut self, pending: Vec<Event>, remote: Vec<Candidate>) -> Result<()> {
        for e in pending {
            self.handle_event(e);
        }
        tracing::info!(count = remote.len(), "adding remote candidates");
        for c in remote {
            self.rtc.add_remote_candidate(c);
            self.drain()?;
        }

        let mut events = Events::with_capacity(64);
        let mut next_timeout = self.drain()?;
        while !self.shutdown {
            let now = Instant::now();
            self.flush_video(now);
            let mut deadline = next_timeout;
            if let Some(t) = self.playout.next_due() {
                deadline = deadline.min(t);
            }
            if self.handshake_done {
                deadline = deadline.min(self.last_gamepad_send + GAMEPAD_HEARTBEAT);
                deadline = deadline.min(self.last_video + MEDIA_TIMEOUT);
            }
            if let Some(t) = self.ice_down_since {
                deadline = deadline.min(t + ICE_DISCONNECT_GRACE);
            }
            if let Some(t) = self.connected_at
                && !self.handshake_done
            {
                deadline = deadline.min(t + HANDSHAKE_TIMEOUT);
            }
            let wait = deadline.saturating_duration_since(now);
            match self.poll.poll(&mut events, Some(wait)) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }

            for ev in events.iter() {
                match ev.token() {
                    WAKER_TOKEN => {
                        if let Some(t) = self.handle_commands()? {
                            next_timeout = t;
                        }
                    }
                    Token(i) => {
                        if let Some(t) = self.read_socket(i)? {
                            next_timeout = t;
                        }
                    }
                }
            }

            let now = Instant::now();
            self.flush_video(now);
            if self
                .ice_down_since
                .is_some_and(|t| now.duration_since(t) >= ICE_DISCONNECT_GRACE)
            {
                self.fail("Network connection lost");
            }
            if self.handshake_done && now.duration_since(self.last_video) >= MEDIA_TIMEOUT {
                self.fail("The stream stopped");
            }
            if !self.handshake_done
                && self
                    .connected_at
                    .is_some_and(|t| now.duration_since(t) >= HANDSHAKE_TIMEOUT)
            {
                self.fail("The stream did not start");
            }
            if now >= next_timeout {
                self.rtc.handle_input(Input::Timeout(now))?;
                next_timeout = self.drain()?;
            }
            if self.handshake_done && now >= self.last_gamepad_send + GAMEPAD_HEARTBEAT {
                self.flush_input(true);
                next_timeout = self.drain()?;
            }
            if now >= self.last_stats_emit + STATS_INTERVAL {
                self.last_stats_emit = now;
                self.stats.buffer_ms = self.playout.buffer_ms();
                let _ = self
                    .sinks
                    .events
                    .send(StreamEvent::Stats(self.stats.clone()));
            }
        }

        self.rtc.disconnect();
        let _ = self.drain();
        Ok(())
    }

    fn read_socket(&mut self, i: usize) -> Result<Option<Instant>> {
        let mut timeout = None;
        loop {
            let Some(sock) = self.sockets.get(i) else {
                return Ok(timeout);
            };
            let local = sock.local;
            match sock.socket.recv_from(&mut self.buf) {
                Ok((n, source)) => {
                    let Ok(contents) = self.buf[..n].try_into() else {
                        continue;
                    };
                    let input = Input::Receive(
                        Instant::now(),
                        Receive {
                            proto: Protocol::Udp,
                            source,
                            destination: local,
                            contents,
                        },
                    );
                    if self.rtc.accepts(&input) {
                        if let Err(e) = self.rtc.handle_input(input) {
                            tracing::debug!("rtc rejected packet: {e}");
                        }
                        timeout = Some(self.drain()?);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(timeout),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    tracing::debug!("recv error: {e}");
                    return Ok(timeout);
                }
            }
        }
    }

    fn handle_commands(&mut self) -> Result<Option<Instant>> {
        let mut input_changed = false;
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                Command::Gamepad(i, state) => {
                    if self.set_pad(i, state, None) && self.handshake_done {
                        self.flush_input(false);
                    }
                }
                Command::GamepadAt { index, state, at } => {
                    if self.set_pad(index, state, Some(at)) && self.handshake_done {
                        self.flush_input(false);
                    }
                }
                Command::GamepadConnected(i, added) => {
                    if let Some(slot) = self.pads.get_mut(i as usize) {
                        let was = slot.is_some();
                        let now_present = added || i == 0;
                        if now_present && !was {
                            *slot = Some(GamepadState::default());
                        } else if !now_present {
                            *slot = None;
                            self.pending_pad_at[i as usize] = None;
                        }
                        if was != now_present && self.handshake_done {
                            self.send(
                                ChannelKind::Control,
                                false,
                                messages::control_gamepad_changed(i, now_present).into_bytes(),
                            );
                        }
                    }
                }
                Command::FrameMetadata(m) => {
                    self.pending_metadata.push(m);
                    if self.pending_metadata.len() >= 6 {
                        input_changed = true;
                    }
                }
                Command::Keys(k) => {
                    self.pending_keys.extend(k);
                    input_changed = true;
                }
                Command::RequestKeyframe => {
                    self.request_keyframe(false);
                }
                Command::SetPlayout(ms) => {
                    self.playout.set_target(ms, Instant::now());
                    self.stats.buffer_ms = self.playout.buffer_ms();
                }
                Command::DialogResult {
                    transaction_id,
                    result,
                } => {
                    self.send(
                        ChannelKind::Message,
                        false,
                        messages::transaction_complete(
                            &transaction_id,
                            serde_json::json!({ "Result": result }),
                        )
                        .into_bytes(),
                    );
                }
                Command::Shutdown => self.shutdown = true,
            }
        }
        if input_changed && self.handshake_done {
            self.flush_input(false);
        }
        Ok(Some(self.drain()?))
    }

    fn set_pad(&mut self, i: u8, state: GamepadState, at: Option<Instant>) -> bool {
        let Some(slot) = self.pads.get_mut(i as usize) else {
            self.stats.input_dropped += 1;
            return false;
        };
        if slot.is_none() {
            self.stats.input_dropped += 1;
            return false;
        }
        if *slot == Some(state) {
            return false;
        }
        if self.pending_pad_at[i as usize].is_some() {
            self.stats.input_coalesced += 1;
        }
        *slot = Some(state);
        self.pads_dirty = true;
        if let Some(at) = at {
            let pending = &mut self.pending_pad_at[i as usize];
            *pending = Some(pending.map_or(at, |old| old.min(at)));
        }
        true
    }

    fn flush_input(&mut self, heartbeat: bool) {
        let include_pads = self.pads_dirty || heartbeat;
        let mut pads = [(0u8, GamepadState::default()); MAX_GAMEPADS];
        let mut count = 0;
        if include_pads {
            for (i, state) in self.pads.iter().enumerate() {
                if let Some(state) = state {
                    pads[count] = (i as u8, *state);
                    count += 1;
                }
            }
        }
        let now = Instant::now();
        if include_pads {
            let mut measured = false;
            for at in self.pending_pad_at.iter_mut().flatten() {
                let ms = now.saturating_duration_since(*at).as_secs_f32() * 1000.0;
                self.stats.input_latency_ms = ms;
                self.stats.input_latency_max_ms = self.stats.input_latency_max_ms.max(ms);
                self.input_latency_sum_ms += ms as f64;
                self.input_latency_samples += 1;
                self.stats.input_samples = self.input_latency_samples;
                self.stats.input_latency_avg_ms =
                    (self.input_latency_sum_ms / self.input_latency_samples as f64) as f32;
                measured = true;
            }
            if measured {
                self.pending_pad_at = [None; MAX_GAMEPADS];
            }
        }
        let ts = self.ms();
        let metadata = std::mem::take(&mut self.pending_metadata);
        let keys = std::mem::take(&mut self.pending_keys);
        if let Some(pkt) = self.encoder.encode(ts, &metadata, &pads[..count], &keys) {
            self.send(ChannelKind::Input, true, pkt);
        }
        if include_pads {
            self.pads_dirty = false;
            self.last_gamepad_send = Instant::now();
        }
    }

    fn send(&mut self, kind: ChannelKind, binary: bool, data: Vec<u8>) {
        if !self.open.contains(&kind) {
            if (kind != ChannelKind::Input || !self.handshake_done) && self.outbox.len() < 256 {
                self.outbox.push_back((kind, binary, data));
            }
            return;
        }
        let id = self.channels.id(kind);
        match self.rtc.channel(id) {
            Some(mut ch) => match ch.write(binary, &data) {
                Ok(true) => {}
                Ok(false) => {
                    if kind != ChannelKind::Input && self.outbox.len() < 256 {
                        self.outbox.push_back((kind, binary, data));
                    }
                }
                Err(e) => tracing::warn!(?kind, "channel write failed: {e}"),
            },
            None => {
                self.open.retain(|k| *k != kind);
                if kind != ChannelKind::Input && self.outbox.len() < 256 {
                    self.outbox.push_back((kind, binary, data));
                }
            }
        }
    }

    fn flush_outbox(&mut self, kind: ChannelKind) {
        let pending = std::mem::take(&mut self.outbox);
        for (k, binary, data) in pending {
            if k == kind {
                self.send(k, binary, data);
            } else {
                self.outbox.push_back((k, binary, data));
            }
        }
    }

    fn request_keyframe(&mut self, force: bool) -> bool {
        let now = Instant::now();
        if !force
            && self
                .last_keyframe_request
                .is_some_and(|t| now.duration_since(t) < KEYFRAME_REQUEST_MIN_INTERVAL)
        {
            return false;
        }
        self.last_keyframe_request = Some(now);
        self.stats.keyframe_requests += 1;
        tracing::debug!("requesting keyframe");
        if let Some(rx) = self.rtc.direct_api().stream_rx_by_mid(self.video_mid, None) {
            rx.request_keyframe(KeyframeRequestKind::Pli);
        }
        if self.handshake_done {
            self.send(
                ChannelKind::Control,
                false,
                messages::control_keyframe_request(false).into_bytes(),
            );
        }
        true
    }

    fn note_video_queue_depth(&mut self) {
        let depth = self.sinks.video.len();
        self.stats.video_queue_high_water = self.stats.video_queue_high_water.max(depth);
    }

    fn begin_video_queue_stall(&mut self, now: Instant, reason: &'static str) {
        if self.video_queue_blocked {
            return;
        }
        self.video_queue_blocked = true;
        self.video_queue_needs_keyframe = false;
        self.video_queue_keyframe_requested = false;
        self.video_queue_stalled_at = Some(now);
        self.stats.video_queue_stalls += 1;
        self.note_video_queue_depth();
        tracing::warn!(
            queue = self.sinks.video.len(),
            capacity = self.sinks.video.capacity().unwrap_or(0),
            reason,
            "video queue stalled; pausing video feed"
        );
    }

    fn flush_blocked_video(&mut self, now: Instant) {
        self.note_video_queue_depth();
        if !self.sinks.video.is_empty() {
            return;
        }
        if self.video_queue_needs_keyframe {
            if self.video_queue_keyframe_requested
                && self
                    .video_queue_stalled_at
                    .is_some_and(|t| now.duration_since(t) >= VIDEO_KEYFRAME_WAIT)
            {
                self.video_queue_blocked = false;
                self.video_queue_needs_keyframe = false;
                self.video_queue_keyframe_requested = false;
                self.video_queue_stalled_at = None;
                tracing::warn!("video queue stall timed out; resuming without a keyframe");
                return;
            }
            if let Some(queued) = self.playout.take_keyframe() {
                match self.sinks.video.try_send(queued.frame) {
                    Ok(()) => {
                        self.note_video_queue_depth();
                        self.video_queue_blocked = false;
                        self.video_queue_needs_keyframe = false;
                        self.video_queue_keyframe_requested = false;
                        self.video_queue_stalled_at = None;
                        self.video_waiting_keyframe = None;
                        tracing::info!(
                            full_events = self.stats.video_queue_full_events,
                            keyframe_requests = self.stats.keyframe_requests,
                            "video queue recovered; keyframe resumed"
                        );
                    }
                    Err(TrySendError::Full(_)) => {
                        self.stats.video_queue_full_events += 1;
                        self.note_video_queue_depth();
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        self.fail("The video pipeline stopped");
                    }
                }
                return;
            }
            if !self.video_queue_keyframe_requested && self.request_keyframe(false) {
                self.video_queue_keyframe_requested = true;
                self.video_queue_stalled_at = Some(now);
                self.stats.video_queue_keyframe_requests += 1;
                tracing::info!(
                    queue = self.sinks.video.len(),
                    "video queue drained; requesting one keyframe"
                );
            }
            return;
        }
        self.video_queue_blocked = false;
        self.video_queue_keyframe_requested = false;
        self.video_queue_stalled_at = None;
        tracing::info!(
            full_events = self.stats.video_queue_full_events,
            "video queue resumed"
        );
    }

    fn flush_video(&mut self, now: Instant) {
        let playout_overflow = self.playout.take_keyframe_needed();
        if playout_overflow {
            if self.video_queue_blocked {
                self.video_queue_needs_keyframe = true;
            } else {
                tracing::warn!("playout overflow; requesting keyframe");
                self.video_waiting_keyframe = Some(now);
                self.request_keyframe(false);
            }
        }
        if self.video_queue_blocked {
            self.flush_blocked_video(now);
            return;
        }
        while let Some(queued) = self.playout.pop_due(now) {
            let frame = queued.frame;
            if self.video_waiting_keyframe.is_some() && !frame.keyframe {
                continue;
            }
            if frame.keyframe {
                self.video_waiting_keyframe = None;
            }
            match self.sinks.video.try_send(frame) {
                Ok(()) => self.note_video_queue_depth(),
                Err(TrySendError::Full(frame)) => {
                    self.stats.video_queue_full_events += 1;
                    self.playout.push_front(QueuedVideo {
                        frame,
                        due: queued.due,
                    });
                    self.begin_video_queue_stall(now, "full");
                    if playout_overflow {
                        self.video_queue_needs_keyframe = true;
                    }
                    break;
                }
                Err(TrySendError::Disconnected(_)) => {
                    self.fail("The video pipeline stopped");
                    break;
                }
            }
        }
    }

    fn drain(&mut self) -> Result<Instant> {
        loop {
            match self.rtc.poll_output()? {
                Output::Timeout(t) => return Ok(t),
                Output::Transmit(t) => {
                    let sock = self
                        .sockets
                        .iter()
                        .find(|s| s.local == t.source)
                        .or_else(|| {
                            self.sockets
                                .iter()
                                .find(|s| s.local.is_ipv4() == t.destination.is_ipv4())
                        });
                    if let Some(s) = sock
                        && let Err(e) = s.socket.send_to(&t.contents, t.destination)
                    {
                        tracing::trace!("send failed: {e}");
                    }
                }
                Output::Event(e) => self.handle_event(e),
            }
        }
    }

    fn handle_event(&mut self, e: Event) {
        match e {
            Event::IceConnectionStateChange(state) => {
                tracing::info!(?state, "ICE state");
                if state.is_connected() {
                    self.ice_down_since = None;
                } else if state == IceConnectionState::Disconnected {
                    self.ice_down_since.get_or_insert_with(Instant::now);
                }
            }
            Event::Connected => {
                tracing::info!("WebRTC connected (DTLS up)");
                self.connected_at = Some(Instant::now());
                let _ = self.sinks.events.send(StreamEvent::Connected);
            }
            Event::ChannelOpen(id, label) => {
                tracing::info!(%label, "data channel open");
                let Some(kind) = self.channels.kind(id) else {
                    return;
                };
                self.open.push(kind);
                if kind == ChannelKind::Message {
                    self.send(
                        ChannelKind::Message,
                        false,
                        messages::message_handshake().into_bytes(),
                    );
                }
                self.flush_outbox(kind);
            }
            Event::ChannelData(d) => match self.channels.kind(d.id) {
                Some(ChannelKind::Message) => self.on_message(&d.data),
                Some(ChannelKind::Input) => {
                    match parse_server_packet(&d.data, self.encoder.version()) {
                        Some(ServerInput::VideoSize { width, height }) => {
                            let _ = self
                                .sinks
                                .events
                                .send(StreamEvent::VideoSize { width, height });
                        }
                        None => {}
                    }
                }
                Some(ChannelKind::Control) => {
                    tracing::debug!(bytes = d.data.len(), "control message data");
                }
                _ => {}
            },
            Event::ChannelClose(id) => {
                if let Some(kind) = self.channels.kind(id) {
                    self.open.retain(|k| *k != kind);
                }
                if matches!(
                    self.channels.kind(id),
                    Some(ChannelKind::Message | ChannelKind::Control)
                ) {
                    self.fail("The console closed the stream");
                }
            }
            Event::MediaData(d) => self.on_media(d),
            Event::ChannelBufferedAmountLow(id) => {
                if let Some(kind) = self.channels.kind(id) {
                    self.flush_outbox(kind);
                }
            }
            Event::MediaIngressStats(s) => {
                let now = s.timestamp;
                let prev = if s.mid == self.video_mid {
                    &mut self.last_video_stats
                } else {
                    &mut self.last_audio_stats
                };
                let kbps = match prev {
                    Some((bytes, t)) if now > *t => {
                        let secs = now.duration_since(*t).as_secs_f32();
                        (s.bytes.saturating_sub(*bytes) as f32 * 8.0 / 1000.0) / secs
                    }
                    _ => 0.0,
                };
                *prev = Some((s.bytes, now));
                if s.mid == self.video_mid {
                    self.stats.video_kbps = kbps;
                    self.stats.nacks_total = s.nacks;
                    self.stats.plis_total = s.plis;
                    self.stats.loss_percent = s.loss.unwrap_or(0.0) * 100.0;
                    self.stats.jitter_ms = s.jitter as f32 / 90.0;
                    if let Some(rtt) = s.rtt {
                        self.stats.rtt_ms = Some(rtt.as_secs_f32() * 1000.0);
                    }
                } else {
                    self.stats.audio_kbps = kbps;
                }
            }
            Event::PeerStats(p) => {
                if let Some(rtt) = p.rtt {
                    self.stats.rtt_ms = Some(rtt.as_secs_f32() * 1000.0);
                }
                if let Some(pair) = p.selected_candidate_pair {
                    self.stats.candidate = Some(format!("{pair:?}"));
                }
            }
            Event::MediaAdded(m) => tracing::debug!(mid = %m.mid, kind = ?m.kind, "media added"),
            _ => {}
        }
    }

    fn on_media(&mut self, d: MediaData) {
        let rtp_timestamp = d.time.numer() as u32;
        if d.mid == self.video_mid {
            let now = Instant::now();
            self.last_video = now;
            let keyframe =
                matches!(d.codec_extra, str0m::format::CodecExtra::H264(e) if e.is_keyframe);
            if keyframe {
                if self.video_waiting_keyframe.take().is_some() {
                    tracing::info!("video keyframe received; resuming");
                }
            } else if let Some(since) = self.video_waiting_keyframe {
                let wait = now.duration_since(since);
                if wait < VIDEO_KEYFRAME_WAIT {
                    self.request_keyframe(false);
                    return;
                }
                self.video_waiting_keyframe = None;
                tracing::warn!(
                    wait_ms = wait.as_millis(),
                    "video keyframe wait timed out; resuming"
                );
            }
            if !d.contiguous && !keyframe {
                self.stats.packets_lost_total += 1;
                self.request_keyframe(false);
            }
            let contiguous = d.contiguous;
            let frame = EncodedVideoFrame {
                data: d.data,
                rtp_timestamp,
                arrival: d.network_time,
                keyframe,
                contiguous,
            };
            self.playout.push(frame, now, !contiguous);
        } else if d.mid == self.audio_mid {
            let packet = EncodedAudioPacket {
                data: d.data,
                rtp_timestamp,
                arrival: d.network_time,
            };
            let _ = self.sinks.audio.try_send(packet);
        }
    }

    fn on_message(&mut self, data: &[u8]) {
        tracing::debug!(bytes = data.len(), "message channel data");
        match messages::parse_message(data) {
            Some(MessageEvent::HandshakeAck) => {
                tracing::info!("message handshake acknowledged; starting input");
                self.handshake_done = true;
                self.last_video = Instant::now();
                self.send(
                    ChannelKind::Control,
                    false,
                    messages::control_authorization().into_bytes(),
                );
                for i in 0..MAX_GAMEPADS {
                    if self.pads[i].is_some() {
                        self.send(
                            ChannelKind::Control,
                            false,
                            messages::control_gamepad_changed(i as u8, true).into_bytes(),
                        );
                    }
                }
                let ts = self.ms();
                let meta = self.encoder.client_metadata(1, ts);
                self.send(ChannelKind::Input, true, meta);
                let install_id = uuid::Uuid::new_v4().to_string();
                for m in messages::initial_configuration(
                    self.video_size.0,
                    self.video_size.1,
                    &install_id,
                ) {
                    self.send(ChannelKind::Message, false, m.into_bytes());
                }
                self.request_keyframe(true);
                let _ = self.sinks.events.send(StreamEvent::Ready);
            }
            Some(MessageEvent::ServerDisconnect { transaction_id }) => {
                if let Some(id) = transaction_id {
                    self.send(
                        ChannelKind::Message,
                        false,
                        messages::transaction_complete(&id, serde_json::json!("")).into_bytes(),
                    );
                }
                let _ = self.sinks.events.send(StreamEvent::Disconnected(
                    "The server ended the session".into(),
                ));
                self.shutdown = true;
            }
            Some(MessageEvent::TitleInfo(v)) => {
                let _ = self.sinks.events.send(StreamEvent::TitleInfo(v));
            }
            Some(MessageEvent::Dialog(d)) => {
                let _ = self.sinks.events.send(StreamEvent::Dialog(d));
            }
            Some(MessageEvent::Other) | None => {}
        }
    }
}

impl From<std::net::AddrParseError> for Error {
    fn from(e: std::net::AddrParseError) -> Self {
        Error::Rtc(e.to_string())
    }
}
