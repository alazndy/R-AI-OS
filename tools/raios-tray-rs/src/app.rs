//! The window: projects on the left, tasks / handoffs / memory on the right.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};
use raios_contracts::{TaskNodeDto, TaskState};

use crate::data::{
    self, build_tree, clean_title, display_name, group_by_plan, is_cancellable, is_startable,
    iter_tasks, open_handoffs, project_rows, stale_memory, state_label, Handoff, Node, Snapshot,
    AGENTS, STALE_MEMORY_DAYS,
};
use crate::start;

const REFRESH_EVERY: Duration = Duration::from_secs(15);
const GREEN: Color32 = Color32::from_rgb(0x16, 0xa3, 0x4a);
const BLUE: Color32 = Color32::from_rgb(0x3b, 0x82, 0xf6);
const ORANGE: Color32 = Color32::from_rgb(0xd9, 0x77, 0x06);
const RED: Color32 = Color32::from_rgb(0xdc, 0x26, 0x26);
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

    fn note(&self) -> Option<&'static str> {
        match self {
            Self::StartTask { worktree: true, .. } => Some("İzole bir git worktree'de çalışır."),
            Self::CancelTask(_) => Some("Yalnızca veritabanı değişir; plan dosyasına dokunulmaz."),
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
    selected: Option<String>,
    agent: usize,
    worktree: bool,
    pending: Option<Action>,
    notice: Option<(String, bool)>,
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
            updated: String::new(),
            project: None,
            tab: Tab::Tasks,
            search: String::new(),
            show_done: false,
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

/// One look for the whole window: dark surfaces, rounded corners, roomier spacing and text.
fn apply_theme(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = Color32::from_rgb(0x14, 0x16, 0x1b);
    v.window_fill = Color32::from_rgb(0x1b, 0x1e, 0x25);
    v.extreme_bg_color = Color32::from_rgb(0x0f, 0x11, 0x15);
    v.faint_bg_color = Color32::from_rgb(0x1a, 0x1d, 0x23);
    v.selection.bg_fill = Color32::from_rgb(0x2a, 0x4a, 0x7f);
    v.widgets.noninteractive.bg_stroke =
        egui::Stroke::new(1.0, Color32::from_rgb(0x2a, 0x2e, 0x37));
    v.widgets.noninteractive.corner_radius = 6.0.into();
    v.widgets.inactive.corner_radius = 6.0.into();
    v.widgets.hovered.corner_radius = 6.0.into();
    v.widgets.active.corner_radius = 6.0.into();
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

/// A small coloured pill: `text` on a tint of `color`.
fn chip(ui: &mut egui::Ui, text: impl Into<String>, color: Color32) {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.18))
        .stroke(egui::Stroke::new(1.0, color.gamma_multiply(0.45)))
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
                    .fill(Color32::from_rgb(0x14, 0x16, 0x1b))
                    .inner_margin(egui::Margin::symmetric(16, 12)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let open = open_handoffs(&self.snap.handoffs).len();
                    let stale = stale_memory(&self.snap.reflect).len();
                    ui.selectable_value(&mut self.tab, Tab::Tasks, "Görevler");
                    ui.selectable_value(
                        &mut self.tab,
                        Tab::Handoffs,
                        format!("Handoff ({open} açık)"),
                    );
                    ui.selectable_value(
                        &mut self.tab,
                        Tab::Memory,
                        format!("Hafıza ({stale} bayat)"),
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
                    .fill(Color32::from_rgb(0x1b, 0x1e, 0x25))
                    .inner_margin(egui::Margin::symmetric(14, 10)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let running = self
                        .all_tasks()
                        .iter()
                        .filter(|t| t.state == TaskState::InProgress)
                        .count();
                    let ready = self
                        .all_tasks()
                        .iter()
                        .filter(|t| t.state == TaskState::Ready)
                        .count();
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
                    .fill(Color32::from_rgb(0x17, 0x19, 0x1f))
                    .inner_margin(egui::Margin::same(12)),
            )
            .default_size(300.0)
            .min_size(220.0)
            .show(ui, |ui| {
                ui.heading("Projeler");
                ui.add_space(4.0);
                let rows = project_rows(&self.snap);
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
                    .desired_width(320.0),
            );
            ui.checkbox(&mut self.show_done, "Tamamlananları göster");
        });
        ui.add_space(4.0);
        let needle = self.search.trim().to_lowercase();
        let tree = build_tree(self.all_tasks(), self.project.as_deref(), self.show_done);
        let groups = group_by_plan(tree);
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
                    if !g.nodes.iter().any(|n| matches(n, &needle)) {
                        continue;
                    }
                    let total = iter_tasks(&g.nodes).len();
                    egui::CollapsingHeader::new(
                        RichText::new(format!("{}  ({total})", g.name)).strong(),
                    )
                    .id_salt(("plan", &g.name))
                    .default_open(true)
                    .show(ui, |ui| {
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
        if !matches(n, needle) {
            return;
        }
        let t = &n.task;
        let selected = self.selected.as_deref() == Some(t.id.as_str());
        let mut label = format!("{} {}", state_mark(t.state), clean_title(&t.title));
        if t.total > 0 {
            label += &format!("   {}/{}", t.done, t.total);
        }
        let mut text = RichText::new(label).color(state_color(t.state));
        if matches!(t.state, TaskState::Completed | TaskState::Cancelled) {
            text = text.weak();
        }
        if t.state == TaskState::InProgress {
            text = text.strong();
        }
        if n.children.is_empty() {
            if ui.selectable_label(selected, text).clicked() {
                *clicked = Some(t.id.clone());
            }
        } else {
            let open = matches!(
                t.state,
                TaskState::InProgress | TaskState::Ready | TaskState::Queued
            );
            let r = egui::CollapsingHeader::new(text)
                .id_salt(&t.id)
                .default_open(open || !needle.is_empty())
                .show(ui, |ui| {
                    for c in &n.children {
                        self.node_ui(ui, c, needle, clicked);
                    }
                });
            if r.header_response.clicked() {
                *clicked = Some(t.id.clone());
            }
        }
    }

    fn start_bar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("start").show(ui, |ui| {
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
                    if ui
                        .add_enabled(startable, egui::Button::new("Başlat…"))
                        .clicked()
                    {
                        if let Some(task) = sel.clone() {
                            self.pending = Some(Action::StartTask {
                                task,
                                agent: AGENTS[self.agent],
                                worktree: self.worktree,
                            });
                        }
                    }
                    let cancellable = sel
                        .as_ref()
                        .is_some_and(|t| is_cancellable(t, self.all_tasks()));
                    if ui
                        .add_enabled(cancellable, egui::Button::new("Görevi iptal et…"))
                        .clicked()
                    {
                        if let Some(task) = sel.clone() {
                            self.pending = Some(Action::CancelTask(task));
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
        let note = a.note();
        let mut decision: Option<bool> = None;
        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ui.ctx(), |ui| {
                ui.set_max_width(460.0);
                ui.label(question);
                ui.label(RichText::new(target).strong());
                if let Some(n) = note {
                    ui.weak(n);
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button(confirm).clicked() {
                        decision = Some(true);
                    }
                    if ui.button("Vazgeç").clicked() {
                        decision = Some(false);
                    }
                });
            });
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
                                let agent = start::handoff_agent(&h.to_agent);
                                if ui
                                    .add_enabled(agent.is_some(), egui::Button::new("Başlat…"))
                                    .clicked()
                                {
                                    if let Some(agent) = agent {
                                        chosen = Some(Action::StartHandoff {
                                            handoff: h.clone(),
                                            agent,
                                        });
                                    }
                                }
                                if ui.button("İptal…").clicked() {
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
