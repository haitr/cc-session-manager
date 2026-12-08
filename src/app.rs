//! App state, key handling and worker-event draining (shared by both render hosts).
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::widgets::ListState;
use ratatui_cheese::select::SelectState;
use ratatui_cheese::spinner::{Spinner, SpinnerState, SpinnerType};
use ratatui_cheese::theme::Palette;

use crate::sessions::{self, ScanEvent, Session, TrashItem};

const PREVIEW_MESSAGES: usize = 12;
/// Rows one wheel notch moves.
const WHEEL_ROWS: isize = 3;
/// Two clicks on one row this close together open it.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// A mouse event in terminal cells, whichever host it came from.
#[derive(Clone, Copy)]
pub enum Mouse {
    Click { col: u16, row: u16 },
    Wheel { col: u16, row: u16, down: bool },
}

/// Where the last draw put the clickable things; the view refills it every frame.
#[derive(Default)]
pub struct Hits {
    /// Rows of the list this stage shows (sessions, trash or folder picker), one item per row.
    pub list:        Rect,
    /// Index of the item on the first row of `list`.
    pub list_offset: usize,
    pub tab_row:     u16,
    /// Folder tabs as `(x start, x end, group)`, end exclusive.
    pub tabs:        Vec<(u16, u16, usize)>,
    /// Confirm prompt body: the question on the first row, option i on row `y + 1 + i`.
    pub options:     Option<Rect>,
}

fn contains(area: Rect, col: u16, row: u16) -> bool {
    col >= area.x && col < area.right() && row >= area.y && row < area.bottom()
}

/// How a text or `group:` term matches: substring, or `regex:<pattern>`.
enum Attempt {
    /// Lowercased needle.
    Text(String),
    Regex(regex_lite::Regex),
    /// A pattern that does not compile (usually still being typed).
    Never,
}

impl Attempt {
    fn parse(text: &str) -> Self {
        match text.strip_prefix("regex:") {
            None => Attempt::Text(text.to_lowercase()),
            Some(pattern) => regex_lite::RegexBuilder::new(pattern)
                .case_insensitive(true)
                .build()
                .map_or(Attempt::Never, Attempt::Regex),
        }
    }

    fn matches(&self, haystack: &str) -> bool {
        match self {
            Attempt::Text(needle) => haystack.to_lowercase().contains(needle),
            Attempt::Regex(regex) => regex.is_match(haystack),
            Attempt::Never => false,
        }
    }
}

/// Seconds in an ISO 8601 duration written without its leading `P`: `30D`, `2W`, `1M`,
/// `1DT12H`, `T30M`. `M` is months before the `T` and minutes after it. Case-insensitive.
// ponytail: a month is 30 days and a year 365; calendar-exact spans need a date library.
fn span_secs(text: &str) -> Option<u64> {
    let (mut total, mut digits, mut time, mut units) = (0u64, String::new(), false, 0);
    for c in text.chars().map(|c| c.to_ascii_uppercase()) {
        if c.is_ascii_digit() {
            digits.push(c);
        } else if c == 'T' && digits.is_empty() && !time {
            time = true;
        } else {
            let unit = match (c, time) {
                ('Y', false) => 365 * 86_400,
                ('M', false) => 30 * 86_400,
                ('W', false) => 7 * 86_400,
                ('D', false) => 86_400,
                ('H', true) => 3_600,
                ('M', true) => 60,
                ('S', true) => 1,
                _ => return None,
            };
            total = total.checked_add(digits.parse::<u64>().ok()?.checked_mul(unit)?)?;
            digits.clear();
            units += 1;
        }
    }
    (digits.is_empty() && units > 0).then_some(total)
}

/// Parsed filter text: comma-separated terms. Terms of one kind are alternatives, and every
/// kind present must hold. An empty filter matches everything.
// ponytail: a literal comma inside a term is not expressible; add escaping if anyone needs it.
#[derive(Default)]
struct Query {
    /// Plain and `regex:` terms, matched against label, cwd and uuid.
    text:   Vec<Attempt>,
    /// `group:` terms, matched against the folder name (last component of the cwd).
    groups: Vec<Attempt>,
    /// `older:<span>`: idle for at least this many seconds.
    older:  Option<u64>,
    /// `newer:<span>`: active within this many seconds.
    newer:  Option<u64>,
    /// First term that could not be understood; such a term matches nothing.
    error:  Option<String>,
}

impl Query {
    fn parse(filter: &str) -> Self {
        let mut query = Self::default();
        for term in filter.split(',').map(str::trim).filter(|term| !term.is_empty()) {
            // Same-kind spans are alternatives: the loosest one wins.
            let understood = if let Some(span) = term.strip_prefix("older:") {
                let secs = span_secs(span);
                query.older = secs.map(|s| query.older.map_or(s, |old| old.min(s)));
                secs.is_some()
            } else if let Some(span) = term.strip_prefix("newer:") {
                let secs = span_secs(span);
                query.newer = secs.map(|s| query.newer.map_or(s, |new| new.max(s)));
                secs.is_some()
            } else {
                let (list, attempt) = match term.strip_prefix("group:") {
                    Some(name) => (&mut query.groups, Attempt::parse(name)),
                    None => (&mut query.text, Attempt::parse(term)),
                };
                let understood = !matches!(attempt, Attempt::Never);
                list.push(attempt);
                understood
            };
            if !understood {
                query.error.get_or_insert_with(|| term.to_string());
                if term.starts_with("older:") || term.starts_with("newer:") {
                    query.older = Some(u64::MAX); // a bad span matches nothing, like a bad regex
                }
            }
        }
        query
    }

    fn matches(&self, s: &Session) -> bool {
        let any = |list: &[Attempt], fields: &[&str]| {
            list.is_empty() || list.iter().any(|attempt| fields.iter().any(|field| attempt.matches(field)))
        };
        let age = sessions::age_secs(s.mtime);
        any(&self.groups, &[project(s)])
            && any(&self.text, &[&s.label, &s.cwd, &s.uuid])
            && self.older.is_none_or(|secs| age >= secs)
            && self.newer.is_none_or(|secs| age <= secs)
    }
}

/// Apply a scroll key to `offset`; false when `code` is not one. The views clamp the result.
fn scroll_key(code: KeyCode, offset: &mut u16, page: u16) -> bool {
    *offset = match code {
        KeyCode::Up | KeyCode::Char('k') => offset.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => offset.saturating_add(1),
        KeyCode::PageUp => offset.saturating_sub(page),
        KeyCode::PageDown | KeyCode::Char(' ') => offset.saturating_add(page),
        KeyCode::Home => 0,
        KeyCode::End => u16::MAX,
        _ => return false,
    };
    true
}

