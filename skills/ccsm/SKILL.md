---
name: ccsm
description: List, trash, restore, move, claim and resume Claude Code sessions with the ccsm CLI. Use when the user asks to clean up, delete, find, recover, move or resume past Claude Code sessions or conversations, or to free space in ~/.claude/projects.
---

# ccsm: manage Claude Code sessions

`ccsm` manages the transcripts under `~/.claude/projects` (or `$CLAUDE_CONFIG_DIR/projects`). Trash is recoverable; only `purge` deletes.

## Check it is installed

Run `ccsm usage`. If the command is missing or prints no `list` line, tell the user to install it and stop. They can get a build from https://github.com/haitr/claude-code-session-manager/releases, or run
`cargo install --locked --git https://github.com/haitr/claude-code-session-manager`.

## Commands

| Command | Does |
| --- | --- |
| `ccsm list` | one session per line: `uuid  ●  age  size  cwd  label`, newest first (`●` = in use) |
| `ccsm list --trash` | trashed sessions: `uuid  age  size  folder` |
| `ccsm trash <id>... -y` | move sessions to the trash (recoverable) |
| `ccsm restore <id>...` | put trashed sessions back |
| `ccsm purge <id>... -y` | delete trashed sessions for good |
| `ccsm move <id>... --to <cwd> -y` | move sessions to the project folder whose recorded cwd is `<cwd>` |
| `ccsm claim <id>... -y` | change the owner of sessions to the signed-in account |
| `ccsm resume <id>` | print `cd <cwd> && claude --resume <id>` |

An id is a session uuid or any unique prefix of it. Each command prints one line per session, then a summary. It exits non-zero if any session failed or was skipped.

## Rules

- **Confirm with the user first.** You have no terminal, so a changing command refuses to run without `-y`. Before passing `-y`, show the user exactly which sessions will change (uuid, cwd, label from `ccsm list`) and wait for their yes.
- **`purge` cannot be undone.** Prefer `trash`. Purge only when the user asks for it by name, and confirm every time.
- **Sessions in use are skipped.** That means the `●` rows: a running Claude Code process, or written in the last 10 minutes. The current conversation is one of them. Do not try to work around that.
- **Filter `ccsm list` yourself** by cwd, label or age (e.g. `ccsm list | grep /my-project`). Then pass the uuids.
- **Resuming:** give the user the command that `ccsm resume` prints. You cannot resume a session from inside this one.
- **Moving:** the `--to` value must be the cwd of an existing project folder, as shown in the cwd column of `ccsm list`.

## Example: trash old sessions of one project

1. `ccsm list | grep /home/me/app`
2. Pick the rows the user means, e.g. older than 2 weeks, skipping `●` rows.
3. Show those rows and ask: "Trash these 7 sessions? They can be restored with `ccsm restore`."
4. After the yes: `ccsm trash 5282a87b 9f31c0d2 ... -y`
5. Report the summary line.
