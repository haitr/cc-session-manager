# Manual test cases for the audit fixes

`cargo test` already covers: the stale-mtime guard (1), the resume-command string (3), same-kind filter
alternatives (8), and file permissions after a claim (9, Unix only). The cases below need a real run.

Tip: work on a throwaway copy of your data, e.g. `cp -r ~/.claude /tmp/claude-copy` and
`CLAUDE_CONFIG_DIR=/tmp/claude-copy ccsm`. Case 2 then gets tested at the same time.

## 1. In-use guard reads the disk, not the startup time
1. Start `ccsm` and leave it open.
2. In another terminal, resume an old session (`claude --resume <id>`), send one message, then quit Claude.
3. Back in ccsm, put the cursor on that session and press `d`, then `y`.
   - **Expect:** the trash fails with `… is in use by Claude Code`, and the file stays where it was.
4. Do the same with `c` on a session owned by another account.
   - **Expect:** refused, and the file's last-changed time is not set back.
5. Wait more than 10 minutes and try again.
   - **Expect:** it now works.

## 2. `CLAUDE_CONFIG_DIR`
1. `CLAUDE_CONFIG_DIR=/tmp/claude-copy ccsm` (PowerShell: `$env:CLAUDE_CONFIG_DIR='C:\tmp\claude-copy'; ccsm`).
   - **Expect:** the sessions from that folder are listed. A session trashed now lands in
     `/tmp/claude-copy/.session-cleaner-trash`, and the cache is written to `/tmp/claude-copy/ccsm-cache.json`.
2. Set the variable to an empty string.
   - **Expect:** ccsm falls back to `~/.claude`.
3. With `.claude.json` inside the custom folder, sessions owned by other accounts still show in the second colour.

## 3. Resume command (`y`)
| Shell | Session folder | Paste the copied command. Expect |
| --- | --- | --- |
| cmd, current drive `C:` | on `D:\…` | moves to `D:\…`, `claude` resumes |
| PowerShell 7 | on another drive | same |
| Git Bash on Windows | any | same |
| bash/zsh (macOS/Linux) | name has a space | resumes |
| bash/zsh | name has `$` (e.g. `a$b`) | goes to `a$b`, not `a` |
| bash/zsh | name has `'` | resumes, quoting intact |
| bash/zsh | name has a backtick | nothing runs, goes to the folder |

Also: press `y` in the transcript view (`enter`), and check that the same command is copied.

## 4. Clipboard fallback
- Windows (`clip`) and macOS (`pbcopy`): `y`, then paste. **Expect:** the command is there, status says `copied:`.
- Linux X11 with `wl-clipboard` installed: **expect** `wl-copy` fails, `xclip` is used, and the paste works.
- Linux with no clipboard tool, or over SSH with no display: **expect** status `copy failed (…)`, never `copied:`.

## 5. `Cargo.lock` / `--locked`
- `cargo build --locked` passes on a clean checkout.
- Bump `version` in `Cargo.toml` without committing the updated `Cargo.lock`: CI fails at `--locked`. This is the expected trap.
- After committing the lock file: CI is green.

## 6. Standalone CI job
- Push a branch: the new `standalone` job runs on Windows and passes.
- Locally: `cargo run --features standalone`. Check that the window opens, the loading bar shows, and keys and
  typing in the filter work.

## 7. Restore rollback (Windows)
1. Trash a session that has an artifacts folder (`<uuid>/`, e.g. one with subagents).
2. Open a file inside `.session-cleaner-trash/<item>/artifacts/` in a program that locks it, so the folder can't be moved.
3. Press `tab`, then `r` on that item.
   - **Expect:** status shows `restored 0, 1 failed: moving artifacts…`. The item is still listed in the trash,
     `session.jsonl` is back in the trash folder, and nothing is at the original path.
4. Close the file and press `r` again.
   - **Expect:** the transcript and artifacts are both restored, and the session shows in the list.

## 8. Filter alternatives
- `/older:1D, older:30D`: shows everything idle for 1 day or more (before the fix: only 30 days or more).
- `/newer:T1H, newer:T24H`: shows everything active in the last 24 h.
- `/older:soon, older:1D`: the `bad filter: older:soon` warning shows, and the 1D term still filters.
- `/older:7D, newer:T1H`: matches nothing (both kinds must hold).

## 9. Permissions after a claim (macOS/Linux)
1. `chmod 600` a transcript owned by another account.
2. In ccsm, press `c`, then `y`.
   - **Expect:** `ls -l` still shows `-rw-------`. The last-changed time is unchanged, and the session keeps its place in the list.

## 10. `publish.yml` removed
- Run Actions → release with **pre-release** ticked: the build passes, a pre-release is created, and no publish step or dispatch error appears.
- A proper release (version bumped): same, no hand-over step.

## 11. Loading bar (`LineGauge`)
- Delete `ccsm-cache.json` and start `ccsm` with many sessions: a spinner, `Scanning sessions… n/total` and a bar
  that fills to the end.
- Try every theme (`t`) after loading, then restart in each if needed. The bar uses the theme's primary colour.
- Empty store (no sessions): no crash; the bar shows empty or full, and the list says 0 sessions.

## 12. Merged batch loop: status texts
| Action | Expect status |
| --- | --- |
| trash 2 | `trashed 2 — tab to view / restore` |
| claim 1 | `claimed 1 session(s)` |
| restore 2 (`r` in trash) | `restored 2` |
| purge 1 (`x`, `y`) | `purged 1` |
| one failure (e.g. case 7) | `<verb> <n>, 1 failed: <error>` |

Also: select several sessions, then trash; check that the selection count drops to 0 and the right rows disappear.

## 13. Calmer redraw
- While idle, ccsm's CPU use is near 0% (Task Manager / `top`). Before the fix it redrew every 80 ms.
- Keys still respond at once: hold `j`, press PageDown, type a filter. The preview follows the cursor with no lag.
- Over about a minute, the age column updates (`now` → `1m`).
- Standalone window: the same three checks.
- Folder tabs: with a filter on, each tab is named after a folder that has matches; `←` and `→` still cycle.
