#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

mod audio_out;
mod diagnostics;
mod doctor;
mod gamepad;
mod pipeline;
mod render;
mod settings;
mod shared;
mod ui;
mod update;

use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender, unbounded};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, KeyCode, ModifiersState, PhysicalKey};
use winit::window::{Fullscreen, Window, WindowId};

use crate::gamepad::Gamepads;
use crate::settings::{Paths, Settings};
use crate::shared::{AppEvent, MainMsg, MainTx, Shared, UiInput, UiMsg};

fn set_deck_scale() {
    if !cfg!(target_os = "linux") || std::env::var_os("WINIT_X11_SCALE_FACTOR").is_some() {
        return;
    }
    let is =
        |key: &str, value: &str| std::env::var(key).is_ok_and(|v| v.eq_ignore_ascii_case(value));
    let gamescope = std::env::var_os("SteamDeck").is_some()
        || std::env::var_os("SteamOS").is_some()
        || std::env::var_os("GAMESCOPE_WAYLAND_DISPLAY").is_some()
        || is("XDG_SESSION_DESKTOP", "gamescope")
        || is("DESKTOP_SESSION", "gamescope")
        || std::fs::read_to_string("/etc/os-release")
            .is_ok_and(|s| s.lines().any(|l| l == "ID=steamos"));
    if gamescope {
        unsafe {
            std::env::set_var("WINIT_X11_SCALE_FACTOR", "1");
        }
    }
}

fn egui_key(key: &Key) -> Option<egui::Key> {
    match key {
        Key::Named(n) => egui::Key::from_name(&format!("{n:?}")),
        Key::Character(c) => egui::Key::from_name(c),
        _ => None,
    }
}

fn egui_modifiers(m: ModifiersState) -> egui::Modifiers {
    let mac = cfg!(target_os = "macos");
    egui::Modifiers {
        alt: m.alt_key(),
        ctrl: m.control_key(),
        shift: m.shift_key(),
        mac_cmd: mac && m.super_key(),
        command: if mac { m.super_key() } else { m.control_key() },
    }
}

fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() && !('\u{e000}'..='\u{f8ff}').contains(c))
        .collect()
}

struct Shell {
    settings: Settings,
    paths: Paths,
    proxy: EventLoopProxy<AppEvent>,
    shared: Arc<Shared>,
    ui_tx: Sender<UiMsg>,
    ui_rx: Option<Receiver<UiMsg>>,
    window: Option<Arc<Window>>,
    ui_thread: Option<JoinHandle<()>>,
    pads: Gamepads,
    modifiers: ModifiersState,
    pointer: egui::Pos2,
    error: Option<anyhow::Error>,
}

impl Shell {
    fn start(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let size = LogicalSize::new(1280.0, 800.0);
        let mut attrs = Window::default_attributes()
            .with_title("Nimbus")
            .with_inner_size(size)
            .with_min_inner_size(LogicalSize::new(720.0, 450.0))
            .with_fullscreen(
                self.settings
                    .start_fullscreen
                    .then_some(Fullscreen::Borderless(None)),
            );
        let monitor = event_loop
            .primary_monitor()
            .or_else(|| event_loop.available_monitors().next());
        let display_hz = monitor
            .as_ref()
            .and_then(|m| m.refresh_rate_millihertz())
            .map(|m| m as f32 / 1000.0)
            .unwrap_or(0.0);
        if let Some(m) = monitor {
            let s = size.to_physical::<i32>(m.scale_factor());
            let (mw, mh) = (m.size().width as i32, m.size().height as i32);
            attrs = attrs.with_position(PhysicalPosition::new(
                m.position().x + (mw - s.width).max(0) / 2,
                m.position().y + (mh - s.height).max(0) / 2,
            ));
        }
        #[cfg(target_os = "linux")]
        {
            use winit::platform::x11::WindowAttributesExtX11;
            attrs = attrs.with_name("nimbus", "Nimbus");
        }
        let window = Arc::new(event_loop.create_window(attrs).context("create window")?);

        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_with_display_handle_from_env(
                Box::new(event_loop.owned_display_handle()),
            ));
        let surface = instance
            .create_surface(window.clone())
            .context("create wgpu surface")?;

