use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use egui::{
    Align, Align2, Color32, CornerRadius, FontId, Frame, Layout, Margin, RichText, Sense, Stroke,
    Ui, vec2,
};
use xcloud::device_info::Resolution;
use xcloud::stream::CodecPreference;

use super::app::{App, DoctorAction, Load, LoginState, Screen, StreamTarget, Tab};
use super::images::Images;
use super::style::{ACCENT, ACCENT_BRIGHT, BG_CARD, BG_CARD_HOVER, TEXT_DIM, paint_focus_ring};
use crate::settings::{PresentPref, Preset, Settings, UI_SCALES, Upscaling};
use crate::shared::MainMsg;
use crate::update::{self, UpdateState};

pub fn draw(app: &mut App, ui: &mut Ui) -> bool {
    let focus_reset_at_start = app.request_focus_reset;
    let focus_moved = !app.pending_focus_moves.is_empty();
    if app.request_focus_reset {
        app.focus_follow_frames = app.focus_follow_frames.max(2);
    }
    let follow_focus = app.focus_follow_frames > 0;
    ui.ctx().data_mut(|d| {
        d.insert_temp(egui::Id::unique("nimbus_focus_follow"), follow_focus);
    });
    if app.request_focus_reset && app.focus_reset_frames == 0 {
        ui.ctx().memory_mut(|m| {
            if let Some(id) = m.focused() {
                m.surrender_focus(id);
            }
        });
    }
    for dir in app.pending_focus_moves.drain(..) {
        ui.ctx().memory_mut(|m| {
            if m.focused().is_none() {
                m.move_focus(egui::FocusDirection::Next);
            } else {
                m.move_focus(dir);
            }
        });
    }
    match &app.screen {
        Screen::Startup => {
            ui.centered_and_justified(|ui| busy(ui, app.settings.reduce_motion, 24.0));
        }
        Screen::Login(_) => login(app, ui),
        Screen::Home => home(app, ui),
        Screen::Connecting(_) => connecting(app, ui),
        Screen::Streaming => streaming(app, ui),
    }
    toast(app, ui);
    if app.request_focus_reset {
        app.focus_reset_frames += 1;
        if focus_reset_at_start
            && (ui.ctx().memory(|m| m.focused().is_some()) || app.focus_reset_frames > 600)
        {
            app.request_focus_reset = false;
        }
    }
    if !app.request_focus_reset {
        app.focus_reset_frames = 0;
    }
    app.focus_follow_frames = app.focus_follow_frames.saturating_sub(1);
    focus_moved
}

fn focus_following(ui: &Ui) -> bool {
    ui.ctx().data(|d| {
        d.get_temp::<bool>(egui::Id::unique("nimbus_focus_follow"))
            .unwrap_or(false)
    })
}

fn busy(ui: &mut Ui, reduce_motion: bool, size: f32) {
    if reduce_motion {
        ui.label(RichText::new("…").size(size.max(16.0)).color(TEXT_DIM));
    } else {
        ui.add(egui::Spinner::new().size(size).color(ACCENT_BRIGHT));
    }
}

fn scroll_bottom_margin(ui: &Ui) -> f32 {
    let zoom = ui.ctx().zoom_factor();
    let pixels = if zoom < 0.95 {
        40.0
    } else if zoom < 1.05 {
        48.0
    } else if zoom < 1.2 {
        36.0
    } else {
        35.0
    };
    pixels / ui.pixels_per_point()
}

fn focus_scroll(ui: &Ui, resp: &egui::Response) {
    if resp.has_focus() && focus_following(ui) {
        ui.scroll_to_rect(resp.rect.expand(scroll_bottom_margin(ui)), None);
    }
}

fn focus_scroll_rect(ui: &Ui, rect: egui::Rect) {
    if focus_following(ui) {
        ui.scroll_to_rect(rect.expand(scroll_bottom_margin(ui)), None);
    }
}

fn mask_scroll_edges<R>(ui: &Ui, output: &egui::scroll_area::ScrollAreaOutput<R>, fill: Color32) {
    let bottom = ui.max_rect().bottom().max(output.inner_rect.bottom());
    mask_scroll_edges_at(ui, output, fill, bottom, scroll_bottom_margin(ui));
}

fn mask_scroll_edges_at<R>(
    ui: &Ui,
    output: &egui::scroll_area::ScrollAreaOutput<R>,
    fill: Color32,
    bottom: f32,
    mask: f32,
) {
    let viewport = output.inner_rect;
    let max_offset = (output.content_size.y - viewport.height()).max(0.0);
    if max_offset <= 0.0 || viewport.height() <= mask * 2.0 {
        return;
    }
    let offset = output.state.clamped_offset().y;
    let layer = egui::LayerId::new(egui::Order::Foreground, output.id.with("scroll-mask"));
    let painter = ui.ctx().layer_painter(layer);
    if offset > 0.5 {
        let rect = egui::Rect::from_min_max(
            viewport.left_top(),
            egui::pos2(viewport.right(), viewport.top() + mask),
        );
        painter.rect_filled(rect, 0.0, fill);
    }
    if offset < max_offset - 0.5 {
        let rect = egui::Rect::from_min_max(
            egui::pos2(viewport.left(), bottom - mask),
            egui::pos2(viewport.right(), bottom),
        );
        painter.rect_filled(rect, 0.0, fill);
    }
}

fn settings_rows_id() -> egui::Id {
    egui::Id::unique("nimbus_settings_rows")
}

fn clear_settings_rows(ui: &Ui) {
    ui.ctx()
        .data_mut(|d| d.insert_temp(settings_rows_id(), Vec::<egui::Rect>::new()));
}

fn record_settings_row(ui: &Ui, rect: egui::Rect) {
    ui.ctx().data_mut(|d| {
        let mut rows = d
            .get_temp::<Vec<egui::Rect>>(settings_rows_id())
            .unwrap_or_default();
        rows.push(rect);
        d.insert_temp(settings_rows_id(), rows);
    });
}

fn settings_mask(ui: &Ui, bottom: f32, default: f32) -> f32 {
    let rows = ui.ctx().data(|d| {
        d.get_temp::<Vec<egui::Rect>>(settings_rows_id())
            .unwrap_or_default()
    });
    let cutoff = bottom - default;
    rows.iter()
        .filter(|row| row.top() < cutoff && row.bottom() > cutoff)
        .map(|row| (bottom - row.top()).min(default * 4.0))
        .fold(default, f32::max)
}

fn focus_button(ui: &mut Ui, text: &str) -> egui::Response {
    let resp = ui.button(text);
    record_settings_row(ui, resp.rect);
    focus_scroll(ui, &resp);
    resp
}

fn big_button(ui: &mut Ui, text: &str) -> egui::Response {
    let resp = ui.add(
        egui::Button::new(RichText::new(text).size(20.0).strong())
            .min_size(vec2(260.0, 48.0))
            .corner_radius(10.0),
    );
    record_settings_row(ui, resp.rect);
    focus_scroll(ui, &resp);
    if resp.has_focus() {
        paint_focus_ring(ui.painter(), resp.rect, 10.0);
    }
    resp
}

