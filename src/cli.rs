//! One-shot subcommands: the TUI's operators as shell commands, with Tab completion.
use std::collections::HashSet;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Result, bail};

use crate::app::{project, resume_command};
use crate::sessions::{self, ScanEvent, Session, TrashItem};

const HELP: &str = "\
ccsm                                  open the session browser
ccsm list [--trash]                   sessions (● = in use), or trashed ones
ccsm trash   <id>... [-y]             move sessions to the trash
ccsm restore <id>...                  put trashed sessions back
ccsm purge   <id>... [-y]             delete trashed sessions for good
ccsm move    <id>... --to <cwd> [-y]  move sessions to the project folder of <cwd>
ccsm claim   <id>... [-y]             change owner to the signed-in account
ccsm resume  <id>                     print the command that resumes a session
ccsm completions <fish|zsh|bash>      print a Tab-completion script
ccsm usage                            print this usage
ids: a session uuid or any unique prefix of it";

struct Args {
    cmd:   String,
    ids:   Vec<String>,
    yes:   bool,
    trash: bool,
    to:    Option<String>,
}

fn parse_args(args: &[String]) -> Result<Args> {
    let mut a = Args { cmd: args[0].clone(), ids: vec![], yes: false, trash: false, to: None };
    let mut it = args[1..].iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-y" | "--yes" => a.yes = true,
            "--trash" => a.trash = true,
            "--to" => a.to = Some(it.next().cloned().ok_or_else(|| anyhow::anyhow!("--to needs a cwd"))?),
            flag if flag.starts_with('-') && flag.len() > 1 => bail!("unknown option {flag}"),
            id => a.ids.push(id.to_string()),
        }
    }
    Ok(a)
}

/// Run the subcommand in `args` (program name excluded); None when there is none, for the TUI.
pub fn run(root: &Path, args: &[String]) -> Result<Option<ExitCode>> {
    let Some(first) = args.first() else { return Ok(None) };
    let a = parse_args(args)?;
    let ok = match first.as_str() {
        "-V" | "--version" => {
            // CCSM_BUILD is the CI run number, set only for numbered pre-release builds.
            let build = option_env!("CCSM_BUILD").filter(|n| !n.is_empty()).map(|n| format!("+{n}")).unwrap_or_default();
            println!("ccsm {}{build}", env!("CARGO_PKG_VERSION"));
            true
        }
        "-h" | "--help" | "help" | "usage" => {
            println!("{HELP}");
            true
        }
        "list" => list(root, a.trash),
        "trash" => trash(root, &a)?,
        "restore" | "purge" => empty_trash(root, &a)?,
        "move" => move_to(root, &a)?,
        "claim" => claim(root, &a)?,
        "resume" => {
            let [id] = a.ids.as_slice() else { bail!("resume takes one id") };
            let all = load(root);
            let s = resolve(std::slice::from_ref(id), &all, |s| &s.uuid)?[0];
            println!("{}", resume_command(&s.cwd, &s.uuid));
            true
        }
        "completions" => {
            let script = match a.ids.first().map(String::as_str) {
                Some("fish") => FISH,
                Some("zsh") => ZSH,
                Some("bash") => BASH,
                _ => bail!("completions takes fish, zsh or bash"),
            };
            print!("{script}");
            true
        }
        "__complete" => {
            complete(root, a.ids.first().map(String::as_str).unwrap_or_default());
            true
        }
        other => bail!("unknown command {other}\n\n{HELP}"),
    };
    Ok(Some(if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }))
}

/// Every session, newest first, read through the metadata cache (which this refreshes).
fn load(root: &Path) -> Vec<Session> {
    let mut all: Vec<Session> = sessions::scan(root.to_path_buf())
        .into_iter()
        .filter_map(|event| match event {
            ScanEvent::Parsed(session) => session,
            _ => None,
        })
        .collect();
    all.sort_by_key(|s| std::cmp::Reverse(s.mtime));
    sessions::save_cache(root, &all);
    all
}

fn trash_id(item: &TrashItem) -> &str {
    item.original.file_stem().and_then(|s| s.to_str()).unwrap_or_default()
}

/// The item each id names: an exact key, else the only key it prefixes.
fn resolve<'a, T>(ids: &[String], items: &'a [T], key: impl Fn(&T) -> &str) -> Result<Vec<&'a T>> {
    if ids.is_empty() {
        bail!("no ids given");
    }
    let mut seen = HashSet::new();
    let mut out = vec![];
    for id in ids {
        let hits: Vec<&T> = match items.iter().find(|t| key(t) == id) {
            Some(exact) => vec![exact],
            None => items.iter().filter(|t| key(t).starts_with(id.as_str())).collect(),
        };
        match hits.as_slice() {
            [] => bail!("no session matches {id}"),
            [one] => {
                if seen.insert(key(one).to_string()) {
                    out.push(*one);
                }
            }
            many => {
                let names: Vec<&str> = many.iter().map(|t| key(t)).collect();
                bail!("{id} is ambiguous: {}", names.join(", "))
            }
        }
    }
    Ok(out)
}

