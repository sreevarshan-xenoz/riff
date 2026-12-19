//! Riff: the other sources (`crate::sources`) in the window: the shelf of what they found
//! under a search's results, and their Settings.

use std::sync::{Arc, Mutex};

use egui::{RichText, Ui};

use super::pages::{self, Rows, divider, filter_show, setting_row, toggle};
use super::widgets::{self, pill, track_row};
use super::{Action, App};
use crate::model::{Target, Track};
use crate::sources::hub::SEARCH_WITHIN;
use crate::sources::{self, BANDCAMP, Hub, JAMENDO, JELLYFIN, LOCAL, SUBSONIC, Scan, SecretsEdit, Settings, ShelfState, Why, YTDLP};
use crate::theme;

/// Songs a source lists in the shelf.
const SHELF_SONGS: usize = 4;

// ------------------------------------------------------------------ the shelf

/// What one source found, as the shelf shows it.
enum View {
    /// The songs, and how many of the places the source asked had nothing to give.
    Songs(Vec<Track>, usize),
    /// Not asked: it isn't ready, and Settings says why.
    Off,
    Slow,
    Failed,
}

#[derive(Default)]
struct Slot {
    /// The search the shelf is for, and whether it was asked yet.
    query: String,
    shelves: Option<Vec<(&'static str, View)>>,
}

/// "From your sources": what the other sources found for `q`, under YouTube Music's own
/// results. Each is asked at once, a slow one leaving its own songs out and no others'.
pub(super) fn shelf(app: &mut App, ui: &mut Ui, q: &str, now: f64) {
    let q = q.trim();
    if q.is_empty() || app.search_all_shown().is_some() {
        return;
    }
    let Some(hub) = sources::hub() else { return };
    let link = sources::link_id(q).filter(|id| hub.why_not(sources::source_of(id).unwrap_or(YTDLP)).is_none());
    let slot = slot(ui);
    {
        let mut s = slot.lock().unwrap_or_else(|e| e.into_inner());
        if s.query != q {
            s.query = q.to_owned();
            s.shelves = None;
            // A link is opened, not searched for.
            if link.is_none() {
                let (slot, query, hub, backend) = (slot.clone(), q.to_owned(), hub.clone(), app.backend.clone());
                app.backend.spawn(async move {
                    let found = hub.search_each(&query, SHELF_SONGS, SEARCH_WITHIN).await;
                    let views = found
                        .into_iter()
                        .map(|shelf| {
                            let view = match shelf.state {
                                ShelfState::Found(tracks) => View::Songs(tracks.iter().map(sources::track_from).collect(), 0),
                                ShelfState::Partial { found, missed } => View::Songs(found.iter().map(sources::track_from).collect(), missed),
                                ShelfState::Off => View::Off,
                                ShelfState::TimedOut => View::Slow,
                                ShelfState::Failed(e) => {
                                    log::debug!("sources: {} search failed: {}", shelf.source, e.code);
                                    View::Failed
                                }
                            };
                            (shelf.source, view)
                        })
                        .collect();
                    let mut s = slot.lock().unwrap_or_else(|e| e.into_inner());
                    if s.query == query {
                        s.shelves = Some(views);
                    }
                    drop(s);
                    backend.wake();
                });
            }
        }
    }
    let rows = Rows::new(app, now);
    let current = app.playing_song();
    let play = |t: &Track| if current.is(&t.id) { Action::TogglePlay } else { Action::Open(Target::Song(t.clone())) };
    if let Some(id) = link {
        heading(ui);
        let t = Track { id, title: q.to_owned(), ..Track::default() };
        let o = rows.opts(&app.liked, &t, None, false);
        if track_row(ui, &t, &o, &mut app.actions).clicked() {
            app.actions.push(play(&t));
        }
        return;
    }
    let s = slot.lock().unwrap_or_else(|e| e.into_inner());
    let Some(shelves) = &s.shelves else {
        // Until the first answer: a quiet line, not a heading with nothing under it.
        ui.add_space(26.0);
        ui.horizontal(|ui| {
            widgets::loader(ui);
            ui.label(RichText::new(tr!("sources-searching")).font(theme::regular(13.0)).color(theme::text_dim()));
        });
        return;
    };
    if shelves.iter().all(|(_, view)| matches!(view, View::Off)) {
        return;
    }
    let found = shelves.iter().any(|(_, view)| matches!(view, View::Songs(songs, _) if !songs.is_empty()));
    let mut late: Vec<String> = shelves.iter().filter(|(_, view)| matches!(view, View::Slow | View::Failed)).map(|(name, _)| tr!("sources-search-late", source = sources::label(name))).collect();
    late.extend(shelves.iter().filter_map(|(name, view)| match view {
        View::Songs(_, missed) if *missed > 0 => Some(tr!("sources-search-partial", source = sources::label(name), count = *missed)),
        _ => None,
    }));
    if !found && late.is_empty() {
        return;
    }
    heading(ui);
    let acts = &mut app.actions;
    let liked = &app.liked;
    for (name, view) in shelves {
        let View::Songs(songs, _) = view else { continue };
        let songs: Vec<&Track> = songs.iter().filter(|t| rows.shows(t)).collect();
        if songs.is_empty() {
            continue;
        }
        ui.add_space(14.0);
        ui.label(RichText::new(sources::label(name)).font(theme::semibold(14.0)).color(theme::text_dim()));
        ui.add_space(6.0);
        for (i, t) in songs.into_iter().enumerate() {
            ui.push_id((*name, i), |ui| {
                let o = rows.opts(liked, t, None, true);
                if track_row(ui, t, &o, acts).clicked() {
                    acts.push(play(t));
                }
            });
        }
    }
    for line in late {
        ui.add_space(8.0);
        ui.label(RichText::new(line).font(theme::regular(12.5)).color(theme::text_dim()));
    }
}

fn heading(ui: &mut Ui) {
    ui.add_space(26.0);
    ui.label(RichText::new(tr!("sources-shelf")).font(theme::bold(24.0)));
}

fn slot(ui: &Ui) -> Arc<Mutex<Slot>> {
    let id = egui::Id::unique("sources-shelf-slot");
    ui.data_mut(|d| d.get_temp_mut_or_insert_with(id, || Arc::new(Mutex::new(Slot::default()))).clone())
}

// ------------------------------------------------------------------ Settings

/// What is typed in the forms, kept between frames.
#[derive(Clone, Default)]
struct Draft {
    loaded: bool,
    subsonic_url: String,
    subsonic_user: String,
    subsonic_password: String,
    jellyfin_url: String,
    jellyfin_user_id: String,
    jellyfin_token: String,
    jamendo: String,
}

impl Draft {
    fn load(&mut self, s: &Settings) {
        *self = Self {
            loaded: true,
            subsonic_url: s.subsonic_url.clone(),
            subsonic_user: s.subsonic_user.clone(),
            subsonic_password: String::new(),
            jellyfin_url: s.jellyfin_url.clone(),
            jellyfin_user_id: s.jellyfin_user_id.clone(),
            jellyfin_token: String::new(),
            jamendo: s.jamendo_client_id.clone(),
        };
    }
}

fn why_text(why: &Why) -> String {
    match why {
        Why::Off => tr!("sources-why-off").to_owned(),
        Why::Proxy => tr!("sources-why-proxy").to_owned(),
        Why::NoFolders => tr!("sources-why-folders").to_owned(),
        Why::NoServer => tr!("sources-why-server").to_owned(),
        Why::NoClientId => tr!("sources-why-client-id").to_owned(),
        Why::NoYtDlp => tr!("sources-why-ytdlp").to_owned(),
        Why::Other(reason) => reason.clone(),
    }
}

fn about(name: &str) -> &'static str {
    match name {
        sources::LOCAL => tr!("sources-about-local"),
        sources::SUBSONIC => tr!("sources-about-subsonic"),
        sources::JELLYFIN => tr!("sources-about-jellyfin"),
        sources::AUDIUS => tr!("sources-about-audius"),
        sources::JAMENDO => tr!("sources-about-jamendo"),
        sources::ARCHIVE => tr!("sources-about-archive"),
        sources::CCMIXTER => tr!("sources-about-ccmixter"),
        sources::SOUNDCLOUD => tr!("sources-about-soundcloud"),
        sources::PODCAST => tr!("sources-about-podcast"),
        sources::RADIO => tr!("sources-about-radio"),
        BANDCAMP => tr!("sources-about-bandcamp"),
        _ => tr!("sources-about-links"),
    }
}

