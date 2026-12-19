mod app;
mod data;
mod start;
mod tray;

use std::path::PathBuf;

fn main() -> eframe::Result {
    let raios: PathBuf =
        std::env::var_os("RAIOS_BIN").map_or_else(|| "raios".into(), PathBuf::from);
    // `raios-tray-rs window` is the window; with no argument it is the tray that opens it.
    if std::env::args().nth(1).as_deref() == Some("window") {
        app::run()
    } else {
        tray::run(&raios)
    }
}