/// Ask before a change; `-y` answers yes. Without a terminal there is no one to ask.
fn confirm(question: &str, yes: bool) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        bail!("{question}: pass -y to confirm without a terminal");
    }
    eprint!("{question}? [y/N] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}

/// Apply `action` to each item, one line per result plus a summary; true when none failed.
fn batch<T>(items: Vec<T>, verb: &str, name: impl Fn(&T) -> String, mut action: impl FnMut(T) -> Result<()>) -> bool {
    let (mut done, mut failed) = (0, 0);
    for item in items {
        let id = name(&item);
        match action(item) {
            Ok(()) => {
                done += 1;
                println!("{verb} {id}");
            }
            Err(e) => {
                failed += 1;
                eprintln!("failed {id}: {e:#}");
            }
        }
    }
    println!("{verb} {done}{}", if failed > 0 { format!(", {failed} failed") } else { String::new() });
    failed == 0
}

/// Drop sessions in use (the TUI never offers them), saying so; false if any were dropped.
fn idle<'a>(root: &Path, targets: Vec<&'a Session>) -> (Vec<&'a Session>, bool) {
    let live = sessions::live_ids(root);
    let (busy, idle): (Vec<_>, Vec<_>) = targets.into_iter().partition(|s| s.active(&live));
    busy.iter().for_each(|s| eprintln!("skipped {}: in use by Claude Code", s.uuid));
    (idle, busy.is_empty())
}

/// Write lines until stdout closes (e.g. piped into `head`), instead of panicking.
fn emit(lines: impl Iterator<Item = String>) {
    let mut out = std::io::stdout().lock();
    for line in lines {
        if writeln!(out, "{line}").is_err() {
            return;
        }
    }
}

fn list(root: &Path, trash: bool) -> bool {
    if trash {
        emit(sessions::list_trash(root).into_iter().map(|item| {
            let dir = item.original.parent().and_then(|d| d.file_name()).map(|d| d.to_string_lossy());
            let (age, size) = (sessions::age(item.trashed), sessions::human_size(item.size));
            format!("{}  {age:>4}  {size:>8}  {}", trash_id(&item), dir.unwrap_or_default())
        }));
        return true;
    }
    let live = sessions::live_ids(root);
    emit(load(root).into_iter().map(|s| {
        let mark = if s.active(&live) { '●' } else { ' ' };
        let (age, size) = (sessions::age(s.mtime), sessions::human_size(s.size));
        format!("{} {mark} {age:>4}  {size:>8}  {}  {}", s.uuid, s.cwd, s.label)
    }));
    true
}

fn trash(root: &Path, a: &Args) -> Result<bool> {
    let all = load(root);
    let (targets, all_idle) = idle(root, resolve(&a.ids, &all, |s| &s.uuid)?);
    if targets.is_empty() || !confirm(&format!("trash {} session(s)", targets.len()), a.yes)? {
        return Ok(false);
    }
    Ok(batch(targets, "trashed", |s| s.uuid.clone(), |s| sessions::trash(root, s)) && all_idle)
}

fn empty_trash(root: &Path, a: &Args) -> Result<bool> {
    let items = sessions::list_trash(root);
    let targets = resolve(&a.ids, &items, trash_id)?;
    let name = |item: &&TrashItem| trash_id(item).to_string();
    if a.cmd == "restore" {
        return Ok(batch(targets, "restored", name, sessions::restore));
    }
    if !confirm(&format!("delete {} trashed session(s) for good", targets.len()), a.yes)? {
        return Ok(false);
    }
    Ok(batch(targets, "purged", name, |item| sessions::purge(item).map_err(Into::into)))
}

/// Project folders to move to, one per folder, named by its newest session's cwd: `(dir, cwd)`.
fn dests(all: &[Session]) -> Vec<(PathBuf, String)> {
    let mut seen = HashSet::new();
    all.iter()
        .filter_map(|s| Some((s.path.parent()?.to_path_buf(), s.cwd.clone())))
        .filter(|(dir, _)| seen.insert(dir.clone()))
        .collect()
}

