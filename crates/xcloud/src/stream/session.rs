use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use str0m::change::SdpAnswer;
use str0m::channel::{ChannelConfig, Reliability};
use str0m::format::{Codec, FormatParams};
use str0m::media::{Direction, Frequency, MediaKind};
use str0m::{Candidate, Rtc};

use super::rtc::{self, ChannelIds, DriverInit};
use super::{Command, StreamEvent, StreamHandle, StreamSinks};
use crate::account::Account;
use crate::api::{GssvApi, IceCandidateJson, SessionInfo, StreamKind};
use crate::device_info::Resolution;
use crate::error::{Error, Result};
use crate::ice;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum CodecPreference {
    High,
    #[default]
    Main,
    Baseline,
}

impl CodecPreference {
    pub const ALL: [CodecPreference; 3] = [Self::High, Self::Main, Self::Baseline];

    pub fn label(self) -> &'static str {
        match self {
            Self::High => "High (experimental)",
            Self::Main => "Main",
            Self::Baseline => "Baseline",
        }
    }

    fn h264_params(self) -> Vec<(u8, u8, u32)> {
        let high = (102, 103, 0x64001f);
        let main = (123, 119, 0x4d001f);
        let cb = (108, 109, 0x42e01f);
        let base = (127, 121, 0x42001f);
        match self {
            Self::High => vec![high, main, cb, base],
            Self::Main => vec![main, cb, base],
            Self::Baseline => vec![cb, base],
        }
    }
}

#[derive(Debug, Clone)]
pub struct StreamConfig {
    pub resolution: Resolution,
    pub codec: CodecPreference,
    pub max_video_kbps: Option<u32>,
    pub locale: String,
    pub playout_ms: u32,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            resolution: Resolution::default(),
            codec: CodecPreference::default(),
            max_video_kbps: None,
            locale: "en-US".into(),
            playout_ms: 50,
        }
    }
}

#[derive(Debug, Clone)]
pub enum SessionProgress {
    Requesting,
    Created(SessionInfo),
    Queued { wait_seconds: Option<i64> },
    Provisioning,
    Authorizing,
    Negotiating,
    Connecting,
}

pub struct StreamSession {
    pub handle: StreamHandle,
    pub info: SessionInfo,
    api: GssvApi,
    keepalive: tokio::task::JoinHandle<()>,
    thread: Option<std::thread::JoinHandle<()>>,
    stopped: bool,
}

impl StreamSession {
    pub fn api(&self) -> &GssvApi {
        &self.api
    }

    pub async fn stop(mut self) {
        self.handle.send(Command::Shutdown);
        self.keepalive.abort();
        if let Err(e) = self.api.stop(&self.info).await {
            tracing::warn!("failed to stop session: {e}");
        }
        self.stopped = true;
        if let Some(t) = self.thread.take() {
            let _ = tokio::time::timeout(
                Duration::from_secs(3),
                tokio::task::spawn_blocking(move || t.join()),
            )
            .await;
        }
    }
}

impl Drop for StreamSession {
    fn drop(&mut self) {
        self.handle.send(Command::Shutdown);
        self.keepalive.abort();
        if !self.stopped {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let api = self.api.clone();
                let info = self.info.clone();
                handle.spawn(async move {
                    let _ = api.stop(&info).await;
                });
            } else {
                tracing::warn!("stream session dropped without a running runtime");
            }
        }
    }
}

fn build_rtc(cfg: &StreamConfig) -> Rtc {
    let mut builder = Rtc::builder()
        .clear_codecs()
        .set_reordering_size_video(4096)
        .set_reordering_size_audio(8)
        .set_stats_interval(Some(Duration::from_secs(1)));
    {
        let codecs = builder.codec_config();
        codecs.add_config(
            111.into(),
            None,
            Codec::Opus,
            Frequency::FORTY_EIGHT_KHZ,
            Some(2),
            FormatParams {
                min_p_time: Some(10),
                use_inband_fec: Some(true),
                stereo: Some(true),
                ..Default::default()
            },
        );
        for (pt, rtx, plid) in cfg.codec.h264_params() {
            codecs.add_h264(pt.into(), Some(rtx.into()), true, plid);
        }
    }
    builder.build(Instant::now())
}

pub(crate) fn apply_video_bitrate(sdp: &str, kbps: u32) -> String {
    let mut out = Vec::new();
    let mut in_video = false;
    let mut inserted = false;
    let mut video_start = None;
    for line in sdp.split("\r\n") {
        if line.starts_with("m=") {
            in_video = line.starts_with("m=video");
            if in_video {
                video_start = Some(out.len());
            }
            out.push(line.to_owned());
            continue;
        }
        if in_video && line.starts_with("b=AS:") {
            continue;
        }
        out.push(line.to_owned());
        if in_video && !inserted && line.starts_with("c=") {
            out.push(format!("b=AS:{kbps}"));
            inserted = true;
        }
    }
    if let Some(index) = video_start
        && !inserted
    {
        out.insert(index + 1, format!("b=AS:{kbps}"));
    }
    out.join("\r\n")
}