        let px = window.inner_size();
        let init = ui::UiInit {
            instance,
            surface,
            width: px.width,
            height: px.height,
            scale: window.scale_factor() as f32,
            display_hz,
            ui_rx: self.ui_rx.take().context("UI already started")?,
            main_tx: MainTx(self.proxy.clone()),
            shared: self.shared.clone(),
            settings: self.settings.clone(),
            paths: self.paths.clone(),
        };
        let proxy = self.proxy.clone();
        self.ui_thread = Some(
            std::thread::Builder::new()
                .name("ui".into())
                .spawn(move || {
                    struct QuitOnExit(EventLoopProxy<AppEvent>);
                    impl Drop for QuitOnExit {
                        fn drop(&mut self) {
                            if self.0.send_event(AppEvent::Main(MainMsg::Quit)).is_err() {
                                tracing::warn!("main event loop already closed");
                            }
                        }
                    }
                    let _quit = QuitOnExit(proxy.clone());
                    let outcome =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ui::run(init)));
                    let message = match outcome {
                        Ok(Ok(())) => return,
                        Ok(Err(e)) => format!("{e:#}"),
                        Err(payload) => diagnostics::panic_payload(&payload),
                    };
                    tracing::error!("UI thread stopped: {message}");
                    if proxy
                        .send_event(AppEvent::Main(MainMsg::Fatal(message)))
                        .is_err()
                    {
                        tracing::warn!("main event loop already closed");
                    }
                })?,
        );
        gamepad::spawn_reader(self.proxy.clone());
        self.window = Some(window);
        Ok(())
    }

    fn ui(&self, msg: UiMsg) {
        let _ = self.ui_tx.send(msg);
    }

    fn send_resize(&self) {
        if let Some(w) = &self.window {
            let px = w.inner_size();
            self.ui(UiMsg::Resize {
                width: px.width,
                height: px.height,
                scale: w.scale_factor() as f32,
            });
        }
    }

    fn scale(&self) -> f32 {
        self.window
            .as_ref()
            .map_or(1.0, |w| w.scale_factor() as f32)
            .max(0.5)
    }

    fn set_fullscreen(&self, on: bool) {
        if let Some(w) = &self.window {
            w.set_fullscreen(on.then_some(Fullscreen::Borderless(None)));
        }
    }

    fn is_fullscreen(&self) -> bool {
        self.window
            .as_ref()
            .is_some_and(|w| w.fullscreen().is_some())
    }

    fn text_input(&self, on: bool) {
        if cfg!(target_os = "linux") && std::env::var_os("SteamDeck").is_some_and(|v| v == "1") {
            let url = if on {
                "steam://open/keyboard?XPosition=0&YPosition=0&Width=0&Height=0&Mode=0"
            } else {
                "steam://close/keyboard"
            };
            if let Ok(mut child) = std::process::Command::new("xdg-open").arg(url).spawn() {
                std::thread::spawn(move || child.wait());
            }
        }
    }

    fn on_key(&mut self, ev: KeyEvent) {
        let at = Instant::now();
        let down = ev.state == ElementState::Pressed;
        let code = match ev.physical_key {
            PhysicalKey::Code(c) => Some(c),
            PhysicalKey::Unidentified(_) => None,
        };
        if down && !ev.repeat {
            match code {
                Some(KeyCode::F11) => {
                    self.set_fullscreen(!self.is_fullscreen());
                    return;
                }
                Some(KeyCode::F1) => {
                    self.ui(UiMsg::ToggleStats);
                    return;
                }
                Some(KeyCode::Escape | KeyCode::F10) if self.shared.is_streaming() => {
                    self.pads.release_keyboard();
                    self.pads.flush(&self.shared, &self.ui_tx);
                    self.ui(UiMsg::ToggleMenu);
                    return;
                }
                _ => {}
            }
        }
        if self.shared.game_input().is_some() {
            if !ev.repeat
                && let Some(c) = code
            {
                self.pads.handle_key(c, down, at);
                self.pads.flush(&self.shared, &self.ui_tx);
            }
            return;
        }
        if let Some(key) = egui_key(&ev.logical_key) {
            self.ui(UiMsg::Input(UiInput::Key {
                key,
                pressed: down,
                modifiers: egui_modifiers(self.modifiers),
            }));
        }
        if down
            && !self.modifiers.control_key()
            && !self.modifiers.super_key()
            && let Some(text) = ev.text.as_deref().map(printable)
            && !text.is_empty()
        {
            self.ui(UiMsg::Input(UiInput::Text(text)));
        }
    }
}