pub enum Pending {
    /// Session paths to move to the trash.
    Trash(Vec<PathBuf>),
    /// Session paths whose owner becomes the signed-in account.
    Claim(Vec<PathBuf>),
    /// Trash item dirs to delete for good.
    Purge(Vec<PathBuf>),
    /// Session paths to move into project folder `dir`, recording `cwd`; `name` is its tab label.
    Move { targets: Vec<PathBuf>, dir: PathBuf, cwd: String, name: String },
}

pub enum Stage {
    Loading,
    Browse,
    Filter,
    /// Full transcript of the cursor session, drawn over the list.
    Detail,
    Trash,
    /// Picking the folder to move these session paths to.
    MoveTo(Vec<PathBuf>),
    Confirm(Pending),
}

pub struct Model {
    pub root:          PathBuf,
    pub stage:         Stage,
    pub sessions:      Vec<Session>,
    /// Indices into `sessions` matching `group` and `filter`, in display order.
    pub visible:       Vec<usize>,
    pub selected:      HashSet<PathBuf>,
    pub live:          HashSet<String>,
    /// Signed-in `(accountUuid, organizationUuid)`; None when `.claude.json` has no account.
    pub me:            Option<(String, String)>,
    /// Project folders holding a session that passes `filter`, most recently used first.
    /// `group` 0 means all; n means `groups[n - 1]`.
    pub groups:        Vec<PathBuf>,
    /// Tab label for each entry of `groups`.
    group_names:       Vec<String>,
    pub group:         usize,
    pub filter:        String,
    /// Term of `filter` that could not be understood, for the info row.
    pub filter_error:  Option<String>,
    /// Key guide overlay is showing, scrolled to `help_scroll`.
    pub help:          bool,
    pub help_scroll:   u16,
    pub list:          ListState,
    pub trash:         Vec<TrashItem>,
    pub trash_list:    ListState,
    /// Selected trash items, by their dir.
    pub trash_selected: HashSet<PathBuf>,
    pub choice:        SelectState,
    /// Folders `m` can move to: `(dir, cwd, name)`, most recently used first.
    pub move_dests:    Vec<(PathBuf, String, String)>,
    pub move_list:     ListState,
    pub preview:       Vec<(bool, String)>,
    preview_for:       Option<PathBuf>,
    pub detail:        Vec<(bool, String)>,
    /// First visible line of the detail view; the view clamps it to the content each draw.
    pub detail_scroll: u16,
    /// Rows the detail view showed last draw, for page-sized scrolling.
    pub detail_page:   u16,
    /// (parsed, total) while scanning.
    pub progress:      (usize, usize),
    rx:                Option<Receiver<ScanEvent>>,
    pub status:        String,
    pub palette:       Palette,
    /// Index of `palette` in `Palette::presets()`; `t` cycles it.
    theme:             usize,
    pub spinner:       Spinner,
    pub spinner_state: SpinnerState,
    pub should_quit:   bool,
    pub hits:          Hits,
    /// Time and row of the last list click, to spot a double-click.
    last_click:        Option<(Instant, usize)>,
}

fn choice(options: usize) -> SelectState {
    let mut state = SelectState::new(options);
    state.set_focused(true);
    state
}

fn step(list: &mut ListState, len: usize, delta: isize) {
    let cur = list.selected().unwrap_or(0) as isize;
    list.select((len > 0).then(|| cur.saturating_add(delta).clamp(0, len as isize - 1) as usize));
}

/// Apply a list-movement key to `list`; false when `code` is not one.
fn list_key(code: KeyCode, list: &mut ListState, len: usize) -> bool {
    let delta = match code {
        KeyCode::Up | KeyCode::Char('k') => -1,
        KeyCode::Down | KeyCode::Char('j') => 1,
        KeyCode::PageUp => -10,
        KeyCode::PageDown => 10,
        KeyCode::Home => isize::MIN,
        KeyCode::End => isize::MAX,
        _ => return false,
    };
    step(list, len, delta);
    true
}

fn toggle(selected: &mut HashSet<PathBuf>, path: PathBuf) {
    if !selected.remove(&path) {
        selected.insert(path);
    }
}

/// Select everything in `shown`, or unselect it all when it already is.
fn toggle_all(selected: &mut HashSet<PathBuf>, shown: Vec<PathBuf>) {
    if shown.iter().all(|path| selected.contains(path)) {
        selected.retain(|path| !shown.contains(path));
    } else {
        selected.extend(shown);
    }
}

/// Last component of the session's working directory. Splits on either separator on every
/// platform, so a Windows-recorded cwd also reads right elsewhere.
pub fn project(s: &Session) -> &str {
    s.cwd.rsplit(['/', '\\']).find(|part| !part.is_empty()).unwrap_or(&s.cwd)
}

impl Model {
    pub fn new(root: PathBuf) -> Self {
        let palette = Palette::charm();
        let theme = Palette::presets().iter().position(|(name, _)| name.eq_ignore_ascii_case("charm")).unwrap_or(0);
        Self {
            rx: Some(sessions::scan(root.clone())),
            live: sessions::live_ids(&root),
            me: sessions::current_account(&root),
            trash: sessions::list_trash(&root),
            root,
            stage: Stage::Loading,
            sessions: Vec::new(),
            visible: Vec::new(),
            selected: HashSet::new(),
            groups: Vec::new(),
            group_names: Vec::new(),
            group: 0,
            filter: String::new(),
            filter_error: None,
            help: false,
            help_scroll: 0,
            list: ListState::default(),
            trash_list: ListState::default(),
            trash_selected: HashSet::new(),
            choice: choice(2),
            move_dests: Vec::new(),
            move_list: ListState::default(),
            preview: Vec::new(),
            preview_for: None,
            detail: Vec::new(),
            detail_scroll: 0,
            detail_page: 1,
            progress: (0, 0),
            status: String::new(),
            spinner: Spinner::default().style(Style::default().fg(palette.primary)),
            spinner_state: SpinnerState::new(SpinnerType::Dot),
            palette,
            theme,
            should_quit: false,
            hits: Hits::default(),
            last_click: None,
        }
    }

    /// How long the host may wait for input before the next frame: fast while the spinner
    /// runs, slow otherwise (only the age column changes on its own).
    pub fn frame_interval(&self) -> std::time::Duration {
        std::time::Duration::from_millis(if matches!(self.stage, Stage::Loading) { 80 } else { 1000 })
    }

    pub fn cursor(&self) -> Option<&Session> {
        self.visible.get(self.list.selected()?).map(|&i| &self.sessions[i])
    }

    /// Owned by an account other than the signed-in one. Sessions with no owner record, or an
    /// unknown signed-in account, are not flagged.
    pub fn foreign(&self, s: &Session) -> bool {
        matches!((&self.me, &s.owner), (Some((me, _)), Some(owner)) if me != owner)
    }

    /// Tab labels: `[all]`, then one per folder in `groups`.
    pub fn group_labels(&self) -> Vec<&str> {
        std::iter::once("[all]").chain(self.group_names.iter().map(String::as_str)).collect()
    }