/// Settings › Connections: each source, whether it is ready and why not, and what it takes.
pub(super) fn settings_section(app: &mut App, ui: &mut Ui) {
    let Some(hub) = sources::hub() else { return };
    let settings = hub.settings();
    let draft = {
        let id = egui::Id::unique("sources-draft");
        ui.data_mut(|d| d.get_temp_mut_or_insert_with(id, || Arc::new(Mutex::new(Draft::default()))).clone())
    };
    let mut typed = draft.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if !typed.loaded {
        typed.load(&settings);
    }
    let mut failed: Option<String> = None;
    let mut apply = |settings: Settings, edit: SecretsEdit| {
        if let Err(e) = hub.apply(settings, edit) {
            failed = Some(format!("{e:#}"));
        }
    };
    let ctx = ui.ctx().clone();
    pages::settings_section(ui, tr!("sources-title"), None, Some(tr!("sources-note")), |ui| {
        let (statuses, scans) = (hub.statuses(), hub.scans());
        let (has_password, has_token) = hub.has_secrets();
        for (i, status) in statuses.iter().enumerate() {
            let name = status.name;
            if i > 0 {
                divider(ui);
            }
            let state = match &status.why {
                None => tr!("sources-ready").to_owned(),
                Some(why) => tr!("sources-not-ready", reason = why_text(why)),
            };
            let label = sources::label(name);
            setting_row(ui, label, Some(&format!("{}\n{state}", about(name))), |ui| {
                let mut on = settings.is_on(name);
                if toggle(ui, &mut on, label).changed() {
                    let mut next = settings.clone();
                    if on {
                        next.off.remove(name);
                    } else {
                        next.off.insert(name.to_owned());
                    }
                    apply(next, SecretsEdit::default());
                }
            });
            match name {
                LOCAL => folders(ui, &settings, &scans, &hub, &ctx),
                SUBSONIC => {
                    if filter_show(ui, &format!("{label} {}", tr!("sources-server-address"))) {
                        ui.add_space(4.0);
                        super::text_field(ui, tr!("sources-server-address"), &mut typed.subsonic_url, false, "https://music.example.com");
                        ui.add_space(8.0);
                        super::text_field(ui, tr!("sources-server-user"), &mut typed.subsonic_user, false, "");
                        ui.add_space(8.0);
                        secret_field(ui, tr!("sources-server-password"), &mut typed.subsonic_password, has_password);
                        ui.add_space(10.0);
                        let dirty = typed.subsonic_url.trim() != settings.subsonic_url || typed.subsonic_user.trim() != settings.subsonic_user || !typed.subsonic_password.is_empty();
                        let mut clear = false;
                        let mut save = false;
                        ui.horizontal(|ui| {
                            save = pill(ui, if dirty { tr!("settings-save") } else { tr!("settings-saved") }, None, dirty).clicked() && dirty;
                            if !settings.subsonic_url.is_empty() || has_password {
                                clear = pill(ui, tr!("sources-forget"), None, false).clicked();
                            }
                        });
                        ui.add_space(12.0);
                        if save {
                            let mut next = settings.clone();
                            (next.subsonic_url, next.subsonic_user) = (typed.subsonic_url.clone(), typed.subsonic_user.clone());
                            let password = (!typed.subsonic_password.is_empty()).then(|| typed.subsonic_password.clone());
                            typed.subsonic_password.clear();
                            apply(next, SecretsEdit { subsonic_password: password, ..SecretsEdit::default() });
                        }
                        if clear {
                            let mut next = settings.clone();
                            (next.subsonic_url, next.subsonic_user) = (String::new(), String::new());
                            (typed.subsonic_url, typed.subsonic_user, typed.subsonic_password) = (String::new(), String::new(), String::new());
                            apply(next, SecretsEdit { subsonic_password: Some(String::new()), ..SecretsEdit::default() });
                        }
                    }
                }
                JELLYFIN => {
                    if filter_show(ui, &format!("{label} {}", tr!("sources-server-address"))) {
                        ui.add_space(4.0);
                        super::text_field(ui, tr!("sources-server-address"), &mut typed.jellyfin_url, false, "https://jellyfin.example.com");
                        ui.add_space(8.0);
                        secret_field(ui, tr!("sources-server-token"), &mut typed.jellyfin_token, has_token);
                        ui.add_space(8.0);
                        super::text_field(ui, tr!("sources-jellyfin-user"), &mut typed.jellyfin_user_id, false, "");
                        ui.add_space(10.0);
                        let dirty = typed.jellyfin_url.trim() != settings.jellyfin_url || typed.jellyfin_user_id.trim() != settings.jellyfin_user_id || !typed.jellyfin_token.is_empty();
                        let mut clear = false;
                        let mut save = false;
                        ui.horizontal(|ui| {
                            save = pill(ui, if dirty { tr!("settings-save") } else { tr!("settings-saved") }, None, dirty).clicked() && dirty;
                            if !settings.jellyfin_url.is_empty() || has_token {
                                clear = pill(ui, tr!("sources-forget"), None, false).clicked();
                            }
                        });
                        ui.add_space(12.0);
                        if save {
                            let mut next = settings.clone();
                            (next.jellyfin_url, next.jellyfin_user_id) = (typed.jellyfin_url.clone(), typed.jellyfin_user_id.clone());
                            let token = (!typed.jellyfin_token.is_empty()).then(|| typed.jellyfin_token.clone());
                            typed.jellyfin_token.clear();
                            apply(next, SecretsEdit { jellyfin_token: token, ..SecretsEdit::default() });
                        }
                        if clear {
                            let mut next = settings.clone();
                            (next.jellyfin_url, next.jellyfin_user_id) = (String::new(), String::new());
                            (typed.jellyfin_url, typed.jellyfin_user_id, typed.jellyfin_token) = (String::new(), String::new(), String::new());
                            apply(next, SecretsEdit { jellyfin_token: Some(String::new()), ..SecretsEdit::default() });
                        }
                    }
                }
                JAMENDO if filter_show(ui, &format!("{label} {}", tr!("sources-jamendo-id"))) => {
                    ui.add_space(4.0);
                    super::text_field(ui, tr!("sources-jamendo-id"), &mut typed.jamendo, false, "");
                    ui.add_space(10.0);
                    let dirty = typed.jamendo.trim() != settings.jamendo_client_id;
                    if pill(ui, if dirty { tr!("settings-save") } else { tr!("settings-saved") }, None, dirty).clicked() && dirty {
                        let mut next = settings.clone();
                        next.jamendo_client_id = typed.jamendo.clone();
                        apply(next, SecretsEdit::default());
                    }
                    ui.add_space(12.0);
                }
                _ => {}
            }
        }
    });
    *draft.lock().unwrap_or_else(|e| e.into_inner()) = typed;
    if let Some(e) = failed {
        app.toast(tr!("sources-save-failed", error = e));
    }
}