fn login(app: &mut App, ui: &mut Ui) {
    let mut action_login = false;
    let mut action_cancel = false;
    let mut open_url = None;
    let focus_reset = app.request_focus_reset;
    let login_scroll = egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
        .show(ui, |ui| {
            ui.vertical_centered(|ui| {
                let compact = ui.available_height() < 780.0;
                ui.add_space(
                    (ui.available_height() * if compact { 0.04 } else { 0.12 })
                        .max(if compact { 12.0 } else { 20.0 }),
                );
        ui.label(
            RichText::new("NIMBUS")
                .size(56.0)
                .strong()
                .color(ACCENT_BRIGHT),
        );
        ui.label(
            RichText::new("Native Xbox remote play & cloud gaming")
                .size(18.0)
                .color(TEXT_DIM),
        );
        ui.label(
            RichText::new(
                "Sign in with the Microsoft account that owns your Xbox or Game Pass Ultimate subscription.",
            )
            .size(15.0)
            .color(TEXT_DIM),
        );
        ui.add_space(if compact { 14.0 } else { 40.0 });
        let Screen::Login(state) = &app.screen else {
            return;
        };
        match state {
            LoginState::Idle => {
                let b = big_button(ui, "Sign in with Microsoft");
                if focus_reset {
                    b.request_focus();
                }
                if b.clicked() {
                    action_login = true;
                }
            }
            LoginState::Requesting => {
                busy(ui, app.settings.reduce_motion, 24.0);
                ui.label("Contacting Microsoft…");
            }
            LoginState::Code { code, qr } => {
                ui.label(RichText::new("On your phone or computer, go to").size(18.0));
                ui.label(
                    RichText::new("microsoft.com/link")
                        .size(28.0)
                        .strong()
                        .color(ACCENT_BRIGHT),
                );
                ui.label(RichText::new("and enter this code").size(18.0));
                ui.add_space(8.0);
                ui.label(
                    RichText::new(&code.user_code)
                        .font(FontId::monospace(if compact { 38.0 } else { 44.0 }))
                        .strong(),
                );
                ui.add_space(12.0);
                if let Some(qr) = qr {
                    let qr_size = if compact { 140.0 } else { 190.0 };
                    ui.add(
                        egui::Image::new((qr.id(), vec2(qr_size, qr_size))).corner_radius(8.0),
                    );
                    ui.label(RichText::new("or scan this QR code").color(TEXT_DIM));
                }
                ui.add_space(if compact { 6.0 } else { 12.0 });
                ui.horizontal(|ui| {
                    let w = 2.0 * 220.0 + ui.spacing().item_spacing.x;
                    ui.add_space(((ui.available_width() - w) / 2.0).max(0.0));
                    let b =
                        ui.add(egui::Button::new("Open in browser").min_size(vec2(220.0, 44.0)));
                    focus_scroll(ui, &b);
                    if focus_reset {
                        b.request_focus();
                    }
                    if b.clicked() {
                        open_url = Some(code.verification_uri_complete());
                    }
                    let cancel =
                        ui.add(egui::Button::new("Cancel").min_size(vec2(220.0, 44.0)));
                    focus_scroll(ui, &cancel);
                    if cancel.clicked() {
                        action_cancel = true;
                    }
                });
                ui.add_space(if compact { 8.0 } else { 16.0 });
                ui.horizontal(|ui| {
                    ui.add_space((ui.available_width() - 220.0).max(0.0) / 2.0);
                    busy(ui, app.settings.reduce_motion, 24.0);
                    ui.label("Waiting for you to sign in…");
                });
            }
            LoginState::Error(e) => {
                ui.label(RichText::new(e).color(Color32::from_rgb(255, 120, 120)));
                ui.add_space(12.0);
                let b = big_button(ui, "Try again");
                if focus_reset {
                    b.request_focus();
                }
                if b.clicked() {
                    action_login = true;
                }
                if app.reauth_pending() {
                    let back = ui.add(egui::Button::new("Back").min_size(vec2(200.0, 44.0)));
                    focus_scroll(ui, &back);
                    if back.clicked() {
                        action_cancel = true;
                    }
                }
            }
        }
    });
        });
    mask_scroll_edges(ui, &login_scroll, Color32::BLACK);
    if let Some(url) = open_url {
        let _ = webbrowser::open(&url);
    }
    if action_login {
        app.begin_login();
        app.request_focus_reset = true;
    }
    if action_cancel {
        app.cancel_login();
        app.request_focus_reset = true;
    }
}

fn home(app: &mut App, ui: &mut Ui) {
    egui::Panel::top("top")
        .frame(
            Frame::new()
                .inner_margin(Margin::symmetric(24, 14))
                .fill(Color32::from_rgb(14, 16, 15)),
        )
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("NIMBUS")
                        .size(26.0)
                        .strong()
                        .color(ACCENT_BRIGHT),
                );
                ui.add_space(24.0);
                for tab in Tab::ALL {
                    let selected = app.tab == tab;
                    let r = ui.add(
                        egui::Button::new(RichText::new(tab.label()).size(18.0))
                            .selected(selected)
                            .min_size(vec2(150.0, 40.0))
                            .corner_radius(20.0),
                    );
                    if r.clicked() {
                        app.tab = tab;
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if let Some(tag) = &app.gamertag {
                        let r = ui.add(
                            egui::Label::new(RichText::new(tag).size(18.0).strong()).truncate(),
                        );
                        r.on_hover_text(tag);
                    }
                    let pads = app.gamepads.len();
                    let label = if pads == 0 {
                        "No controller".to_owned()
                    } else {
                        format!("{pads} controller{}", if pads > 1 { "s" } else { "" })
                    };
                    ui.label(RichText::new(label).color(TEXT_DIM))
                        .on_hover_text(
                            app.gamepads
                                .iter()
                                .map(|(_, n)| n.as_str())
                                .collect::<Vec<_>>()
                                .join("\n"),
                        );
                });
            });
        });
    egui::Panel::bottom("hints")
        .frame(Frame::new().inner_margin(Margin::symmetric(24, 8)).fill(Color32::from_rgb(14, 16, 15)))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new("LB / RB  switch tabs      A  select      B  back      Y  refresh      Right stick  scroll      View + Menu  in-game menu")
                        .size(14.0)
                        .color(TEXT_DIM),
                )
                .wrap(),
            );
        });
    if app.tab == Tab::Doctor && matches!(app.doctor.report, Load::NotLoaded) {
        app.refresh_doctor();
    }
    egui::CentralPanel::default()
        .frame(Frame::new().inner_margin(Margin::symmetric(24, 18)))
        .show(ui, |ui| match app.tab {
            Tab::Consoles => consoles(app, ui),
            Tab::Cloud => cloud(app, ui),
            Tab::Settings => settings(app, ui),
            Tab::Doctor => doctor(app, ui),
        });
}

fn section_title(ui: &mut Ui, text: &str) {
    let title = ui.label(RichText::new(text).size(24.0).strong());
    record_settings_row(ui, title.rect);
    ui.add_space(6.0);
}

fn consoles(app: &mut App, ui: &mut Ui) {
    ui.horizontal(|ui| {
        section_title(ui, "Remote play");
        let empty = !matches!(&app.consoles, Load::Loaded(l) if !l.is_empty());
        let focus = app.request_focus_reset && empty && !app.consoles.is_loading();
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let r = ui.button("Refresh");
            if focus {
                r.request_focus();
            }
            if r.clicked() {
                app.refresh_consoles();
            }
        });
    });
    let mut start = None;
    let scroll = app.ui_scroll;
    let consoles_scroll = egui::ScrollArea::vertical()
        .auto_shrink(false)
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
        .show(ui, |ui| {
            ui.scroll_with_delta(scroll);
            match &app.consoles {
                Load::NotLoaded | Load::Loading => {
                    ui.horizontal(|ui| {
                        busy(ui, app.settings.reduce_motion, 20.0);
                        ui.label("Looking for your consoles…");
                    });
                }
                Load::Failed(e) => {
                    ui.colored_label(
                        Color32::from_rgb(255, 120, 120),
                        format!("Couldn't list consoles: {e}"),
                    );
                    ui.label(
                        RichText::new("Check your network and sign-in, then retry.")
                            .color(TEXT_DIM),
                    );
                    if ui.button("Retry").clicked() {
                        app.refresh_consoles();
                    }
                }
                Load::Loaded(list) if list.is_empty() => {
                    ui.label("No console found for this account.");
                    ui.label(
                        RichText::new(
                            "On your Xbox: Settings › Devices & connections › Remote features › enable remote features.",
                        )
                        .color(TEXT_DIM),
                    );
                }
                Load::Loaded(list) => {
                    let focus_reset = app.request_focus_reset;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(18.0, 18.0);
                        for (i, c) in list.iter().enumerate() {
                            let (rect, resp) =
                                ui.allocate_exact_size(vec2(340.0, 190.0), Sense::click());
                            let resp = resp.on_hover_text(&c.device_name);
                            if i == 0 && focus_reset {
                                resp.request_focus();
                            }
                            if resp.has_focus() && focus_following(ui) {
                                focus_scroll_rect(ui, rect);
                            }
                            let focused = resp.has_focus() || resp.hovered();
                            let p = ui.painter();
                            p.rect_filled(rect, 14.0, if focused { BG_CARD_HOVER } else { BG_CARD });
                            if resp.has_focus() {
                                paint_focus_ring(p, rect, 14.0);
                            }
                            let x = rect.left() + 22.0;
                            let name_rect = egui::Rect::from_min_size(
                                egui::pos2(x, rect.top() + 22.0),
                                vec2(rect.width() - 44.0, 32.0),
                            );
                            let max_name_w = name_rect.width();
                            let mut name_font = 26.0;
                            let mut name = p.layout_no_wrap(
                                c.device_name.clone(),
                                FontId::proportional(name_font),
                                Color32::WHITE,
                            );
                            if name.size().x > max_name_w {
                                name_font =
                                    (name_font * max_name_w / name.size().x).clamp(16.0, 26.0);
                                name = p.layout_no_wrap(
                                    c.device_name.clone(),
                                    FontId::proportional(name_font),
                                    Color32::WHITE,
                                );
                            }
                            p.with_clip_rect(name_rect).galley(
                                name_rect.min,
                                name,
                                Color32::WHITE,
                            );
                            p.text(
                                egui::pos2(x, rect.top() + 60.0),
                                Align2::LEFT_TOP,
                                c.pretty_type(),
                                FontId::proportional(17.0),
                                TEXT_DIM,
                            );
                            let (dot, state) = if c.is_on() {
                                (ACCENT_BRIGHT, "On")
                            } else if c.power_state.eq_ignore_ascii_case("ConnectedStandby") {
                                (Color32::from_rgb(240, 190, 60), "Sleeping (will wake up)")
                            } else {
                                (TEXT_DIM, c.power_state.as_str())
                            };
                            p.circle_filled(egui::pos2(x + 6.0, rect.top() + 100.0), 6.0, dot);
                            p.text(
                                egui::pos2(x + 20.0, rect.top() + 100.0),
                                Align2::LEFT_CENTER,
                                state,
                                FontId::proportional(16.0),
                                Color32::from_gray(210),
                            );
                            let btn = egui::Rect::from_min_size(
                                egui::pos2(x, rect.bottom() - 56.0),
                                vec2(rect.width() - 44.0, 38.0),
                            );
                            p.rect_filled(btn, 19.0, ACCENT);
                            p.text(
                                btn.center(),
                                Align2::CENTER_CENTER,
                                "Play remotely",
                                FontId::proportional(18.0),
                                Color32::WHITE,
                            );
                            if resp.clicked() {
                                start = Some(StreamTarget::Home {
                                    server_id: c.server_id.clone(),
                                    name: c.device_name.clone(),
                                });
                            }
                        }
                    });
                }
            }
        });
    mask_scroll_edges(ui, &consoles_scroll, Color32::BLACK);
    if let Some(t) = start {
        app.start_stream(t);
    }
}

