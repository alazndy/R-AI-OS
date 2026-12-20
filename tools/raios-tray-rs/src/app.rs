//! The window: projects on the left, tasks / handoffs / memory on the right.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};
use raios_contracts::{TaskNodeDto, TaskState};

use crate::data::{
    self, build_tree, clean_title, display_name, group_by_plan, is_cancellable, is_next_handoff,
    is_startable, iter_tasks, needs_attention, open_handoffs, project_rows, stale_memory,
    state_label, Handoff, Node, Snapshot, AGENTS, STALE_MEMORY_DAYS,
};
use crate::start;

const REFRESH_EVERY: Duration = Duration::from_secs(15);
const GREEN: Color32 = Color32::from_rgb(0x16, 0xa3, 0x4a);
const BLUE: Color32 = Color32::from_rgb(0x3b, 0x82, 0xf6);
const ORANGE: Color32 = Color32::from_rgb(0xd9, 0x77, 0x06);
const RED: Color32 = Color32::from_rgb(0xdc, 0x26, 0x26);
const ACCENT: Color32 = Color32::from_rgb(0x7c, 0x8c, 0xff);
const BLACK: Color32 = Color32::BLACK;
const GRAY: Color32 = Color32::from_rgb(0x9c, 0xa3, 0xaf);

pub fn run() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([900.0, 560.0])
            .with_title("raios"),
        ..Default::default()
    };
    eframe::run_native(
        "raios",
        options,
        Box::new(|cc| Ok(Box::new(PanelApp::new(cc.egui_ctx.clone())))),
    )
}

/// Parent process id from `/proc/self/stat` (field 4, after the `(name)` that may hold spaces).
fn parent_pid() -> Option<u32> {
    ppid_of(&std::fs::read_to_string("/proc/self/stat").ok()?)
}