    /// Rebuild `groups` and `visible` after `sessions`, `group` or `filter` changed.
    fn refilter(&mut self) {
        let query = Query::parse(&self.filter);
        self.filter_error.clone_from(&query.error);
        let matching: Vec<usize> = (0..self.sessions.len()).filter(|&i| query.matches(&self.sessions[i])).collect();

        // Tabs are the folders the filter leaves something in.
        let current = self.group.checked_sub(1).and_then(|i| self.groups.get(i).cloned());
        // Each tab is named after the newest matching session in its folder.
        let mut seen = HashSet::new();
        (self.groups, self.group_names) = matching
            .iter()
            .map(|&i| &self.sessions[i])
            .filter_map(|s| Some((s.path.parent()?, s)))
            .filter(|(dir, _)| seen.insert(*dir))
            .map(|(dir, s)| (dir.to_path_buf(), project(s).to_string()))
            .unzip();
        // Follow the active folder by path; fall back to [all] when it no longer has a tab.
        self.group = current.and_then(|c| self.groups.iter().position(|g| *g == c)).map_or(0, |i| i + 1);

        let folder = self.group.checked_sub(1).map(|i| self.groups[i].as_path());
        self.visible =
            matching.into_iter().filter(|&i| folder.is_none() || self.sessions[i].path.parent() == folder).collect();
        step(&mut self.list, self.visible.len(), 0);
    }

    fn reload_trash(&mut self) {
        self.trash = sessions::list_trash(&self.root);
        self.trash_selected.retain(|dir| self.trash.iter().any(|item| item.dir == *dir));
        step(&mut self.trash_list, self.trash.len(), 0);
    }

    fn sort(&mut self) {
        self.sessions.sort_by_key(|s| std::cmp::Reverse(s.mtime));
    }

    /// Drain scan results and keep the preview in sync with the cursor. Call once per frame.
    pub fn apply(&mut self) {
        if let Some(rx) = self.rx.take() {
            let mut done = false;
            for event in rx.try_iter() {
                match event {
                    ScanEvent::Total(n) => self.progress.1 = n,
                    ScanEvent::Parsed(s) => {
                        self.progress.0 += 1;
                        self.sessions.extend(s);
                    }
                    ScanEvent::Done => done = true,
                }
            }
            if done {
                self.sort();
                sessions::save_cache(&self.root, &self.sessions);
                self.stage = Stage::Browse;
                self.refilter();
            } else {
                self.rx = Some(rx);
            }
        }
        let current = self.cursor().map(|s| s.path.clone());
        if current != self.preview_for {
            self.preview = current.as_ref().map(|p| sessions::preview(p, PREVIEW_MESSAGES)).unwrap_or_default();
            self.preview_for = current;
        }
    }

    pub fn handle(&mut self, code: KeyCode) {
        self.status.clear();
        // The key guide scrolls; any other key dismisses it without acting. `?` opens it,
        // except while typing a filter, where it is text (and regex syntax).
        if self.help {
            self.help = scroll_key(code, &mut self.help_scroll, 10);
            return;
        }
        if code == KeyCode::Char('?') && !matches!(self.stage, Stage::Filter) {
            (self.help, self.help_scroll) = (true, 0);
            return;
        }
        match self.stage {
            Stage::Loading => self.should_quit = matches!(code, KeyCode::Esc | KeyCode::Char('q')),
            Stage::Browse => self.browse(code),
            Stage::Filter => self.filter_key(code),
            Stage::Detail => self.detail_key(code),
            Stage::Trash => self.trash_view(code),
            Stage::MoveTo(_) => self.move_key(code),
            Stage::Confirm(_) => self.confirm(code),
        }
    }