fn game_tile(
    images: &mut Images,
    ui: &mut Ui,
    game: &super::app::CloudGame,
    focus: bool,
) -> egui::Response {
    let size = vec2(178.0, 236.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if focus {
        resp.request_focus();
    }
    if resp.has_focus() && focus_following(ui) {
        focus_scroll_rect(ui, rect);
    }
    if !ui.is_rect_visible(rect) {
        return resp;
    }
    let focused = resp.has_focus() || resp.hovered();
    let img_rect = egui::Rect::from_min_size(rect.min, vec2(size.x, size.x));
    let p = ui.painter();
    let tex = game.image.as_deref().and_then(|u| images.get(u));
    match tex {
        Some(id) => {
            let mut mesh_rect = img_rect;
            if focused {
                mesh_rect = mesh_rect.expand(3.0);
            }
            p.rect_filled(mesh_rect, 12.0, BG_CARD);
            egui::Image::new((id, mesh_rect.size()))
                .corner_radius(12.0)
                .paint_at(ui, mesh_rect);
        }
        None => {
            p.rect_filled(img_rect, 12.0, BG_CARD);
            let initials: String = game
                .name
                .split_whitespace()
                .filter_map(|w| w.chars().next())
                .take(2)
                .collect();
            p.text(
                img_rect.center(),
                Align2::CENTER_CENTER,
                initials,
                FontId::proportional(42.0),
                TEXT_DIM,
            );
        }
    }
    if resp.has_focus() {
        paint_focus_ring(p, img_rect, 12.0);
    }
    let resp = if game.publisher.is_empty() {
        resp.on_hover_text(&game.name)
    } else {
        resp.on_hover_text(format!("{}\n{}", game.name, game.publisher))
    };
    if !game.playable {
        let badge =
            egui::Rect::from_min_size(img_rect.left_top() + vec2(8.0, 8.0), vec2(96.0, 22.0));
        p.rect_filled(badge, 11.0, Color32::from_black_alpha(200));
        p.text(
            badge.center(),
            Align2::CENTER_CENTER,
            "Not owned",
            FontId::proportional(13.0),
            Color32::WHITE,
        );
    }
    let text_rect =
        egui::Rect::from_min_max(egui::pos2(rect.left(), img_rect.bottom() + 6.0), rect.max);
    let galley = ui.painter().layout(
        game.name.clone(),
        FontId::proportional(15.0),
        if focused {
            Color32::WHITE
        } else {
            Color32::from_gray(200)
        },
        text_rect.width(),
    );
    ui.painter()
        .with_clip_rect(text_rect)
        .galley(text_rect.min, galley, Color32::WHITE);
    resp
}

fn cloud(app: &mut App, ui: &mut Ui) {
    let lib = match &app.cloud {
        Load::NotLoaded | Load::Loading => {
            ui.horizontal(|ui| {
                busy(ui, app.settings.reduce_motion, 20.0);
                ui.label("Loading the cloud library…");
            });
            return;
        }
        Load::Failed(e) => {
            ui.label(RichText::new(e).color(Color32::from_rgb(255, 120, 120)));
            if focus_button(ui, "Retry").clicked() {
                app.refresh_cloud();
            }
            return;
        }
        Load::Loaded(lib) => lib,
    };
    let offering = match lib.offering {
        xcloud::auth::Offering::XCloudF2p => "Free-to-play",
        _ => "Game Pass Ultimate",
    };
    let region = lib.region.clone();
    let query = app.search.to_lowercase();
    let show_all = app.show_all_games;
    let games: Vec<&super::app::CloudGame> = lib
        .games
        .iter()
        .filter(|g| show_all || g.playable)
        .filter(|g| query.is_empty() || g.name.to_lowercase().contains(&query))
        .collect();
    let recent: Vec<&super::app::CloudGame> = if query.is_empty() {
        lib.recent
            .iter()
            .filter_map(|id| lib.games.iter().find(|g| &g.title_id == id))
            .take(10)
            .collect()
    } else {
        Vec::new()
    };
    let total = lib.games.len();

    ui.horizontal(|ui| {
        section_title(ui, "Cloud gaming");
        ui.label(RichText::new(format!("{offering} · {region} · {total} games")).color(TEXT_DIM));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.checkbox(&mut app.show_all_games, "Show games I don't own");
            ui.add(
                egui::TextEdit::singleline(&mut app.search)
                    .hint_text("Search games")
                    .text_color(Color32::WHITE)
                    .desired_width(220.0),
            );
        });
    });
    ui.add_space(6.0);

    let mut start = None;
    let mut clear_search = false;
    let mut first = app.request_focus_reset;
    let scroll = app.ui_scroll;
    let cloud_scroll = egui::ScrollArea::vertical()
        .auto_shrink(false)
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
        .show(ui, |ui| {
            ui.scroll_with_delta(scroll);
            if !recent.is_empty() {
                ui.label(RichText::new("Jump back in").size(19.0).strong());
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(16.0, 16.0);
                    for g in &recent {
                        if game_tile(&mut app.images, ui, g, std::mem::take(&mut first)).clicked() {
                            start = Some((*g).clone());
                        }
                    }
                });
                ui.add_space(14.0);
                ui.label(RichText::new("Library").size(19.0).strong());
                ui.add_space(4.0);
            }
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(16.0, 16.0);
                for g in &games {
                    if game_tile(&mut app.images, ui, g, std::mem::take(&mut first)).clicked() {
                        start = Some((*g).clone());
                    }
                }
            });
            if games.is_empty() {
                if query.is_empty() {
                    ui.label(RichText::new("No playable games in this library.").color(TEXT_DIM));
                } else {
                    ui.label(RichText::new("No game matches.").color(TEXT_DIM));
                    if focus_button(ui, "Clear search").clicked() {
                        clear_search = true;
                    }
                }
            }
        });
    mask_scroll_edges(ui, &cloud_scroll, Color32::BLACK);
    if clear_search {
        app.search.clear();
    }
    if let Some(g) = start {
        if g.playable {
            app.start_stream(StreamTarget::Cloud {
                title_id: g.title_id,
                name: g.name,
            });
        } else {
            app.toast(format!("{} isn't included in your subscription.", g.name));
        }
    }
}

fn choice<T: PartialEq + Copy>(
    ui: &mut Ui,
    label: &str,
    value: &mut T,
    options: &[(T, &str)],
) -> bool {
    choice_focus(ui, label, value, options, false)
}

fn choice_focus<T: PartialEq + Copy>(
    ui: &mut Ui,
    label: &str,
    value: &mut T,
    options: &[(T, &str)],
    focus_selected: bool,
) -> bool {
    let mut changed = false;
    let response = ui.horizontal_wrapped(|ui| {
        let (rect, _) = ui.allocate_exact_size(vec2(220.0, 36.0), Sense::hover());
        ui.painter().text(
            rect.left_center(),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(17.0),
            Color32::from_gray(200),
        );
        for (v, text) in options {
            let r = ui.add(
                egui::Button::new(*text)
                    .selected(*value == *v)
                    .min_size(vec2(0.0, 36.0))
                    .corner_radius(18.0),
            );
            if focus_selected && *value == *v {
                r.request_focus();
            }
            focus_scroll(ui, &r);
            if r.clicked() && *value != *v {
                *value = *v;
                changed = true;
            }
        }
    });
    record_settings_row(ui, response.response.rect);
    changed
}