/// The music folders: each with how its scan went, and Add folder.
fn folders(ui: &mut Ui, settings: &Settings, scans: &std::collections::BTreeMap<String, Scan>, hub: &Arc<Hub>, ctx: &egui::Context) {
    for folder in &settings.folders {
        divider(ui);
        let state = match scans.get(folder) {
            Some(Scan::Running) => tr!("sources-folder-scanning").to_owned(),
            Some(Scan::Done(n)) => tr!("sources-folder-songs", count = *n as u64),
            Some(Scan::Failed(_)) => tr!("sources-folder-failed").to_owned(),
            None => String::new(),
        };
        setting_row(ui, folder, Some(&state).filter(|s| !s.is_empty()).map(String::as_str), |ui| {
            if pill(ui, tr!("sources-remove"), None, false).clicked() {
                let mut next = settings.clone();
                next.folders.retain(|f| f != folder);
                if let Err(e) = hub.apply(next, SecretsEdit::default()) {
                    log::warn!("sources: settings not saved: {e:#}");
                }
            }
        });
    }
    divider(ui);
    setting_row(ui, tr!("sources-add-folder"), Some(tr!("sources-add-folder-desc")), |ui| {
        if pill(ui, tr!("sources-choose"), None, false).clicked() {
            let (hub, ctx) = (hub.clone(), ctx.clone());
            std::thread::spawn(move || {
                if let Some(dir) = super::picking(|| rfd::FileDialog::new().set_title(tr!("sources-add-folder")).pick_folder()) {
                    let mut next = hub.settings();
                    next.folders.push(dir.display().to_string());
                    if let Err(e) = hub.apply(next, SecretsEdit::default()) {
                        log::warn!("sources: settings not saved: {e:#}");
                    }
                    ctx.request_repaint();
                }
            });
        }
    });
}