    fn browse(&mut self, code: KeyCode) {
        if list_key(code, &mut self.list, self.visible.len()) {
            return;
        }
        match code {
            KeyCode::Left => self.switch_group(-1),
            KeyCode::Right => self.switch_group(1),
            KeyCode::Char(' ') => {
                if let Some(path) = self.cursor().map(|s| s.path.clone()) {
                    toggle(&mut self.selected, path);
                }
            }
            KeyCode::Char('a') => {
                let shown = self.visible.iter().map(|&i| self.sessions[i].path.clone()).collect();
                toggle_all(&mut self.selected, shown);
            }
            KeyCode::Enter => {
                if let Some(path) = self.cursor().map(|s| s.path.clone()) {
                    self.detail = sessions::transcript(&path);
                    self.detail_scroll = 0;
                    self.stage = Stage::Detail;
                }
            }
            KeyCode::Char('/') => self.stage = Stage::Filter,
            KeyCode::Char('d') => self.ask_trash(),
            KeyCode::Char('c') => self.ask_claim(),
            KeyCode::Char('m') => self.ask_move(),
            KeyCode::Char('y') => self.copy_resume(),
            // ponytail: theme lasts for this run only; persist the name if that gets annoying.
            KeyCode::Char('t') => {
                let mut presets = Palette::presets();
                self.theme = (self.theme + 1) % presets.len();
                let (name, palette) = presets.swap_remove(self.theme);
                self.spinner = Spinner::default().style(Style::default().fg(palette.primary));
                self.palette = palette;
                self.status = format!("theme: {name}");
            }
            KeyCode::Tab => {
                self.reload_trash();
                self.stage = Stage::Trash;
            }
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.refilter();
            }
            KeyCode::Esc | KeyCode::Char('q') => self.should_quit = true,
            _ => {}
        }
    }

    pub fn mouse(&mut self, ev: Mouse) {
        self.status.clear();
        let (col, row) = match ev {
            Mouse::Click { col, row } | Mouse::Wheel { col, row, .. } => (col, row),
        };
        if let Mouse::Wheel { down, .. } = ev {
            let delta = if down { WHEEL_ROWS } else { -WHEEL_ROWS };
            let scroll = |offset: &mut u16| {
                *offset = offset.saturating_add_signed(delta as i16);
            };
            match self.stage {
                _ if self.help => scroll(&mut self.help_scroll),
                Stage::Detail => scroll(&mut self.detail_scroll),
                Stage::Browse | Stage::Filter => step(&mut self.list, self.visible.len(), delta),
                Stage::Trash => step(&mut self.trash_list, self.trash.len(), delta),
                Stage::MoveTo(_) => step(&mut self.move_list, self.move_dests.len(), delta),
                Stage::Confirm(_) if down => self.choice.next(),
                Stage::Confirm(_) => self.choice.prev(),
                Stage::Loading => {}
            }
            return;
        }
        if self.help {
            self.help = false; // like any key that is not a scroll key
            return;
        }
        if let Stage::Confirm(_) = self.stage {
            let option = self.hits.options.filter(|&body| contains(body, col, row)).map(|body| row - body.y);
            if let Some(i @ (1 | 2)) = option {
                self.choice.set_cursor(i as usize - 1);
                self.resolve(i == 2);
            }
            return;
        }
        if !matches!(self.stage, Stage::Browse | Stage::Filter | Stage::Trash | Stage::MoveTo(_)) {
            return;
        }
        if matches!(self.stage, Stage::Browse | Stage::Filter) && row == self.hits.tab_row {
            if let Some(&(_, _, group)) = self.hits.tabs.iter().find(|&&(start, end, _)| col >= start && col < end) {
                self.group = group;
                self.list = ListState::default();
                self.refilter();
            }
            return;
        }
        if !contains(self.hits.list, col, row) {
            return;
        }
        let index = self.hits.list_offset + (row - self.hits.list.y) as usize;
        let (list, len) = match self.stage {
            Stage::Trash => (&mut self.trash_list, self.trash.len()),
            Stage::MoveTo(_) => (&mut self.move_list, self.move_dests.len()),
            _ => (&mut self.list, self.visible.len()),
        };
        if index >= len {
            return;
        }
        list.select(Some(index));
        let double = self.last_click.is_some_and(|(at, i)| i == index && at.elapsed() < DOUBLE_CLICK);
        self.last_click = (!double).then(|| (Instant::now(), index));
        // The first columns hold the cursor mark and `[x]`: a click there toggles selection.
        let on_mark = col < self.hits.list.x + 5;
        match self.stage {
            Stage::Trash if on_mark => {
                let dir = self.trash[index].dir.clone();
                toggle(&mut self.trash_selected, dir);
            }
            Stage::Browse | Stage::Filter if on_mark => {
                let path = self.sessions[self.visible[index]].path.clone();
                toggle(&mut self.selected, path);
            }
            Stage::Browse | Stage::Filter if double => {
                self.stage = Stage::Browse;
                self.browse(KeyCode::Enter);
            }
            Stage::MoveTo(_) if double => self.move_key(KeyCode::Enter),
            _ => {}
        }
    }

    /// Cycle `[all]` → folders → `[all]`, wrapping in both directions.
    fn switch_group(&mut self, delta: isize) {
        let count = self.groups.len() as isize + 1;
        self.group = (self.group as isize + delta).rem_euclid(count) as usize;
        self.list = ListState::default();
        self.refilter();
    }

    fn filter_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Up => step(&mut self.list, self.visible.len(), -1),
            KeyCode::Down => step(&mut self.list, self.visible.len(), 1),
            // The filter box has no text cursor, so the arrows stay on folder tabs.
            KeyCode::Left => return self.switch_group(-1),
            KeyCode::Right => return self.switch_group(1),
            KeyCode::Enter => self.stage = Stage::Browse,
            KeyCode::Esc => {
                self.filter.clear();
                self.stage = Stage::Browse;
            }
            KeyCode::Backspace => {
                self.filter.pop();
            }
            KeyCode::Char(c) => self.filter.push(c),
            _ => return,
        }
        self.refilter();
    }

    fn detail_key(&mut self, code: KeyCode) {
        if scroll_key(code, &mut self.detail_scroll, self.detail_page) {
            return;
        }
        match code {
            KeyCode::Char('y') => self.copy_resume(),
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
                self.detail = Vec::new();
                self.stage = Stage::Browse;
            }
            _ => {}
        }
    }

    /// Paths an action applies to: the selection, or the cursor row when nothing is selected,
    /// narrowed to sessions that are not in use and pass `keep`.
    fn targets(&mut self, keep: impl Fn(&Self, &Session) -> bool) -> Vec<PathBuf> {
        self.live = sessions::live_ids(&self.root);
        let cursor = self.cursor().map(|s| &s.path);
        self.sessions
            .iter()
            .filter(|s| if self.selected.is_empty() { cursor == Some(&s.path) } else { self.selected.contains(&s.path) })
            .filter(|s| !s.active(&self.live) && keep(self, s))
            .map(|s| s.path.clone())
            .collect()
    }

    fn ask_trash(&mut self) {
        let targets = self.targets(|_, _| true);
        if targets.is_empty() {
            self.status = "nothing to trash (sessions in use are protected)".into();
        } else {
            self.choice = choice(2);
            self.stage = Stage::Confirm(Pending::Trash(targets));
        }
    }

    fn ask_claim(&mut self) {
        if self.me.is_none() {
            self.status = "no signed-in account found in .claude.json".into();
            return;
        }
        let targets = self.targets(Self::foreign);
        if targets.is_empty() {
            self.status = "nothing to claim (already yours, no owner recorded, or in use)".into();
        } else {
            self.choice = choice(2);
            self.stage = Stage::Confirm(Pending::Claim(targets));
        }
    }

    fn ask_move(&mut self) {
        let targets = self.targets(|_, _| true);
        if targets.is_empty() {
            self.status = "nothing to move (sessions in use are protected)".into();
            return;
        }
        // Every folder with a session, filtered out or not, named after its newest session;
        // a folder that already holds every target is no destination.
        let mut seen = HashSet::new();
        self.move_dests = self
            .sessions
            .iter()
            .filter_map(|s| Some((s.path.parent()?, s)))
            .filter(|(dir, _)| seen.insert(*dir))
            .filter(|(dir, _)| !targets.iter().all(|t| t.parent() == Some(*dir)))
            .map(|(dir, s)| (dir.to_path_buf(), s.cwd.clone(), project(s).to_string()))
            .collect();
        if self.move_dests.is_empty() {
            self.status = "no other folder to move to".into();
            return;
        }
        self.move_list = ListState::default().with_selected(Some(0));
        self.stage = Stage::MoveTo(targets);
    }

    fn move_key(&mut self, code: KeyCode) {
        if list_key(code, &mut self.move_list, self.move_dests.len()) {
            return;
        }
        match code {
            KeyCode::Enter => {
                let Some((dir, cwd, name)) = self.move_list.selected().and_then(|i| self.move_dests.get(i)).cloned()
                else {
                    return;
                };
                if let Stage::MoveTo(targets) = std::mem::replace(&mut self.stage, Stage::Browse) {
                    self.choice = choice(2);
                    self.stage = Stage::Confirm(Pending::Move { targets, dir, cwd, name });
                }
            }
            KeyCode::Esc | KeyCode::Char('q') => self.stage = Stage::Browse,
            _ => {}
        }
    }

    fn trash_view(&mut self, code: KeyCode) {
        if list_key(code, &mut self.trash_list, self.trash.len()) {
            return;
        }
        let dirs = || self.trash.iter().map(|item| item.dir.clone());
        let cursor = self.trash_list.selected().and_then(|i| dirs().nth(i));
        // What r / x act on: the selection, or the cursor row when nothing is selected.
        let targets: Vec<PathBuf> = if self.trash_selected.is_empty() {
            cursor.iter().cloned().collect()
        } else {
            dirs().filter(|dir| self.trash_selected.contains(dir)).collect()
        };
        match code {
            KeyCode::Char(' ') => cursor.into_iter().for_each(|dir| toggle(&mut self.trash_selected, dir)),
            KeyCode::Char('a') => {
                let all = dirs().collect();
                toggle_all(&mut self.trash_selected, all);
            }
            KeyCode::Char('r') => self.empty_trash(targets, true),
            KeyCode::Char('x') if !targets.is_empty() => {
                self.choice = choice(2);
                self.stage = Stage::Confirm(Pending::Purge(targets));
            }
            KeyCode::Tab | KeyCode::Esc => self.stage = Stage::Browse,
            KeyCode::Char('q') => self.should_quit = true,
            _ => {}
        }
    }

    /// Restore (or, with `restore` false, permanently delete) the trash items in `dirs`.
    fn empty_trash(&mut self, dirs: Vec<PathBuf>, restore: bool) {
        let verb = if restore { "restored" } else { "purged" };
        self.batch(dirs, verb, "", |m, dir| {
            let item = m.trash.iter().find(|item| item.dir == dir)?;
            let result = if restore { sessions::restore(item) } else { sessions::purge(item).map_err(Into::into) };
            if result.is_ok()
                && restore
                && let Ok(session) = sessions::parse(&item.original)
            {
                m.sessions.push(session);
            }
            Some(result)
        });
        self.sort();
        self.reload_trash();
        self.refilter();
    }

    fn confirm(&mut self, code: KeyCode) {
        let yes = match code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.choice.prev();
                return;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.choice.next();
                return;
            }
            KeyCode::Enter => self.choice.selected() == 1,
            KeyCode::Char('y') => true,
            KeyCode::Esc | KeyCode::Char('n') => false,
            _ => return,
        };
        self.resolve(yes);
    }

    /// Answer the pending question.
    fn resolve(&mut self, yes: bool) {
        match std::mem::replace(&mut self.stage, Stage::Browse) {
            Stage::Confirm(Pending::Trash(targets)) if yes => self.trash_sessions(targets),
            Stage::Confirm(Pending::Claim(targets)) if yes => self.claim_sessions(targets),
            Stage::Confirm(Pending::Move { targets, dir, cwd, .. }) if yes => self.move_sessions(targets, &dir, &cwd),
            Stage::Confirm(Pending::Purge(dirs)) => {
                if yes {
                    self.empty_trash(dirs, false);
                }
                self.stage = Stage::Trash;
            }
            _ => {}
        }
    }

    /// Run `action` on each item (None: item is gone, skip it) and report the outcome in
    /// `status`: `"<verb> <done><ok_tail>"`, or the failure count and first error.
    fn batch<T>(
        &mut self,
        items: Vec<T>,
        verb: &str,
        ok_tail: &str,
        mut action: impl FnMut(&mut Self, T) -> Option<anyhow::Result<()>>,
    ) {
        let (mut done, mut failed, mut first) = (0, 0, None);
        for item in items {
            match action(self, item) {
                None => {}
                Some(Ok(())) => done += 1,
                Some(Err(e)) => {
                    failed += 1;
                    first.get_or_insert(format!("{e:#}"));
                }
            }
        }
        self.status = match first {
            None => format!("{verb} {done}{ok_tail}"),
            Some(e) => format!("{verb} {done}, {failed} failed: {e}"),
        };
    }

    fn index_of(&self, path: &Path) -> Option<usize> {
        self.sessions.iter().position(|s| s.path == path)
    }

    fn trash_sessions(&mut self, targets: Vec<PathBuf>) {
        self.batch(targets, "trashed", " — tab to view / restore", |m, path| {
            let i = m.index_of(&path)?;
            Some(sessions::trash(&m.root, &m.sessions[i]).map(|()| {
                m.sessions.remove(i);
                m.selected.remove(&path);
            }))
        });
        self.reload_trash();
        self.refilter();
    }

    fn move_sessions(&mut self, targets: Vec<PathBuf>, dir: &Path, cwd: &str) {
        self.batch(targets, "moved", " session(s)", |m, path| {
            let i = m.index_of(&path)?;
            if path.parent() == Some(dir) {
                return None;
            }
            Some((|| {
                let new = sessions::move_session(&m.root, &m.sessions[i], dir, cwd)?;
                m.selected.remove(&path);
                m.sessions[i] = sessions::parse(&new)?;
                Ok(())
            })())
        });
        // The mtime is kept, so the order stands. Paths changed: save so the next launch need not re-parse.
        sessions::save_cache(&self.root, &self.sessions);
        self.refilter();
    }

    fn claim_sessions(&mut self, targets: Vec<PathBuf>) {
        let Some((account, org)) = self.me.clone() else { return };
        self.batch(targets, "claimed", " session(s)", |m, path| {
            let i = m.index_of(&path)?;
            Some((|| {
                sessions::set_owner(&m.root, &m.sessions[i], &account, &org)?;
                m.sessions[i] = sessions::parse(&path)?;
                Ok(())
            })())
        });
        // A claim keeps size and mtime, so the cache cannot notice it by itself.
        sessions::save_cache(&self.root, &self.sessions);
    }

    fn copy_resume(&mut self) {
        let Some(s) = self.cursor() else { return };
        let command = resume_command(&s.cwd, &s.uuid);
        self.status = match copy_to_clipboard(&command) {
            Ok(()) => format!("copied: {command}"),
            Err(e) => format!("copy failed ({e}): {command}"),
        };
    }
}

