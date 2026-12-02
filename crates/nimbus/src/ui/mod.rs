pub mod app;
pub mod images;
pub mod style;
pub mod views;

use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, bounded, select};
use egui::{Event, FocusDirection, Key, Modifiers, MouseWheelSource, TouchPhase};

use self::app::{App, Screen};
use crate::pipeline::DecodedPicture;
use crate::render::Renderer;
use crate::settings::{Paths, Settings};
use crate::shared::{MainMsg, MainTx, NavAction, Shared, UiInput, UiMsg};

/// Menus only need a low-rate clock; input always wakes the loop immediately.
const MENU_REPAINT: Duration = Duration::from_millis(500);

pub struct UiInit {
    pub instance: wgpu::Instance,
    pub surface: wgpu::Surface<'static>,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub display_hz: f32,
    pub ui_rx: Receiver<UiMsg>,
    pub main_tx: MainTx,
    pub shared: Arc<Shared>,
    pub settings: Settings,
    pub paths: Paths,
}

fn convert(input: UiInput, modifiers: &mut Modifiers, ui_scale: f32) -> Option<Event> {
    let ui_scale = ui_scale.max(0.1);
    Some(match input {
        UiInput::PointerMoved(p) => Event::PointerMoved(p / ui_scale),
        UiInput::PointerButton {
            pos,
            button,
            pressed,
        } => Event::PointerButton {
            pos: pos / ui_scale,
            button,
            pressed,
            modifiers: *modifiers,
        },
        UiInput::PointerGone => Event::PointerGone,
        UiInput::Scroll { delta, unit } => Event::MouseWheel {
            unit,
            delta: if matches!(unit, egui::MouseWheelUnit::Point) {
                delta / ui_scale
            } else {
                delta
            },
            phase: TouchPhase::Move,
            source: MouseWheelSource::Unknown,
            modifiers: *modifiers,
        },
        UiInput::Key {
            key,
            pressed,
            modifiers: m,
        } => {
            *modifiers = m;
            Event::Key {
                key,
                physical_key: Some(key),
                pressed,
                repeat: false,
                modifiers: m,
            }
        }
        UiInput::Text(t) => Event::Text(t),
        UiInput::Focus(f) => Event::WindowFocused(f),
    })
}

fn key_tap(events: &mut Vec<Event>, key: Key) {
    for pressed in [true, false] {
        events.push(Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        });
    }
}

fn apply_nav(app: &mut App, nav: NavAction, events: &mut Vec<Event>) {
    let dir = match nav {
        NavAction::Up => Some(FocusDirection::Up),
        NavAction::Down => Some(FocusDirection::Down),
        NavAction::Left => Some(FocusDirection::Left),
        NavAction::Right => Some(FocusDirection::Right),
        _ => None,
    };
    if let Some(dir) = dir {
        app.pending_focus_moves.push(dir);
        app.focus_follow_frames = 2;
        return;
    }
    match nav {
        NavAction::Activate => key_tap(events, Key::Enter),
        NavAction::Back => key_tap(events, Key::Escape),
        _ => {}
    }
}

fn timeout_hint(next: &mut Option<Instant>, at: Instant) {
    if next.is_none_or(|n| n > at) {
        *next = Some(at);
    }
}

