use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use parking_lot::Mutex;
use xcloud::account::Account;
use xcloud::api::{Console, GssvApi, SessionInfo, StreamKind};
use xcloud::auth::{Auth, DeviceCode, Offering};
use xcloud::protocol::input::FrameMetadata;
use xcloud::protocol::messages::Dialog;
use xcloud::stream::{
    Command, NetworkStats, SessionProgress, StreamConfig, StreamEvent, StreamSession, StreamSinks,
};

use crate::doctor;
use crate::pipeline::{
    AudioPipeline, AudioStatsSnapshot, DecodeStats, DecodedPicture, VideoPipeline,
};
use crate::settings::{Paths, Settings};
use crate::shared::{MainMsg, MainTx, NavAction, Shared};
use crate::ui::images::Images;
use crate::update::{self, Release, UpdateState};

const VIDEO_QUEUE_CAPACITY: usize = 8;

pub enum Load<T> {
    NotLoaded,
    Loading,
    Loaded(T),
    Failed(String),
}

impl<T> Load<T> {
    pub fn is_loading(&self) -> bool {
        matches!(self, Load::Loading)
    }
}

#[derive(Clone)]
pub struct CloudGame {
    pub title_id: String,
    pub name: String,
    pub publisher: String,
    pub image: Option<String>,
    pub playable: bool,
}

pub struct CloudLibrary {
    pub offering: Offering,
    pub region: String,
    pub regions: Vec<String>,
    pub base_uri: String,
    pub games: Vec<CloudGame>,
    pub recent: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Consoles,
    Cloud,
    Settings,
    Doctor,
}

impl Tab {
    pub const ALL: [Tab; 4] = [Tab::Consoles, Tab::Cloud, Tab::Settings, Tab::Doctor];
    pub fn label(self) -> &'static str {
        match self {
            Tab::Consoles => "My consoles",
            Tab::Cloud => "Cloud gaming",
            Tab::Settings => "Settings",
            Tab::Doctor => "Doctor",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DoctorAction {
    PinWifi,
    UnpinWifi,
    Preview,
    Reboot,
}

pub struct DoctorState {
    pub report: Load<doctor::Report>,
    pub busy: Option<DoctorAction>,
    pub note: Option<String>,
}

pub enum LoginState {
    Idle,
    Requesting,
    Code {
        code: DeviceCode,
        qr: Option<egui::TextureHandle>,
    },
    Error(String),
}

pub struct Connecting {
    pub name: String,
    pub status: String,
    pub started: Instant,
    pub wait_seconds: Option<i64>,
    pub attempt: u32,
    pub next_retry: Option<Instant>,
    pub error: Option<String>,
    pub can_retry: bool,
}

pub enum Screen {
    Startup,
    Login(LoginState),
    Home,
    Connecting(Connecting),
    Streaming,
}

pub enum Backend {
    DeviceCode(u64, Result<DeviceCode, String>),
    LoggedIn(u64, Result<Arc<Account>, String>),
    Profile(u64, Result<String, String>),
    Consoles(u64, Result<(String, Vec<Console>), String>),
    Cloud(u64, Result<Option<CloudLibrary>, String>),
    StreamProgress(u64, SessionProgress),
    StreamStarted(u64, Result<StreamSession, StreamFailure>),
    AuthExpired(u64),
    Diagnostics(Result<PathBuf, String>),
    DoctorReport(Result<doctor::Report, String>),
    DoctorAction(DoctorAction, Result<(String, doctor::Report), String>),
    UpdateChecked(Result<Option<Release>, String>),
    UpdateInstalled(Result<PathBuf, String>),
}

#[derive(Clone)]
pub enum StreamTarget {
    Home { server_id: String, name: String },
    Cloud { title_id: String, name: String },
}

impl StreamTarget {
    fn name(&self) -> &str {
        match self {
            StreamTarget::Home { name, .. } | StreamTarget::Cloud { name, .. } => name,
        }
    }
}

const RETRY_DELAYS: [u64; 6] = [1, 2, 4, 8, 15, 30];
const MAX_AUTO_RETRIES: u32 = 5;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone)]
pub struct StreamFailure {
    pub message: String,
    pub retryable: bool,
    pub auth: bool,
}

impl StreamFailure {
    fn from_error(error: &xcloud::Error) -> Self {
        let message = match error {
            xcloud::Error::Network(_) => {
                "Network connection failed. Check Wi-Fi/Ethernet and retry.".into()
            }
            xcloud::Error::Http { status, .. } => {
                format!("Xbox service error (HTTP {status}). Retry or go back.")
            }
            xcloud::Error::Rtc(_) => "The streaming transport failed. Retry the connection.".into(),
            xcloud::Error::Io(_) => "A local network/socket error occurred. Retry.".into(),
            _ => error.to_string(),
        };
        let (retryable, auth) = match error {
            xcloud::Error::Network(_) | xcloud::Error::Io(_) | xcloud::Error::Rtc(_) => {
                (true, false)
            }
            xcloud::Error::Http { status, .. } => (
                *status == 408 || *status == 425 || *status == 429 || *status >= 500,
                *status == 401 || *status == 403,
            ),
            xcloud::Error::Session(message) => (session_error_retryable(message), false),
            xcloud::Error::ReauthRequired(_)
            | xcloud::Error::Auth(_)
            | xcloud::Error::NotSignedIn => (false, true),
            xcloud::Error::Cancelled | xcloud::Error::Json(_) => (false, false),
        };
        Self {
            message,
            retryable,
            auth,
        }
    }
}