fn move_to(root: &Path, a: &Args) -> Result<bool> {
    let Some(to) = &a.to else { bail!("move needs --to <cwd>") };
    let mut all = load(root);
    let dests = dests(&all);
    let Some((dir, cwd)) = dests.iter().find(|(_, cwd)| cwd == to).cloned() else {
        bail!("no project folder has cwd {to} (Tab lists them)")
    };
    let (targets, all_idle) = idle(root, resolve(&a.ids, &all, |s| &s.uuid)?);
    let targets: Vec<PathBuf> =
        targets.into_iter().filter(|s| s.path.parent() != Some(&dir)).map(|s| s.path.clone()).collect();
    if targets.is_empty() || !confirm(&format!("move {} session(s) to {cwd}", targets.len()), a.yes)? {
        return Ok(false);
    }
    let name = |path: &PathBuf| path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let ok = batch(targets, "moved", name, |path| {
        let i = all.iter().position(|s| s.path == path).expect("target comes from all");
        let new = sessions::move_session(root, &all[i], &dir, &cwd)?;
        all[i] = sessions::parse(&new)?;
        Ok(())
    });
    sessions::save_cache(root, &all);
    Ok(ok && all_idle)
}

fn claim(root: &Path, a: &Args) -> Result<bool> {
    let Some((account, org)) = sessions::current_account(root) else {
        bail!("no signed-in account found in .claude.json")
    };
    let mut all = load(root);
    let (targets, all_idle) = idle(root, resolve(&a.ids, &all, |s| &s.uuid)?);
    let (foreign, own): (Vec<_>, Vec<_>) = targets.into_iter().partition(|s| s.owner.as_ref().is_some_and(|o| *o != account));
    own.iter().for_each(|s| eprintln!("skipped {}: already yours or no owner recorded", s.uuid));
    let targets: Vec<PathBuf> = foreign.into_iter().map(|s| s.path.clone()).collect();
    if targets.is_empty() || !confirm(&format!("change owner of {} session(s) to you", targets.len()), a.yes)? {
        return Ok(false);
    }
    let name = |path: &PathBuf| path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let ok = batch(targets, "claimed", name, |path| {
        let i = all.iter().position(|s| s.path == path).expect("target comes from all");
        sessions::set_owner(root, &all[i], &account, &org)?;
        all[i] = sessions::parse(&path)?;
        Ok(())
    });
    // A claim keeps size and mtime, so the cache cannot notice it by itself.
    sessions::save_cache(root, &all);
    Ok(ok && all_idle)
}

/// Candidates for the completion scripts, one `value\tdescription` per line.
fn complete(root: &Path, kind: &str) {
    let clip = |text: &str| text.chars().take(60).collect::<String>();
    match kind {
        "sessions" => emit(load(root).into_iter().map(|s| format!("{}\t{}: {}", s.uuid, project(&s), clip(&s.label)))),
        "trash" => emit(
            sessions::list_trash(root)
                .into_iter()
                .map(|item| format!("{}\ttrashed {} ago", trash_id(&item), sessions::age(item.trashed))),
        ),
        "dests" => emit(dests(&load(root)).into_iter().map(|(_, cwd)| format!("{cwd}\tproject folder"))),
        _ => {}
    }
}

const FISH: &str = r#"complete -c ccsm -f
complete -c ccsm -n __fish_use_subcommand -a 'list trash restore purge move claim resume completions usage'
complete -c ccsm -n '__fish_seen_subcommand_from trash move claim resume' -a '(ccsm __complete sessions)'
complete -c ccsm -n '__fish_seen_subcommand_from restore purge' -a '(ccsm __complete trash)'
complete -c ccsm -n '__fish_seen_subcommand_from move' -l to -x -a '(ccsm __complete dests)'
complete -c ccsm -n '__fish_seen_subcommand_from trash purge move claim' -s y -l yes -d 'skip the confirm'
complete -c ccsm -n '__fish_seen_subcommand_from list' -l trash -d 'list trashed sessions'
complete -c ccsm -n '__fish_seen_subcommand_from completions' -a 'fish zsh bash'
"#;

const ZSH: &str = r#"_ccsm() {
  local -a items
  local kind line
  if (( CURRENT == 2 )); then
    compadd list trash restore purge move claim resume completions usage
    return
  fi
  if [[ ${words[CURRENT-1]} == --to ]]; then
    kind=dests
  else
    case ${words[2]} in
      trash|move|claim|resume) kind=sessions ;;
      restore|purge) kind=trash ;;
      completions) compadd fish zsh bash; return ;;
      *) return ;;
    esac
  fi
  for line in "${(@f)$(ccsm __complete $kind)}"; do
    [[ -n $line ]] && items+=("${${line%%$'\t'*}//:/\\:}:${line#*$'\t'}")
  done
  _describe $kind items
}
compdef _ccsm ccsm
"#;