pub fn run(init: UiInit) -> anyhow::Result<()> {
    let mut renderer = Renderer::new(
        &init.instance,
        init.surface,
        init.width,
        init.height,
        init.settings.present,
        init.settings.zero_copy,
    )?;
    let (frame_tx, frame_rx) = bounded::<()>(1);
    let (wake_tx, wake_rx) = bounded::<()>(1);

    let ctx = egui::Context::default();
    style::apply(&ctx);
    ctx.options_mut(|o| o.zoom_with_keyboard = false);
    ctx.set_zoom_factor(init.settings.ui_scale);
    style::set_reduce_motion(&ctx, init.settings.reduce_motion);

    let display_hz = init.display_hz;
    let initial_ui_scale = init.settings.ui_scale;
    let initial_reduce_motion = init.settings.reduce_motion;
    let mut app = App::new(
        init.paths,
        init.settings,
        init.shared.clone(),
        init.main_tx.clone(),
        frame_tx,
        wake_tx,
    );
    app.renderer_info = format!(
        "{} · {:?} · display {:.0} Hz",
        renderer.adapter_name,
        renderer.present_mode(),
        display_hz
    );

    let ui_rx = init.ui_rx;
    let mut scale = init.scale.max(0.5);
    let mut ui_scale = initial_ui_scale;
    let mut reduce_motion = initial_reduce_motion;
    let start = Instant::now();
    let mut events: Vec<Event> = Vec::new();
    let mut modifiers = Modifiers::default();
    let mut navs: Vec<NavAction> = Vec::new();
    let mut next_repaint: Option<Instant> = Some(Instant::now());
    let mut pending_pic: Option<DecodedPicture> = None;
    let mut text_input_active = false;
    let mut present_pref = app.settings.present;
    let mut last_stall_paint = Instant::now();
    let mut last_loop = Instant::now();
    let mut last_slow_log = Instant::now();
    let mut stall_logged = false;
    let mut screenshot: Option<(std::path::PathBuf, Instant)> =
        std::env::var("NIMBUS_SCREENSHOT").ok().map(|v| {
            let mut it = v.splitn(2, ',');
            let path = std::path::PathBuf::from(it.next().unwrap_or("nimbus.png"));
            let secs: f32 = it.next().and_then(|s| s.parse().ok()).unwrap_or(3.0);
            (path, Instant::now() + Duration::from_secs_f32(secs))
        });

    'outer: loop {
        let now = Instant::now();
        let loop_gap_ms = now.duration_since(last_loop).as_secs_f32() * 1000.0;
        last_loop = now;
        let menu_open = app.stream.as_ref().is_some_and(|s| s.menu_open);
        let mut timeout = next_repaint
            .map(|t| t.saturating_duration_since(now))
            .unwrap_or(Duration::from_secs(3600));
        if app.stream.is_some() {
            timeout = timeout.min(if menu_open {
                MENU_REPAINT
            } else {
                Duration::from_millis(20)
            });
        } else if matches!(app.screen, Screen::Connecting(_)) {
            timeout = timeout.min(Duration::from_millis(50));
        }

        let mut woke = false;
        let mut msgs = Vec::new();
        select! {
            recv(ui_rx) -> m => match m {
                Ok(m) => msgs.push(m),
                Err(_) => break 'outer,
            },
            recv(frame_rx) -> _ => woke = true,
            recv(wake_rx) -> _ => woke = true,
            default(timeout) => {},
        }
        msgs.extend(ui_rx.try_iter());

        for m in msgs {
            match m {
                UiMsg::Input(i) => {
                    if let Some(e) = convert(i, &mut modifiers, ui_scale) {
                        events.push(e);
                    }
                }
                UiMsg::Resize {
                    width,
                    height,
                    scale: s,
                } => {
                    renderer.resize(width, height);
                    scale = s.max(0.5);
                    woke = true;
                }
                UiMsg::Nav(n) => {
                    navs.push(n);
                    woke = true;
                }
                UiMsg::Scroll { dx, dy } => {
                    app.ui_scroll += egui::vec2(dx, dy);
                    woke = true;
                }
                UiMsg::ToggleMenu => {
                    if app.is_streaming() {
                        app.toggle_menu();
                    }
                    woke = true;
                }
                UiMsg::ToggleStats => {
                    app.settings.show_stats = !app.settings.show_stats;
                    woke = true;
                }
                UiMsg::AppResumed => {
                    app.on_resume();
                    woke = true;
                }
                UiMsg::Gamepads(g) => {
                    app.gamepads = g;
                    woke = true;
                }
                UiMsg::Quit => break 'outer,
            }
        }

        let update_start = Instant::now();
        app.update(&ctx);
        let update_ms = update_start.elapsed().as_secs_f32() * 1000.0;
        if app.quit {
            break;
        }
        if let Some((path, at)) = &screenshot {
            if Instant::now() >= *at {
                renderer.request_screenshot(path.clone());
                screenshot = None;
                woke = true;
            } else {
                timeout_hint(&mut next_repaint, *at);
            }
        }
        if app.settings.present != present_pref {
            present_pref = app.settings.present;
            renderer.set_present(present_pref);
            app.renderer_info = format!(
                "{} · {:?} · display {:.0} Hz",
                renderer.adapter_name,
                renderer.present_mode(),
                display_hz
            );
        }

        let paused_for_menu = app.stream.as_ref().is_some_and(|s| s.menu_open);
        let stalled = !paused_for_menu && app.video_stalled(Duration::from_millis(250));
        let stall_due = stalled && last_stall_paint.elapsed() >= Duration::from_millis(250);
        if stall_due {
            last_stall_paint = Instant::now();
        }
        if stalled && !stall_logged {
            tracing::warn!("video stalled; holding last frame");
            stall_logged = true;
        } else if !stalled && stall_logged {
            tracing::info!("video resumed");
            stall_logged = false;
        }

        let due = next_repaint.is_some_and(|t| Instant::now() >= t);
        if !(woke || due || stall_due || pending_pic.is_some() || !events.is_empty()) {
            continue;
        }

        if let Some(nav) = navs.first().copied() {
            navs.remove(0);
            if !app.on_nav(nav) {
                apply_nav(&mut app, nav, &mut events);
            }
        }
        let navs_pending = !navs.is_empty();

        let wanted_scale = app.settings.ui_scale;
        if (wanted_scale - ui_scale).abs() > 0.001 {
            ui_scale = wanted_scale;
            ctx.set_zoom_factor(ui_scale);
        }
        let wanted_motion = app.settings.reduce_motion;
        if wanted_motion != reduce_motion {
            reduce_motion = wanted_motion;
            style::set_reduce_motion(&ctx, reduce_motion);
        }

        let (w, h) = renderer.size();
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(w as f32 / (scale * ui_scale), h as f32 / (scale * ui_scale)),
            )),
            time: Some(start.elapsed().as_secs_f64()),
            events: std::mem::take(&mut events),
            focused: true,
            max_texture_side: Some(8192),
            ..Default::default()
        };
        let keyboard_focus = raw.events.iter().any(|e| {
            matches!(
                e,
                Event::Key {
                    key: Key::ArrowUp
                        | Key::ArrowDown
                        | Key::ArrowLeft
                        | Key::ArrowRight
                        | Key::Tab,
                    pressed: true,
                    ..
                }
            )
        });
        if let Some(vp) = raw.viewports.get_mut(&egui::ViewportId::ROOT) {
            vp.native_pixels_per_point = Some(scale);
        } else {
            raw.viewports.insert(
                egui::ViewportId::ROOT,
                egui::ViewportInfo {
                    native_pixels_per_point: Some(scale),
                    ..Default::default()
                },
            );
        }

        let mut focus_moved = false;
        let ui_start = Instant::now();
        let output = ctx.run_ui(raw, |ui| {
            focus_moved = views::draw(&mut app, ui);
        });
        let ui_ms = ui_start.elapsed().as_secs_f32() * 1000.0;
        app.ui_scroll = egui::Vec2::ZERO;

        let wants_text = output.platform_output.ime.is_some();
        if wants_text != text_input_active {
            text_input_active = wants_text;
            let _ = init.main_tx.send(MainMsg::TextInput(wants_text));
        }
        for cmd in &output.platform_output.commands {
            if let egui::OutputCommand::OpenUrl(u) = cmd {
                let _ = webbrowser::open(&u.url);
            }
        }
        let delay = output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|v| v.repaint_delay)
            .unwrap_or(Duration::MAX);
        next_repaint = (delay < Duration::from_secs(3600)).then(|| Instant::now() + delay);
        if focus_moved || navs_pending || keyboard_focus {
            next_repaint = Some(Instant::now());
        }

        if !menu_open {
            if let Some(pic) = app.take_picture() {
                renderer.upload(&pic.frame, app.settings.sharpness);
                pending_pic = Some(pic);
            } else if !app.is_streaming() && renderer.has_video() {
                renderer.clear_video();
            }
        }
        renderer.set_sharpness(app.settings.sharpness);
        renderer.set_upscaling(app.settings.upscaling);

        let ppp = output.pixels_per_point;
        let draw_video = app.is_streaming();
        let render_start = Instant::now();
        let render_info = renderer.render(draw_video, &ctx, output, ppp);
        let render_ms = render_start.elapsed().as_secs_f32() * 1000.0;
        let surface_wait_ms = render_info.as_ref().map_or(0.0, |i| i.surface_wait_ms);
        if let Some(info) = render_info
            && let Some(pic) = pending_pic.take()
        {
            app.on_presented(
                &pic,
                info.surface_wait_ms,
                info.submitted_at,
                info.presented_at,
            );
        }
        if last_slow_log.elapsed() >= Duration::from_secs(1) {
            if loop_gap_ms >= 100.0 && !menu_open && app.stream.is_some() {
                tracing::warn!(
                    stage = "ui_loop_gap",
                    gap_ms = loop_gap_ms,
                    timeout_ms = timeout.as_secs_f32() * 1000.0,
                    woke,
                    "ui frame slow"
                );
                last_slow_log = Instant::now();
            } else if update_ms >= 50.0 {
                tracing::warn!(stage = "app_update", ms = update_ms, "ui frame slow");
                last_slow_log = Instant::now();
            } else if ui_ms >= 50.0 {
                tracing::warn!(stage = "ui_build", ms = ui_ms, "ui frame slow");
                last_slow_log = Instant::now();
            } else if render_ms >= 50.0 {
                tracing::warn!(
                    stage = "render",
                    ms = render_ms,
                    surface_wait_ms,
                    "ui frame slow"
                );
                last_slow_log = Instant::now();
            }
        }
        pending_pic = None;
    }

    tracing::info!("UI thread shutting down");
    app.shutdown();
    let _ = init.main_tx.send(MainMsg::Quit);
    Ok(())
}