fn ppid_of(stat: &str) -> Option<u32> {
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

enum Event {
    Snapshot(Snapshot),
    Started(Result<String, String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Tasks,
    Handoffs,
    Memory,
}

/// Something that starts or cancels work; nothing runs until the user confirms it.
enum Action {
    StartTask {
        task: TaskNodeDto,
        agent: &'static str,
        worktree: bool,
    },
    CancelTask(TaskNodeDto),
    StartHandoff {
        handoff: Handoff,
        agent: &'static str,
    },
    CancelHandoff(Handoff),
}

impl Action {
    /// Window title, question, the line naming the target, and the confirm button.
    fn describe(&self) -> (&'static str, String, String, &'static str) {
        match self {
            Self::StartTask { task, agent, .. } => (
                "Görevi başlat",
                format!("{agent} ile başlatılsın mı?"),
                clean_title(&task.title),
                "Başlat",
            ),
            Self::CancelTask(task) => (
                "Görevi iptal et",
                "Görev iptal edilsin mi?".into(),
                clean_title(&task.title),
                "İptal et",
            ),
            Self::StartHandoff { handoff, agent } => (
                "Handoff'u başlat",
                format!("{agent} bu handoff için başlatılsın mı?"),
                handoff.message.clone(),
                "Başlat",
            ),
            Self::CancelHandoff(handoff) => (
                "Handoff'u iptal et",
                "Handoff kuyruktan kaldırılsın mı?".into(),
                handoff.message.clone(),
                "İptal et",
            ),
        }
    }

    fn destructive(&self) -> bool {
        matches!(self, Self::CancelTask(_) | Self::CancelHandoff(_))
    }

    fn note(&self) -> Option<&'static str> {
        match self {
            Self::StartTask { worktree: true, .. } => Some("İzole bir git worktree'de çalışır."),
            Self::CancelTask(_) => Some("Plan dosyasındaki kutu da iptal olarak işaretlenir."),
            Self::StartHandoff { .. } => {
                Some("Terminalde bir ajan oturumu açılır ve handoff'u kabul eder.")
            }
            Self::CancelHandoff(_) => Some("Kayıt geçmişte kalır, kuyruktan çıkar."),
            Self::StartTask { .. } => None,
        }
    }
}

struct PanelApp {
    ctx: egui::Context,
    raios: PathBuf,
    snap: Snapshot,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    loading: bool,
    last_refresh: Option<Instant>,
    updated: String,
    project: Option<String>,
    tab: Tab,
    search: String,
    show_done: bool,
    only_attention: bool,
    attention: HashSet<String>,
    selected: Option<String>,
    agent: usize,
    worktree: bool,
    pending: Option<Action>,
    notice: Option<(String, bool)>,
    /// The process that started this window; when it changes, that process is gone.
    parent: Option<u32>,
}

impl PanelApp {
    fn new(ctx: egui::Context) -> Self {
        apply_theme(&ctx);
        let (tx, rx) = channel();
        Self {
            ctx,
            raios: std::env::var_os("RAIOS_BIN").map_or_else(|| "raios".into(), PathBuf::from),
            snap: Snapshot::default(),
            tx,
            rx,
            loading: false,
            last_refresh: None,
            parent: parent_pid(),
            updated: String::new(),
            project: None,
            tab: Tab::Tasks,
            search: String::new(),
            show_done: false,
            only_attention: false,
            attention: HashSet::new(),
            selected: None,
            agent: 0,
            worktree: false,
            pending: None,
            notice: None,
        }
    }

    fn refresh(&mut self) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.last_refresh = Some(Instant::now());
        let (raios, tx, ctx) = (self.raios.clone(), self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(Event::Snapshot(data::fetch(&raios, true)));
            ctx.request_repaint();
        });
    }

    fn run_action(&mut self, action: Action) {
        let (raios, tx, ctx) = (self.raios.clone(), self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let r = match action {
                Action::StartTask {
                    task,
                    agent,
                    worktree,
                } => start::start(&raios, &task.id, &clean_title(&task.title), agent, worktree),
                Action::CancelTask(task) => {
                    start::cancel_task(&raios, &task.id, &clean_title(&task.title))
                }
                Action::StartHandoff { handoff, agent } => start::start_handoff(
                    &raios,
                    agent,
                    handoff.project.as_deref(),
                    handoff.directory.as_deref(),
                ),
                Action::CancelHandoff(h) => start::remove_handoff(&raios, &h.id, &h.to_agent),
            }
            .map_err(|e| e.to_string());
            let _ = tx.send(Event::Started(r));
            ctx.request_repaint();
        });
    }

    fn poll(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                Event::Snapshot(s) => {
                    self.snap = s;
                    self.loading = false;
                    self.updated = clock();
                }
                Event::Started(r) => {
                    self.notice = Some(match r {
                        Ok(m) => (m, true),
                        Err(e) => (e, false),
                    });
                    self.last_refresh = None; // refresh now: the task changed
                }
            }
        }
        if self
            .last_refresh
            .is_none_or(|t| t.elapsed() >= REFRESH_EVERY)
        {
            self.refresh();
        }
        // A window must not outlive the tray that opened it (the tray is restarted by an install).
        if self.parent.is_some() && parent_pid() != self.parent {
            self.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.ctx.request_repaint_after(Duration::from_secs(1));
    }

    fn all_tasks(&self) -> &[TaskNodeDto] {
        self.snap.tasks.as_ref().map_or(&[], |t| t.tasks.as_slice())
    }

    fn selected_task(&self) -> Option<&TaskNodeDto> {
        let id = self.selected.as_deref()?;
        self.all_tasks().iter().find(|t| t.id == id)
    }
}

/// `color` mixed with black at `strength` (0..=1). Opaque, unlike `gamma_multiply`, which adds transparency.
fn solid(color: Color32, strength: f32) -> Color32 {
    let k = |c: u8| (f32::from(c) * strength).round() as u8;
    Color32::from_rgb(k(color.r()), k(color.g()), k(color.b()))
}

