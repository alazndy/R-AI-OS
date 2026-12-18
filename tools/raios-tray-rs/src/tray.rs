//! The tray process: an icon (StatusNotifierItem through `ksni`) that shows the state at a
//! glance and opens or closes the window. The window is a separate process (`raios-tray-rs window`):
//! winit cannot hide a window on Wayland, and a client cannot raise one there either, so a click
//! starts the window and the next click ends it.

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::Duration;

use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::StandardItem;
use ksni::{MenuItem, ToolTip};
use raios_contracts::TaskState;

use crate::data::{self, open_handoffs, Snapshot};

const POLL_EVERY: Duration = Duration::from_secs(15);

/// What the icon shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    pub daemon_active: bool,
    pub running: usize,
    pub ready: usize,
    pub open_handoffs: usize,
    pub loaded: bool,
}

impl Status {
    pub fn of(snap: &Snapshot) -> Self {
        let tasks = snap.tasks.as_ref().map_or(&[][..], |t| t.tasks.as_slice());
        let count = |s| tasks.iter().filter(|t| t.state == s).count();
        Self {
            daemon_active: snap.daemon_active,
            running: count(TaskState::InProgress),
            ready: count(TaskState::Ready),
            open_handoffs: open_handoffs(&snap.handoffs).len(),
            loaded: snap.tasks.is_some(),
        }
    }

    pub fn tooltip(&self) -> String {
        if !self.loaded {
            return "raios: veri yok".into();
        }
        let mut s = format!(
            "raios · {} çalışıyor · {} hazır · {} açık handoff",
            self.running, self.ready, self.open_handoffs
        );
        if !self.daemon_active {
            s += " · DAEMON KAPALI";
        }
        s
    }

    pub fn icon(&self) -> &'static str {
        if !self.loaded || !self.daemon_active {
            "dialog-error"
        } else if self.open_handoffs > 0 {
            "mail-unread"
        } else if self.running > 0 {
            "emblem-synchronizing"
        } else {
            "applications-development"
        }
    }
}

struct PanelTray {
    status: Status,
    exe: PathBuf,
    window: Option<Child>,
}

impl PanelTray {
    fn window_open(&mut self) -> bool {
        self.window
            .as_mut()
            .is_some_and(|c| matches!(c.try_wait(), Ok(None)))
    }

    /// Open the window, or close it when it is open.
    fn toggle(&mut self) {
        if self.window_open() {
            if let Some(mut c) = self.window.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        } else {
            self.window = Command::new(&self.exe).arg("window").spawn().ok();
        }
    }

    fn close_window(&mut self) {
        if let Some(mut c) = self.window.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl ksni::Tray for PanelTray {
    fn id(&self) -> String {
        "raios-tray-rs".into()
    }

    fn title(&self) -> String {
        "raios".into()
    }

    fn icon_name(&self) -> String {
        self.status.icon().into()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: self.status.tooltip(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.toggle();
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            StandardItem {
                label: "Aç / kapat".into(),
                activate: Box::new(|t: &mut Self| t.toggle()),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Çık".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|t: &mut Self| {
                    t.close_window();
                    std::process::exit(0)
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// One tray per login: a second start would add a second icon.
fn lock_file() -> Option<std::fs::File> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("raios-tray-rs.lock"))
        .ok()?;
    f.try_lock().ok()?;
    Some(f)
}

/// Run the tray until Quit. Without a StatusNotifier host the window opens directly instead.
pub fn run(raios: &Path) -> eframe::Result {
    let Some(_lock) = lock_file() else {
        eprintln!("raios-tray-rs: another tray is already running");
        return Ok(());
    };
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("raios-tray-rs"));
    let tray = PanelTray {
        status: Status::default(),
        exe,
        window: None,
    };
    let handle: Handle<PanelTray> = match tray.spawn() {
        Ok(h) => h,
        Err(e) => {
            eprintln!("raios-tray-rs: no system tray ({e}); opening the window instead");
            return crate::app::run();
        }
    };
    loop {
        let status = Status::of(&data::fetch(raios, false));
        handle.update(move |t: &mut PanelTray| t.status = status);
        std::thread::sleep(POLL_EVERY);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_icon_follows_the_most_urgent_state() {
        let ok = Status {
            daemon_active: true,
            loaded: true,
            ..Default::default()
        };
        assert_eq!(ok.icon(), "applications-development");
        assert_eq!(
            Status {
                running: 1,
                ..ok.clone()
            }
            .icon(),
            "emblem-synchronizing"
        );
        assert_eq!(
            Status {
                running: 1,
                open_handoffs: 2,
                ..ok.clone()
            }
            .icon(),
            "mail-unread"
        );
        assert_eq!(
            Status {
                daemon_active: false,
                ..ok.clone()
            }
            .icon(),
            "dialog-error"
        );
        assert_eq!(Status::default().icon(), "dialog-error"); // nothing loaded yet
    }

    #[test]
    fn the_tooltip_says_when_the_daemon_is_down() {
        let s = Status {
            daemon_active: false,
            loaded: true,
            running: 1,
            ready: 2,
            open_handoffs: 3,
        };
        assert!(s.tooltip().contains("DAEMON KAPALI"));
        assert!(s.tooltip().contains("1 çalışıyor"));
    }

    #[test]
    fn a_missing_task_list_is_shown_as_no_data() {
        let st = Status::of(&Snapshot::default());
        assert!(!st.loaded);
        assert_eq!(st.tooltip(), "raios: veri yok");
    }
}
