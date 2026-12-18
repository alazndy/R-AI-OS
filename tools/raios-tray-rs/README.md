# raios-tray-rs

A KDE tray icon and a window for raios, in Rust (`eframe`/egui and `ksni`). Own workspace and
lockfile, like `tools/raios-workspace-native`: its GUI dependencies stay out of the main workspace.

- **Tray** (`raios-tray-rs`): shows the state in the tooltip and icon (daemon down, open handoffs,
  running tasks). Click toggles the window; the menu has Open/close and Quit. One tray per login
  (a lock file in `$XDG_RUNTIME_DIR`). Without a StatusNotifier host it opens the window directly.
- **Window** (`raios-tray-rs window`, a separate process): projects on the left; Tasks (grouped by plan
  file, nested sub-tasks, search, Start), Handoffs and Memory tabs. A ready task without sub-tasks has
  a Start button: it asks first, runs `raios tasks dispatch`, and opens the printed command in Konsole.
  It is a separate process because winit cannot hide a window on Wayland.

Data comes from `raios tasks list --all --json`, `raios handoffs list --json`, `raios reflect --json`
and `systemctl --user is-active raios-hub.service`, refreshed every 15 seconds. Needs a `raios` whose
task list has the `project` field (this branch and later). `RAIOS_BIN` points at another `raios`.

```bash
cargo build --release --manifest-path tools/raios-tray-rs/Cargo.toml
tools/raios-tray-rs/target/release/raios-tray-rs          # tray; `... window` opens the window alone
cargo test --manifest-path tools/raios-tray-rs/Cargo.toml
```

Not installed or autostarted by `install.sh`, and not built in CI.