fn settings_card(ui: &mut Ui, title: &str, add: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, Color32::from_rgb(48, 54, 51)))
        .corner_radius(12)
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            section_title(ui, title);
            add(ui);
        });
    ui.add_space(12.0);
}

fn dropdown<T: PartialEq + Copy>(
    ui: &mut Ui,
    label: &str,
    value: &mut T,
    options: &[(T, &str)],
) -> bool {
    let selected = options
        .iter()
        .find(|(v, _)| *v == *value)
        .map_or("—", |(_, text)| *text);
    let width = (ui.available_width() - 250.0).clamp(180.0, 420.0);
    let mut changed = false;
    let response = ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(vec2(220.0, 36.0), Sense::hover());
        ui.painter().text(
            rect.left_center(),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(17.0),
            Color32::from_gray(200),
        );
        let combo = egui::ComboBox::from_id_salt(label)
            .width(width)
            .height(340.0)
            .selected_text(selected)
            .truncate()
            .show_ui(ui, |ui| {
                for (v, text) in options {
                    let r = ui.selectable_label(*v == *value, *text);
                    if r.clicked() && *v != *value {
                        *value = *v;
                        changed = true;
                    }
                }
            });
        focus_scroll(ui, &combo.response);
    });
    record_settings_row(ui, response.response.rect);
    changed
}

fn slider_u32(
    ui: &mut Ui,
    label: &str,
    value: &mut u32,
    range: RangeInclusive<u32>,
    step: u32,
    suffix: &str,
    tooltip: &str,
) -> bool {
    let width = (ui.available_width() - 250.0).clamp(180.0, 420.0);
    let response = ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(vec2(220.0, 36.0), Sense::hover());
        ui.painter().text(
            rect.left_center(),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(17.0),
            Color32::from_gray(200),
        );
        let slider = ui
            .scope(|ui| {
                ui.spacing_mut().slider_width = (width - 72.0).max(80.0);
                ui.add(
                    egui::Slider::new(value, range)
                        .step_by(step as f64)
                        .suffix(suffix)
                        .trailing_fill(true),
                )
            })
            .inner;
        let slider = slider.on_hover_text(tooltip);
        focus_scroll(ui, &slider);
        slider.changed()
    });
    record_settings_row(ui, response.response.rect);
    response.inner
}

struct SettingsUi {
    settings: Settings,
    regions: Vec<String>,
    update: UpdateState,
    mock: bool,
    logs: PathBuf,
    renderer_info: String,
    focus_reset: bool,
    reduce_motion: bool,
    changed: bool,
    region_changed: bool,
    sign_out: bool,
    reset_settings: bool,
    export_diagnostics: bool,
    check_updates: bool,
    prepare_update: bool,
    install_update: bool,
    cancel_update: bool,
    open_release: Option<String>,
}

impl SettingsUi {
    fn interface(&mut self, ui: &mut Ui) {
        settings_card(ui, "Interface & region", |ui| {
            let scales: Vec<(f32, &str)> = UI_SCALES
                .iter()
                .map(|s| {
                    (
                        *s,
                        match *s {
                            0.9 => "90%",
                            1.0 => "100%",
                            1.1 => "110%",
                            _ => "125%",
                        },
                    )
                })
                .collect();
            self.changed |= choice(ui, "Interface scale", &mut self.settings.ui_scale, &scales);
            self.changed |= choice(
                ui,
                "Reduce motion",
                &mut self.settings.reduce_motion,
                &[(false, "Off"), (true, "On")],
            );
            self.changed |= choice(
                ui,
                "Fullscreen while playing",
                &mut self.settings.fullscreen_on_stream,
                &[(true, "On"), (false, "Off")],
            );
            self.changed |= choice(
                ui,
                "Start fullscreen",
                &mut self.settings.start_fullscreen,
                &[(true, "On"), (false, "Off")],
            );
            self.changed |= choice(
                ui,
                "Statistics overlay",
                &mut self.settings.show_stats,
                &[(true, "On"), (false, "Off")],
            );
            ui.label(
                RichText::new(
                    "Display and motion apply immediately. Start fullscreen applies on the next launch; market language and cloud region apply on the next stream.",
                )
                .color(TEXT_DIM),
            );
            let locales = [
                ("en-US", "English (US)"),
                ("en-GB", "English (UK)"),
                ("fr-FR", "French"),
                ("de-DE", "German"),
                ("es-ES", "Spanish"),
                ("it-IT", "Italian"),
                ("ja-JP", "Japanese"),
                ("pt-BR", "Portuguese (BR)"),
            ];
            let mut locale = self.settings.locale.as_str();
            if dropdown(ui, "Market language", &mut locale, &locales) {
                self.settings.locale = locale.to_owned();
                self.changed = true;
                self.region_changed = true;
            }
            let regions = self.regions.clone();
            if regions.len() > 1 {
                let mut opts: Vec<(Option<&str>, &str)> = vec![(None, "Automatic")];
                opts.extend(regions.iter().map(|r| (Some(r.as_str()), r.as_str())));
                let mut current = self.settings.xcloud_region.as_deref();
                if dropdown(ui, "Cloud region", &mut current, &opts) {
                    self.settings.xcloud_region = current.map(str::to_owned);
                    self.changed = true;
                    self.region_changed = true;
                }
            } else {
                ui.label(RichText::new("Cloud regions appear after signing in.").color(TEXT_DIM));
            }
        });
    }

    fn stream(&mut self, ui: &mut Ui) {
        settings_card(ui, "Stream quality", |ui| {
            ui.label(
                RichText::new("Resolution, codec and bitrate apply on the next stream.")
                    .color(TEXT_DIM),
            );
            let res: Vec<(Resolution, &str)> =
                Resolution::ALL.iter().map(|r| (*r, r.label())).collect();
            self.changed |= choice_focus(
                ui,
                "Resolution",
                &mut self.settings.resolution,
                &res,
                self.focus_reset,
            );
            let codecs: Vec<(CodecPreference, &str)> = CodecPreference::ALL
                .iter()
                .map(|c| (*c, c.label()))
                .collect();
            self.changed |= choice(ui, "H.264 profile", &mut self.settings.codec, &codecs);
            self.changed |= slider_u32(
                ui,
                "Max bitrate",
                &mut self.settings.max_bitrate_mbps,
                0..=200,
                5,
                " Mbps",
                "0 uses the server default. Higher values improve detail but need stable Wi-Fi.",
            );
            ui.label(RichText::new("0 Mbps leaves the bitrate to the server.").color(TEXT_DIM));
        });
    }

    fn video(&mut self, ui: &mut Ui) {
        settings_card(ui, "Video", |ui| {
            ui.label(
                RichText::new("Presentation and sharpening apply immediately.").color(TEXT_DIM),
            );
            let presets: Vec<(Preset, &str)> =
                Preset::ALL.iter().map(|p| (*p, p.label())).collect();
            let mut preset = self.settings.preset;
            if choice(ui, "Preset", &mut preset, &presets) {
                self.settings.apply_preset(preset);
                self.changed = true;
            }
            if focus_button(ui, "Apply preset").clicked() {
                self.settings.apply_preset(self.settings.preset);
                self.changed = true;
            }
            let presents: Vec<(PresentPref, &str)> =
                PresentPref::ALL.iter().map(|p| (*p, p.label())).collect();
            self.changed |= choice(ui, "Presentation", &mut self.settings.present, &presents);
            self.changed |= slider_u32(
                ui,
                "Playout buffer",
                &mut self.settings.playout_ms,
                0..=150,
                5,
                " ms",
                "Reorder buffer before decode: lower is snappier, higher hides network jitter.",
            );
            self.changed |= dropdown(
                ui,
                "Forced presentation FPS",
                &mut self.settings.present_fps,
                &[(0, "Off"), (24, "24"), (30, "30"), (40, "40"), (60, "60")],
            );
            let upscalers: Vec<(Upscaling, &str)> =
                Upscaling::ALL.iter().map(|u| (*u, u.label())).collect();
            self.changed |= choice(ui, "Upscaling", &mut self.settings.upscaling, &upscalers);
            if self.settings.upscaling == Upscaling::Fsr {
                ui.label(
                    RichText::new(
                        "EASU upscales when the stream is smaller than the display; RCAS uses the sharpening strength.",
                    )
                    .color(TEXT_DIM),
                );
            }
            let mut sharp = (self.settings.sharpness * 100.0).round() as u32;
            if slider_u32(
                ui,
                "Sharpening",
                &mut sharp,
                0..=100,
                5,
                "%",
                "RCAS sharpening strength. Subtle values avoid halos.",
            ) {
                self.settings.sharpness = sharp as f32 / 100.0;
                self.changed = true;
            }
        });
    }