/// A text field whose text is hidden. Empty, it says whether one is saved.
fn secret_field(ui: &mut Ui, label: &str, text: &mut String, saved: bool) -> egui::Response {
    use egui::{Sense, vec2};
    ui.label(RichText::new(label).font(theme::semibold(13.0)).color(theme::text_dim()));
    ui.add_space(4.0);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 42.0), Sense::hover());
    let bg = ui.painter().add(egui::Shape::Noop);
    let inner = rect.shrink2(vec2(14.0, 4.0));
    let hint = if saved { tr!("sources-secret-saved") } else { "" };
    let resp = ui.put(
        inner,
        egui::TextEdit::singleline(text).password(true).align(egui::Align2::LEFT_CENTER).hint_text(RichText::new(hint).color(theme::text_faint())).font(theme::regular(14.0)).frame(egui::Frame::NONE).desired_width(inner.width()),
    );
    let focus = theme::anim_bool(ui.ctx(), resp.id.with("focus"), resp.has_focus(), 0.15);
    ui.painter().set(
        bg,
        egui::Shape::Vec(vec![
            egui::Shape::rect_filled(rect, theme::corner(10.0), theme::glass(0.08 + 0.03 * focus)),
            egui::Shape::rect_stroke(rect, theme::corner(10.0), egui::Stroke::new(1.0, theme::glass(0.06 + 0.18 * focus)), egui::StrokeKind::Inside),
        ]),
    );
    resp
}