fn session_error_retryable(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "network",
        "timed out",
        "timeout",
        "not reachable",
        "unreachable",
        "session no longer",
        "session ended",
        "stream stopped",
        "no usable network",
        "no usable ice",
        "sdp",
        "exchange",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

#[derive(Clone)]
struct Recovery {
    target: StreamTarget,
    attempt: u32,
    next_at: Instant,
    auto: bool,
}

pub struct ActiveStream {
    pub id: u64,
    pub name: String,
    pub target: StreamTarget,
    pub session: Option<StreamSession>,
    task: Option<tokio::task::JoinHandle<()>>,
    cancel: Arc<AtomicBool>,
    created: Arc<Mutex<Option<(GssvApi, SessionInfo)>>>,
    video: Option<VideoPipeline>,
    audio: Option<AudioPipeline>,
    events: Receiver<StreamEvent>,
    pub net: NetworkStats,
    pub decode: DecodeStats,
    pub audio_stats: AudioStatsSnapshot,
    pub ready: bool,
    pub menu_open: bool,
    pub settings_open: bool,
    pub dialog: Option<Dialog>,
    pub confirm_disconnect: bool,
    present_times: VecDeque<Instant>,
    pub fps: f32,
    pub latency_ms: f32,
    pub queue_ms: f32,
    pub render_ms: f32,
    pub present_wait_ms: f32,
    pub surface_wait_ms: f32,
    stats_ticks: u64,
    stats_at: Instant,
    last_stats_log: Instant,
    pub first_frame: Option<Instant>,
    pub server_video_size: Option<(u32, u32)>,
    pub title_info: Option<String>,
}

pub struct App {
    pub rt: tokio::runtime::Runtime,
    http: reqwest::Client,
    pub paths: Paths,
    pub settings: Settings,
    pub shared: Arc<Shared>,
    pub main_tx: MainTx,
    backend_tx: Sender<Backend>,
    backend_rx: Receiver<Backend>,
    pub frame_notify: Sender<()>,
    pub account: Option<Arc<Account>>,
    pub gamertag: Option<String>,
    pub screen: Screen,
    pub tab: Tab,
    pub consoles: Load<Vec<Console>>,
    home_base: Option<String>,
    pub cloud: Load<CloudLibrary>,
    pub images: Images,
    pub search: String,
    pub show_all_games: bool,
    pub stream: Option<ActiveStream>,
    cleanup: Vec<tokio::task::JoinHandle<()>>,
    recovery: Option<Recovery>,
    reauth_target: Option<StreamTarget>,
    next_stream_id: u64,
    login_task: Option<tokio::task::JoinHandle<()>>,
    login_epoch: u64,
    next_login_epoch: u64,
    backend_epoch: u64,
    pub toast: Option<(String, Instant)>,
    pub gamepads: Vec<(u8, String)>,
    pub mock: Option<String>,
    pub update: UpdateState,
    pub doctor: DoctorState,
    pub quit: bool,
    pub renderer_info: String,
    pub request_focus_reset: bool,
    pub focus_reset_frames: u32,
    pub pending_focus_moves: Vec<egui::FocusDirection>,
    pub focus_follow_frames: u8,
    pub ui_scroll: egui::Vec2,
}

impl App {
    pub fn new(
        paths: Paths,
        settings: Settings,
        shared: Arc<Shared>,
        main_tx: MainTx,
        frame_notify: Sender<()>,
        wake: Sender<()>,
    ) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("nimbus-net")
            .build()
            .expect("tokio runtime");
        let http = reqwest::Client::builder()
            .user_agent(concat!("Nimbus/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(30))
            .build()
            .expect("http client");
        shared.set_present_fps(settings.present_fps);
        let (backend_tx, backend_rx) = unbounded();
        let images = Images::new(
            rt.handle().clone(),
            http.clone(),
            paths.cache_dir.join("images"),
            wake,
        );
        let mut app = Self {
            rt,
            http,
            paths,
            settings,
            shared,
            main_tx,
            backend_tx,
            backend_rx,
            frame_notify,
            account: None,
            gamertag: None,
            screen: Screen::Startup,
            tab: Tab::Consoles,
            consoles: Load::NotLoaded,
            home_base: None,
            cloud: Load::NotLoaded,
            images,
            search: String::new(),
            show_all_games: false,
            stream: None,
            cleanup: Vec::new(),
            recovery: None,
            reauth_target: None,
            next_stream_id: 1,
            login_task: None,
            login_epoch: 0,
            next_login_epoch: 1,
            backend_epoch: 0,
            toast: None,
            gamepads: Vec::new(),
            mock: std::env::var("NIMBUS_MOCK").ok(),
            update: UpdateState::Idle,
            doctor: DoctorState {
                report: Load::NotLoaded,
                busy: None,
                note: None,
            },
            quit: false,
            renderer_info: String::new(),
            request_focus_reset: true,
            focus_reset_frames: 0,
            pending_focus_moves: Vec::new(),
            focus_follow_frames: 0,
            ui_scroll: egui::Vec2::ZERO,
        };
        app.tab = match std::env::var("NIMBUS_TAB").as_deref() {
            Ok("cloud") => Tab::Cloud,
            Ok("settings") => Tab::Settings,
            Ok("doctor") => Tab::Doctor,
            _ => Tab::Consoles,
        };
        app.startup();
        if app.settings.check_updates_on_start {
            app.check_updates();
        }
        app
    }

    fn spawn<F>(&self, f: F)
    where
        F: Future<Output = Backend> + Send + 'static,
    {
        let tx = self.backend_tx.clone();
        let waker = self.images.waker();
        self.rt.spawn(async move {
            let msg = f.await;
            let _ = tx.send(msg);
            let _ = waker.try_send(());
        });
    }

    pub fn toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn startup(&mut self) {
        if self.mock.is_some() {
            tracing::warn!("MOCK MODE: using local mock server, no sign-in");
            self.gamertag = Some("MockPlayer".into());
            self.screen = Screen::Home;
            self.refresh_all();
            return;
        }
        let auth = Auth::new(self.http.clone());
        match Account::load(auth, &self.paths.account()) {
            Some(acc) => {
                self.account = Some(Arc::new(acc));
                self.screen = Screen::Home;
                self.refresh_all();
            }
            None => self.screen = Screen::Login(LoginState::Idle),
        }
    }

    pub fn begin_login(&mut self) {
        self.cancel_login_task();
        self.next_login_epoch = self.next_login_epoch.wrapping_add(1);
        self.login_epoch = self.next_login_epoch;
        let epoch = self.login_epoch;
        self.screen = Screen::Login(LoginState::Requesting);
        let auth = Auth::new(self.http.clone());
        let tx = self.backend_tx.clone();
        let waker = self.images.waker();
        let path = self.paths.account();
        self.login_task = Some(self.rt.spawn(async move {
            let code = match auth.start_device_code().await {
                Ok(c) => c,
                Err(e) => {
                    let _ = tx.send(Backend::DeviceCode(epoch, Err(e.to_string())));
                    let _ = waker.try_send(());
                    return;
                }
            };
            let _ = tx.send(Backend::DeviceCode(epoch, Ok(code.clone())));
            let _ = waker.try_send(());
            let result = async {
                let token = auth.device_code_login(&code).await?;
                let acc = Account::from_login(auth.clone(), Some(&path), token)?;
                acc.persist().await?;
                acc.web_xsts().await?;
                Ok::<_, xcloud::Error>(Arc::new(acc))
            }
            .await;
            let _ = tx.send(Backend::LoggedIn(epoch, result.map_err(|e| e.to_string())));
            let _ = waker.try_send(());
        }));
    }

    fn cancel_login_task(&mut self) {
        if let Some(t) = self.login_task.take() {
            t.abort();
        }
    }

    pub fn cancel_login(&mut self) {
        self.cancel_login_task();
        self.next_login_epoch = self.next_login_epoch.wrapping_add(1);
        self.login_epoch = self.next_login_epoch;
        if matches!(self.screen, Screen::Login(_)) {
            self.reauth_target = None;
            self.screen = Screen::Login(LoginState::Idle);
        }
    }

    pub fn sign_out(&mut self) {
        if let Some(s) = self.stream.take() {
            self.stop_active_stream(s);
            let _ = self.main_tx.send(MainMsg::ShowCursor(true));
            let _ = self.main_tx.send(MainMsg::SetFullscreen(false));
            self.request_focus_reset = true;
        }
        self.recovery = None;
        self.reauth_target = None;
        self.cancel_login();
        self.backend_epoch = self.backend_epoch.wrapping_add(1);
        if let Some(acc) = self.account.take() {
            acc.delete_saved();
        }
        self.gamertag = None;
        self.consoles = Load::NotLoaded;
        self.cloud = Load::NotLoaded;
        self.screen = Screen::Login(LoginState::Idle);
    }

    pub fn refresh_all(&mut self) {
        self.refresh_consoles();
        self.refresh_cloud();
        if let Some(acc) = self.account.clone() {
            let epoch = self.backend_epoch;
            self.spawn(async move {
                match acc.web_xsts().await {
                    Ok(t) => Backend::Profile(epoch, Ok(t.gamertag.unwrap_or_default())),
                    Err(xcloud::Error::ReauthRequired(_)) => Backend::AuthExpired(epoch),
                    Err(e) => Backend::Profile(epoch, Err(e.to_string())),
                }
            });
        }
    }

    pub fn refresh_consoles(&mut self) {
        if self.consoles.is_loading() {
            return;
        }
        self.consoles = Load::Loading;
        let http = self.http.clone();
        let settings = self.settings.clone();
        if let Some(base) = self.mock.clone() {
            let epoch = self.backend_epoch;
            self.spawn(async move {
                let api = GssvApi::new(
                    http,
                    &base,
                    "mock",
                    StreamKind::Home,
                    settings.resolution,
                    &settings.locale,
                );
                Backend::Consoles(
                    epoch,
                    api.consoles()
                        .await
                        .map(|c| (base, c))
                        .map_err(|e| e.to_string()),
                )
            });
            return;
        }
        let Some(acc) = self.account.clone() else {
            return;
        };
        let epoch = self.backend_epoch;
        self.spawn(async move {
            let result = async {
                let token = acc.xhome_token().await?;
                let mut regions = token.offering_settings.regions.clone();
                regions.sort_by_key(|r| !r.is_default);
                let mut last_err = None;
                for region in &regions {
                    let api = GssvApi::new(
                        http.clone(),
                        &region.base_uri,
                        &token.gs_token,
                        StreamKind::Home,
                        settings.resolution,
                        &settings.locale,
                    );
                    match api.consoles().await {
                        Ok(c) if !c.is_empty() => return Ok((region.base_uri.clone(), c)),
                        Ok(_) => {}
                        Err(e) => last_err = Some(e),
                    }
                }
                match (last_err, regions.first()) {
                    (Some(e), _) => Err(e),
                    (None, Some(r)) => Ok((r.base_uri.clone(), Vec::new())),
                    (None, None) => Ok((String::new(), Vec::new())),
                }
            }
            .await;
            match result {
                Err(xcloud::Error::ReauthRequired(_)) => Backend::AuthExpired(epoch),
                r => Backend::Consoles(epoch, r.map_err(|e| e.to_string())),
            }
        });
    }

    pub fn refresh_cloud(&mut self) {
        if self.cloud.is_loading() {
            return;
        }
        self.cloud = Load::Loading;
        let http = self.http.clone();
        let settings = self.settings.clone();
        if let Some(base) = self.mock.clone() {
            let epoch = self.backend_epoch;
            self.spawn(async move {
                let api = GssvApi::new(
                    http,
                    &base,
                    "mock",
                    StreamKind::Cloud,
                    settings.resolution,
                    &settings.locale,
                );
                let r = api.titles().await.map(|titles| {
                    Some(CloudLibrary {
                        offering: Offering::XCloud,
                        region: "Mock".into(),
                        regions: vec!["Mock".into()],
                        base_uri: base.clone(),
                        games: titles
                            .into_iter()
                            .map(|t| CloudGame {
                                name: t.details.product_id.clone().unwrap_or(t.title_id.clone()),
                                title_id: t.title_id,
                                publisher: "Mock".into(),
                                image: None,
                                playable: true,
                            })
                            .collect(),
                        recent: Vec::new(),
                    })
                });
                Backend::Cloud(epoch, r.map_err(|e| e.to_string()))
            });
            return;
        }
        let Some(acc) = self.account.clone() else {
            return;
        };
        let epoch = self.backend_epoch;
        self.spawn(async move {
            let result = async {
                let Some((offering, token)) = acc.xcloud_token().await? else {
                    return Ok(None);
                };
                let region = settings
                    .xcloud_region
                    .as_ref()
                    .and_then(|name| {
                        token
                            .offering_settings
                            .regions
                            .iter()
                            .find(|r| &r.name == name)
                    })
                    .or_else(|| token.default_region())
                    .cloned()
                    .ok_or_else(|| xcloud::Error::Session("no xCloud region".into()))?;
                let api = GssvApi::new(
                    http.clone(),
                    &region.base_uri,
                    &token.gs_token,
                    StreamKind::Cloud,
                    settings.resolution,
                    &settings.locale,
                );
                let titles = api.titles().await?;
                let recent = api
                    .recent_titles()
                    .await
                    .map(|t| t.into_iter().map(|t| t.title_id).collect())
                    .unwrap_or_default();
                let product_ids: Vec<String> = titles
                    .iter()
                    .filter_map(|t| t.details.product_id.clone())
                    .collect();
                let products =
                    xcloud::catalog::products(&http, &token.market, &settings.locale, &product_ids)
                        .await
                        .unwrap_or_else(|e| {
                            tracing::warn!("catalog lookup failed: {e}");
                            Default::default()
                        });
                let mut games: Vec<CloudGame> = titles
                    .into_iter()
                    .map(|t| {
                        let product = t
                            .details
                            .product_id
                            .as_ref()
                            .and_then(|id| products.get(id));
                        CloudGame {
                            name: product
                                .map(|p| p.product_title.clone())
                                .filter(|n| !n.is_empty())
                                .unwrap_or_else(|| t.title_id.clone()),
                            publisher: product
                                .and_then(|p| p.publisher_name.clone())
                                .unwrap_or_default(),
                            image: product.and_then(|p| p.tile_url()),
                            playable: t.playable(),
                            title_id: t.title_id,
                        }
                    })
                    .collect();
                games.sort_by_cached_key(|g| g.name.to_lowercase());
                let regions = token
                    .offering_settings
                    .regions
                    .iter()
                    .map(|r| r.name.clone())
                    .collect();
                Ok(Some(CloudLibrary {
                    offering,
                    regions,
                    region: region.name,
                    base_uri: region.base_uri,
                    games,
                    recent,
                }))
            }
            .await;
            match result {
                Err(xcloud::Error::ReauthRequired(_)) => Backend::AuthExpired(epoch),
                r => Backend::Cloud(epoch, r.map_err(|e: xcloud::Error| e.to_string())),
            }
        });
    }

    pub fn start_stream(&mut self, target: StreamTarget) {
        if self.stream.is_some() {
            return;
        }
        if matches!(self.update, UpdateState::Installing) {
            self.toast("Wait for the update to finish before starting a stream.");
            return;
        }
        let attempt = self.recovery.as_ref().map_or(0, |r| r.attempt);
        let id = self.next_stream_id;
        self.next_stream_id += 1;
        let (video_tx, video_rx) = xcloud::stream::video_channel(VIDEO_QUEUE_CAPACITY);
        let (audio_tx, audio_rx) = bounded(64);
        let (events_tx, events_rx) = unbounded();
        let (video_width, video_height) = self.settings.resolution.dimensions();
        let video = VideoPipeline::spawn(
            video_rx,
            self.shared.clone(),
            self.frame_notify.clone(),
            events_tx.clone(),
            self.settings.software_decode,
            video_width,
            video_height,
        );
        let audio =
            AudioPipeline::spawn(audio_rx, self.settings.audio_buffer_ms, events_tx.clone());
        let sinks = StreamSinks {
            video: video_tx,
            audio: audio_tx,
            events: events_tx,
        };
        let cfg = StreamConfig {
            resolution: self.settings.resolution,
            codec: self.settings.codec,
            max_video_kbps: (self.settings.max_bitrate_mbps > 0)
                .then_some(self.settings.max_bitrate_mbps * 1000),
            locale: self.settings.locale.clone(),
            playout_ms: std::env::var("NIMBUS_PLAYOUT_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(self.settings.playout_ms)
                .min(500),
        };
        let created: Arc<Mutex<Option<(GssvApi, SessionInfo)>>> = Arc::default();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_task = cancel.clone();

        let http = self.http.clone();
        let account = self.account.clone();
        let mock = self.mock.clone();
        let home_base = self.home_base.clone();
        let settings = self.settings.clone();
        let cloud_base = match &self.cloud {
            Load::Loaded(c) => Some(c.base_uri.clone()),
            _ => None,
        };
        let tx = self.backend_tx.clone();
        let waker = self.images.waker();
        let created2 = created.clone();
        let created3 = created.clone();
        let target2 = target.clone();
        let task = self.rt.spawn(async move {
            let result = async {
                let (kind, target_id) = match &target2 {
                    StreamTarget::Home { server_id, .. } => (StreamKind::Home, server_id.clone()),
                    StreamTarget::Cloud { title_id, .. } => (StreamKind::Cloud, title_id.clone()),
                };
                let api = if let Some(base) = mock {
                    GssvApi::new(
                        http,
                        &base,
                        "mock",
                        kind,
                        settings.resolution,
                        &settings.locale,
                    )
                } else {
                    let acc = account.clone().ok_or(xcloud::Error::NotSignedIn)?;
                    match kind {
                        StreamKind::Home => {
                            let t = acc.xhome_token().await?;
                            let base = home_base
                                .or_else(|| t.default_region().map(|r| r.base_uri.clone()))
                                .ok_or_else(|| {
                                    xcloud::Error::Session("no remote play region".into())
                                })?;
                            GssvApi::new(
                                http,
                                &base,
                                &t.gs_token,
                                kind,
                                settings.resolution,
                                &settings.locale,
                            )
                        }
                        StreamKind::Cloud => {
                            let (_, t) = acc.xcloud_token().await?.ok_or_else(|| {
                                xcloud::Error::Session(
                                    "Cloud gaming is not available for this account".into(),
                                )
                            })?;
                            let base = cloud_base
                                .or_else(|| t.default_region().map(|r| r.base_uri.clone()))
                                .ok_or_else(|| xcloud::Error::Session("no xCloud region".into()))?;
                            GssvApi::new(
                                http,
                                &base,
                                &t.gs_token,
                                kind,
                                settings.resolution,
                                &settings.locale,
                            )
                        }
                    }
                };
                let api2 = api.clone();
                let tx2 = tx.clone();
                let waker2 = waker.clone();
                xcloud::stream::start_stream(
                    account,
                    api,
                    target_id,
                    cfg,
                    sinks,
                    cancel_task,
                    move |p| {
                        if let SessionProgress::Created(info) = &p {
                            *created2.lock() = Some((api2.clone(), info.clone()));
                        }
                        let _ = tx2.send(Backend::StreamProgress(id, p));
                        let _ = waker2.try_send(());
                    },
                )
                .await
            }
            .await;
            if result.is_err() {
                *created3.lock() = None;
            }
            let _ = tx.send(Backend::StreamStarted(
                id,
                result.map_err(|e| StreamFailure::from_error(&e)),
            ));
            let _ = waker.try_send(());
        });

        self.stream = Some(ActiveStream {
            id,
            name: target.name().to_owned(),
            target: target.clone(),
            session: None,
            task: Some(task),
            created,
            cancel,
            video: Some(video),
            audio: Some(audio),
            events: events_rx,
            net: NetworkStats::default(),
            decode: DecodeStats::default(),
            audio_stats: AudioStatsSnapshot::default(),
            ready: false,
            menu_open: false,
            settings_open: false,
            dialog: None,
            confirm_disconnect: false,
            present_times: VecDeque::new(),
            fps: 0.0,
            latency_ms: 0.0,
            queue_ms: 0.0,
            render_ms: 0.0,
            present_wait_ms: 0.0,
            surface_wait_ms: 0.0,
            stats_ticks: 0,
            stats_at: Instant::now(),
            last_stats_log: Instant::now(),
            first_frame: None,
            server_video_size: None,
            title_info: None,
        });
        self.screen = Screen::Connecting(Connecting {
            name: target.name().to_owned(),
            status: if attempt == 0 {
                "Requesting a session…".into()
            } else {
                format!("Reconnecting (attempt {attempt})…")
            },
            started: Instant::now(),
            wait_seconds: None,
            attempt,
            next_retry: None,
            error: None,
            can_retry: false,
        });
    }

    fn stop_active_stream(&mut self, mut s: ActiveStream) {
        *self.shared.stream.lock() = None;
        self.shared
            .menu_open
            .store(false, std::sync::atomic::Ordering::Relaxed);
        s.cancel.store(true, Ordering::Relaxed);
        let task = s.task.take();
        let session = s.session.take();
        let created = s.created.clone();
        let cleanup = self.rt.spawn(async move {
            if let Some(task) = task {
                let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
            }
            if let Some(session) = session {
                session.stop().await;
            } else {
                let created = created.lock().take();
                if let Some((api, info)) = created {
                    let _ = api.stop(&info).await;
                }
            }
        });
        self.cleanup.retain(|handle| !handle.is_finished());
        self.cleanup.push(cleanup);
        let video = s.video.take();
        let audio = s.audio.take();
        std::thread::spawn(move || {
            if let Some(v) = video {
                v.join();
            }
            if let Some(a) = audio {
                a.join();
            }
        });
    }

    pub fn end_stream(&mut self, reason: Option<String>) {
        self.recovery = None;
        let Some(s) = self.stream.take() else {
            if matches!(self.screen, Screen::Connecting(_)) {
                let _ = self.main_tx.send(MainMsg::ShowCursor(true));
                let _ = self.main_tx.send(MainMsg::SetFullscreen(false));
                self.screen = Screen::Home;
                self.request_focus_reset = true;
            }
            return;
        };
        self.stop_active_stream(s);
        let _ = self.main_tx.send(MainMsg::ShowCursor(true));
        let _ = self.main_tx.send(MainMsg::SetFullscreen(false));
        self.screen = Screen::Home;
        self.request_focus_reset = true;
        if let Some(r) = reason {
            self.toast(r);
        }
        self.consoles = Load::NotLoaded;
        self.refresh_consoles();
    }

    fn retry_delay(attempt: u32) -> Duration {
        let index = attempt.saturating_sub(1).min(RETRY_DELAYS.len() as u32 - 1) as usize;
        Duration::from_secs(RETRY_DELAYS[index])
    }

    fn begin_recovery(&mut self, message: String) {
        let Some(s) = self.stream.take() else {
            return;
        };
        let target = s.target.clone();
        self.stop_active_stream(s);
        let _ = self.main_tx.send(MainMsg::ShowCursor(true));
        let attempt = self.recovery.as_ref().map_or(1, |r| r.attempt + 1);
        let next_at = Instant::now() + Self::retry_delay(attempt);
        tracing::info!(attempt, "stream disconnected; scheduling reconnect");
        self.recovery = Some(Recovery {
            target: target.clone(),
            attempt,
            next_at,
            auto: true,
        });
        self.screen = Screen::Connecting(Connecting {
            name: target.name().to_owned(),
            status: format!(
                "Connection lost. Retrying in {}s…",
                Self::retry_delay(attempt).as_secs()
            ),
            started: Instant::now(),
            wait_seconds: None,
            attempt,
            next_retry: Some(next_at),
            error: Some(message),
            can_retry: true,
        });
        self.request_focus_reset = true;
    }

    fn fail_stream(&mut self, failure: StreamFailure) {
        if failure.auth {
            self.begin_reauth(failure.message);
            return;
        }
        let target = self
            .stream
            .as_ref()
            .map(|s| s.target.clone())
            .or_else(|| self.recovery.as_ref().map(|r| r.target.clone()));
        if let Some(s) = self.stream.take() {
            self.stop_active_stream(s);
        }
        let _ = self.main_tx.send(MainMsg::ShowCursor(true));
        let Some(target) = target else {
            self.toast(failure.message);
            return;
        };
        let previous = self.recovery.as_ref().map_or(0, |r| r.attempt);
        let next_attempt = previous.saturating_add(1);
        let auto = failure.retryable && next_attempt <= MAX_AUTO_RETRIES;
        let next_at = Instant::now()
            + if auto {
                Self::retry_delay(next_attempt)
            } else {
                Duration::ZERO
            };
        tracing::warn!(
            attempt = next_attempt,
            auto,
            retryable = failure.retryable,
            "stream connection failed"
        );
        self.recovery = Some(Recovery {
            target: target.clone(),
            attempt: next_attempt,
            next_at,
            auto,
        });
        self.screen = Screen::Connecting(Connecting {
            name: target.name().to_owned(),
            status: if auto {
                format!(
                    "Connection failed. Retrying in {}s…",
                    Self::retry_delay(next_attempt).as_secs()
                )
            } else {
                "Could not connect.".into()
            },
            started: Instant::now(),
            wait_seconds: None,
            attempt: next_attempt,
            next_retry: auto.then_some(next_at),
            error: Some(failure.message),
            can_retry: true,
        });
        self.request_focus_reset = true;
    }

    pub fn retry_connect(&mut self) {
        let Some(recovery) = self.recovery.as_ref() else {
            return;
        };
        let target = recovery.target.clone();
        self.recovery = Some(Recovery {
            target: target.clone(),
            attempt: 1,
            next_at: Instant::now(),
            auto: true,
        });
        if self.stream.is_none() {
            self.start_stream(target);
        }
    }

    pub fn cancel_connecting(&mut self) {
        self.recovery = None;
        self.end_stream(None);
    }

    fn begin_reauth(&mut self, message: String) {
        let target = self
            .stream
            .as_ref()
            .map(|s| s.target.clone())
            .or_else(|| self.recovery.as_ref().map(|r| r.target.clone()));
        if let Some(s) = self.stream.take() {
            self.stop_active_stream(s);
        }
        let _ = self.main_tx.send(MainMsg::ShowCursor(true));
        self.recovery = None;
        self.backend_epoch = self.backend_epoch.wrapping_add(1);
        if target.is_some() {
            self.reauth_target = target;
        }
        self.cancel_login_task();
        if let Some(acc) = self.account.take() {
            acc.delete_saved();
        }
        self.gamertag = None;
        if self.consoles.is_loading() {
            self.consoles = Load::NotLoaded;
        }
        if self.cloud.is_loading() {
            self.cloud = Load::NotLoaded;
        }
        self.screen = Screen::Login(LoginState::Error(message));
        self.request_focus_reset = true;
    }

    pub fn reauth_pending(&self) -> bool {
        self.reauth_target.is_some()
    }

    fn tick_recovery(&mut self) {
        if matches!(self.update, UpdateState::Installing) {
            return;
        }
        let connect_timeout = match self.stream.as_ref().map(|s| &s.target) {
            Some(StreamTarget::Cloud { .. }) => Duration::from_secs(30 * 60),
            _ => CONNECT_TIMEOUT,
        };
        if let Screen::Connecting(c) = &self.screen
            && self.stream.is_some()
            && c.started.elapsed() > connect_timeout
        {
            self.fail_stream(StreamFailure {
                message: "Connecting timed out. The console may be asleep or unreachable.".into(),
                retryable: true,
                auth: false,
            });
            return;
        }
        let Some(recovery) = self.recovery.as_ref() else {
            return;
        };
        if !recovery.auto || self.stream.is_some() || Instant::now() < recovery.next_at {
            return;
        }
        let target = recovery.target.clone();
        let attempt = recovery.attempt;
        tracing::info!(attempt, "reconnect attempt starting");
        self.start_stream(target);
    }

    pub fn on_resume(&mut self) {
        if let Some(recovery) = &mut self.recovery {
            recovery.next_at = Instant::now();
            return;
        }
        if self
            .stream
            .as_ref()
            .is_some_and(|s| s.menu_open || s.dialog.is_some())
        {
            return;
        }
        if matches!(self.screen, Screen::Streaming) && self.video_stalled(Duration::from_secs(2)) {
            self.begin_recovery("Connection lost after resume.".into());
        }
    }

    pub fn shutdown(&mut self) {
        let mut active = self.stream.take();
        if let Some(s) = &mut active {
            *self.shared.stream.lock() = None;
            self.shared
                .menu_open
                .store(false, std::sync::atomic::Ordering::Relaxed);
            s.cancel.store(true, Ordering::Relaxed);
        }
        let cleanup = std::mem::take(&mut self.cleanup);
        let backend_rx = self.backend_rx.clone();
        self.rt.block_on(async move {
            for handle in cleanup {
                let _ = handle.await;
            }
            if let Some(mut s) = active {
                let task = s.task.take();
                let session = s.session.take();
                let created = s.created.clone();
                if let Some(task) = task {
                    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
                }
                if let Some(session) = session {
                    session.stop().await;
                } else {
                    let created = created.lock().take();
                    if let Some((api, info)) = created {
                        let _ = api.stop(&info).await;
                    }
                }
            }
            while let Ok(msg) = backend_rx.try_recv() {
                if let Backend::StreamStarted(_, Ok(session)) = msg {
                    session.stop().await;
                }
            }
        });
    }

    pub fn is_streaming(&self) -> bool {
        matches!(self.screen, Screen::Streaming)
    }

    pub fn video_stalled(&self, after: Duration) -> bool {
        self.stream.as_ref().is_some_and(|s| {
            s.first_frame.is_some() && s.present_times.back().is_some_and(|t| t.elapsed() >= after)
        })
    }

    pub fn take_picture(&mut self) -> Option<DecodedPicture> {
        let s = self.stream.as_ref()?;
        s.video.as_ref()?.mailbox.take()
    }

    pub fn on_presented(
        &mut self,
        pic: &DecodedPicture,
        surface_wait: f32,
        submitted: Instant,
        presented: Instant,
    ) {
        let Some(s) = self.stream.as_mut() else {
            return;
        };
        let interval_ms = s
            .present_times
            .back()
            .map(|t| presented.duration_since(*t).as_secs_f32() * 1000.0);
        if let Some(interval_ms) = interval_ms {
            tracing::trace!(interval_ms, "frame presented");
        }
        if s.first_frame.is_none() {
            s.first_frame = Some(presented);
            let _ = self.main_tx.send(MainMsg::ShowCursor(false));
        }
        s.present_times.push_back(presented);
        while s
            .present_times
            .front()
            .is_some_and(|t| presented.duration_since(*t) > Duration::from_secs(1))
        {
            s.present_times.pop_front();
        }
        s.fps = s.present_times.len() as f32;
        let ema = |prev: f32, v: f32| if prev == 0.0 { v } else { prev * 0.9 + v * 0.1 };
        let ms = |a: Instant, b: Instant| b.saturating_duration_since(a).as_secs_f32() * 1000.0;
        s.latency_ms = ema(s.latency_ms, ms(pic.arrival, presented));
        s.queue_ms = ema(s.queue_ms, ms(pic.arrival, pic.decode_start));
        s.render_ms = ema(s.render_ms, ms(pic.decoded, submitted));
        s.present_wait_ms = ema(s.present_wait_ms, ms(submitted, presented));
        s.surface_wait_ms = ema(s.surface_wait_ms, surface_wait);
        if let Some(sess) = &s.session {
            let h = &sess.handle;
            h.send(Command::FrameMetadata(FrameMetadata {
                server_data_key: pic.rtp_timestamp,
                first_packet_arrival_ms: h.ms(pic.arrival),
                submitted_ms: h.ms(pic.decode_start),
                decoded_ms: h.ms(pic.decoded),
                rendered_ms: h.ms(presented),
            }));
        }
    }

    pub fn toggle_menu(&mut self) {
        if let Some(s) = self.stream.as_mut() {
            if s.dialog.is_some() {
                return;
            }
            s.menu_open = !s.menu_open;
            s.settings_open = false;
            s.confirm_disconnect = false;
            self.shared
                .menu_open
                .store(s.menu_open, std::sync::atomic::Ordering::Relaxed);
            let _ = self.main_tx.send(MainMsg::ShowCursor(s.menu_open));
            self.request_focus_reset = true;
        }
    }

    pub fn close_stream_settings(&mut self) {
        if let Some(s) = self.stream.as_mut() {
            s.settings_open = false;
        }
        self.request_focus_reset = true;
    }

    pub fn answer_dialog(&mut self, index: usize) {
        if let Some(s) = self.stream.as_mut()
            && let Some(d) = s.dialog.take()
        {
            if let Some(sess) = &s.session {
                sess.handle.send(Command::DialogResult {
                    transaction_id: d.transaction_id,
                    result: index as u32,
                });
            }
            self.shared
                .menu_open
                .store(s.menu_open, std::sync::atomic::Ordering::Relaxed);
        }
    }

    pub fn save_settings(&mut self) {
        if let Err(e) = self.settings.save(&self.paths.settings()) {
            tracing::error!("cannot save settings: {e}");
            self.toast("Could not save settings. Check disk space and permissions.");
        }
        self.shared.set_deadzone(self.settings.deadzone);
        self.shared.set_present_fps(self.settings.present_fps);
        #[cfg(target_os = "linux")]
        if !self.settings.zero_copy {
            nimbus_media::video::set_dmabuf_supported(false);
        } else if nimbus_media::video::dmabuf_capable() {
            nimbus_media::video::set_dmabuf_supported(true);
        }
        if let Some(session) = self.stream.as_ref().and_then(|s| s.session.as_ref()) {
            let playout = std::env::var("NIMBUS_PLAYOUT_MS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(self.settings.playout_ms)
                .min(500);
            session.handle.send(Command::SetPlayout(playout));
        }
    }

    pub fn check_updates(&mut self) {
        if matches!(self.update, UpdateState::Checking | UpdateState::Installing) {
            return;
        }
        self.update = UpdateState::Checking;
        let http = self.http.clone();
        let tx = self.backend_tx.clone();
        let wake = self.images.waker();
        self.rt.spawn(async move {
            let result = update::check(&http).await;
            if tx.send(Backend::UpdateChecked(result)).is_err() {
                tracing::warn!("update check result dropped");
            }
            if wake.try_send(()).is_err() {
                tracing::warn!("update check wake dropped");
            }
        });
    }

    pub fn prepare_update(&mut self) {
        if let UpdateState::Available(release) = &self.update {
            self.update = UpdateState::Confirm(release.clone());
        }
    }

    pub fn cancel_update(&mut self) {
        if let UpdateState::Confirm(release) = &self.update {
            self.update = UpdateState::Available(release.clone());
        }
    }

    pub fn install_update(&mut self) {
        if self.stream.is_some() {
            self.toast("Finish the current stream before installing an update.");
            return;
        }
        let UpdateState::Confirm(release) = self.update.clone() else {
            return;
        };
        self.update = UpdateState::Installing;
        let cache = self.paths.cache_dir.clone();
        let tx = self.backend_tx.clone();
        let wake = self.images.waker();
        self.rt.spawn(async move {
            let result = update::install(&release, &cache).await;
            if tx.send(Backend::UpdateInstalled(result)).is_err() {
                tracing::warn!("update install result dropped");
            }
            if wake.try_send(()).is_err() {
                tracing::warn!("update install wake dropped");
            }
        });
    }

    pub fn refresh_doctor(&mut self) {
        if self.doctor.busy.is_some() {
            return;
        }
        self.doctor.report = Load::Loading;
        let tx = self.backend_tx.clone();
        let wake = self.images.waker();
        self.rt.spawn_blocking(move || {
            let result = doctor::scan();
            if tx.send(Backend::DoctorReport(Ok(result))).is_err() {
                tracing::warn!("doctor report dropped");
            }
            if wake.try_send(()).is_err() {
                tracing::warn!("doctor wake dropped");
            }
        });
    }

    pub fn run_doctor_action(&mut self, action: DoctorAction) {
        if self.doctor.busy.is_some() {
            return;
        }
        self.doctor.busy = Some(action);
        self.doctor.note = None;
        let tx = self.backend_tx.clone();
        let wake = self.images.waker();
        self.rt.spawn_blocking(move || {
            let result = match action {
                DoctorAction::PinWifi => doctor::pin_wifi(),
                DoctorAction::UnpinWifi => doctor::unpin_wifi(),
                DoctorAction::Preview => doctor::install_preview(),
                DoctorAction::Reboot => doctor::reboot(),
            }
            .map(|message| (message, doctor::scan()));
            if tx.send(Backend::DoctorAction(action, result)).is_err() {
                tracing::warn!("doctor action result dropped");
            }
            if wake.try_send(()).is_err() {
                tracing::warn!("doctor wake dropped");
            }
        });
    }

    pub fn export_diagnostics(&mut self) {
        let paths = self.paths.clone();
        let settings = self.settings.clone();
        let renderer = self.renderer_info.clone();
        let pads = self.gamepads.clone();
        let tx = self.backend_tx.clone();
        let wake = self.images.waker();
        self.rt.spawn_blocking(move || {
            let result = crate::diagnostics::export_bundle(&paths, &settings, &renderer, &pads)
                .map_err(|e| e.to_string());
            if tx.send(Backend::Diagnostics(result)).is_err() {
                tracing::warn!("diagnostics result dropped");
            }
            if wake.try_send(()).is_err() {
                tracing::warn!("diagnostics wake dropped");
            }
        });
    }

    pub fn on_nav(&mut self, nav: NavAction) -> bool {
        match (&self.screen, nav) {
            (Screen::Home, NavAction::PrevTab | NavAction::NextTab) => {
                let i = Tab::ALL.iter().position(|t| *t == self.tab).unwrap_or(0) as i32;
                let d = if nav == NavAction::NextTab { 1 } else { -1 };
                self.tab = Tab::ALL[((i + d).rem_euclid(Tab::ALL.len() as i32)) as usize];
                self.request_focus_reset = true;
                true
            }
            (Screen::Home, NavAction::Secondary) => {
                self.refresh_all();
                true
            }
            (Screen::Connecting(_), NavAction::Back) => {
                self.cancel_connecting();
                true
            }
            (Screen::Login(_), NavAction::Back) => {
                self.cancel_login();
                true
            }
            (Screen::Streaming, NavAction::Back) => {
                if let Some(s) = self.stream.as_ref()
                    && s.dialog.is_none()
                    && s.settings_open
                {
                    self.close_stream_settings();
                } else if self.stream.as_ref().is_some_and(|s| s.dialog.is_none()) {
                    self.toggle_menu();
                }
                true
            }
            _ => false,
        }
    }

    pub fn update(&mut self, ctx: &egui::Context) {
        self.images.poll(ctx);
        while let Ok(msg) = self.backend_rx.try_recv() {
            self.on_backend(ctx, msg);
        }
        self.poll_stream();
        self.tick_recovery();
        if let Some((_, t)) = &self.toast
            && t.elapsed() > Duration::from_secs(8)
        {
            self.toast = None;
        }
    }

    fn on_backend(&mut self, ctx: &egui::Context, msg: Backend) {
        match msg {
            Backend::DeviceCode(epoch, Ok(code)) => {
                if epoch != self.login_epoch {
                    return;
                }
                let qr = crate::ui::images::qr_texture(ctx, &code.verification_uri_complete());
                self.screen = Screen::Login(LoginState::Code { code, qr });
            }
            Backend::DeviceCode(epoch, Err(e)) => {
                if epoch == self.login_epoch {
                    self.screen = Screen::Login(LoginState::Error(e));
                }
            }
            Backend::LoggedIn(epoch, Ok(acc)) => {
                if epoch != self.login_epoch {
                    return;
                }
                self.login_task = None;
                self.backend_epoch = self.backend_epoch.wrapping_add(1);
                self.account = Some(acc);
                self.screen = Screen::Home;
                self.request_focus_reset = true;
                if let Some(target) = self.reauth_target.take() {
                    self.start_stream(target);
                    self.toast("Signed in. Reconnecting to your session…");
                    self.refresh_all();
                } else {
                    self.refresh_all();
                }
            }
            Backend::LoggedIn(epoch, Err(e)) => {
                if epoch != self.login_epoch {
                    return;
                }
                self.login_task = None;
                self.screen = Screen::Login(LoginState::Error(e));
            }
            Backend::Profile(epoch, Ok(tag)) => {
                if epoch == self.backend_epoch && !tag.is_empty() {
                    self.gamertag = Some(tag);
                }
            }
            Backend::Profile(_, Err(e)) => tracing::warn!("profile unavailable: {e}"),
            Backend::Consoles(epoch, Ok((base, list))) => {
                if epoch != self.backend_epoch {
                    return;
                }
                if !base.is_empty() {
                    self.home_base = Some(base);
                }
                if std::env::var("NIMBUS_AUTOSTREAM").as_deref() == Ok("home")
                    && self.stream.is_none()
                    && self.next_stream_id == 1
                    && let Some(c) = list.first()
                {
                    let target = StreamTarget::Home {
                        server_id: c.server_id.clone(),
                        name: c.device_name.clone(),
                    };
                    self.consoles = Load::Loaded(list);
                    self.start_stream(target);
                    return;
                }
                self.consoles = Load::Loaded(list);
            }
            Backend::Consoles(epoch, Err(e)) => {
                if epoch == self.backend_epoch {
                    self.consoles = Load::Failed(e);
                }
            }
            Backend::Cloud(epoch, Ok(Some(lib))) => {
                if epoch != self.backend_epoch {
                    return;
                }
                self.cloud = Load::Loaded(lib);
            }
            Backend::Cloud(epoch, Ok(None)) => {
                if epoch == self.backend_epoch {
                    self.cloud = Load::Failed(
                        "Xbox Cloud Gaming isn't available for this account or region.".into(),
                    );
                }
            }
            Backend::Cloud(epoch, Err(e)) => {
                if epoch == self.backend_epoch {
                    self.cloud = Load::Failed(e);
                }
            }
            Backend::DoctorReport(result) => match result {
                Ok(report) => self.doctor.report = Load::Loaded(report),
                Err(error) => self.doctor.report = Load::Failed(error),
            },
            Backend::DoctorAction(action, result) => {
                self.doctor.busy = None;
                match result {
                    Ok((message, report)) => {
                        self.doctor.report = Load::Loaded(report);
                        self.doctor.note = Some(message);
                    }
                    Err(error) => self.doctor.note = Some(error),
                }
                tracing::info!(?action, "doctor action finished");
            }
            Backend::Diagnostics(result) => match result {
                Ok(path) => self.toast(format!("Diagnostics exported to {}", path.display())),
                Err(e) => {
                    tracing::warn!("diagnostics export failed: {e}");
                    self.toast(format!("Could not export diagnostics: {e}"));
                }
            },
            Backend::UpdateChecked(result) => {
                self.update = match result {
                    Ok(Some(release)) => UpdateState::Available(release),
                    Ok(None) => UpdateState::UpToDate,
                    Err(e) => UpdateState::Failed(e),
                };
            }
            Backend::UpdateInstalled(result) => {
                self.update = match result {
                    Ok(path) => UpdateState::Installed(path),
                    Err(e) => UpdateState::Failed(e),
                };
            }
            Backend::AuthExpired(epoch) => {
                if epoch != self.backend_epoch {
                    return;
                }
                tracing::warn!("authentication expired; reauthentication required");
                self.begin_reauth("Your Xbox session expired. Sign in again to continue.".into());
            }
            Backend::StreamProgress(id, p) => {
                if self.stream.as_ref().map(|s| s.id) != Some(id) {
                    return;
                }
                if let Screen::Connecting(c) = &mut self.screen {
                    c.status = match p {
                        SessionProgress::Requesting => "Requesting a session…".into(),
                        SessionProgress::Created(_) => "Session created…".into(),
                        SessionProgress::Queued { wait_seconds } => {
                            c.wait_seconds = wait_seconds;
                            "Waiting in queue…".into()
                        }
                        SessionProgress::Provisioning => "Starting the game…".into(),
                        SessionProgress::Authorizing => "Authorizing…".into(),
                        SessionProgress::Negotiating => "Negotiating stream…".into(),
                        SessionProgress::Connecting => "Connecting…".into(),
                    };
                }
            }
            Backend::StreamStarted(id, result) => {
                if self.stream.as_ref().map(|s| s.id) != Some(id) {
                    if let Ok(session) = result {
                        self.rt.spawn(session.stop());
                    }
                    return;
                }
                match result {
                    Ok(session) => {
                        self.recovery = None;
                        if let Some(s) = self.stream.as_mut() {
                            s.task = None;
                            *self.shared.stream.lock() = Some(session.handle.clone());
                            for (slot, _) in self.gamepads.iter().filter(|(s, _)| *s != 0) {
                                session.handle.send(Command::GamepadConnected(*slot, true));
                            }
                            s.session = Some(session);
                        }
                        self.screen = Screen::Streaming;
                        if std::env::var("NIMBUS_DEBUG_MENU").is_ok() {
                            self.toggle_menu();
                        }
                        if self.settings.fullscreen_on_stream {
                            let _ = self.main_tx.send(MainMsg::SetFullscreen(true));
                        }
                    }
                    Err(failure) => self.fail_stream(failure),
                }
            }
        }
    }

    fn poll_stream(&mut self) {
        let mut disconnect = None;
        let Some(s) = self.stream.as_mut() else {
            return;
        };
        let now = Instant::now();
        if now.duration_since(s.stats_at) >= Duration::from_millis(250) {
            s.stats_at = now;
            if let Some(v) = &s.video {
                s.decode = v.stats.lock().clone();
            }
            if let Some(a) = &s.audio {
                s.audio_stats = a.stats();
            }
        }
        while let Ok(ev) = s.events.try_recv() {
            match ev {
                StreamEvent::Connected => tracing::info!("transport connected"),
                StreamEvent::Ready => s.ready = true,
                StreamEvent::Disconnected(reason) => disconnect = Some(reason),
                StreamEvent::VideoSize { width, height } => {
                    s.server_video_size = Some((width, height))
                }
                StreamEvent::Dialog(d) => {
                    s.dialog = Some(d);
                    self.shared
                        .menu_open
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    self.request_focus_reset = true;
                }
                StreamEvent::TitleInfo(v) => {
                    s.title_info = v
                        .get("titleName")
                        .or_else(|| v.get("TitleName"))
                        .and_then(|t| t.as_str())
                        .map(str::to_owned);
                }
                StreamEvent::Stats(n) => {
                    s.net = n;
                    s.stats_ticks += 1;
                    if s.last_stats_log.elapsed() >= Duration::from_secs(30) {
                        s.last_stats_log = Instant::now();
                        tracing::info!(
                            presented_fps = s.fps,
                            stream_fps = format!("{:.0}", s.decode.stream_fps),
                            latency_ms = format!("{:.1}", s.latency_ms),
                            queue_ms = format!("{:.1}", s.queue_ms),
                            decode_ms = format!("{:.1}", s.decode.decode_ms_avg),
                            render_ms = format!("{:.1}", s.render_ms),
                            mbps = format!("{:.1}", s.net.video_kbps / 1000.0),
                            decoded = s.decode.decoded_frames,
                            skipped = s.decode.skipped_frames,
                            zero_copy = s.decode.zero_copy,
                            video_queue_high_water = s.net.video_queue_high_water,
                            video_queue_full_events = s.net.video_queue_full_events,
                            video_queue_stalls = s.net.video_queue_stalls,
                            video_queue_keyframe_requests = s.net.video_queue_keyframe_requests,
                            keyframe_requests = s.net.keyframe_requests,
                            rtt_ms = s.net.rtt_ms.map(|v| format!("{v:.1}")),
                            candidate = s.net.candidate.as_deref(),
                            "stream stats"
                        );
                    }
                    if s.stats_ticks % 5 == 0 {
                        tracing::debug!(
                            presented_fps = s.fps,
                            stream_fps = format!("{:.1}", s.decode.stream_fps),
                            target_fps = s.decode.target_fps,
                            latency_ms = format!("{:.1}", s.latency_ms),
                            queue_ms = format!("{:.1}", s.queue_ms),
                            decode_ms = format!("{:.1}", s.decode.decode_ms_avg),
                            render_ms = format!("{:.1}", s.render_ms),
                            present_wait_ms = format!("{:.1}", s.present_wait_ms),
                            surface_wait_ms = format!("{:.1}", s.surface_wait_ms),
                            buffer_ms = format!("{:.0}", s.net.buffer_ms),
                            mbps = format!("{:.1}", s.net.video_kbps / 1000.0),
                            decoded = s.decode.decoded_frames,
                            skipped = s.decode.skipped_frames,
                            zero_copy = s.decode.zero_copy,
                            target_skipped = s.decode.target_skipped,
                            video_queue_high_water = s.net.video_queue_high_water,
                            video_queue_full_events = s.net.video_queue_full_events,
                            video_queue_stalls = s.net.video_queue_stalls,
                            video_queue_keyframe_requests = s.net.video_queue_keyframe_requests,
                            keyframe_requests = s.net.keyframe_requests,
                            input_latency_ms = format!("{:.2}", s.net.input_latency_ms),
                            input_latency_avg_ms = format!("{:.2}", s.net.input_latency_avg_ms),
                            input_latency_max_ms = format!("{:.2}", s.net.input_latency_max_ms),
                            input_samples = s.net.input_samples,
                            input_coalesced = s.net.input_coalesced,
                            input_dropped = s.net.input_dropped,
                            audio_target_ms = s.audio_stats.target_ms,
                            audio_device_ms = format!("{:.1}", s.audio_stats.device_latency_ms),
                            audio_queue_ms = format!("{:.1}", s.audio_stats.queue_ms),
                            audio_underruns = s.audio_stats.underruns,
                            audio_overruns = s.audio_stats.overruns,
                            "stream stats"
                        );
                    }
                }
            }
        }
        if let Some(reason) = disconnect {
            self.begin_recovery(reason);
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_retryable_and_auth_failures() {
        let network = StreamFailure::from_error(&xcloud::Error::Http {
            status: 503,
            body: "secret".into(),
        });
        assert!(network.retryable);
        assert!(!network.auth);

        let auth = StreamFailure::from_error(&xcloud::Error::ReauthRequired("secret".into()));
        assert!(auth.auth);
        assert!(!auth.retryable);

        let console = StreamFailure::from_error(&xcloud::Error::Session(
            "The console is not reachable".into(),
        ));
        assert!(console.retryable);

        let region = StreamFailure::from_error(&xcloud::Error::Session("no xCloud region".into()));
        assert!(!region.retryable);
    }

    #[test]
    fn http_error_display_does_not_include_body() {
        let error = xcloud::Error::Http {
            status: 500,
            body: "sensitive response".into(),
        };
        assert!(!error.to_string().contains("sensitive"));
    }
}