    fn controls(&mut self, ui: &mut Ui) {
        settings_card(ui, "Controls & audio", |ui| {
            ui.label(
                RichText::new(
                    "Deadzone applies immediately; audio buffer applies on the next stream.",
                )
                .color(TEXT_DIM),
            );
            let mut dz = (self.settings.deadzone * 100.0).round() as u32;
            if slider_u32(
                ui,
                "Stick deadzone",
                &mut dz,
                0..=50,
                1,
                "%",
                "Ignore tiny stick movements so the controller rests at center.",
            ) {
                self.settings.deadzone = dz as f32 / 100.0;
                self.changed = true;
            }
            self.changed |= slider_u32(
                ui,
                "Audio buffer",
                &mut self.settings.audio_buffer_ms,
                10..=200,
                5,
                " ms",
                "Larger buffers survive jitter better but delay audio.",
            );
        });
    }

    fn advanced(&mut self, ui: &mut Ui) {
        settings_card(ui, "Advanced", |ui| {
            ui.label(
                RichText::new("Decoding applies on the next stream or launch.").color(TEXT_DIM),
            );
            #[cfg(target_os = "linux")]
            {
                self.changed |= choice(
                    ui,
                    "Zero-copy DMA-BUF",
                    &mut self.settings.zero_copy,
                    &[(true, "On"), (false, "Off (CPU transfer)")],
                );
                self.changed |= choice(
                    ui,
                    "H.264 decoding",
                    &mut self.settings.software_decode,
                    &[(false, "Hardware (VA-API)"), (true, "Software (FFmpeg)")],
                );
            }
            #[cfg(target_os = "windows")]
            {
                self.changed |= choice(
                    ui,
                    "H.264 decoding",
                    &mut self.settings.software_decode,
                    &[
                        (false, "Hardware (Media Foundation)"),
                        (true, "Software (OpenH264)"),
                    ],
                );
            }
            ui.horizontal_wrapped(|ui| {
                let reset = ui.add(egui::Button::new("Reset settings").min_size(vec2(180.0, 38.0)));
                focus_scroll(ui, &reset);
                if reset.clicked() {
                    self.reset_settings = true;
                }
                let export =
                    ui.add(egui::Button::new("Export diagnostics").min_size(vec2(200.0, 38.0)));
                focus_scroll(ui, &export);
                if export.clicked() {
                    self.export_diagnostics = true;
                }
            });
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Logs: {}", self.logs.display())).color(TEXT_DIM),
                )
                .truncate(),
            );
            if let Ok(v) = std::env::var("NIMBUS_PLAYOUT_MS") {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "NIMBUS_PLAYOUT_MS={v} overrides the playout target at stream start."
                        ))
                        .color(TEXT_DIM),
                    )
                    .truncate(),
                );
            }
        });
    }

    fn account(&mut self, ui: &mut Ui) {
        settings_card(ui, "Account & updates", |ui| {
            if self.mock {
                ui.label("Mock mode (no account).");
            } else {
                let r = ui.add(egui::Button::new("Sign out").min_size(vec2(160.0, 38.0)));
                focus_scroll(ui, &r);
                if r.clicked() {
                    self.sign_out = true;
                }
            }
            ui.add_space(8.0);
            ui.label(
                RichText::new(format!(
                    "Nimbus {} · build {} · commit {}",
                    update::VERSION,
                    update::BUILD_TAG,
                    update::BUILD_COMMIT
                ))
                .color(TEXT_DIM),
            );
            ui.label(RichText::new(format!("GPU: {}", self.renderer_info)).color(TEXT_DIM));
            ui.label(
                RichText::new(
                    "Updates are checked against GitHub releases, SHA-256 verified, and installed only after confirmation. Linux/Steam Deck can replace the running install; Windows and macOS use the published installer.",
                )
                .color(TEXT_DIM),
            );
            let update = self.update.clone();
            match &update {
                UpdateState::Idle => {
                    if focus_button(ui, "Check for updates").clicked() {
                        self.check_updates = true;
                    }
                }
                UpdateState::Checking => {
                    ui.horizontal(|ui| {
                        busy(ui, self.reduce_motion, 20.0);
                        ui.label("Checking GitHub releases…");
                    });
                }
                UpdateState::UpToDate => {
                    ui.label("Nimbus is up to date with the latest release.");
                    if focus_button(ui, "Check again").clicked() {
                        self.check_updates = true;
                    }
                }
                UpdateState::Available(release) => {
                    ui.label(
                        RichText::new(format!("Update {} is available.", release.tag))
                            .size(18.0)
                            .strong()
                            .color(ACCENT_BRIGHT),
                    );
                    ui.label(RichText::new(&release.name).color(TEXT_DIM));
                    if release.size > 0 {
                        ui.label(
                            RichText::new(format!(
                                "Download: {:.1} MB",
                                release.size as f64 / (1024.0 * 1024.0)
                            ))
                            .color(TEXT_DIM),
                        );
                    }
                    ui.horizontal_wrapped(|ui| {
                        if focus_button(ui, "View release notes").clicked() {
                            self.open_release = Some(release.notes_url.clone());
                        }
                        if cfg!(target_os = "linux") {
                            if focus_button(ui, "Download & install").clicked() {
                                self.prepare_update = true;
                            }
                        } else {
                            ui.label(
                                RichText::new(
                                    "Use the platform installer to update on this device.",
                                )
                                .color(TEXT_DIM),
                            );
                        }
                        if focus_button(ui, "Check again").clicked() {
                            self.check_updates = true;
                        }
                    });
                }
                UpdateState::Confirm(release) => {
                    ui.label(
                        RichText::new(format!(
                            "Install {} over ~/Applications/nimbus?",
                            release.tag
                        ))
                        .color(ACCENT_BRIGHT),
                    );
                    ui.label(
                        RichText::new(
                            "Updates and streams are mutually exclusive. Finish or disconnect the stream before installing; starting a stream is disabled while installing. The old binary stays in place until installation succeeds.",
                        )
                        .color(TEXT_DIM),
                    );
                    ui.horizontal_wrapped(|ui| {
                        if focus_button(ui, "Confirm install").clicked() {
                            self.install_update = true;
                        }
                        if focus_button(ui, "Cancel").clicked() {
                            self.cancel_update = true;
                        }
                        if focus_button(ui, "Release notes").clicked() {
                            self.open_release = Some(release.notes_url.clone());
                        }
                    });
                }
                UpdateState::Installing => {
                    ui.horizontal(|ui| {
                        busy(ui, self.reduce_motion, 20.0);
                        ui.label("Downloading, verifying and installing…");
                    });
                }
                UpdateState::Installed(path) => {
                    ui.label(
                        RichText::new(format!("Installed at {}.", path.display()))
                            .color(ACCENT_BRIGHT),
                    );
                    ui.label("Quit Nimbus and launch it again to use the new build.");
                }
                UpdateState::Failed(error) => {
                    ui.label(RichText::new(error).color(Color32::from_rgb(255, 120, 120)));
                    if focus_button(ui, "Check again").clicked() {
                        self.check_updates = true;
                    }
                }
            }
            self.changed |= choice(
                ui,
                "Check for updates on start",
                &mut self.settings.check_updates_on_start,
                &[(true, "On"), (false, "Off")],
            );
        });
    }
}

