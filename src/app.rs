use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText, Ui};

use crate::guard;
use crate::model::{self, CENTER_SHAPES, Crosshair, MELEE_LOOKS, RETICLE_SHAPES, SIGHT_SHAPES};
use crate::preview::{self, Params};
use crate::site;
use crate::store::{self, Backup};

const ACCENT: Color32 = Color32::from_rgb(0xFF, 0x5A, 0x36);
const OK: Color32 = Color32::from_rgb(0x3D, 0xBE, 0x7A);
const WARN: Color32 = Color32::from_rgb(0xE3, 0xA9, 0x2B);
const POLL: Duration = Duration::from_secs(2);
const ARM_FOR: Duration = Duration::from_secs(5);

#[derive(PartialEq, Clone, Copy)]
enum View {
    Crosshair,
    Scope,
}

/// What the preview should show while a setting is being edited, so a change is never made out of sight.
#[derive(PartialEq, Clone, Copy, Debug)]
enum Focus {
    Crosshair,
    Melee,
    Scope,
}

impl Focus {
    fn of_key(key: &str) -> Focus {
        if key.starts_with("GameplayOption.Sights.") {
            Focus::Scope
        } else if key.starts_with("GameplayOption.Crosshair.Melee") {
            Focus::Melee
        } else {
            Focus::Crosshair
        }
    }
}

enum Tone {
    Info,
    Good,
    Bad,
}

/// The crosshair being edited replaces by something else (a preset, the game's, an import…).
struct Replace {
    cur: Crosshair,
    /// What "unchanged" means afterwards: set for things that exist on their own (a preset, the game's file),
    /// left alone for imports and defaults, which stay unsaved until saved.
    baseline: Option<Crosshair>,
    /// "the preset 'X'": shown when unsaved changes are about to be replaced.
    what: String,
    message: String,
    tone: Tone,
    /// Came from the import box (it is cleared once the import really happens).
    from_import: bool,
}

/// An action waiting for the user to decide what happens to their unsaved changes.
enum Pending {
    Replace(Replace),
    Quit,
}

/// Unsaved changes: the crosshair differs from what was last loaded or saved.
fn is_dirty(cur: &Crosshair, baseline: &Crosshair) -> bool {
    cur.name != baseline.name || cur.values != baseline.values
}

/// Where a background download leaves its answer.
type FetchSlot = Arc<Mutex<Option<Result<Crosshair, String>>>>;

pub struct App {
    cur: Crosshair,
    /// The crosshair as last loaded from the game or a preset, or saved or applied: "no unsaved changes".
    baseline: Crosshair,
    pending: Option<Pending>,
    shown_dirty: bool,
    quit_ok: bool,
    presets: Vec<Crosshair>,
    backups: Vec<Backup>,
    save_path: PathBuf,
    game: Option<String>,
    game_shared: Arc<Mutex<Option<String>>>,
    view: View,
    backdrop: usize,
    zoom: f32,
    spread: f32,
    animate: bool,
    melee: bool,
    status: (String, Tone),
    armed: Option<Instant>,
    import_text: String,
    show_import: bool,
    /// An import-by-link that is downloading on its own thread; the answer lands here.
    fetch: Option<FetchSlot>,
}

pub fn setup_style(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = Color32::from_rgb(0x17, 0x19, 0x1e);
    v.window_fill = Color32::from_rgb(0x1d, 0x20, 0x26);
    v.extreme_bg_color = Color32::from_rgb(0x11, 0x13, 0x17);
    v.selection.bg_fill = ACCENT.gamma_multiply(0.75);
    v.hyperlink_color = ACCENT;
    ctx.set_visuals(v);
    ctx.global_style_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 7.0);
        s.spacing.button_padding = egui::vec2(12.0, 6.0);
        s.spacing.slider_width = 150.0;
        for (_, f) in s.text_styles.iter_mut() {
            f.size *= 1.08;
        }
    });
}

/// Polls the process list on its own thread; requests a repaint only when the answer changes.
fn watch_game(ctx: &egui::Context) -> Arc<Mutex<Option<String>>> {
    let shared = Arc::new(Mutex::new(guard::running_game()));
    let (s, ctx) = (shared.clone(), ctx.clone());
    std::thread::spawn(move || {
        let mut last = s.lock().ok().and_then(|g| g.clone());
        loop {
            std::thread::sleep(POLL);
            let now = guard::running_game();
            if now != last {
                if let Ok(mut g) = s.lock() {
                    *g = now.clone();
                }
                last = now;
                ctx.request_repaint();
            }
        }
    });
    shared
}