/// One look for the whole window: dark surfaces, rounded corners, roomier spacing and text.
fn apply_theme(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = BLACK;
    v.window_fill = BLACK;
    v.window_stroke = egui::Stroke::new(1.0, Color32::from_rgb(0x3a, 0x3a, 0x40));
    v.window_shadow = egui::Shadow::NONE;
    v.popup_shadow = egui::Shadow::NONE;
    v.weak_text_color = Some(Color32::from_rgb(0x8e, 0x8e, 0x96));
    v.extreme_bg_color = BLACK;
    v.faint_bg_color = Color32::from_rgb(0x0f, 0x0f, 0x11);
    v.selection.bg_fill = solid(ACCENT, 0.38);
    v.selection.stroke = egui::Stroke::new(1.0, ACCENT);
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(0x1c, 0x1c, 0x20);
    v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, Color32::from_rgb(0x2c, 0x2c, 0x32));
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x2a, 0x2a, 0x30);
    v.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, solid(ACCENT, 0.6));
    v.widgets.noninteractive.bg_stroke =
        egui::Stroke::new(1.0, Color32::from_rgb(0x26, 0x26, 0x2b));
    v.widgets.noninteractive.corner_radius = 8.0.into();
    v.widgets.inactive.corner_radius = 8.0.into();
    v.widgets.hovered.corner_radius = 8.0.into();
    v.widgets.active.corner_radius = 8.0.into();
    v.window_corner_radius = 10.0.into();
    ctx.set_visuals(v);
    ctx.global_style_mut(|st| {
        st.spacing.item_spacing = egui::vec2(8.0, 6.0);
        st.spacing.button_padding = egui::vec2(10.0, 5.0);
        st.spacing.indent = 18.0;
        for (style, size) in [
            (egui::TextStyle::Body, 15.0),
            (egui::TextStyle::Button, 15.0),
            (egui::TextStyle::Heading, 20.0),
            (egui::TextStyle::Small, 12.5),
        ] {
            if let Some(f) = st.text_styles.get_mut(&style) {
                f.size = size;
            }
        }
    });
}

/// A pill-shaped tab; the open one is filled with the accent colour.
fn tab_button(ui: &mut egui::Ui, current: &mut Tab, tab: Tab, label: String) {
    let on = *current == tab;
    let text = RichText::new(label)
        .color(if on { Color32::WHITE } else { GRAY })
        .strong();
    let button = egui::Button::new(text)
        .fill(if on {
            solid(ACCENT, 0.6)
        } else {
            Color32::TRANSPARENT
        })
        .stroke(egui::Stroke::NONE)
        .corner_radius(16.0)
        .min_size(egui::vec2(0.0, 32.0));
    if ui.add(button).clicked() {
        *current = tab;
    }
}

/// The main action: filled with the accent colour.
fn primary(text: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).color(Color32::WHITE).strong()).fill(solid(ACCENT, 0.75))
}

/// A thin progress bar with its count, for a plan.
fn progress(ui: &mut egui::Ui, done: usize, total: usize) {
    let f = if total == 0 {
        0.0
    } else {
        done as f32 / total as f32
    };
    ui.horizontal(|ui| {
        // The bar's track uses the field background, which is pure black here.
        ui.visuals_mut().extreme_bg_color = Color32::from_rgb(0x2a, 0x2a, 0x30);
        ui.add(
            egui::ProgressBar::new(f)
                .desired_width(220.0)
                .desired_height(8.0)
                .fill(if done == total { GREEN } else { ACCENT }),
        );
        ui.weak(format!("{done}/{total} tamamlandı"));
    });
}

/// A small coloured pill: `text` on a tint of `color`.
fn chip(ui: &mut egui::Ui, text: impl Into<String>, color: Color32) {
    egui::Frame::new()
        .fill(solid(color, 0.18))
        .stroke(egui::Stroke::new(1.0, solid(color, 0.45)))
        .corner_radius(10.0)
        .inner_margin(egui::Margin::symmetric(9, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text.into()).color(color).strong().size(13.5));
        });
}

fn clock() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    // Local time without a time crate: the offset comes from `date` once per refresh.
    std::process::Command::new("date")
        .arg("+%H:%M:%S")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map_or_else(|| format!("{secs}"), |s| s.trim().to_string())
}

fn state_color(s: TaskState) -> Color32 {
    match s {
        TaskState::InProgress => BLUE,
        TaskState::Ready => GREEN,
        TaskState::Queued => ORANGE,
        TaskState::Failed => RED,
        TaskState::Completed | TaskState::Cancelled => GRAY,
    }
}

fn state_mark(s: TaskState) -> &'static str {
    match s {
        TaskState::InProgress => "▶",
        TaskState::Ready => "●",
        TaskState::Queued => "○",
        TaskState::Failed => "✗",
        TaskState::Completed => "✓",
        TaskState::Cancelled => "–",
    }
}