fn channel(label: &str, protocol: &str) -> ChannelConfig {
    ChannelConfig {
        label: label.into(),
        ordered: true,
        reliability: Reliability::Reliable,
        negotiated: None,
        protocol: protocol.into(),
    }
}

struct StopGuard {
    api: GssvApi,
    info: SessionInfo,
    armed: bool,
}

impl StopGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StopGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let api = self.api.clone();
            let info = self.info.clone();
            handle.spawn(async move {
                let _ = api.stop(&info).await;
            });
        }
    }
}

pub async fn start_stream(
    account: Option<Arc<Account>>,
    api: GssvApi,
    target: String,
    cfg: StreamConfig,
    sinks: StreamSinks,
    cancel: Arc<AtomicBool>,
    progress: impl Fn(SessionProgress) + Send + Sync + 'static,
) -> Result<StreamSession> {
    progress(SessionProgress::Requesting);
    let info = api.start_session(&target).await?;
    let mut stop_guard = StopGuard {
        api: api.clone(),
        info: info.clone(),
        armed: true,
    };
    tracing::info!("session created");
    progress(SessionProgress::Created(info.clone()));
    if cancel.load(Ordering::Relaxed) {
        let _ = api.stop(&info).await;
        stop_guard.disarm();
        return Err(Error::Session("Cancelled".into()));
    }

    let mut connect_sent_at: Option<Instant> = None;
    let mut wait_fetched = false;
    let mut errors = 0;
    let started = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = api.stop(&info).await;
            stop_guard.disarm();
            return Err(Error::Session("Cancelled".into()));
        }
        let state = match api.session_state(&info).await {
            Ok(s) => {
                errors = 0;
                s
            }
            Err(e) if crate::api::is_transient(&e) && errors < 10 => {
                errors += 1;
                tracing::warn!("session state poll failed (will retry): {e}");
                tokio::time::sleep(Duration::from_millis(1000)).await;
                continue;
            }
            Err(Error::Http { status: 404, .. }) => {
                return Err(Error::Session("The session no longer exists".into()));
            }
            Err(e) => return Err(e),
        };
        tracing::debug!(state = %state.state, "session state");
        match state.state.as_str() {
            "Provisioned" => break,
            "Provisioning" => progress(SessionProgress::Provisioning),
            "WaitingForResources" => {
                if !wait_fetched && api.kind() == StreamKind::Cloud {
                    wait_fetched = true;
                    let w = api.wait_time(&target).await.unwrap_or_default();
                    progress(SessionProgress::Queued {
                        wait_seconds: w.estimated_total_wait_time_in_seconds,
                    });
                }
            }
            "ReadyToConnect" => {
                if connect_sent_at.is_none_or(|t| t.elapsed() > Duration::from_secs(8)) {
                    connect_sent_at = Some(Instant::now());
                    progress(SessionProgress::Authorizing);
                    let account = account
                        .as_ref()
                        .ok_or_else(|| Error::Session("Cloud sessions require sign-in".into()))?;
                    let token = account.transfer_token().await?;
                    api.connect(&info, &token).await?;
                }
            }
            "Failed" => {
                let details = state.error_details.unwrap_or_default();
                let msg = match details.code.as_deref() {
                    Some("WNSError")
                        if details
                            .message
                            .as_deref()
                            .is_some_and(|m| m.contains("WaitingForServerToRegister")) =>
                    {
                        "The console is not reachable. Make sure it's on (or in sleep mode) and that remote features are enabled.".to_owned()
                    }
                    _ => format!("Failed to start the session ({details})"),
                };
                return Err(Error::Session(msg));
            }
            other => tracing::debug!(state = other, "unknown session state"),
        }
        if started.elapsed() > Duration::from_secs(60 * 30) {
            return Err(Error::Session("Timed out waiting for the session".into()));
        }
        tokio::time::sleep(Duration::from_millis(1000)).await;
    }

    if cancel.load(Ordering::Relaxed) {
        let _ = api.stop(&info).await;
        stop_guard.disarm();
        return Err(Error::Session("Cancelled".into()));
    }
    progress(SessionProgress::Negotiating);
    let server_details = if api.kind() == StreamKind::Home {
        api.server_details(&info).await.unwrap_or_else(|e| {
            tracing::warn!("no console configuration: {e}");
            None
        })
    } else {
        None
    };

    let mut rtc = build_rtc(&cfg);
    let mut pending_events = Vec::new();
    let mut sdp = rtc.sdp_api();
    let audio_mid = sdp.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
    let video_mid = sdp.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    let chat = sdp.add_channel_with_config(channel("chat", "chatV1"));
    let control = sdp.add_channel_with_config(channel("control", "controlV1"));
    let input = sdp.add_channel_with_config(channel("input", "1.0"));
    let message = sdp.add_channel_with_config(channel("message", "messageV1"));
    let (offer, pending) = sdp
        .apply()
        .ok_or_else(|| Error::Rtc("failed to create offer".into()))?;
    rtc::drain_setup(&mut rtc, &mut pending_events)?;

    let mut offer_sdp = offer.to_sdp_string();
    if let Some(kbps) = cfg.max_video_kbps {
        offer_sdp = apply_video_bitrate(&offer_sdp, kbps);
    }
    tracing::debug!(bytes = offer_sdp.len(), "local offer ready");

    let exchange = api.exchange_sdp(&info, &offer_sdp).await?;
    if cancel.load(Ordering::Relaxed) {
        let _ = api.stop(&info).await;
        stop_guard.disarm();
        return Err(Error::Session("Cancelled".into()));
    }
    let answer_sdp = exchange.sdp;
    let input_version = exchange.input_version.unwrap_or(9);
    tracing::debug!(bytes = answer_sdp.len(), "remote answer received");
    let answer = SdpAnswer::from_sdp_string(&answer_sdp)
        .map_err(|e| Error::Rtc(format!("bad SDP answer: {e}")))?;
    rtc.sdp_api().accept_answer(pending, answer)?;
    rtc::drain_setup(&mut rtc, &mut pending_events)?;

    progress(SessionProgress::Connecting);
    let locals = ice::local_addresses();
    let sockets = rtc::bind_sockets(&locals);
    if sockets.is_empty() {
        return Err(Error::Session("No usable network interface".into()));
    }
    let mut local_json = Vec::new();
    for s in &sockets {
        let c = Candidate::host(s.local, "udp").map_err(|e| Error::Rtc(e.to_string()))?;
        if let Some(added) = rtc.add_local_candidate(c) {
            local_json.push(IceCandidateJson {
                candidate: added.to_sdp_string(),
                sdp_mid: Some(audio_mid.to_string()),
                sdp_mline_index: Some(0),
            });
        }
        rtc::drain_setup(&mut rtc, &mut pending_events)?;
    }
    for (mapped, base) in rtc::stun_mappings(&sockets, Duration::from_millis(400)).await {
        if mapped == base {
            continue;
        }
        tracing::info!("public address discovered (STUN)");
        if let Ok(c) = Candidate::server_reflexive(mapped, base, "udp")
            && let Some(added) = rtc.add_local_candidate(c)
        {
            local_json.push(IceCandidateJson {
                candidate: added.to_sdp_string(),
                sdp_mid: Some(audio_mid.to_string()),
                sdp_mline_index: Some(0),
            });
        }
        rtc::drain_setup(&mut rtc, &mut pending_events)?;
    }
    let remote_json = api.exchange_ice(&info, &local_json).await?;
    if cancel.load(Ordering::Relaxed) {
        let _ = api.stop(&info).await;
        stop_guard.disarm();
        return Err(Error::Session("Cancelled".into()));
    }
    let has_v6 = sockets.iter().any(|s| s.local.is_ipv6());
    let remote: Vec<Candidate> = ice::remote_candidates(&remote_json, server_details.as_ref())
        .into_iter()
        .filter(|c| has_v6 || c.addr.is_ipv4())
        .filter_map(|c| Candidate::host(c.addr, "udp").ok())
        .collect();
    if remote.is_empty() {
        return Err(Error::Session(
            "The server sent no usable ICE candidates".into(),
        ));
    }

    let (w, h) = cfg.resolution.dimensions();
    let events = sinks.events.clone();
    let (handle, thread) = rtc::spawn(DriverInit {
        rtc,
        sockets,
        remote_candidates: remote,
        channels: ChannelIds {
            chat,
            control,
            input,
            message,
        },
        audio_mid,
        video_mid,
        pending_events,
        sinks,
        video_size: (w, h),
        input_version,
        playout_ms: cfg.playout_ms,
    })?;

    let keepalive = {
        let api = api.clone();
        let info = info.clone();
        let events = events.clone();
        tokio::spawn(async move {
            let mut interval = Duration::from_secs(30);
            loop {
                tokio::time::sleep(interval).await;
                match api.keepalive(&info).await {
                    Ok(r) => {
                        if matches!(
                            r.code.as_deref(),
                            Some("SessionNotActive" | "SessionNotFound")
                        ) {
                            tracing::info!("session no longer active, stopping keepalive");
                            let _ =
                                events.send(StreamEvent::Disconnected("The session ended".into()));
                            break;
                        }
                        if let Some(s) = r.alert_after_interval_in_seconds {
                            interval = Duration::from_secs(s.max(10));
                        }
                    }
                    Err(crate::Error::Http {
                        status: 401 | 403 | 404,
                        ..
                    }) => {
                        tracing::warn!("keepalive rejected; session token expired or session gone");
                        let _ =
                            events.send(StreamEvent::Disconnected("The session expired".into()));
                        break;
                    }
                    Err(e) => tracing::warn!("keepalive failed: {e}"),
                }
            }
        })
    };

    stop_guard.disarm();
    Ok(StreamSession {
        handle,
        info,
        api,
        keepalive,
        thread: Some(thread),
        stopped: false,
    })
}