fn settings(app: &mut App, ui: &mut Ui) {
    clear_settings_rows(ui);
    let regions: Vec<String> = match &app.cloud {
        Load::Loaded(lib) if lib.regions.len() > 1 => lib.regions.clone(),
        _ => Vec::new(),
    };
    let mut state = SettingsUi {
        settings: app.settings.clone(),
        regions,
        update: app.update.clone(),
        mock: app.mock.is_some(),
        logs: app.paths.logs(),
        renderer_info: app.renderer_info.clone(),
        focus_reset: app.request_focus_reset,
        reduce_motion: app.settings.reduce_motion,
        changed: false,
        region_changed: false,
        sign_out: false,
        reset_settings: false,
        export_diagnostics: false,
        check_updates: false,
        prepare_update: false,
        install_update: false,
        cancel_update: false,
        open_release: None,
    };
    let scroll = app.ui_scroll;
    let settings_scroll = egui::ScrollArea::vertical()
        .auto_shrink(false)
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
        .show(ui, |ui| {
            ui.scroll_with_delta(scroll);
            if ui.available_width() >= 1600.0 {
                ui.columns(3, |cols| {
                    state.interface(&mut cols[0]);
                    state.stream(&mut cols[0]);
                    state.video(&mut cols[1]);
                    state.controls(&mut cols[2]);
                    state.advanced(&mut cols[2]);
                    state.account(&mut cols[2]);
                });
            } else if ui.available_width() >= 1080.0 {
                ui.columns(2, |cols| {
                    state.interface(&mut cols[0]);
                    state.stream(&mut cols[0]);
                    state.video(&mut cols[0]);
                    state.controls(&mut cols[1]);
                    state.advanced(&mut cols[1]);
                    state.account(&mut cols[1]);
                });
            } else {
                state.interface(ui);
                state.stream(ui);
                state.video(ui);
                state.controls(ui);
                state.advanced(ui);
                state.account(ui);
            }
        });
    let bottom = ui
        .max_rect()
        .bottom()
        .max(settings_scroll.inner_rect.bottom());
    mask_scroll_edges_at(
        ui,
        &settings_scroll,
        Color32::BLACK,
        bottom,
        settings_mask(ui, bottom, scroll_bottom_margin(ui)),
    );
    let SettingsUi {
        settings,
        changed,
        region_changed,
        sign_out,
        reset_settings,
        export_diagnostics,
        check_updates,
        prepare_update,
        install_update,
        cancel_update,
        open_release,
        ..
    } = state;
    app.settings = settings;
    if reset_settings {
        app.settings = Settings::default();
        app.request_focus_reset = true;
    }
    if changed || reset_settings {
        app.save_settings();
    }
    if region_changed || reset_settings {
        app.cloud = Load::NotLoaded;
        app.refresh_cloud();
    }
    if let Some(url) = open_release {
        let _ = webbrowser::open(&url);
    }
    if prepare_update {
        app.prepare_update();
    }
    if cancel_update {
        app.cancel_update();
    }
    if install_update {
        app.install_update();
    }
    if check_updates {
        app.check_updates();
    }
    if export_diagnostics {
        app.export_diagnostics();
    }
    if sign_out {
        app.sign_out();
    }
}

fn doctor(app: &mut App, ui: &mut Ui) {
    clear_settings_rows(ui);
    let mut refresh = false;
    let mut action = None;
    let busy_action = app.doctor.busy;
    let report = match &app.doctor.report {
        Load::Loaded(report) => Some(report.clone()),
        _ => None,
    };
    let scroll = app.ui_scroll;
    let doctor_scroll = egui::ScrollArea::vertical()
        .auto_shrink(false)
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
        .show(ui, |ui| {
            ui.scroll_with_delta(scroll);
            ui.horizontal(|ui| {
                section_title(ui, "Doctor");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let button = ui.add_enabled(
                        busy_action.is_none(),
                        egui::Button::new("Rescan").min_size(vec2(140.0, 38.0)),
                    );
                    focus_scroll(ui, &button);
                    if button.clicked() {
                        refresh = true;
                    }
                });
            });
            match &app.doctor.report {
                Load::NotLoaded | Load::Loading => {
                    ui.horizontal(|ui| {
                        busy(ui, app.settings.reduce_motion, 20.0);
                        ui.label("Checking this system…");
                    });
                }
                Load::Failed(error) => {
                    ui.colored_label(Color32::from_rgb(255, 120, 120), error);
                }
                Load::Loaded(_) => {}
            }
            if let Some(note) = &app.doctor.note {
                ui.label(RichText::new(note).color(TEXT_DIM));
            }
            if let Some(report) = report {
                ui.add_space(14.0);
                section_title(ui, "SteamOS");
                if report.os.steamos {
                    let version = report.os.version.as_deref().unwrap_or("unknown");
                    let build = report.os.build.as_deref().unwrap_or("unknown");
                    let branch = report.os.branch.as_deref().unwrap_or("unknown");
                    let staged = report.os.update_status.as_deref() == Some("successful");
                    ui.label(format!("Version {version} · build {build} · {branch} channel"));
                    if staged {
                        ui.label(RichText::new("An update is staged and waiting for a reboot.").color(ACCENT_BRIGHT));
                        let button = ui.add_enabled(
                            busy_action.is_none(),
                            egui::Button::new("Reboot to activate update").min_size(vec2(280.0, 38.0)),
                        );
                        focus_scroll(ui, &button);
                        if button.clicked() {
                            action = Some(DoctorAction::Reboot);
                        }
                        ui.label(RichText::new("Save your game before rebooting.").color(TEXT_DIM));
                    } else if branch == "preview" {
                        let button = ui.add_enabled(
                            busy_action.is_none(),
                            egui::Button::new("Install latest preview").min_size(vec2(260.0, 38.0)),
                        );
                        focus_scroll(ui, &button);
                        if button.clicked() {
                            action = Some(DoctorAction::Preview);
                        }
                        ui.label(
                            RichText::new(
                                "Downloads the current preview and stages it for the next reboot. Large download.",
                            )
                            .color(TEXT_DIM),
                        );
                    } else {
                        let button = ui.add_enabled(
                            busy_action.is_none(),
                            egui::Button::new("Switch to Preview and update")
                                .min_size(vec2(300.0, 38.0)),
                        );
                        focus_scroll(ui, &button);
                        if button.clicked() {
                            action = Some(DoctorAction::Preview);
                        }
                        ui.label(
                            RichText::new(
                                "Preview carries newer GPU/VCN firmware. This downloads the update and asks for a reboot.",
                            )
                            .color(TEXT_DIM),
                        );
                    }
                } else {
                    ui.label(RichText::new("SteamOS-only actions are unavailable on this platform.").color(TEXT_DIM));
                }
                ui.add_space(14.0);
                section_title(ui, "Wi-Fi background scans");
                if let Some(error) = &report.wifi.error {
                    ui.label(RichText::new(error).color(TEXT_DIM));
                } else if let (Some(device), Some(bssid)) = (&report.wifi.device, &report.wifi.bssid) {
                    let pinned = report.wifi.pinned.as_deref();
                    let is_current = pinned.is_some_and(|p| p.eq_ignore_ascii_case(bssid));
                    ui.label(format!("Wi-Fi interface {device} · access point {bssid}"));
                    if is_current {
                        ui.label(RichText::new("Pinned to this access point. Background roaming scans are suppressed.").color(ACCENT_BRIGHT));
                        let button = ui.add_enabled(
                            busy_action.is_none(),
                            egui::Button::new("Unpin Wi-Fi BSSID").min_size(vec2(240.0, 38.0)),
                        );
                        focus_scroll(ui, &button);
                        if button.clicked() {
                            action = Some(DoctorAction::UnpinWifi);
                        }
                    } else {
                        let warning = if pinned.is_some() {
                            "Pinned to another access point. Re-pin to the current one."
                        } else {
                            "Not pinned. Background roaming scans can freeze low-latency streams for 1–3 seconds."
                        };
                        ui.label(RichText::new(warning).color(Color32::from_rgb(240, 190, 60)));
                        let button = ui.add_enabled(
                            busy_action.is_none(),
                            egui::Button::new("Pin Wi-Fi BSSID").min_size(vec2(240.0, 38.0)),
                        );
                        focus_scroll(ui, &button);
                        if button.clicked() {
                            action = Some(DoctorAction::PinWifi);
                        }
                    }
                    ui.label(RichText::new("System changes use pkexec and may ask for authorization.").color(TEXT_DIM));
                }
                ui.add_space(14.0);
                section_title(ui, "Nimbus");
                ui.label(format!(
                    "{} · {} · zero-copy {} · playout {} ms · FPS cap {}",
                    app.settings.resolution.label(),
                    app.settings.codec.label(),
                    if app.settings.zero_copy { "on" } else { "off" },
                    app.settings.playout_ms,
                    if app.settings.present_fps == 0 {
                        "off".to_owned()
                    } else {
                        format!("{} fps", app.settings.present_fps)
                    },
                ));
                ui.label(RichText::new(format!("GPU: {}", app.renderer_info)).color(TEXT_DIM));
            }
        });
    let bottom = ui
        .max_rect()
        .bottom()
        .max(doctor_scroll.inner_rect.bottom());
    mask_scroll_edges_at(
        ui,
        &doctor_scroll,
        Color32::BLACK,
        bottom,
        settings_mask(ui, bottom, scroll_bottom_margin(ui)),
    );
    if refresh {
        app.refresh_doctor();
    }
    if let Some(action) = action {
        app.run_doctor_action(action);
    }
}