impl ApplicationHandler<AppEvent> for Shell {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        if let Err(e) = self.start(event_loop) {
            self.error = Some(e);
            event_loop.exit();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => self.send_resize(),
            WindowEvent::Focused(focused) => {
                if !focused {
                    self.pads.release_keyboard();
                    if self.shared.game_input().is_some() {
                        self.pads.flush(&self.shared, &self.ui_tx);
                    }
                } else {
                    self.ui(UiMsg::AppResumed);
                }
                self.ui(UiMsg::Input(UiInput::Focus(focused)));
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => self.on_key(event),
            WindowEvent::CursorMoved { position, .. } => {
                let s = self.scale();
                self.pointer = egui::pos2(position.x as f32 / s, position.y as f32 / s);
                self.ui(UiMsg::Input(UiInput::PointerMoved(self.pointer)));
            }
            WindowEvent::CursorLeft { .. } => self.ui(UiMsg::Input(UiInput::PointerGone)),
            WindowEvent::MouseInput { state, button, .. } => {
                let button = match button {
                    MouseButton::Left => egui::PointerButton::Primary,
                    MouseButton::Right => egui::PointerButton::Secondary,
                    MouseButton::Middle => egui::PointerButton::Middle,
                    _ => return,
                };
                self.ui(UiMsg::Input(UiInput::PointerButton {
                    pos: self.pointer,
                    button,
                    pressed: state == ElementState::Pressed,
                }));
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (delta, unit) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => {
                        (egui::vec2(x, y), egui::MouseWheelUnit::Line)
                    }
                    MouseScrollDelta::PixelDelta(p) => {
                        let s = self.scale();
                        (
                            egui::vec2(p.x as f32 / s, p.y as f32 / s),
                            egui::MouseWheelUnit::Point,
                        )
                    }
                };
                self.ui(UiMsg::Input(UiInput::Scroll { delta, unit }));
            }
            _ => {}
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: AppEvent) {
        match event {
            AppEvent::Pad(ev) => {
                if self.pads.handle_event(ev, &self.shared) {
                    self.ui(UiMsg::Gamepads(self.pads.names()));
                }
                if self.shared.game_input().is_some() {
                    self.pads.flush(&self.shared, &self.ui_tx);
                }
            }
            AppEvent::Main(msg) => match msg {
                MainMsg::SetFullscreen(on) => self.set_fullscreen(on),
                MainMsg::ToggleFullscreen => self.set_fullscreen(!self.is_fullscreen()),
                MainMsg::TextInput(on) => self.text_input(on),
                MainMsg::ShowCursor(on) => {
                    if let Some(w) = &self.window {
                        w.set_cursor_visible(on);
                    }
                }
                MainMsg::PressNexus => {
                    self.pads.pulse_nexus();
                    if self.shared.game_input().is_some() {
                        self.pads.flush(&self.shared, &self.ui_tx);
                    }
                }
                MainMsg::Fatal(message) => {
                    self.error = Some(anyhow::anyhow!(message));
                    event_loop.exit();
                }
                MainMsg::Quit => event_loop.exit(),
            },
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.pads.flush(&self.shared, &self.ui_tx);
        event_loop.set_control_flow(match self.pads.next_tick() {
            Some(t) => ControlFlow::WaitUntil(t),
            None => ControlFlow::Wait,
        });
    }

    fn exiting(&mut self, _: &ActiveEventLoop) {
        self.ui(UiMsg::Quit);
        if let Some(t) = self.ui_thread.take() {
            let _ = t.join();
        }
    }
}

fn main() -> Result<()> {
    set_deck_scale();
    let paths = Paths::new();
    let log_path = diagnostics::init_logging(&paths);
    diagnostics::install_panic_hook(&paths);
    let settings = Settings::load(&paths.settings());
    tracing::info!(log = %log_path.display(), "starting Nimbus");

    let event_loop = match EventLoop::<AppEvent>::with_user_event().build() {
        Ok(event_loop) => event_loop,
        Err(e) => {
            let error = anyhow::Error::new(e).context("create event loop");
            diagnostics::report_fatal(&format!("{error:#}"), &paths);
            return Err(error);
        }
    };
    let (ui_tx, ui_rx) = unbounded::<UiMsg>();
    let mut shell = Shell {
        shared: Arc::new(Shared::new(settings.deadzone)),
        settings,
        paths,
        proxy: event_loop.create_proxy(),
        ui_tx,
        ui_rx: Some(ui_rx),
        window: None,
        ui_thread: None,
        pads: Gamepads::new(),
        modifiers: ModifiersState::empty(),
        pointer: egui::Pos2::ZERO,
        error: None,
    };
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        event_loop.run_app(&mut shell)
    }));
    if let Err(payload) = outcome {
        shell.error = Some(anyhow::anyhow!(diagnostics::panic_payload(&payload)));
    }
    if let Some(t) = shell.ui_thread.take() {
        if shell.ui_tx.send(UiMsg::Quit).is_err() {
            tracing::warn!("UI channel already closed");
        }
        if t.join().is_err() {
            tracing::error!("UI thread panicked");
        }
    }
    match shell.error.take() {
        Some(e) => {
            diagnostics::report_fatal(&format!("{e:#}"), &shell.paths);
            Err(e)
        }
        None => Ok(()),
    }
}