impl App {
    pub fn new(ctx: &egui::Context) -> App {
        let save_path = store::save_path();
        let game_shared = watch_game(ctx);
        let (cur, status) = match store::read_current(&save_path) {
            Ok(c) => (
                c,
                (
                    "Loaded your current in-game crosshair.".to_string(),
                    Tone::Info,
                ),
            ),
            Err(e) => (Crosshair::defaults(), (e, Tone::Bad)),
        };
        App {
            baseline: cur.clone(),
            cur,
            pending: None,
            shown_dirty: false,
            quit_ok: false,
            presets: store::list_presets(),
            backups: store::list_backups(),
            save_path,
            game: game_shared.lock().ok().and_then(|g| g.clone()),
            game_shared,
            view: if std::env::var("FC_VIEW").as_deref() == Ok("scope") {
                View::Scope
            } else {
                View::Crosshair
            },
            backdrop: std::env::var("FC_BACKDROP")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0)
                .min(preview::BACKDROPS.len() - 1),
            zoom: 3.0,
            spread: 8.0,
            animate: false,
            melee: std::env::var("FC_MELEE").is_ok(),
            status,
            armed: None,
            import_text: String::new(),
            show_import: false,
            fetch: None,
        }
    }

    fn dirty(&self) -> bool {
        is_dirty(&self.cur, &self.baseline)
    }

    /// Swaps the crosshair being edited, asking first when that would throw away unsaved changes.
    fn replace_with(&mut self, r: Replace) {
        if self.dirty() {
            self.pending = Some(Pending::Replace(r));
        } else {
            self.commit(r);
        }
    }

    fn commit(&mut self, r: Replace) {
        self.cur = r.cur;
        if let Some(b) = r.baseline {
            self.baseline = b;
        }
        if r.from_import {
            self.import_text.clear();
            self.show_import = false;
        }
        if !r.message.is_empty() {
            self.say(r.tone, r.message);
        }
    }

    /// Applies the answer of a finished download, if there is one.
    fn poll_fetch(&mut self) {
        let Some(slot) = &self.fetch else { return };
        let done = slot.lock().ok().and_then(|mut r| r.take());
        if let Some(result) = done {
            self.fetch = None;
            match result {
                Ok(c) => self.replace_with(Replace {
                    message: format!("Imported '{}'. Save it to keep it.", c.name),
                    cur: c,
                    baseline: None,
                    what: "the downloaded crosshair".into(),
                    tone: Tone::Good,
                    from_import: true,
                }),
                Err(e) => self.say(Tone::Bad, e),
            }
        }
    }

    /// Starts downloading a crosshair from the site without freezing the window.
    fn start_fetch(&mut self, ctx: &egui::Context, id: String) {
        let slot = Arc::new(Mutex::new(None));
        self.fetch = Some(slot.clone());
        self.say(Tone::Info, "Downloading from the site…");
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = site::fetch(&id);
            if let Ok(mut r) = slot.lock() {
                *r = Some(result);
            }
            ctx.request_repaint();
        });
    }

    fn say(&mut self, tone: Tone, msg: impl Into<String>) {
        self.status = (msg.into(), tone);
    }

    /// The background watcher wakes the UI only when the game starts or stops, so an idle window costs nothing.
    fn sync_game(&mut self) {
        if let Ok(g) = self.game_shared.lock() {
            self.game = g.clone();
        }
    }

    // ── actions ─────────────────────────────────────────────────────────────

    fn load_from_game(&mut self) {
        match store::read_current(&self.save_path) {
            Ok(c) => self.replace_with(Replace {
                baseline: Some(c.clone()),
                cur: c,
                what: "your current in-game crosshair".into(),
                message: "Loaded your current in-game crosshair.".into(),
                tone: Tone::Info,
                from_import: false,
            }),
            Err(e) => self.say(Tone::Bad, e),
        }
    }

    fn save_preset(&mut self) {
        let name = self.cur.name.trim().to_string();
        if name.is_empty() || name == "Current in game" {
            self.say(Tone::Bad, "Give the preset a name first.");
            return;
        }
        self.cur.name = name.clone();
        match store::save_preset(&self.cur) {
            Ok(()) => {
                self.presets = store::list_presets();
                self.baseline = self.cur.clone();
                self.say(Tone::Good, format!("Saved '{name}'."));
            }
            Err(e) => self.say(Tone::Bad, format!("Couldn't save: {e}")),
        }
    }

    fn apply(&mut self) {
        match store::apply(&self.save_path, &self.cur) {
            Ok(a) => {
                self.backups = store::list_backups();
                self.baseline = self.cur.clone(); // what is in the game now: nothing left to apply
                let n = a.changed;
                let bk = a
                    .backup
                    .file_name()
                    .map(|f| f.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.say(
                    Tone::Good,
                    format!(
                        "Applied: {n} setting{} changed. Backup: {bk}. Start the game to see it.",
                        if n == 1 { "" } else { "s" }
                    ),
                );
            }
            Err(e) => self.say(Tone::Bad, e),
        }
    }

    fn restore(&mut self, path: PathBuf) {
        match store::restore(&self.save_path, &path) {
            Ok(()) => self.say(Tone::Good, "Restored that backup."),
            Err(e) => self.say(Tone::Bad, e),
        }
    }

    // ── panels ──────────────────────────────────────────────────────────────

    fn top_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            crate::logo::paint(ui, 24.0);
            ui.label(RichText::new("Finals Crosshair").size(19.0).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (text, col) = match &self.game {
                    None => ("Game closed".to_string(), OK),
                    Some(n) => (format!("Game running ({n})"), WARN),
                };
                ui.label(RichText::new(text).color(col).strong());
                let (dot, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                ui.painter().circle_filled(dot.center(), 5.0, col);
            });
        });
    }

    fn presets_panel(&mut self, ui: &mut Ui) {
        egui::ScrollArea::vertical()
            .id_salt("left")
            .auto_shrink([false, false])
            .show(ui, |ui| self.presets_contents(ui));
    }

    fn presets_contents(&mut self, ui: &mut Ui) {
        ui.add_space(4.0);
        ui.label(RichText::new("Presets").strong().size(15.0));
        ui.horizontal_wrapped(|ui| {
            if ui
                .button("From game")
                .on_hover_text("Read the crosshair you currently have in the game")
                .clicked()
            {
                self.load_from_game();
            }
            if ui.button("Defaults").clicked() {
                let mut c = Crosshair::defaults();
                c.name = self.cur.name.clone();
                self.replace_with(Replace {
                    cur: c,
                    baseline: None,
                    what: "the game's defaults".into(),
                    message: String::new(),
                    tone: Tone::Info,
                    from_import: false,
                });
            }
        });
        ui.separator();
        let mut pick = None;
        let mut delete = None;
        let dirty = self.dirty();
        egui::ScrollArea::vertical()
            .id_salt("presets")
            .max_height(190.0)
            .show(ui, |ui| {
                if self.presets.is_empty() {
                    ui.label(
                        RichText::new(
                            "No saved presets yet. Name the current crosshair below and save it.",
                        )
                        .weak(),
                    );
                }
                for (i, p) in self.presets.iter().enumerate() {
                    ui.horizontal(|ui| {
                        let on = self.cur.name == p.name;
                        let label = if on && dirty {
                            format!("{} ●", p.name)
                        } else {
                            p.name.clone()
                        };
                        if ui.selectable_label(on, label).clicked() {
                            pick = Some(i);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .small_button("×")
                                .on_hover_text("Delete this preset")
                                .clicked()
                            {
                                delete = Some(i);
                            }
                        });
                    });
                }
            });
        if let Some(i) = pick {
            let c = self.presets[i].clone();
            self.replace_with(Replace {
                what: format!("the preset '{}'", c.name),
                baseline: Some(c.clone()),
                cur: c,
                message: String::new(),
                tone: Tone::Info,
                from_import: false,
            });
        }
        if let Some(i) = delete {
            store::delete_preset(&self.presets[i].name);
            self.presets = store::list_presets();
        }
        ui.separator();
        ui.horizontal(|ui| {
            ui.label("Name");
            if dirty {
                ui.label(RichText::new("● Unsaved changes").color(WARN).small())
                    .on_hover_text("This crosshair differs from the preset or game file it was loaded from");
            }
        });
        ui.add(egui::TextEdit::singleline(&mut self.cur.name).desired_width(f32::INFINITY));
        ui.horizontal_wrapped(|ui| {
            if ui.button("Save preset").clicked() {
                self.save_preset();
            }
            if ui
                .button("Copy code")
                .on_hover_text("Copy this crosshair as text to share")
                .clicked()
            {
                ui.ctx().copy_text(self.cur.to_short_code());
                self.say(Tone::Info, "Copied. Paste it to a friend or into Import.");
            }
        });
        if ui
            .button(if self.show_import {
                "Hide import"
            } else {
                "Import code…"
            })
            .clicked()
        {
            self.show_import = !self.show_import;
        }
        if self.show_import {
            // The buttons come first: however much text is pasted below, they stay in reach.
            let idle = self.fetch.is_none();
            let mut do_import = false;
            ui.horizontal(|ui| {
                do_import = ui.add_enabled(idle, egui::Button::new("Import")).clicked();
                if ui.button("Clear").clicked() {
                    self.import_text.clear();
                }
                if self.import_text.len() > 200 {
                    ui.label(
                        RichText::new(format!("{} characters", self.import_text.len()))
                            .weak()
                            .small(),
                    );
                }
            });
            egui::ScrollArea::vertical()
                .id_salt("import")
                .max_height(88.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut self.import_text)
                            .desired_rows(3)
                            .desired_width(f32::INFINITY)
                            .hint_text("Paste a crosshair code, or a link from the site"),
                    );
                });
            if do_import {
                if let Some(id) = site::parse_target(&self.import_text) {
                    self.start_fetch(ui.ctx(), id);
                } else {
                    match Crosshair::from_share_code(&self.import_text) {
                        Ok(c) => self.replace_with(Replace {
                            message: format!("Imported '{}'. Save it to keep it.", c.name),
                            cur: c,
                            baseline: None,
                            what: "the imported crosshair".into(),
                            tone: Tone::Good,
                            from_import: true,
                        }),
                        Err(e) => self.say(Tone::Bad, e),
                    }
                }
            }
        }
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            if ui
                .button("Browse online")
                .on_hover_text("Open the crosshair site in your browser")
                .clicked()
            {
                site::open(&site::browse_url());
            }
            if ui
                .button("Publish online")
                .on_hover_text("Copy this crosshair's code and open the site's Publish page")
                .clicked()
            {
                ui.ctx().copy_text(self.cur.to_short_code());
                site::open(&site::publish_url());
                self.say(
                    Tone::Info,
                    "Copied your code. Paste it on the Publish page that just opened.",
                );
            }
        });
    }

    fn editor_panel(&mut self, ui: &mut Ui) {
        let before = self.cur.values.clone();
        let mut opened = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let c = &mut self.cur;
                if section(ui, "Center", true, |ui| {
                    piece(
                        ui,
                        c,
                        "GameplayOption.Crosshair.Center",
                        CENTER_SHAPES,
                        true,
                        false,
                    );
                }) {
                    opened = Some(Focus::Crosshair);
                }
                if section(ui, "Moving reticle (spreads when you shoot)", true, |ui| {
                    piece(
                        ui,
                        c,
                        "GameplayOption.Crosshair.DispersionReticle",
                        RETICLE_SHAPES,
                        false,
                        true,
                    );
                }) {
                    opened = Some(Focus::Crosshair);
                }
                if section(ui, "Fixed reticle", false, |ui| {
                    piece(
                        ui,
                        c,
                        "GameplayOption.Crosshair.StaticReticle",
                        RETICLE_SHAPES,
                        false,
                        true,
                    );
                    fslider(
                        ui,
                        c,
                        "GameplayOption.Crosshair.StaticReticle.InnerOffset",
                        "Gap from center",
                    );
                }) {
                    opened = Some(Focus::Crosshair);
                }
                if section(ui, "Melee", false, |ui| {
                    choice(
                        ui,
                        c,
                        "GameplayOption.Crosshair.MeleeLook",
                        "Melee crosshair",
                        MELEE_LOOKS,
                    );
                    piece(
                        ui,
                        c,
                        "GameplayOption.Crosshair.MeleeCenter",
                        CENTER_SHAPES,
                        true,
                        false,
                    );
                    flag(
                        ui,
                        c,
                        "GameplayOption.Crosshair.MeleeInWorldCrosshair",
                        "Show in the world",
                    );
                }) {
                    opened = Some(Focus::Melee);
                }
                if section(ui, "Scope sight", false, |ui| {
                    flag(
                        ui,
                        c,
                        "GameplayOption.Sights.Enabled",
                        "Use my sight settings",
                    );
                    choice(
                        ui,
                        c,
                        "GameplayOption.Sights.ReticleShape",
                        "Shape",
                        SIGHT_SHAPES,
                    );
                    fslider(ui, c, "GameplayOption.Sights.ReticleSize", "Size");
                    rgb(ui, c, "GameplayOption.Sights.Color", "Color");
                    let shape = c.choice("GameplayOption.Sights.ReticleShape");
                    for (k, label) in [
                        ("DotSize", "Dot size"),
                        ("Thickness", "Thickness"),
                        ("Length", "Length"),
                        ("Gap", "Gap"),
                        ("Width", "Width"),
                    ] {
                        let key = format!("GameplayOption.Sights.ReticleShape.{shape}.{k}");
                        if model::float_spec(&key).is_some() {
                            fslider(ui, c, &key, label);
                        }
                    }
                }) {
                    opened = Some(Focus::Scope);
                }
                section(ui, "Other", false, |ui| {
                    flag(
                        ui,
                        c,
                        "GameplayOption.Crosshair.InWorldCrosshair",
                        "Show the crosshair in the world",
                    );
                });
            });
        // Show the part being edited: opening a section or changing one of its settings moves the preview there.
        let edited = self
            .cur
            .values
            .iter()
            .filter(|(k, v)| before.get(*k) != Some(*v))
            .map(|(k, _)| Focus::of_key(k))
            .last();
        match edited.or(opened) {
            Some(Focus::Scope) => self.view = View::Scope,
            Some(Focus::Melee) => {
                self.view = View::Crosshair;
                self.melee = true;
            }
            Some(Focus::Crosshair) => {
                self.view = View::Crosshair;
                self.melee = false;
            }
            None => {}
        }
    }

    fn bottom_bar(&mut self, ui: &mut Ui) {
        if let Some(t) = self.armed {
            if t.elapsed() > ARM_FOR {
                self.armed = None;
            } else {
                ui.ctx().request_repaint_after(ARM_FOR - t.elapsed());
            }
        }
        ui.horizontal(|ui| {
            let (msg, tone) = &self.status;
            let col = match tone {
                Tone::Info => ui.visuals().weak_text_color(),
                Tone::Good => OK,
                Tone::Bad => Color32::from_rgb(0xF0, 0x6A, 0x5A),
            };
            ui.label(RichText::new(msg).color(col));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let can = self.game.is_none() && self.save_path.exists();
                let armed = self.armed.is_some();
                let label = if armed { "Click again to confirm" } else { "Apply to game" };
                let btn = egui::Button::new(RichText::new(label).strong().color(Color32::WHITE)).fill(if armed { WARN.gamma_multiply(0.8) } else { ACCENT });
                let r = ui.add_enabled(can, btn);
                let r = if self.game.is_some() {
                    r.on_disabled_hover_text("Close THE FINALS first. The game would overwrite the change.")
                } else {
                    r.on_hover_text("Writes this crosshair into the game's settings file. A backup is made first.")
                };
                if r.clicked() {
                    if armed {
                        self.armed = None;
                        self.apply();
                    } else {
                        self.armed = Some(Instant::now());
                    }
                }
                if !self.backups.is_empty() {
                    ui.menu_button("Restore backup", |ui| {
                        let mut chosen = None;
                        for b in self.backups.iter().take(12) {
                            if ui.add_enabled(self.game.is_none(), egui::Button::new(&b.label)).clicked() {
                                chosen = Some(b.path.clone());
                                ui.close();
                            }
                        }
                        if let Some(p) = chosen {
                            self.restore(p);
                        }
                    });
                }
            });
        });
    }

    fn preview_panel(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().slider_width = 70.0;
            ui.selectable_value(&mut self.view, View::Crosshair, "Crosshair");
            ui.selectable_value(&mut self.view, View::Scope, "Scope");
            ui.separator();
            ui.label("Backdrop");
            egui::ComboBox::from_id_salt("backdrop")
                .selected_text(preview::BACKDROPS[self.backdrop].0)
                .show_ui(ui, |ui| {
                    for (i, (n, _)) in preview::BACKDROPS.iter().enumerate() {
                        ui.selectable_value(&mut self.backdrop, i, *n);
                    }
                });
            ui.label("Zoom");
            ui.add(egui::Slider::new(&mut self.zoom, 1.0..=8.0).step_by(0.5));
            if self.view == View::Crosshair {
                ui.checkbox(&mut self.melee, "Melee");
                if !self.melee {
                    ui.checkbox(&mut self.animate, "Shoot")
                        .on_hover_text("Animate the spread of the moving reticle");
                    ui.add_enabled(
                        !self.animate,
                        egui::Slider::new(&mut self.spread, 0.0..=30.0).text("Spread"),
                    );
                }
            }
        });

        let (rect, _) = ui.allocate_exact_size(
            ui.available_size() - egui::vec2(0.0, 22.0),
            egui::Sense::hover(),
        );
        let p = ui.painter_at(rect);
        preview::draw_backdrop(&p, rect, self.backdrop);
        let at = rect.center();
        if self.view == View::Crosshair {
            let c = &self.cur;
            let on = |b: &str| c.flag(&format!("GameplayOption.Crosshair.{b}.Enabled"));
            let melee_shows = if c.choice("GameplayOption.Crosshair.MeleeLook") == "Same" {
                on("Center")
            } else {
                on("MeleeCenter")
            };
            let nothing = if self.melee {
                !melee_shows
            } else {
                !(on("Center") || on("StaticReticle") || on("DispersionReticle"))
            };
            if nothing {
                let msg = if self.melee {
                    "No melee crosshair: it is switched off in these settings"
                } else {
                    "No crosshair parts are switched on"
                };
                p.text(
                    at,
                    egui::Align2::CENTER_CENTER,
                    msg,
                    egui::FontId::proportional(15.0),
                    Color32::from_rgba_unmultiplied(120, 120, 120, 200),
                );
            }
        }
        match self.view {
            View::Crosshair => {
                let spread = if self.animate && !self.melee {
                    ui.ctx().request_repaint_after(Duration::from_millis(33));
                    let t = ui.input(|i| i.time) as f32;
                    2.0 + 22.0 * (0.5 + 0.5 * (t * 4.0).sin()).powf(2.0)
                } else {
                    self.spread
                };
                preview::draw_crosshair(
                    &p,
                    at,
                    &self.cur,
                    &Params {
                        scale: self.zoom,
                        spread,
                        melee: self.melee,
                    },
                );
            }
            View::Scope => {
                let radius = rect.height().min(rect.width()) * 0.42;
                preview::lens(&p, at, radius);
                preview::draw_sight(&p, at, &self.cur, self.zoom * 2.0);
                if !self.cur.flag("GameplayOption.Sights.Enabled") {
                    p.text(
                        at,
                        egui::Align2::CENTER_CENTER,
                        "Sight settings are off. Tick \"Use my sight settings\" to see them",
                        egui::FontId::proportional(15.0),
                        Color32::from_rgba_unmultiplied(200, 200, 200, 210),
                    );
                }
            }
        }
        ui.label(RichText::new("1× is roughly real size at 1080p. Exact in-game sizing isn't published, so treat the preview as a close guide.").weak().small());
    }
}