fn connecting(app: &mut App, ui: &mut Ui) {
    let Screen::Connecting(c) = &app.screen else {
        return;
    };
    let mut retry = false;
    let mut back = false;
    let focus_reset = app.request_focus_reset;
    ui.vertical_centered(|ui| {
        ui.add_space(ui.available_height() * 0.28);
        ui.label(RichText::new(&c.name).size(38.0).strong());
        ui.add_space(18.0);
        if c.error.is_none() || c.next_retry.is_some() {
            busy(ui, app.settings.reduce_motion, 44.0);
        } else {
            ui.add_space(44.0);
        }
        ui.add_space(14.0);
        ui.label(RichText::new(&c.status).size(20.0));
        if c.attempt > 0 {
            ui.label(RichText::new(format!("Attempt {}", c.attempt)).color(TEXT_DIM));
        }
        if let Some(w) = c.wait_seconds.filter(|w| *w > 0) {
            ui.label(
                RichText::new(format!("Estimated wait: {} min", (w + 59) / 60)).color(TEXT_DIM),
            );
        }
        if let Some(at) = c.next_retry {
            let seconds = at.saturating_duration_since(Instant::now()).as_secs();
            ui.label(RichText::new(format!("Automatic retry in {seconds}s")).color(TEXT_DIM));
        }
        if let Some(error) = &c.error {
            ui.add_space(8.0);
            ui.label(RichText::new(error).color(Color32::from_rgb(255, 120, 120)));
        }
        ui.label(RichText::new(format!("{} s", c.started.elapsed().as_secs())).color(TEXT_DIM));
        ui.add_space(24.0);
        if c.can_retry {
            let width = 2.0 * 200.0 + ui.spacing().item_spacing.x;
            ui.horizontal(|ui| {
                ui.add_space(((ui.available_width() - width) / 2.0).max(0.0));
                let retry_button = ui.add(egui::Button::new("Retry").min_size(vec2(200.0, 44.0)));
                if focus_reset {
                    retry_button.request_focus();
                }
                if retry_button.clicked() {
                    retry = true;
                }
                if ui
                    .add(egui::Button::new("Back").min_size(vec2(200.0, 44.0)))
                    .clicked()
                {
                    back = true;
                }
            });
        } else {
            let b = ui.add(egui::Button::new("Cancel").min_size(vec2(200.0, 44.0)));
            if focus_reset {
                b.request_focus();
            }
            if b.clicked() {
                back = true;
            }
        }
    });
    ui.ctx().request_repaint_after(Duration::from_millis(100));
    if retry {
        app.retry_connect();
    }
    if back {
        app.cancel_connecting();
    }
}

fn settings_overlay(app: &mut App, ctx: &egui::Context, screen: egui::Rect) {
    ctx.layer_painter(egui::LayerId::background()).rect_filled(
        screen,
        0.0,
        Color32::from_black_alpha(160),
    );
    egui::Area::new(egui::Id::unique("stream-settings"))
        .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            let width = (screen.width() * 0.86).clamp(520.0, 1040.0);
            let height = (screen.height() * 0.84).clamp(420.0, 700.0);
            Frame::new()
                .fill(Color32::from_rgb(24, 27, 26))
                .corner_radius(18.0)
                .inner_margin(Margin::same(20))
                .show(ui, |ui| {
                    ui.set_min_size(vec2(width, height));
                    ui.set_max_size(vec2(width, height));
                    ui.horizontal(|ui| {
                        let back = ui.add(egui::Button::new("Back").min_size(vec2(100.0, 36.0)));
                        focus_scroll(ui, &back);
                        if app.request_focus_reset {
                            back.request_focus();
                        }
                        if back.clicked() {
                            app.close_stream_settings();
                        }
                        ui.label(RichText::new("Settings").size(24.0).strong());
                    });
                    ui.separator();
                    settings(app, ui);
                });
        });
}

fn streaming(app: &mut App, ui: &mut Ui) {
    let ctx = ui.ctx().clone();
    let Some(s) = app.stream.as_ref() else { return };
    let screen = ctx.content_rect();
    let menu_width = (screen.width() * 0.68).clamp(520.0, 720.0);

    if s.first_frame.is_none() {
        egui::Area::new(egui::Id::unique("waiting"))
            .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show(&ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new(&s.name).size(30.0).strong());
                    busy(ui, app.settings.reduce_motion, 36.0);
                    ui.label(if s.ready {
                        "Waiting for video…"
                    } else {
                        "Connecting…"
                    });
                });
            });
        ctx.request_repaint_after(Duration::from_millis(100));
    } else if s
        .first_frame
        .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
        && !s.menu_open
    {
        egui::Area::new(egui::Id::unique("hint"))
            .anchor(Align2::CENTER_BOTTOM, vec2(0.0, -40.0))
            .show(&ctx, |ui| {
                Frame::new()
                    .fill(Color32::from_black_alpha(170))
                    .corner_radius(20.0)
                    .inner_margin(Margin::symmetric(18, 10))
                    .show(ui, |ui| {
                        ui.label(
                            "View + Menu (or Esc) opens the menu  ·  F1 stats  ·  F11 fullscreen",
                        );
                    });
            });
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    let settings_open = app
        .stream
        .as_ref()
        .is_some_and(|s| s.settings_open && s.dialog.is_none());
    if app.settings.show_stats && !settings_open {
        stats_overlay(app, &ctx);
    }
    if settings_open {
        settings_overlay(app, &ctx, screen);
        return;
    }

    let mut action: Option<&'static str> = None;
    let mut dialog_answer = None;
    let mut menu_playout = app.settings.playout_ms;
    let mut menu_preset = app.settings.preset;
    let mut menu_present_fps = app.settings.present_fps;
    let s = app.stream.as_ref().unwrap();
    let mut confirm_disconnect = s.confirm_disconnect;
    if let Some(d) = &s.dialog {
        ctx.layer_painter(egui::LayerId::background()).rect_filled(
            screen,
            0.0,
            Color32::from_black_alpha(140),
        );
        egui::Area::new(egui::Id::unique("dialog"))
            .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show(&ctx, |ui| {
                Frame::new()
                    .fill(Color32::from_rgb(24, 27, 26))
                    .corner_radius(16.0)
                    .inner_margin(Margin::same(28))
                    .show(ui, |ui| {
                        ui.set_max_width(520.0);
                        ui.label(RichText::new(&d.title).size(24.0).strong());
                        ui.add_space(8.0);
                        ui.label(&d.text);
                        ui.add_space(16.0);
                        ui.horizontal_wrapped(|ui| {
                            for (i, b) in d.buttons.iter().enumerate() {
                                let r = ui.add(egui::Button::new(b).min_size(vec2(140.0, 40.0)));
                                if i == 0 && app.request_focus_reset {
                                    r.request_focus();
                                }
                                if r.clicked() {
                                    dialog_answer = Some(i);
                                }
                            }
                        });
                    });
            });
    } else if s.menu_open {
        ctx.layer_painter(egui::LayerId::background()).rect_filled(
            screen,
            0.0,
            Color32::from_black_alpha(150),
        );
        egui::Area::new(egui::Id::unique("menu"))
            .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show(&ctx, |ui| {
                Frame::new()
                    .fill(Color32::from_rgb(24, 27, 26))
                    .corner_radius(18.0)
                    .inner_margin(Margin::same(20))
                    .show(ui, |ui| {
                        ui.set_max_width(menu_width);
                        if screen.height() < 760.0 {
                            ui.set_min_height((screen.height() - 64.0).max(260.0));
                        }
                        ui.spacing_mut().item_spacing.y = 6.0;
                        let mut menu_body = |ui: &mut Ui| {
                            ui.vertical_centered(|ui| {
                                ui.label(RichText::new(&s.name).size(26.0).strong());
                            if let Some(t) = &s.title_info {
                                ui.label(RichText::new(t).color(TEXT_DIM));
                            }
                            ui.label(
                                RichText::new(format!(
                                    "Presented {:.0} fps · stream {:.0} fps · decode {:.1} ms · queue {:.1} ms · present {:.1} ms",
                                    s.fps,
                                    s.decode.stream_fps,
                                    s.decode.decode_ms_avg,
                                    s.queue_ms,
                                    s.present_wait_ms
                                ))
                                .color(TEXT_DIM),
                            );
                            ui.label(RichText::new(&app.renderer_info).color(TEXT_DIM));
                            ui.add_space(8.0);
                            let resume = big_button(ui, "Resume");
                            if app.request_focus_reset {
                                resume.request_focus();
                            }
                            if resume.clicked() {
                                action = Some("resume");
                            }
                            if big_button(ui, "Settings").clicked() {
                                action = Some("settings");
                            }
                            if big_button(ui, "Xbox button").clicked() {
                                action = Some("nexus");
                            }
                            if big_button(
                                ui,
                                if app.settings.show_stats {
                                    "Hide statistics"
                                } else {
                                    "Show statistics"
                                },
                            )
                            .clicked()
                            {
                                action = Some("stats");
                            }
                            if big_button(ui, "Toggle fullscreen").clicked() {
                                action = Some("fullscreen");
                            }
                            if big_button(ui, "Request keyframe").clicked() {
                                action = Some("keyframe");
                            }
                            ui.add_space(6.0);
                            let presets: Vec<(Preset, &str)> =
                                Preset::ALL.iter().map(|p| (*p, p.label())).collect();
                            choice(ui, "Preset", &mut menu_preset, &presets);
                            choice(
                                ui,
                                "Playout",
                                &mut menu_playout,
                                &[
                                    (0, "Off"),
                                    (30, "30"),
                                    (50, "50"),
                                    (80, "80"),
                                    (120, "120"),
                                    (150, "150"),
                                ],
                            );
                            choice(
                                ui,
                                "FPS cap",
                                &mut menu_present_fps,
                                &[(0, "Off"), (24, "24"), (30, "30"), (40, "40"), (60, "60")],
                            );
                            let disconnect = ui.add(
                                egui::Button::new(
                                    RichText::new(if confirm_disconnect {
                                        "Confirm disconnect"
                                    } else {
                                        "Disconnect"
                                    })
                                    .size(20.0)
                                    .strong(),
                                )
                                .fill(Color32::from_rgb(150, 40, 40))
                                .min_size(vec2(260.0, 52.0))
                                .corner_radius(10.0),
                            );
                            focus_scroll(ui, &disconnect);
                            if disconnect.has_focus() {
                                paint_focus_ring(ui.painter(), disconnect.rect, 10.0);
                            }
                            if disconnect.clicked() {
                                if confirm_disconnect {
                                    action = Some("disconnect");
                                } else {
                                    confirm_disconnect = true;
                                }
                            }
                        });
                        };
                        let menu_scroll = egui::ScrollArea::vertical()
                            .max_height((screen.height() - 64.0).max(260.0))
                            .auto_shrink([true, true])
                            .show(ui, |ui| menu_body(ui));
                        let bottom = screen.bottom() - 28.0;
                        let mask = 172.0 / ui.pixels_per_point();
                        mask_scroll_edges_at(
                            ui,
                            &menu_scroll,
                            Color32::from_rgb(24, 27, 26),
                            bottom,
                            mask,
                        );
                    });
            });
    }

    if let Some(i) = dialog_answer {
        app.answer_dialog(i);
    }
    if let Some(s) = app.stream.as_mut() {
        s.confirm_disconnect = confirm_disconnect;
    }
    let preset_changed = menu_preset != app.settings.preset;
    if preset_changed {
        app.settings.apply_preset(menu_preset);
    }
    let playout_changed = !preset_changed && menu_playout != app.settings.playout_ms;
    if playout_changed {
        app.settings.playout_ms = menu_playout;
    }
    let fps_changed = menu_present_fps != app.settings.present_fps;
    if fps_changed {
        app.settings.present_fps = menu_present_fps;
    }
    if preset_changed || playout_changed || fps_changed {
        app.save_settings();
    }
    match action {
        Some("resume") => app.toggle_menu(),
        Some("nexus") => {
            app.toggle_menu();
            let _ = app.main_tx.send(MainMsg::PressNexus);
        }
        Some("settings") => {
            if let Some(s) = app.stream.as_mut() {
                s.settings_open = true;
                s.confirm_disconnect = false;
            }
            app.request_focus_reset = true;
        }
        Some("stats") => app.settings.show_stats = !app.settings.show_stats,
        Some("fullscreen") => {
            let _ = app.main_tx.send(MainMsg::ToggleFullscreen);
        }
        Some("keyframe") => {
            if let Some(sess) = app.stream.as_ref().and_then(|s| s.session.as_ref()) {
                sess.handle.send(xcloud::stream::Command::RequestKeyframe);
            }
        }
        Some("disconnect") => app.end_stream(Some("Disconnected".into())),
        _ => {}
    }
}

