# raios-inbox for OpenCode

`/inbox` opens a dialog with the waiting handoffs of the current project, and sends a new
one, or opens an agent in a tmux pane. A toast announces a new handoff. It needs `raios`
on `PATH`; taking a handoff works only in a session started with `raios run opencode`.

Install: add this folder's absolute path to `plugins` in `~/.config/opencode/cli.json`.

Test: `node --test opencode-mods/raios-inbox/inbox.test.ts`