/// Tasks without sub-tasks: a parent's state is derived from them.
/// One task row: the state mark carries the colour, the title stays neutral and is cut to one line.
fn task_job(ui: &egui::Ui, t: &TaskNodeDto, reserve: f32) -> egui::text::LayoutJob {
    use egui::text::{LayoutJob, TextFormat};
    let font = egui::TextStyle::Body.resolve(ui.style());
    let v = ui.visuals();
    let title_color = match t.state {
        TaskState::Completed | TaskState::Cancelled => v.weak_text_color(),
        TaskState::InProgress => v.strong_text_color(),
        _ => v.text_color(),
    };
    let fmt = |color| TextFormat {
        font_id: font.clone(),
        color,
        ..Default::default()
    };
    let mut job = LayoutJob::default();
    job.append(
        &format!("{} ", state_mark(t.state)),
        0.0,
        fmt(state_color(t.state)),
    );
    if t.total > 0 {
        job.append(
            &format!("{}/{}  ", t.done, t.total),
            0.0,
            fmt(v.weak_text_color()),
        );
    }
    job.append(&clean_title(&t.title), 0.0, fmt(title_color));
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    job.wrap.max_width = (ui.available_width() - reserve).max(80.0);
    job
}

/// A destructive action: red text on a faint red fill, never the accent colour.
fn danger(text: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).color(RED))
        .fill(solid(RED, 0.14))
        .stroke(egui::Stroke::new(1.0, solid(RED, 0.4)))
}

fn leaf_tasks(nodes: &[Node]) -> Vec<&TaskNodeDto> {
    let mut out = Vec::new();
    for n in nodes {
        if n.children.is_empty() {
            out.push(&n.task);
        } else {
            out.extend(leaf_tasks(&n.children));
        }
    }
    out
}

fn touches(n: &Node, ids: &HashSet<String>) -> bool {
    ids.contains(&n.task.id) || n.children.iter().any(|c| touches(c, ids))
}

fn matches(n: &Node, needle: &str) -> bool {
    needle.is_empty()
        || n.task.title.to_lowercase().contains(needle)
        || n.children.iter().any(|c| matches(c, needle))
}

impl eframe::App for PanelApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll();
        self.top_bar(ui);
        self.project_list(ui);
        if self.tab == Tab::Tasks {
            self.start_bar(ui);
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BLACK)
                    .inner_margin(egui::Margin::symmetric(16, 12)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let open = open_handoffs(&self.snap.handoffs).len();
                    let stale = stale_memory(&self.snap.reflect).len();
                    tab_button(ui, &mut self.tab, Tab::Tasks, "Görevler".into());
                    tab_button(
                        ui,
                        &mut self.tab,
                        Tab::Handoffs,
                        format!("Handoff · {open} açık"),
                    );
                    tab_button(
                        ui,
                        &mut self.tab,
                        Tab::Memory,
                        format!("Hafıza · {stale} bayat"),
                    );
                });
                ui.separator();
                match self.tab {
                    Tab::Tasks => self.tasks_tab(ui),
                    Tab::Handoffs => self.handoffs_tab(ui),
                    Tab::Memory => self.memory_tab(ui),
                }
            });
        self.confirm_window(ui);
    }
}