fn stats_overlay(app: &App, ctx: &egui::Context) {
    let Some(s) = app.stream.as_ref() else { return };
    let d = &s.decode;
    let n = &s.net;
    let backend = if d.backend.is_empty() {
        "…".to_owned()
    } else if d.zero_copy {
        format!("{} · zero-copy", d.backend)
    } else {
        d.backend.to_owned()
    };
    let mut lines = vec![
        format!(
            "{}x{} · presented {:.0} fps · stream {:.0} fps   {}",
            d.width, d.height, s.fps, d.stream_fps, backend
        ),
        format!("latency {:>5.1} ms", s.latency_ms),
        format!(
            "  queue {:.1} · decode {:.1} · render {:.1} (surface {:.1}) · present {:.1}",
            s.queue_ms, d.decode_ms_avg, s.render_ms, s.surface_wait_ms, s.present_wait_ms
        ),
        format!(
            "bitrate {:>5.1} Mb/s   audio {:.0} kb/s",
            n.video_kbps / 1000.0,
            n.audio_kbps
        ),
        format!(
            "rtt     {}   jitter {:.1} ms",
            n.rtt_ms
                .map(|r| format!("{r:>5.1} ms"))
                .unwrap_or_else(|| "    -".into()),
            n.jitter_ms
        ),
        format!(
            "loss    {:.2}%   nack {}   pli {}",
            n.loss_percent, n.nacks_total, n.plis_total
        ),
        format!("buffer  {:.0} ms", n.buffer_ms),
        format!(
            "video q  high-water {} · full {} · stalls {} · queue-kf {} · keyframes {}",
            n.video_queue_high_water,
            n.video_queue_full_events,
            n.video_queue_stalls,
            n.video_queue_keyframe_requests,
            n.keyframe_requests
        ),
        format!(
            "input   {:.2}/{:.2}/{:.2} ms last/avg/max · n={}",
            n.input_latency_ms, n.input_latency_avg_ms, n.input_latency_max_ms, n.input_samples
        ),
        format!(
            "        {} coalesced · {} dropped",
            n.input_coalesced, n.input_dropped
        ),
        if s.audio_stats.opened {
            format!(
                "audio   {}→{} Hz{} · {:.0}+{:.1} ms · q {:.1}",
                s.audio_stats.input_rate,
                s.audio_stats.output_rate,
                if s.audio_stats.resampled {
                    " resampled"
                } else {
                    ""
                },
                s.audio_stats.target_ms as f32,
                s.audio_stats.device_latency_ms,
                s.audio_stats.queue_ms
            )
        } else if s.audio_stats.muted {
            "audio   muted".to_owned()
        } else {
            format!(
                "audio   off · open failures {} · under {} over {}",
                s.audio_stats.open_failures, s.audio_stats.underruns, s.audio_stats.overruns
            )
        },
        if s.audio_stats.opened {
            format!(
                "        {} under · {} over · {} xrun · {} pkts · {} err · {} dev",
                s.audio_stats.underruns,
                s.audio_stats.overruns,
                s.audio_stats.xruns,
                s.audio_stats.decoded_packets,
                s.audio_stats.decode_errors,
                s.audio_stats.device_changes
            )
        } else {
            String::new()
        },
        format!(
            "frames  {} decoded · {} skipped · {} hidden · {} fps-cap",
            d.decoded_frames, d.skipped_frames, d.dropped_for_keyframe, d.target_skipped
        ),
    ];
    lines.push(format!(
        "target  {}",
        if app.settings.present_fps == 0 {
            "auto".to_owned()
        } else {
            format!("{} fps", app.settings.present_fps)
        }
    ));
    if let Some((w, h)) = s.server_video_size {
        lines.push(format!("server  {w}x{h}"));
    }
    lines.push(format!("gpu     {}", app.renderer_info));
    egui::Area::new(egui::Id::unique("stats"))
        .anchor(Align2::LEFT_TOP, vec2(12.0, 12.0))
        .interactable(false)
        .show(ctx, |ui| {
            Frame::new()
                .fill(Color32::from_black_alpha(190))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_max_width((ctx.content_rect().width() - 24.0).max(320.0));
                    for l in lines {
                        ui.label(
                            RichText::new(l)
                                .font(FontId::monospace(13.0))
                                .color(Color32::from_gray(230)),
                        );
                    }
                });
        });
    ctx.request_repaint_after(Duration::from_millis(500));
}

fn toast(app: &App, ui: &mut Ui) {
    let Some((msg, _)) = &app.toast else { return };
    egui::Area::new(egui::Id::unique("toast"))
        .anchor(Align2::CENTER_BOTTOM, vec2(0.0, -64.0))
        .interactable(false)
        .show(ui.ctx(), |ui| {
            Frame::new()
                .fill(Color32::from_rgb(34, 38, 36))
                .stroke(Stroke::new(2.0, ACCENT_BRIGHT))
                .corner_radius(12.0)
                .inner_margin(Margin::symmetric(18, 12))
                .show(ui, |ui| {
                    ui.set_max_width((ui.ctx().content_rect().width() - 48.0).max(260.0));
                    ui.add(
                        egui::Label::new(RichText::new(msg).size(16.0).color(Color32::WHITE))
                            .wrap(),
                    );
                });
        });
    ui.ctx().request_repaint_after(Duration::from_millis(500));
}