impl App {
    /// A star in the window title while there are unsaved changes.
    fn sync_title(&mut self, ctx: &egui::Context) {
        let d = self.dirty();
        if d != self.shown_dirty {
            self.shown_dirty = d;
            let title = if d { "Finals Crosshair *" } else { "Finals Crosshair" };
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.into()));
        }
        if ctx.input(|i| i.viewport().close_requested()) && d && !self.quit_ok && self.pending.is_none() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.pending = Some(Pending::Quit);
        }
    }

    /// "You have unsaved changes": keep editing, save first (when the crosshair has a name), or go ahead.
    fn pending_dialog(&mut self, ctx: &egui::Context) {
        let Some(p) = &self.pending else { return };
        let (question, go) = match p {
            Pending::Replace(r) => (format!("Replace your unsaved changes with {}?", r.what), "Discard changes"),
            Pending::Quit => ("Close with unsaved changes?".to_string(), "Close anyway"),
        };
        let name = self.cur.name.trim().to_string();
        let can_save = !name.is_empty() && name != "Current in game";
        // 0 = keep editing, 1 = save first then go ahead, 2 = go ahead
        let mut choice = None;
        egui::Window::new("Unsaved changes")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(question);
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Keep editing").clicked() {
                        choice = Some(0);
                    }
                    if can_save
                        && ui
                            .button(format!("Save '{name}' first"))
                            .on_hover_text("Save this crosshair as a preset, then carry on")
                            .clicked()
                    {
                        choice = Some(1);
                    }
                    if ui.button(RichText::new(go).color(WARN)).clicked() {
                        choice = Some(2);
                    }
                });
            });
        let Some(choice) = choice else { return };
        if choice == 0 {
            self.pending = None;
            return;
        }
        if choice == 1 {
            self.save_preset();
            if self.dirty() {
                self.pending = None; // saving failed: the status line says why, and nothing is lost
                return;
            }
        }
        match self.pending.take() {
            Some(Pending::Replace(r)) => self.commit(r),
            Some(Pending::Quit) => {
                self.quit_ok = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            None => {}
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.sync_game();
        self.poll_fetch();
        let ctx = ui.ctx().clone();
        self.sync_title(&ctx);
        egui::Panel::top("top").show(ui, |ui| self.top_bar(ui));
        egui::Panel::bottom("bottom").show(ui, |ui| self.bottom_bar(ui));
        egui::Panel::left("presets")
            .exact_size(244.0)
            .resizable(false)
            .show(ui, |ui| self.presets_panel(ui));
        egui::Panel::right("editor")
            .exact_size(336.0)
            .resizable(false)
            .show(ui, |ui| self.editor_panel(ui));
        egui::CentralPanel::default().show(ui, |ui| self.preview_panel(ui));
        self.pending_dialog(&ctx);
    }
}