/// Command that resumes the session. Windows: `pushd`, which also switches drive and works in
/// cmd, PowerShell 7 and Git Bash (`cd` does neither in cmd, `cd /d` breaks the other two).
/// Elsewhere: a POSIX shell, single-quoted so `$` and backticks stay literal.
pub(crate) fn resume_command(cwd: &str, uuid: &str) -> String {
    if cfg!(windows) {
        format!("pushd \"{cwd}\" && claude --resume {uuid}")
    } else {
        format!("cd '{}' && claude --resume {uuid}", cwd.replace('\'', r"'\''"))
    }
}

// ponytail: shells out to the platform clipboard tool (clip.exe reads the console codepage, so a
// non-ASCII cwd may arrive garbled); swap in the arboard crate if that matters.
fn copy_to_clipboard(text: &str) -> std::io::Result<()> {
    let tools: &[&[&str]] = if cfg!(windows) {
        &[&["clip"]]
    } else if cfg!(target_os = "macos") {
        &[&["pbcopy"]]
    } else {
        &[&["wl-copy"], &["xclip", "-selection", "clipboard"]]
    };
    let mut last = std::io::Error::other("no clipboard tool");
    for tool in tools {
        let spawned = Command::new(tool[0])
            .args(&tool[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        match spawned {
            Ok(mut child) => {
                // Dropping stdin closes it, so the tool sees end of input.
                let written = child.stdin.take().map_or(Ok(()), |mut stdin| stdin.write_all(text.as_bytes()));
                // A tool that runs but fails (wl-copy outside Wayland, xclip with no display)
                // falls through to the next one.
                let status = child.wait()?;
                last = match written {
                    Ok(()) if status.success() => return Ok(()),
                    Ok(()) => std::io::Error::other(format!("{} exited with {status}", tool[0])),
                    Err(e) => e,
                };
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::tests::{ACCOUNT_JSON, OLD, OWNER_LINE, USER_LINE, backdate, fixture};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn screen(m: &mut Model) -> String {
        screen_sized(m, 140, 20)
    }

    fn screen_sized(m: &mut Model, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| crate::view::view(frame, m)).unwrap();
        terminal.backend().buffer().content().iter().map(|cell| cell.symbol()).collect()
    }

    fn loaded(root: PathBuf) -> Model {
        let mut m = Model::new(root);
        assert!(screen(&mut m).contains("Scanning sessions"));
        while matches!(m.stage, Stage::Loading) {
            m.apply();
            std::thread::yield_now();
        }
        m.apply();
        m
    }

    /// Drives the real key handler and view over a fake Claude home: filter, trash, restore.
    #[test]
    fn browse_trash_restore_flow() {
        let (root, path) = fixture("flow", &[USER_LINE], OLD);
        let mut m = loaded(root);
        let shown = screen(&mut m);
        assert!(shown.contains("first prompt here") && shown.contains("1 sessions"), "{shown}");

        m.handle(KeyCode::Char('/'));
        "zzz".chars().for_each(|c| m.handle(KeyCode::Char(c)));
        assert!(m.visible.is_empty());
        screen(&mut m); // empty list must still draw
        m.handle(KeyCode::Esc);
        assert_eq!(m.visible.len(), 1);

        m.handle(KeyCode::Char('d'));
        assert!(screen(&mut m).contains("Move 1 session(s) to the trash?"));
        m.handle(KeyCode::Enter); // default choice is Cancel
        assert!(path.exists());

        m.handle(KeyCode::Char('d'));
        m.handle(KeyCode::Char('y'));
        assert!(!path.exists() && m.sessions.is_empty() && m.groups.is_empty());
        assert!(screen(&mut m).contains(" tab Trash 1 "));
        m.handle(KeyCode::Char('o')); // no longer a key
        assert!(matches!(m.stage, Stage::Browse));

        m.handle(KeyCode::Tab);
        assert!(screen(&mut m).contains("trash · 1 item(s)"));
        m.handle(KeyCode::Char('x'));
        m.handle(KeyCode::Esc); // declined purge keeps the item
        assert_eq!(m.trash.len(), 1);
        m.handle(KeyCode::Char('r'));
        assert!(path.exists() && m.trash.is_empty());
        assert_eq!(m.sessions.len(), 1);
    }

    #[test]
    fn trash_multi_select_and_jumps() {
        let (root, path, second) = two_folders("multi");
        let mut m = loaded(root);
        let trash_both = |m: &mut Model| {
            for key in [KeyCode::Char('a'), KeyCode::Char('d'), KeyCode::Char('y'), KeyCode::Tab] {
                m.handle(key);
            }
        };

        // Home / End jump in the session list, and are harmless on an empty one.
        m.handle(KeyCode::End);
        assert_eq!(m.list.selected(), Some(1));
        m.handle(KeyCode::Home);
        assert_eq!(m.list.selected(), Some(0));
        trash_both(&mut m);
        assert!(!path.exists() && !second.exists() && matches!(m.stage, Stage::Trash));
        assert_eq!((m.list.selected(), m.trash.len()), (None, 2));

        // Same keys in the trash list.
        m.handle(KeyCode::End);
        assert_eq!(m.trash_list.selected(), Some(1));
        m.handle(KeyCode::Home);
        // Space toggles the cursor row, whatever is already selected.
        m.handle(KeyCode::Char(' '));
        m.handle(KeyCode::Down);
        m.handle(KeyCode::Char(' '));
        assert_eq!(m.trash_selected.len(), 2);
        m.handle(KeyCode::Char(' '));
        let first_row = m.trash[0].dir.clone();
        assert_eq!(m.trash_selected.iter().collect::<Vec<_>>(), vec![&first_row]);
        m.handle(KeyCode::Char(' '));
        m.handle(KeyCode::Home);
        // A declined purge of the whole selection keeps everything.
        assert!(screen(&mut m).contains("2 selected"));
        m.handle(KeyCode::Char('x'));
        assert!(screen(&mut m).contains("Delete 2 trashed session(s) permanently?"));
        m.handle(KeyCode::Esc);
        assert_eq!((m.trash.len(), m.trash_selected.len()), (2, 2));
        // Restore the whole selection.
        m.handle(KeyCode::Char('r'));
        assert!(path.exists() && second.exists() && m.trash.is_empty() && m.trash_selected.is_empty());
        assert_eq!((m.sessions.len(), m.status.as_str()), (2, "restored 2"));

        // Trash both again, then purge only the one selected row.
        m.handle(KeyCode::Tab);
        trash_both(&mut m);
        m.handle(KeyCode::Char(' '));
        assert_eq!(m.trash_selected.len(), 1);
        m.handle(KeyCode::Char('x'));
        m.handle(KeyCode::Char('y'));
        assert_eq!((m.trash.len(), m.status.as_str()), (1, "purged 1"));
        assert!(matches!(m.stage, Stage::Trash) && m.trash_selected.is_empty());
        // With nothing selected, the cursor row is the target.
        m.handle(KeyCode::Char('r'));
        assert!(m.trash.is_empty() && m.sessions.len() == 1);
    }

    #[test]
    fn resume_command_quoting() {
        if cfg!(windows) {
            assert_eq!(resume_command(r"D:\proj", "id"), r#"pushd "D:\proj" && claude --resume id"#);
        } else {
            assert_eq!(resume_command("/home/u/a$b'c", "id"), r"cd '/home/u/a$b'\''c' && claude --resume id");
        }
    }

    #[test]
    fn spans() {
        let (day, hour) = (86_400, 3_600);
        let good = [
            ("30D", 30 * day),
            ("2w", 14 * day),
            ("1M", 30 * day),
            ("1Y", 365 * day),
            ("T12H", 12 * hour),
            ("1DT12H", 36 * hour),
            ("T30M", 1_800),
            ("t1h30m15s", 5_415),
        ];
        for (text, secs) in good {
            assert_eq!(span_secs(text), Some(secs), "{text}");
        }
        for bad in ["", "30", "D", "12H", "T", "x", "1D2", "1S", "99999999999999999999D", "999999999999999Y"] {
            assert_eq!(span_secs(bad), None, "{bad}");
        }
    }

    /// Fake home with two folders: `proj` (newer session, owned by another account) and `other`.
    fn two_folders(name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let (root, path) = fixture(name, &[OWNER_LINE, USER_LINE], OLD);
        std::fs::write(root.join(".claude.json"), ACCOUNT_JSON).unwrap();
        let other = root.join("projects").join("D--other");
        std::fs::create_dir_all(&other).unwrap();
        let second = other.join("99999999-0000-0000-0000-000000000000.jsonl");
        std::fs::write(&second, r#"{"type":"user","cwd":"D:\\other","message":{"content":"second session"}}"#).unwrap();
        backdate(&second, OLD * 2);
        (root, path, second)
    }

    #[test]
    fn filter_queries_and_key_guide() {
        let (root, path, second) = two_folders("query");
        let mut m = loaded(root);
        let shown = |m: &mut Model, filter: &str| -> Vec<PathBuf> {
            m.filter = filter.into();
            m.refilter();
            m.visible.iter().map(|&i| m.sessions[i].path.clone()).collect()
        };
        let (first, other, both) = (vec![path.clone()], vec![second.clone()], vec![path, second]);
        let none: Vec<PathBuf> = Vec::new();

        // Text terms: any may match, case-insensitively; blank terms are ignored.
        assert_eq!(shown(&mut m, "FIRST"), first);
        assert_eq!(shown(&mut m, "nomatch, second"), other);
        assert_eq!(shown(&mut m, "first, second"), both);
        assert_eq!(shown(&mut m, " , ,"), both);
        assert_eq!(shown(&mut m, "regex:^SECOND s"), other);
        assert_eq!(shown(&mut m, "regex:^first|^second"), both);
        assert_eq!(shown(&mut m, "nomatch, regex:prompt\\s+here$"), first);
        // Folder terms match the folder name; they combine with text terms.
        assert_eq!(shown(&mut m, "group:other"), other);
        assert_eq!(shown(&mut m, "group:regex:^pro, group:nothing"), first);
        assert_eq!(shown(&mut m, "group:proj, group:other, second"), other);
        assert_eq!(shown(&mut m, "group:proj, second"), none);
        // Age terms: the fixtures were last written 1 h (proj) and 2 h (other) ago.
        assert_eq!(shown(&mut m, "older:T90M"), other);
        assert_eq!(shown(&mut m, "newer:T90M"), first);
        assert_eq!(shown(&mut m, "older:T30M, newer:T90M"), first);
        assert_eq!(shown(&mut m, "older:1D"), none);
        assert_eq!(shown(&mut m, "older:t30m, group:other"), other);
        // Same-kind spans are alternatives, whatever their order.
        assert_eq!(shown(&mut m, "older:T90M, older:T30M"), both);
        assert_eq!(shown(&mut m, "older:T30M, older:T90M"), both);
        assert_eq!(shown(&mut m, "newer:T3H, newer:T90M"), both);
        // A term that cannot be understood matches nothing and is reported, not a panic.
        assert_eq!(shown(&mut m, "regex:(unclosed"), none);
        assert_eq!(m.filter_error.as_deref(), Some("regex:(unclosed"));
        assert!(screen(&mut m).contains("bad filter: regex:(unclosed"));
        assert_eq!(shown(&mut m, "first, regex:(unclosed"), first);
        assert_eq!(shown(&mut m, "older:soon"), none);
        assert_eq!(m.filter_error.as_deref(), Some("older:soon"));
        assert_eq!(shown(&mut m, "newer:12H"), none); // hours need the T
        assert_eq!(shown(&mut m, ""), both);
        assert!(m.filter_error.is_none());

        // Folder tabs list only the folders the filter leaves something in.
        shown(&mut m, "group:other");
        assert_eq!(m.group_labels(), vec!["[all]", "other"]);
        shown(&mut m, "first");
        assert_eq!(m.group_labels(), vec!["[all]", "proj"]);
        shown(&mut m, "");
        assert_eq!(m.group_labels(), vec!["[all]", "proj", "other"]);

        // `?` opens the guide; it scrolls on a small terminal, and any other key only closes it.
        m.handle(KeyCode::Char('?'));
        let guide = screen_sized(&mut m, 60, 12);
        assert!(guide.contains("toggle selection") && !guide.contains("regex:<pattern>"), "{guide}");
        m.handle(KeyCode::Down);
        m.handle(KeyCode::Down);
        m.handle(KeyCode::Down);
        m.handle(KeyCode::PageDown);
        let guide = screen_sized(&mut m, 60, 12);
        assert!(m.help && m.help_scroll == 13 && guide.contains("regex:<pattern>"), "{guide}");
        m.handle(KeyCode::PageDown);
        m.handle(KeyCode::PageDown);
        m.handle(KeyCode::PageDown);
        screen_sized(&mut m, 60, 12);
        let bottom = m.help_scroll;
        m.handle(KeyCode::PageDown);
        screen_sized(&mut m, 60, 12);
        assert_eq!(m.help_scroll, bottom); // clamped to the content
        m.handle(KeyCode::Char('d'));
        assert!(!m.help && matches!(m.stage, Stage::Browse));

        // `t` walks every built-in theme and comes back to the first; each one draws.
        let start = m.palette.primary;
        let themes = Palette::presets().len();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..themes {
            m.handle(KeyCode::Char('t'));
            assert!(m.status.starts_with("theme: ") && seen.insert(m.status.clone()), "{}", m.status);
            screen(&mut m);
        }
        assert!(themes > 1 && m.palette.primary == start);

        // While typing a filter, `?` is text and the arrows still switch folder.
        m.handle(KeyCode::Char('/'));
        m.handle(KeyCode::Char('?'));
        assert_eq!((m.help, m.filter.as_str()), (false, "?"));
        m.handle(KeyCode::Backspace);
        m.handle(KeyCode::Right);
        assert_eq!((m.group, m.filter.as_str(), m.visible.len()), (1, "", 1));
        assert!(matches!(m.stage, Stage::Filter));
    }

    #[test]
    fn move_to_folder_and_tab_counts() {
        let (root, path, second) = two_folders("move-tabs");
        let mut m = loaded(root);
        assert!(screen(&mut m).contains(" [all]  proj  other "));

        // The selection count shows on [all] and on the folder holding it.
        m.handle(KeyCode::Char(' '));
        assert!(screen(&mut m).contains(" [all](1)  proj(1)  other "));

        // Picker offers only the other folder; esc and a declined confirm change nothing.
        m.handle(KeyCode::Char('m'));
        assert!(matches!(m.stage, Stage::MoveTo(_)));
        assert_eq!(m.move_dests.iter().map(|d| d.2.as_str()).collect::<Vec<_>>(), vec!["other"]);
        m.handle(KeyCode::Esc);
        assert!(matches!(m.stage, Stage::Browse));
        m.handle(KeyCode::Char('m'));
        m.handle(KeyCode::Enter);
        assert!(screen(&mut m).contains("Move 1 session(s) to other?"));
        m.handle(KeyCode::Char('n'));
        assert!(path.exists() && matches!(m.stage, Stage::Browse));

        m.handle(KeyCode::Char('m'));
        m.handle(KeyCode::Enter);
        m.handle(KeyCode::Char('y'));
        let moved = second.parent().unwrap().join(path.file_name().unwrap());
        assert!(!path.exists() && moved.exists() && m.selected.is_empty(), "{}", m.status);
        assert_eq!(m.status, "moved 1 session(s)");
        assert_eq!(m.group_labels(), vec!["[all]", "other"]);
        assert_eq!(sessions::parse(&moved).unwrap().cwd, "D:\\other");
        assert!(m.sessions.iter().all(|s| project(s) == "other"));

        // Everything is in one folder now: nowhere left to go.
        m.handle(KeyCode::Char('a'));
        m.handle(KeyCode::Char('m'));
        assert_eq!((matches!(m.stage, Stage::Browse), m.status.as_str()), (true, "no other folder to move to"));
    }

    /// Clicks and wheel against the 140x20 layout: list rows start at (1, 4), the tabs are row 1,
    /// a confirm prompt's options are rows 4 and 5.
    #[test]
    fn mouse_clicks_and_wheel() {
        let (root, path, second) = two_folders("mouse");
        let mut m = loaded(root);
        let click = |m: &mut Model, col, row| {
            screen(m); // hits come from the last draw
            m.mouse(Mouse::Click { col, row });
        };
        let wheel = |m: &mut Model, down| {
            screen(m);
            m.mouse(Mouse::Wheel { col: 30, row: 5, down });
        };

        // Label click moves the cursor; a click on the mark toggles selection and the tab count.
        click(&mut m, 30, 5);
        assert_eq!(m.list.selected(), Some(1));
        m.last_click = None;
        click(&mut m, 3, 4);
        assert_eq!((m.list.selected(), m.selected.len()), (Some(0), 1));
        assert!(screen(&mut m).contains("proj(1)"));
        click(&mut m, 3, 4);
        assert!(m.selected.is_empty());
        // Below the last row: nothing.
        click(&mut m, 30, 9);
        assert_eq!(m.list.selected(), Some(0));

        // Wheel moves the cursor, clamped to the list.
        wheel(&mut m, true);
        assert_eq!(m.list.selected(), Some(1));
        wheel(&mut m, false);
        assert_eq!(m.list.selected(), Some(0));

        // Double-click opens the transcript; there the wheel scrolls and clicks do nothing.
        m.last_click = None;
        click(&mut m, 30, 4);
        click(&mut m, 30, 4);
        assert!(matches!(m.stage, Stage::Detail));
        wheel(&mut m, true);
        click(&mut m, 30, 4);
        assert!(matches!(m.stage, Stage::Detail));
        m.handle(KeyCode::Esc);

        // Clicking a tab switches folder.
        let tabs: String = screen(&mut m).chars().skip(140).take(140).collect();
        let other = tabs.find("other").unwrap() as u16;
        click(&mut m, other, 1);
        assert_eq!((m.group, m.cursor().map(|s| s.path.clone())), (2, Some(second.clone())));
        click(&mut m, 1, 1);
        assert_eq!(m.group, 0);

        // Confirm buttons: Cancel keeps the session, the other button trashes it.
        m.handle(KeyCode::Char('d'));
        click(&mut m, 2, 4);
        assert!(path.exists() && matches!(m.stage, Stage::Browse));
        m.handle(KeyCode::Char('d'));
        click(&mut m, 2, 5);
        assert!(!path.exists() && m.trash.len() == 1);

        // Trash view: the mark toggles selection there too.
        m.handle(KeyCode::Tab);
        click(&mut m, 3, 4);
        assert_eq!(m.trash_selected.len(), 1);
        m.handle(KeyCode::Char('r'));
        m.handle(KeyCode::Tab);
        assert!(path.exists());

        // Folder picker: a double-click picks the folder.
        m.handle(KeyCode::Home);
        m.handle(KeyCode::Char('m'));
        m.last_click = None;
        click(&mut m, 10, 4);
        click(&mut m, 10, 4);
        assert!(screen(&mut m).contains("Move 1 session(s) to "), "{}", screen(&mut m));
        m.handle(KeyCode::Esc);

        // The key guide: wheel scrolls it, a click closes it.
        m.handle(KeyCode::Char('?'));
        wheel(&mut m, true);
        assert!(m.help && m.help_scroll == 3);
        click(&mut m, 30, 4);
        assert!(!m.help);
    }

    /// Two folders, one session owned by another account: selection, groups, detail, claim.
    #[test]
    fn groups_detail_and_claim() {
        let (root, path, second) = two_folders("groups");
        let mut m = loaded(root);
        assert_eq!((m.visible.len(), m.group_labels()), (2, vec!["[all]", "proj", "other"]));
        assert!(screen(&mut m).contains("1 foreign"));

        // Space toggles in place.
        m.handle(KeyCode::Char(' '));
        assert_eq!((m.list.selected(), m.selected.len()), (Some(0), 1));
        m.handle(KeyCode::Char(' '));
        assert!(m.selected.is_empty());

        // Right walks the folders and wraps back to [all]; left wraps the other way.
        m.handle(KeyCode::Right);
        assert_eq!((m.group, m.visible.len(), m.cursor().map(|s| s.path.clone())), (1, 1, Some(path.clone())));
        m.handle(KeyCode::Right);
        assert_eq!((m.group, m.cursor().map(|s| s.path.clone())), (2, Some(second.clone())));
        m.handle(KeyCode::Right);
        assert_eq!((m.group, m.visible.len()), (0, 2));
        m.handle(KeyCode::Left);
        assert_eq!(m.group, 2);
        m.handle(KeyCode::Right);

        // Detail overlay opens over the list and closes with esc.
        m.handle(KeyCode::Enter);
        assert!(matches!(m.stage, Stage::Detail));
        let shown = screen(&mut m);
        assert_eq!(m.detail_scroll, 0); // opens at the top
        assert!(shown.contains("you  first  prompt") && shown.contains("owner: other account"), "{shown}");
        for key in [KeyCode::Up, KeyCode::PageDown, KeyCode::Home, KeyCode::End] {
            m.handle(key);
            screen(&mut m);
        }
        m.handle(KeyCode::Esc);
        assert!(matches!(m.stage, Stage::Browse));

        // The unowned session cannot be claimed; the foreign one can.
        m.handle(KeyCode::Down);
        m.handle(KeyCode::Char('c'));
        assert!(matches!(m.stage, Stage::Browse) && m.status.starts_with("nothing to claim"));
        m.handle(KeyCode::Up);
        assert!(m.foreign(m.cursor().unwrap()));
        m.handle(KeyCode::Char('c'));
        assert!(screen(&mut m).contains("Change owner of 1 session(s)"));
        m.handle(KeyCode::Char('y'));
        assert_eq!(m.cursor().unwrap().owner.as_deref(), Some("me"));
        assert!(!m.foreign(m.cursor().unwrap()) && m.status == "claimed 1 session(s)");
        assert_eq!(sessions::parse(&path).unwrap().owner.as_deref(), Some("me"));
    }
}