impl PanelApp {
    fn top_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("top")
            .frame(
                egui::Frame::new()
                    .fill(BLACK)
                    .inner_margin(egui::Margin::symmetric(14, 10)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let (running, ready) = data::work_counts(self.all_tasks());
                    if self.snap.daemon_active {
                        chip(ui, "● daemon açık", GREEN);
                    } else {
                        chip(ui, "● DAEMON KAPALI", RED);
                    }
                    chip(ui, format!("▶ {running} çalışıyor"), BLUE);
                    chip(ui, format!("● {ready} hazır"), GREEN);
                    chip(
                        ui,
                        format!(
                            "✉ {} açık handoff",
                            open_handoffs(&self.snap.handoffs).len()
                        ),
                        ORANGE,
                    );
                    if let Some(score) = self.snap.reflect.score {
                        chip(ui, format!("hafıza {score}"), GRAY);
                    }
                    if self.snap.tasks.is_none() && !self.loading {
                        ui.label(
                            RichText::new("görev verisi yok (raios çalışıyor mu?)").color(RED),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(!self.loading, egui::Button::new("Yenile"))
                            .clicked()
                        {
                            self.last_refresh = None;
                        }
                        if self.loading {
                            ui.spinner();
                        } else if !self.updated.is_empty() {
                            ui.weak(format!("güncellendi {}", self.updated));
                        }
                    });
                });
                if let Some((msg, ok)) = self.notice.clone() {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(msg).color(if ok { GREEN } else { RED }));
                        if ui.small_button("×").clicked() {
                            self.notice = None;
                        }
                    });
                }
            });
    }

    fn project_list(&mut self, ui: &mut egui::Ui) {
        egui::Panel::left("projects")
            .frame(
                egui::Frame::new()
                    .fill(BLACK)
                    .inner_margin(egui::Margin::same(12)),
            )
            .default_size(300.0)
            .min_size(220.0)
            .show(ui, |ui| {
                ui.heading("Projeler");
                ui.add_space(4.0);
                let rows = project_rows(&self.snap);
                // A solid scrollbar keeps its own column instead of covering the badges.
                ui.spacing_mut().scroll = egui::style::ScrollStyle::solid();
                egui::ScrollArea::vertical().show(ui, |ui| {
                    if ui
                        .selectable_label(
                            self.project.is_none(),
                            format!("Tüm projeler ({})", rows.len()),
                        )
                        .clicked()
                    {
                        self.project = None;
                    }
                    for r in &rows {
                        let selected = self.project.as_deref() == Some(r.name.as_str());
                        ui.horizontal(|ui| {
                            let mut text = RichText::new(&r.label);
                            if r.running > 0 {
                                text = text.color(BLUE).strong();
                            }
                            if ui.selectable_label(selected, text).clicked() {
                                self.project = Some(r.name.clone());
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if r.dirty > 0 {
                                        ui.label(
                                            RichText::new(format!("±{}", r.dirty))
                                                .small()
                                                .color(GRAY),
                                        );
                                    }
                                    if r.ready > 0 {
                                        ui.label(
                                            RichText::new(format!("●{}", r.ready))
                                                .small()
                                                .color(GREEN),
                                        );
                                    }
                                    if r.running > 0 {
                                        ui.label(
                                            RichText::new(format!("▶{}", r.running))
                                                .small()
                                                .color(BLUE),
                                        );
                                    }
                                },
                            );
                        });
                    }
                });
            });
    }

    fn tasks_tab(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.search)
                    .hint_text("Görev ara…")
                    .desired_width(380.0)
                    .margin(egui::Margin::symmetric(10, 7)),
            );
            ui.checkbox(&mut self.show_done, "Tamamlananları göster");
            self.attention = needs_attention(self.all_tasks());
            let label = format!("Dikkat ister ({})", self.attention.len());
            ui.checkbox(&mut self.only_attention, label);
        });
        ui.add_space(4.0);
        let needle = self.search.trim().to_lowercase();
        let tree = build_tree(self.all_tasks(), self.project.as_deref(), self.show_done);
        let groups = group_by_plan(tree);
        // Progress counts leaf tasks, finished ones included even when they are hidden below.
        let counts: std::collections::HashMap<String, (usize, usize)> =
            group_by_plan(build_tree(self.all_tasks(), self.project.as_deref(), true))
                .into_iter()
                .map(|g| {
                    let leaves = leaf_tasks(&g.nodes);
                    let done = leaves
                        .iter()
                        .filter(|t| t.state == TaskState::Completed)
                        .count();
                    (g.name, (done, leaves.len()))
                })
                .collect();
        let mut clicked: Option<String> = None;
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                if groups.is_empty() {
                    ui.weak("Gösterilecek görev yok.");
                }
                if let Some(list) = self
                    .snap
                    .tasks
                    .as_ref()
                    .filter(|l| !l.sessions_without_task.is_empty())
                {
                    let title =
                        format!("Görevsiz oturumlar  ({})", list.sessions_without_task.len());
                    egui::CollapsingHeader::new(RichText::new(title).strong())
                        .id_salt("unplanned")
                        .show(ui, |ui| {
                            for s in &list.sessions_without_task {
                                ui.label(format!(
                                    "{}  {}",
                                    s.agent,
                                    s.project.as_deref().unwrap_or("")
                                ));
                            }
                        });
                }
                for g in &groups {
                    if !g.nodes.iter().any(|n| matches(n, &needle))
                        || (self.only_attention
                            && !g.nodes.iter().any(|n| touches(n, &self.attention)))
                    {
                        continue;
                    }
                    let total = iter_tasks(&g.nodes).len();
                    egui::CollapsingHeader::new(
                        RichText::new(format!("{}  ({total})", g.name)).strong(),
                    )
                    .id_salt(("plan", &g.name))
                    .default_open(true)
                    .show(ui, |ui| {
                        if let Some((done, all)) = counts.get(&g.name) {
                            progress(ui, *done, *all);
                        }
                        for n in &g.nodes {
                            self.node_ui(ui, n, &needle, &mut clicked);
                        }
                    });
                }
            });
        if clicked.is_some() {
            self.selected = clicked;
        }
    }

    fn node_ui(&self, ui: &mut egui::Ui, n: &Node, needle: &str, clicked: &mut Option<String>) {
        if !matches(n, needle) || (self.only_attention && !touches(n, &self.attention)) {
            return;
        }
        let t = &n.task;
        let selected = self.selected.as_deref() == Some(t.id.as_str());
        let full = clean_title(&t.title);
        if n.children.is_empty() {
            let job = task_job(ui, t, 12.0);
            let resp = ui
                .scope(|ui| {
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                    ui.selectable_label(selected, job)
                })
                .inner;
            if resp.on_hover_text(full).clicked() {
                *clicked = Some(t.id.clone());
            }
        } else {
            let open = matches!(
                t.state,
                TaskState::InProgress | TaskState::Ready | TaskState::Queued
            );
            let r = egui::CollapsingHeader::new(task_job(ui, t, 48.0))
                .id_salt(&t.id)
                .default_open(open || !needle.is_empty())
                .show(ui, |ui| {
                    for c in &n.children {
                        self.node_ui(ui, c, needle, clicked);
                    }
                });
            if r.header_response.on_hover_text(full).clicked() {
                *clicked = Some(t.id.clone());
            }
        }
    }

    fn start_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("start")
            .frame(
                egui::Frame::new()
                    .fill(BLACK)
                    .inner_margin(egui::Margin::symmetric(16, 10)),
            )
            .show(ui, |ui| {
                let sel = self.selected_task().cloned();
                ui.horizontal(|ui| {
                    match &sel {
                        None => {
                            ui.weak("Bir görev seç.");
                        }
                        Some(t) => {
                            ui.vertical(|ui| {
                                ui.label(RichText::new(clean_title(&t.title)).strong());
                                let src = t.source_path.as_deref().unwrap_or("plansız görev");
                                ui.weak(format!("{} · {}", state_label(t.state), src));
                            });
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let startable = sel
                            .as_ref()
                            .is_some_and(|t| is_startable(t, self.all_tasks()));
                        if ui.add_enabled(startable, primary("Başlat…")).clicked() {
                            if let Some(task) = sel.clone() {
                                self.pending = Some(Action::StartTask {
                                    task,
                                    agent: AGENTS[self.agent],
                                    worktree: self.worktree,
                                });
                            }
                        }
                        ui.checkbox(&mut self.worktree, "git worktree'de");
                        egui::ComboBox::from_id_salt("agent")
                            .selected_text(AGENTS[self.agent])
                            .show_ui(ui, |ui| {
                                for (i, a) in AGENTS.iter().enumerate() {
                                    ui.selectable_value(&mut self.agent, i, *a);
                                }
                            });
                        ui.label("Ajan:");
                        ui.separator();
                        let cancellable = sel
                            .as_ref()
                            .is_some_and(|t| is_cancellable(t, self.all_tasks()));
                        if ui
                            .add_enabled(cancellable, danger("Görevi iptal et…"))
                            .clicked()
                        {
                            if let Some(task) = sel.clone() {
                                self.pending = Some(Action::CancelTask(task));
                            }
                        }
                    });
                });
                if let Some(t) = &sel {
                    if !is_startable(t, self.all_tasks()) {
                        ui.weak("Yalnızca alt görevi olmayan, hazır bir görev başlatılabilir.");
                    }
                }
            });
    }

    fn confirm_window(&mut self, ui: &mut egui::Ui) {
        let Some(a) = &self.pending else { return };
        let (title, question, target, confirm) = a.describe();
        let (note, destructive) = (a.note(), a.destructive());
        let mut decision: Option<bool> = None;
        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ui.ctx(), |ui| {
                ui.set_width(440.0);
                ui.label(question);
                ui.label(RichText::new(target).strong());
                if let Some(n) = note {
                    ui.weak(n);
                }
                ui.add_space(8.0);
                // Default action on the right, Cancel on its left (macOS order).
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let button = if destructive {
                        danger(confirm)
                    } else {
                        primary(confirm)
                    };
                    if ui.add(button).clicked() {
                        decision = Some(true);
                    }
                    if ui.button("Vazgeç").clicked() {
                        decision = Some(false);
                    }
                });
            });
        // Esc cancels; Enter confirms only when the action cannot destroy anything.
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            decision = Some(false);
        } else if !destructive && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            decision = Some(true);
        }
        match decision {
            Some(true) => {
                if let Some(a) = self.pending.take() {
                    self.run_action(a);
                }
            }
            Some(false) => self.pending = None,
            None => {}
        }
    }

    fn handoffs_tab(&mut self, ui: &mut egui::Ui) {
        let open: Vec<&str> = open_handoffs(&self.snap.handoffs)
            .iter()
            .map(|h| h.id.as_str())
            .collect();
        let mut all: Vec<_> = self.snap.handoffs.iter().collect();
        all.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        let mut chosen: Option<Action> = None;
        egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
            egui::Grid::new("handoffs")
                .striped(true)
                .num_columns(7)
                .spacing([14.0, 6.0])
                .show(ui, |ui| {
                    for h in ["Durum", "Gönderen", "Alan", "Proje", "Zaman", "Mesaj", ""] {
                        ui.label(RichText::new(h).strong());
                    }
                    ui.end_row();
                    for h in all {
                        if open.contains(&h.id.as_str()) {
                            ui.label(RichText::new("açık").color(ORANGE).strong());
                        } else {
                            ui.label(
                                h.user_status
                                    .as_deref()
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or(&h.delivery_status),
                            );
                        }
                        ui.label(&h.from_agent);
                        ui.label(&h.to_agent);
                        ui.label(h.project.as_deref().unwrap_or(""));
                        ui.label(&h.created_at);
                        ui.label(&h.message);
                        if open.contains(&h.id.as_str()) {
                            ui.horizontal(|ui| {
                                let next = is_next_handoff(h, &self.snap.handoffs);
                                let agent = start::handoff_agent(&h.to_agent).filter(|_| next);
                                let start_btn = ui
                                    .add_enabled(agent.is_some(), primary("Başlat…"))
                                    .on_disabled_hover_text(
                                        "Aynı projede daha yeni bir handoff var; raios run onu alır.",
                                    );
                                if start_btn.clicked() {
                                    if let Some(agent) = agent {
                                        chosen = Some(Action::StartHandoff {
                                            handoff: h.clone(),
                                            agent,
                                        });
                                    }
                                }
                                if ui.add(danger("İptal…")).clicked() {
                                    chosen = Some(Action::CancelHandoff(h.clone()));
                                }
                            });
                        } else {
                            ui.label("");
                        }
                        ui.end_row();
                    }
                });
        });
        if chosen.is_some() {
            self.pending = chosen;
        }
    }

    fn memory_tab(&mut self, ui: &mut egui::Ui) {
        let mut rows: Vec<_> = self.snap.reflect.projects.iter().collect();
        rows.sort_by_key(|p| {
            std::cmp::Reverse(if p.has_memory {
                p.memory_stale_days.unwrap_or(0)
            } else {
                i64::MAX
            })
        });
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                egui::Grid::new("memory")
                    .striped(true)
                    .num_columns(5)
                    .spacing([18.0, 6.0])
                    .show(ui, |ui| {
                        for h in [
                            "Proje",
                            "memory.md",
                            "Bayatlık (gün)",
                            "Kirli dosya",
                            "Son commit (gün)",
                        ] {
                            ui.label(RichText::new(h).strong());
                        }
                        ui.end_row();
                        for p in rows {
                            let bad = !p.has_memory
                                || p.memory_stale_days.unwrap_or(0) > STALE_MEMORY_DAYS;
                            let c = |t: RichText| if bad { t.color(RED) } else { t };
                            ui.label(display_name(&p.name, &self.snap.registry));
                            ui.label(c(RichText::new(if p.has_memory { "var" } else { "YOK" })));
                            ui.label(c(RichText::new(
                                p.memory_stale_days.map_or(String::new(), |d| d.to_string()),
                            )));
                            ui.label(p.dirty_files.to_string());
                            ui.label(p.last_commit_days.map_or(String::new(), |d| d.to_string()));
                            ui.end_row();
                        }
                    });
            });
    }
}

#[cfg(test)]
mod tests {
    use super::ppid_of;

    #[test]
    fn ppid_is_read_after_a_name_with_spaces_and_parens() {
        assert_eq!(ppid_of("42 (raios (tray) x) S 7 42 42 0"), Some(7));
        assert_eq!(ppid_of("garbage"), None);
    }
}