// ── small editor widgets ────────────────────────────────────────────────────

/// A collapsing section; true when its header was clicked this frame.
fn section(ui: &mut Ui, title: &str, open: bool, body: impl FnOnce(&mut Ui)) -> bool {
    egui::CollapsingHeader::new(RichText::new(title).strong())
        .default_open(open)
        .show(ui, body)
        .header_response
        .clicked()
}

fn fslider(ui: &mut Ui, c: &mut Crosshair, key: &str, label: &str) {
    let Some((_, lo, hi)) = model::float_spec(key) else {
        return;
    };
    let mut v = c.float(key);
    let step = if hi - lo > 20.0 { 1.0 } else { 0.05 };
    if ui
        .add(egui::Slider::new(&mut v, lo..=hi).step_by(step).text(label))
        .changed()
    {
        c.set_float(key, v);
    }
}

fn flag(ui: &mut Ui, c: &mut Crosshair, key: &str, label: &str) {
    let mut b = c.flag(key);
    if ui.checkbox(&mut b, label).changed() {
        c.set_flag(key, b);
    }
}

fn rgb(ui: &mut Ui, c: &mut Crosshair, prefix: &str, label: &str) {
    ui.horizontal(|ui| {
        let mut v = c.rgb(prefix);
        if egui::color_picker::color_edit_button_srgb(ui, &mut v).changed() {
            c.set_rgb(prefix, v);
        }
        ui.label(label);
    });
}

