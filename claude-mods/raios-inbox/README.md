# raios-inbox

A Claude Code band above the prompt for R-AI-OS handoffs in the current project.
It is open by default; `/inbox` closes and reopens it.
Inside tmux, `⊞ aç` starts the chosen agent in a pane beside this one.
It lists waiting handoffs with accept and reject buttons, and sends a new handoff to
another installed agent or Claude account. It needs `raios` on `PATH`. Accept works
only in a session started with `raios run`.

Install from the repository root:

    claude plugin marketplace add /path/to/R-AI-OS
    claude plugin install raios-inbox@raios

Test: `claude plugin test claude-mods/raios-inbox`