const BASH: &str = r#"_ccsm() {
  local cur=${COMP_WORDS[COMP_CWORD]} prev=${COMP_WORDS[COMP_CWORD-1]} kind IFS=$'\n'
  if (( COMP_CWORD == 1 )); then
    COMPREPLY=($(compgen -W $'list\ntrash\nrestore\npurge\nmove\nclaim\nresume\ncompletions\nusage' -- "$cur"))
    return
  fi
  if [[ $prev == --to ]]; then
    kind=dests
  else
    case ${COMP_WORDS[1]} in
      trash|move|claim|resume) kind=sessions ;;
      restore|purge) kind=trash ;;
      completions) COMPREPLY=($(compgen -W $'fish\nzsh\nbash' -- "$cur")); return ;;
      *) return ;;
    esac
  fi
  COMPREPLY=($(compgen -W "$(ccsm __complete "$kind" | cut -f1)" -- "$cur"))
}
complete -F _ccsm ccsm
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::tests::{ACCOUNT_JSON, OLD, OWNER_LINE, USER_LINE, fixture};
    use std::fs;
    use std::time::Duration;

    const UUID: &str = "11111111-2222-3333-4444-555555555555";

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn ok(root: &Path, list: &[&str]) -> bool {
        run(root, &args(list)).unwrap() == Some(ExitCode::SUCCESS)
    }

    #[test]
    fn no_args_means_tui() {
        assert!(run(Path::new("."), &[]).unwrap().is_none());
    }

    #[test]
    fn resolve_by_prefix() {
        let keys = ["abc1", "abc2", "def"];
        fn key<'x>(k: &'x &str) -> &'x str {
            k
        }
        assert_eq!(resolve(&args(&["d"]), &keys, key).unwrap(), [&"def"]);
        assert_eq!(resolve(&args(&["abc1", "abc1"]), &keys, key).unwrap(), [&"abc1"]);
        assert!(resolve(&args(&["abc"]), &keys, key).unwrap_err().to_string().contains("ambiguous"));
        assert!(resolve(&args(&["x"]), &keys, key).is_err());
        assert!(resolve(&[], &keys, key).is_err());
    }

    #[test]
    fn trash_restore_purge_round_trip() {
        let (root, path) = fixture("cli-trash", &[USER_LINE], OLD);
        assert!(ok(&root, &["trash", "1111", "-y"]));
        assert!(!path.exists());
        assert!(ok(&root, &["restore", UUID]));
        assert!(path.exists());
        assert!(ok(&root, &["trash", UUID, "--yes"]));
        assert!(ok(&root, &["purge", "11", "-y"]));
        assert!(sessions::list_trash(&root).is_empty());
    }

    #[test]
    fn in_use_session_is_skipped() {
        let (root, path) = fixture("cli-live", &[USER_LINE], Duration::ZERO);
        assert!(!ok(&root, &["trash", UUID, "-y"]));
        assert!(path.exists());
    }

    #[test]
    fn move_rewrites_cwd() {
        let (root, path) = fixture("cli-move", &[USER_LINE], OLD);
        let other = root.join("projects").join("D--other");
        fs::create_dir_all(&other).unwrap();
        let line = r#"{"type":"user","cwd":"D:\\other","message":{"content":"hi"}}"#;
        fs::write(other.join("99999999-0000-0000-0000-000000000000.jsonl"), line).unwrap();
        crate::sessions::tests::backdate(&other.join("99999999-0000-0000-0000-000000000000.jsonl"), OLD);
        assert!(run(&root, &args(&["move", UUID, "--to", "D:\\nowhere", "-y"])).is_err());
        assert!(ok(&root, &["move", UUID, "--to", "D:\\other", "-y"]));
        let moved = sessions::parse(&other.join(format!("{UUID}.jsonl"))).unwrap();
        assert_eq!(moved.cwd, "D:\\other");
        assert!(!path.exists());
    }

    #[test]
    fn claim_takes_foreign_sessions() {
        let (root, path) = fixture("cli-claim", &[OWNER_LINE, USER_LINE], OLD);
        fs::write(root.join(".claude.json"), ACCOUNT_JSON).unwrap();
        assert!(ok(&root, &["claim", UUID, "-y"]));
        assert_eq!(sessions::parse(&path).unwrap().owner.as_deref(), Some("me"));
        // Already ours: nothing left to claim.
        assert!(!ok(&root, &["claim", UUID, "-y"]));
    }
}