fn choice(ui: &mut Ui, c: &mut Crosshair, key: &str, label: &str, options: &[&str]) {
    let cur = c.choice(key);
    ui.horizontal(|ui| {
        ui.label(label);
        egui::ComboBox::from_id_salt(key)
            .selected_text(cur.clone())
            .show_ui(ui, |ui| {
                for o in options {
                    if ui.selectable_label(cur == *o, *o).clicked() {
                        c.set_choice(key, o);
                    }
                }
            });
    });
}

/// One crosshair element: on/off, shape, size, color, opacity and its outline.
fn piece(ui: &mut Ui, c: &mut Crosshair, base: &str, shapes: &[&str], radius: bool, bar: bool) {
    let k = |s: &str| format!("{base}.{s}");
    flag(ui, c, &k("Enabled"), "On");
    choice(ui, c, &k("Shape"), "Shape", shapes);
    if radius {
        fslider(ui, c, &k("Radius"), "Radius");
    }
    if bar {
        fslider(ui, c, &k("Length"), "Length");
        fslider(ui, c, &k("Thickness"), "Thickness");
    }
    rgb(ui, c, &k("Color"), "Color");
    fslider(ui, c, &k("Opacity"), "Opacity");
    ui.collapsing("Outline", |ui| {
        rgb(ui, c, &k("Outline.Color"), "Color");
        fslider(ui, c, &k("Outline.Opacity"), "Opacity");
        fslider(ui, c, &k("Outline.Thickness"), "Thickness");
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsaved_changes_are_noticed_and_undone_by_putting_the_value_back() {
        let base = Crosshair::defaults();
        let mut c = base.clone();
        assert!(!is_dirty(&c, &base));
        c.set_float("GameplayOption.Crosshair.Center.Radius", 7.0);
        assert!(is_dirty(&c, &base));
        c.set_float("GameplayOption.Crosshair.Center.Radius", base.float("GameplayOption.Crosshair.Center.Radius"));
        assert!(!is_dirty(&c, &base), "back to the original value is not a change");
        c.name = "Renamed".into();
        assert!(is_dirty(&c, &base), "a new name is unsaved too");
    }

    fn replacement(c: Crosshair, baseline: bool) -> Replace {
        Replace {
            baseline: baseline.then(|| c.clone()),
            cur: c,
            what: "something".into(),
            message: "Done.".into(),
            tone: Tone::Info,
            from_import: false,
        }
    }

    #[test]
    fn replacing_unsaved_work_waits_for_an_answer() {
        let mut app = App::new(&egui::Context::default());
        let mut preset = Crosshair::defaults();
        preset.name = "Preset".into();
        app.cur = Crosshair::defaults();
        app.baseline = app.cur.clone();

        // nothing edited: the swap happens straight away and becomes the new "unchanged"
        app.replace_with(replacement(preset.clone(), true));
        assert!(app.pending.is_none() && app.cur.name == "Preset" && !app.dirty());

        // an edit makes it dirty; a swap now is held back and the edit survives
        app.cur.set_float("GameplayOption.Crosshair.Center.Radius", 9.0);
        assert!(app.dirty());
        let mut other = Crosshair::defaults();
        other.name = "Other".into();
        app.replace_with(replacement(other.clone(), true));
        assert!(matches!(app.pending, Some(Pending::Replace(_))));
        assert_eq!(app.cur.float("GameplayOption.Crosshair.Center.Radius"), 9.0);
        assert_eq!(app.cur.name, "Preset");

        // going ahead replaces it; the new crosshair is then clean
        if let Some(Pending::Replace(r)) = app.pending.take() {
            app.commit(r);
        }
        assert_eq!(app.cur.name, "Other");
        assert!(!app.dirty());

        // an import has no stored copy: it stays "unsaved" until saved
        let mut imported = Crosshair::defaults();
        imported.name = "Imported".into();
        app.replace_with(replacement(imported, false));
        assert!(app.dirty());
    }

    #[test]
    fn preview_follows_the_edited_setting() {
        assert_eq!(Focus::of_key("GameplayOption.Sights.ReticleSize"), Focus::Scope);
        assert_eq!(
            Focus::of_key("GameplayOption.Sights.ReticleShape.Circle.Gap"),
            Focus::Scope
        );
        assert_eq!(Focus::of_key("GameplayOption.Crosshair.MeleeLook"), Focus::Melee);
        assert_eq!(
            Focus::of_key("GameplayOption.Crosshair.MeleeCenter.Radius"),
            Focus::Melee
        );
        assert_eq!(
            Focus::of_key("GameplayOption.Crosshair.MeleeInWorldCrosshair"),
            Focus::Melee
        );
        assert_eq!(
            Focus::of_key("GameplayOption.Crosshair.Center.Radius"),
            Focus::Crosshair
        );
        assert_eq!(
            Focus::of_key("GameplayOption.Crosshair.InWorldCrosshair"),
            Focus::Crosshair
        );
    }
}
