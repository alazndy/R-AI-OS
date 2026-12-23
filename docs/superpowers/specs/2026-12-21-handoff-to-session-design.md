# Handoff to one running session

Status: skeleton only. No logic is built. Waiting for review.

## Problem

A handoff is addressed to an agent, an optional Claude account and a project. Two sessions of the
same account in the same project both match it. The hook also runs only when the user types in
the receiving session, so a session that is working but not prompted never sees the notice.

## Decisions

- Address one session by its run id (the `RUN` column of `raios sessions --active`).
- No schema change. The id is stored in the handover artifact's `metadata_json` as `session`,
  next to `account`. Selection reads it with `json_extract`, as it does for `account`.
- Keep the owner's approval step. The session still asks the user: take, reject, or leave it.
- Do not type into the terminal (decision of 2026-12-17 stays).
- Add a second hook event, `PostToolUse`, so a working session sees the notice after its next
  tool call without the user typing. An idle session still waits for the user.

## Send side: `raios handoff --to-session <run-id>`

- Replaces `--to`. The agent comes from the session record. `--account` is not needed: a run id
  is already unique. `--to-session` conflicts with `--to`, `--account` and `--run`.
- Refuse at send time when the run id is unknown, not running, or in a different project.
- The ended-session case after sending: the handoff stays queued. `raios handoffs list` shows it
  as addressed to a session that has ended. The user removes it or sends it again.
- Same secret check and plain-text warning as today.

## Receive side

- `session()` also reads `RAIOS_WRAPPER_RUN_ID`.
- Selection order for a session: handoffs addressed to its run id first, then account and
  agent handoffs. A handoff addressed to another run id is never offered.
- The supersede rule (a new handoff replaces a pending one for the same target) compares the
  run id too, so a session handoff never replaces an account handoff.
- `raios handoffs hook --event post-tool`: same lookup, same `handoff-seen-<id>` marker, so each
  notice appears once. Output is JSON with `additionalContext`, as `PostToolUse` requires.

## Tests to write (with the logic)

- A session handoff is offered only to that run id.
- Another session of the same account and project does not see it.
- A session handoff does not supersede an account handoff, and the reverse.
- Send is refused for an unknown run id, an ended run, and a run in another project.
- The notice appears once across `UserPromptSubmit` and `PostToolUse`.
- `handoffs list --json` shows `session`.

## Not in this change

- Typing into a terminal, tmux or a pty.
- Waking an idle session.
- Codex and OpenCode hooks (no hook support checked).
- Windows (the wrapper note directory does not exist there).

## Open questions

- Does the session record carry the account? If yes, `handoffs list` can show both.
- Should `--to-session` accept a prefix of the run id (8 characters are shown)?
