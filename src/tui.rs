//! Keyboard console over `operator::Operator`: every run in one table, one run per page. It reads
//! and acts only through that API and `worker`, like the web server, so it can offer nothing they
//! would refuse. Runs start in detached workers: quitting never touches one.
//!
//! The terminal is restored by a drop guard on every exit path and by ratatui's panic hook.

use crate::operator::{
    Actions, Available, Control, Decision, LogTail, MAX_NOTE_BYTES, Operator, RunSummary, RunView,
    TaskState, clean,
};
use crate::project::{MAX_OBJECTIVE_BYTES, Registry};
use crate::state::{Result as StateResult, now_unix};
use crate::worker;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Padding, Paragraph, Row, Table, TableState,
};
use serde_json::Value;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(250);
const REFRESH: Duration = Duration::from_secs(2);
const LOG_BYTES: usize = 16 * 1024;

// The palette of web/app.css.
const INK: Color = Color::Rgb(0x0c, 0x0c, 0x0f);
const RAISE: Color = Color::Rgb(0x24, 0x21, 0x1a);
const RULE: Color = Color::Rgb(0x3a, 0x38, 0x42);
const TEXT: Color = Color::Rgb(0xe8, 0xe6, 0xe3);
const DIM: Color = Color::Rgb(0xab, 0xa8, 0xa1);
const MOON: Color = Color::Rgb(0xf0, 0xdf, 0xa8);
const OK: Color = Color::Rgb(0x9b, 0xc7, 0x85);
const WARN: Color = Color::Rgb(0xe4, 0xb5, 0x57);
const BAD: Color = Color::Rgb(0xe1, 0x84, 0x73);

const TABS: [&str; 6] = ["Overview", "Plan", "Activity", "Notes", "Events", "Logs"];
const LOGS: usize = 5;

enum Act {
    Control(Control),
    ApprovePlan(u32),
}

/// What the text being typed is for.
enum For {
    New { projects: Vec<Value>, sel: usize },
    Decide { id: String, decision: Decision },
    ChangePlan { id: String, revision: u32 },
}

enum Mode {
    Normal,
    Help,
    Confirm { act: Act, id: String, ask: String },
    Edit { what: For, text: String },
}

pub struct App {
    root: PathBuf,
    registry: PathBuf,
    op: Operator,
    runs: Vec<RunSummary>,
    sel: usize,
    open: bool,
    view: Option<RunView>,
    tab: usize,
    /// Index into the open run's logs; clamped on use, `MAX` means the newest.
    log_sel: usize,
    log: Option<LogTail>,
    /// First body line shown; `draw` clamps it to `max_scroll`.
    scroll: usize,
    max_scroll: usize,
    mode: Mode,
    /// An objective that was cancelled or refused, offered again by the next `n`.
    draft: String,
    /// A worker being started on its own thread, which answers with the run id.
    starting: Option<Receiver<StateResult<String>>>,
    last_refresh: Instant,
    pub status: String,
    bad: bool,
    /// Something may have written to the terminal behind ratatui's back.
    repaint: bool,
    pub quit: bool,
}

impl App {
    pub fn new(root: &Path, registry: &Path) -> Self {
        Self {
            root: root.into(),
            registry: registry.into(),
            op: Operator::new(root),
            runs: Vec::new(),
            sel: 0,
            open: false,
            view: None,
            tab: 0,
            log_sel: usize::MAX,
            log: None,
            scroll: 0,
            max_scroll: 0,
            mode: Mode::Normal,
            draft: String::new(),
            starting: None,
            last_refresh: Instant::now(),
            status: String::new(),
            bad: false,
            repaint: false,
            quit: false,
        }
    }

    fn say(&mut self, msg: impl Into<String>) {
        (self.status, self.bad) = (msg.into(), false);
    }

    fn fail(&mut self, msg: impl Into<String>) {
        (self.status, self.bad) = (msg.into(), true);
    }

    fn selected_id(&self) -> Option<String> {
        self.runs.get(self.sel).map(|r| r.run_id.clone())
    }

    /// Re-read the run list and the selected run, keeping the selection by id.
    pub fn refresh(&mut self) {
        let keep = self.selected_id();
        match self.op.list_runs() {
            Ok(mut runs) => {
                runs.sort_by_key(|r| !active(&r.phase)); // stable: newest first within each group
                self.runs = runs;
            }
            Err(e) => self.fail(format!("list failed: {e}")),
        }
        if let Some(i) = keep.and_then(|id| self.runs.iter().position(|r| r.run_id == id)) {
            self.sel = i;
        }
        self.sel = self.sel.min(self.runs.len().saturating_sub(1));
        self.load_view();
        self.last_refresh = Instant::now();
    }

    fn load_view(&mut self) {
        self.view = None;
        if let Some(id) = self.selected_id() {
            match self.op.view(&id) {
                Ok(v) => self.view = Some(v),
                Err(e) => self.fail(format!("cannot read {id}: {e}")),
            }
        }
        self.load_log();
    }

    fn load_log(&mut self) {
        let follow = self.scroll >= self.max_scroll;
        self.log = None;
        if self.tab != LOGS {
            return;
        }
        let Some(v) = &self.view else { return };
        let Some(name) = v.logs.get(self.log_sel).or(v.logs.last()) else {
            return;
        };
        match self.op.read_log(&v.summary.run_id, name, LOG_BYTES) {
            Ok(t) => self.log = Some(t),
            Err(e) => self.fail(format!("log failed: {e}")),
        }
        if follow {
            self.scroll = usize::MAX;
        }
    }

    /// Pick up a started worker and refresh on the periodic tick.
    pub fn tick(&mut self) {
        let done = match self.starting.as_ref().map(Receiver::try_recv) {
            None | Some(Err(TryRecvError::Empty)) => None,
            Some(Ok(r)) => Some(r.map_err(|e| e.message)),
            Some(Err(TryRecvError::Disconnected)) => Some(Err("the start crashed".into())),
        };
        if let Some(r) = done {
            self.starting = None;
            self.repaint = true;
            self.refresh();
            match r {
                Ok(id) => {
                    if let Some(i) = self.runs.iter().position(|r| r.run_id == id) {
                        self.sel = i;
                        self.load_view();
                    }
                    self.draft.clear();
                    self.say(format!("{id} is running; it keeps going if you quit"));
                }
                Err(m) => self.fail(format!("not started: {m}")),
            }
        }
        if self.last_refresh.elapsed() >= REFRESH {
            self.refresh();
        }
    }

    pub fn handle_key(&mut self, k: KeyEvent) {
        if k.kind == KeyEventKind::Release {
            return;
        }
        self.say("");
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Normal => self.normal_key(k),
            Mode::Help => {}
            Mode::Confirm { act, id, .. } => {
                if !matches!(k.code, KeyCode::Char('y' | 'Y')) {
                    return self.say("cancelled");
                }
                match act {
                    Act::Control(c) => self.control(&id, c),
                    Act::ApprovePlan(rev) => {
                        self.decide_plan(id, true, rev, "");
                    }
                }
            }
            Mode::Edit { what, text } => self.edit_key(k, what, text),
        }
    }

    /// Paste only ever adds text: it sends nothing and presses no key. All of it or none:
    /// a silently shortened plan would be built as if it were whole.
    pub fn handle_paste(&mut self, pasted: &str) {
        let Mode::Edit { what, text } = &mut self.mode else {
            return;
        };
        let mut pasted = pasted.replace("\r\n", "\n").replace('\r', "\n");
        pasted = pasted.replace('\t', "    ");
        pasted.retain(|c| !c.is_control() || c == '\n');
        let max = limit(what);
        if text.len() + pasted.len() > max {
            return self.fail(format!("not pasted: longer than the {max} byte limit"));
        }
        text.push_str(&pasted);
    }

    fn normal_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('q') => self.try_quit(),
            KeyCode::Char('c') if ctrl => self.try_quit(),
            KeyCode::Char('?') | KeyCode::F(1) => self.mode = Mode::Help,
            KeyCode::Char('j') | KeyCode::Down => self.go(1),
            KeyCode::Char('k') | KeyCode::Up => self.go(-1),
            KeyCode::Char('d') | KeyCode::PageDown => self.go(10),
            KeyCode::Char('u') | KeyCode::PageUp => self.go(-10),
            KeyCode::Char('g') | KeyCode::Home => self.go(isize::MIN),
            KeyCode::Char('G') | KeyCode::End => self.go(isize::MAX),
            KeyCode::Enter if !self.open && self.view.is_some() => self.show(self.tab),
            KeyCode::Esc => self.open = false,
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') if self.open => {
                self.show((self.tab + 1) % TABS.len())
            }
            KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') if self.open => {
                self.show((self.tab + TABS.len() - 1) % TABS.len())
            }
            KeyCode::Char(c @ '1'..='6') if self.view.is_some() => {
                self.show(c as usize - '1' as usize)
            }
            KeyCode::Char('[') if self.open => self.move_log(-1),
            KeyCode::Char(']') if self.open => self.move_log(1),
            KeyCode::Char('r') => self.refresh(),
            KeyCode::Char('n' | 'N') => self.new_run(),
            KeyCode::Char('p') => {
                if let Some((id, _)) = self.ready(|a| &a.pause) {
                    self.control(&id, Control::Pause);
                }
            }
            KeyCode::Char('s') => self.confirm("Stop", Control::Stop, |a| &a.stop),
            KeyCode::Char('S') => self.confirm("Stop now:", Control::StopNow, |a| &a.stop_now),
            KeyCode::Char('R') => {
                if let Some((id, _)) = self.ready(|a| &a.resume) {
                    self.resume(id);
                }
            }
            KeyCode::Char('a') => match self.pending_plan() {
                Some((id, rev)) => {
                    self.mode = Mode::Confirm {
                        act: Act::ApprovePlan(rev),
                        ask: format!(
                            "Approve plan revision {rev} of {id}? Building starts at once."
                        ),
                        id,
                    }
                }
                None => self.decide(Decision::Approved, |a| &a.approve),
            },
            KeyCode::Char('c') => match self.pending_plan() {
                Some((id, revision)) => self.edit(For::ChangePlan { id, revision }),
                None => self.decide(Decision::ChangesRequested, |a| &a.request_changes),
            },
            _ => {}
        }
    }

    fn try_quit(&mut self) {
        // The hand-over to the detached worker takes at most a few seconds.
        if self.starting.is_some() {
            self.fail("a run is just starting; quit again in a moment");
        } else {
            self.quit = true;
        }
    }

    /// Scroll the open run, else move the selection.
    fn go(&mut self, d: isize) {
        if self.open {
            self.scroll = self.scroll.saturating_add_signed(d).min(self.max_scroll);
            return;
        }
        let last = self.runs.len().saturating_sub(1);
        let next = self.sel.saturating_add_signed(d).min(last);
        if next != self.sel {
            self.sel = next;
            self.log_sel = usize::MAX;
            self.load_view();
        }
    }

    fn show(&mut self, tab: usize) {
        (self.open, self.tab) = (true, tab);
        (self.scroll, self.max_scroll) = (0, 0); // a log opens at its end, the rest at the top
        self.load_log();
    }

    fn move_log(&mut self, d: isize) {
        let n = self.view.as_ref().map_or(0, |v| v.logs.len());
        if n > 0 {
            self.log_sel = self.log_sel.min(n - 1).saturating_add_signed(d).min(n - 1);
            self.show(LOGS);
        }
    }

    /// The selected run and what the action will do, if it is on offer; otherwise say why not.
    fn ready(&mut self, pick: fn(&Actions) -> &Available) -> Option<(String, String)> {
        let Some(v) = &self.view else {
            self.fail("no run selected");
            return None;
        };
        let a = pick(&v.actions).clone();
        if a.available {
            return Some((v.summary.run_id.clone(), a.reason));
        }
        self.fail(format!("not available: {}", a.reason));
        None
    }

    fn pending_plan(&self) -> Option<(String, u32)> {
        let v = self.view.as_ref()?;
        let p = v.plan_review.as_ref().filter(|p| p.pending)?;
        Some((v.summary.run_id.clone(), p.revision))
    }

    fn confirm(&mut self, verb: &str, c: Control, pick: fn(&Actions) -> &Available) {
        if let Some((id, reason)) = self.ready(pick) {
            self.mode = Mode::Confirm {
                act: Act::Control(c),
                ask: format!("{verb} {id}? {reason}"),
                id,
            };
        }
    }

    fn decide(&mut self, decision: Decision, pick: fn(&Actions) -> &Available) {
        if let Some((id, _)) = self.ready(pick) {
            self.edit(For::Decide { id, decision });
        }
    }

    fn edit(&mut self, what: For) {
        let text = String::new();
        self.mode = Mode::Edit { what, text };
    }

    fn control(&mut self, id: &str, control: Control) {
        let r = self.op.control(id, control);
        self.refresh();
        match r {
            Ok(r) => self.say(r.message),
            Err(e) => self.fail(format!("refused: {e}")),
        }
    }

    fn start(&mut self, f: impl FnOnce() -> StateResult<String> + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || tx.send(f()));
        self.starting = Some(rx);
        self.say("starting ...");
    }

    fn resume(&mut self, id: String) {
        if self.starting.is_some() {
            return self.fail("another run is still starting");
        }
        let root = self.root.clone();
        self.start(move || worker::resume(&root, &id).map(|()| id));
    }

    /// Record the decision, then resume: the next session builds the plan or rewrites it.
    fn decide_plan(&mut self, id: String, approve: bool, revision: u32, note: &str) -> bool {
        if self.starting.is_some() {
            self.fail("another run is still starting");
            return false;
        }
        let r = self.op.plan_decision(&id, approve, revision, note);
        self.refresh();
        match r {
            Ok(_) => self.resume(id),
            Err(e) => self.fail(format!("not recorded: {}", e.message)),
        }
        !self.bad
    }

    fn new_run(&mut self) {
        let projects = match Registry::load(&self.registry) {
            Ok(r) => r.options(&self.root)["projects"].take(),
            Err(e) => return self.fail(e.message),
        };
        self.repaint = true; // an unusable template explains itself on stderr
        let projects = match projects {
            Value::Array(p) if !p.is_empty() => p,
            _ => return self.fail("no projects are registered"),
        };
        let sel = projects.iter().position(|p| p["eligible"] == true);
        self.mode = Mode::Edit {
            what: For::New {
                projects,
                sel: sel.unwrap_or(0),
            },
            text: std::mem::take(&mut self.draft),
        };
    }

    /// The ready bead after the one `text` holds, or the first. Typed text is never replaced.
    fn next_bead(&self, project: &str, text: &str) -> std::result::Result<String, String> {
        let beads = Registry::load(&self.registry)
            .and_then(|r| r.beads(&self.root, project))
            .map_err(|e| e.message)?;
        let texts: Vec<&str> = beads["beads"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b["text"].as_str())
            .collect();
        let at = texts.iter().position(|t| *t == text);
        if texts.is_empty() {
            Err("this project has no ready beads".into())
        } else if at.is_none() && !text.trim().is_empty() {
            Err("clear the text first to fill it from a bead".into())
        } else {
            Ok(texts[at.map_or(0, |i| (i + 1) % texts.len())].to_string())
        }
    }

    fn edit_key(&mut self, k: KeyEvent, mut what: For, mut text: String) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Esc => {
                if let For::New { .. } = what {
                    self.draft = text;
                }
                return self.say("cancelled; nothing was sent");
            }
            // Never a bare key: typed or pasted text must not send itself.
            KeyCode::Char('y') if ctrl => {
                if self.send(&what, &text) {
                    return;
                }
            }
            KeyCode::Char('b') if ctrl => {
                if let For::New { projects, sel } = &what {
                    let id = projects[*sel]["id"].as_str().unwrap_or_default();
                    match self.next_bead(id, &text) {
                        Ok(t) => text = t,
                        Err(m) => self.fail(m),
                    }
                }
            }
            KeyCode::Up | KeyCode::Down | KeyCode::Tab => {
                if let For::New { projects, sel } = &mut what {
                    let step = if k.code == KeyCode::Up {
                        projects.len() - 1
                    } else {
                        1
                    };
                    *sel = (*sel + step) % projects.len();
                }
            }
            KeyCode::Enter => type_char(&what, &mut text, '\n'),
            KeyCode::Backspace => {
                text.pop();
            }
            KeyCode::Char(c) if !ctrl => type_char(&what, &mut text, c),
            _ => {}
        }
        self.mode = Mode::Edit { what, text };
    }

    /// False when refused: the form stays open with its text.
    fn send(&mut self, what: &For, text: &str) -> bool {
        match what {
            For::New { projects, sel } => {
                let p = &projects[*sel];
                let get = |k: &str| p[k].as_str().unwrap_or_default().to_string();
                if self.starting.is_some() {
                    self.fail("another run is still starting");
                } else if p["eligible"] != true {
                    self.fail(format!("not available: {}", get("reason")));
                } else if text.trim().is_empty() {
                    self.fail("say what the run should achieve");
                } else {
                    let (root, registry) = (self.root.clone(), self.registry.clone());
                    let (id, rev, objective) = (get("id"), get("revision"), text.to_string());
                    self.draft = objective.clone(); // kept in case the start is refused
                    self.start(move || {
                        let r = Registry::load(&registry)?;
                        worker::launch(&root, &r, "tui", &id, &objective, &rev)
                    });
                }
            }
            For::Decide { id, decision } => match self.op.decide(id, *decision, text) {
                Ok(r) => {
                    self.refresh();
                    self.say(r.message);
                }
                Err(e) => self.fail(format!("not recorded: {}", e.message)),
            },
            For::ChangePlan { id, revision } => {
                return self.decide_plan(id.clone(), false, *revision, text);
            }
        }
        !self.bad
    }
}

fn limit(what: &For) -> usize {
    match what {
        For::New { .. } => MAX_OBJECTIVE_BYTES,
        _ => MAX_NOTE_BYTES,
    }
}

fn type_char(what: &For, text: &mut String, c: char) {
    if (!c.is_control() || c == '\n') && text.len() + c.len_utf8() <= limit(what) {
        text.push(c);
    }
}

fn active(phase: &str) -> bool {
    running(phase) || matches!(phase, "idle" | "paused" | "awaiting_plan_approval")
}

fn running(phase: &str) -> bool {
    matches!(phase, "worker" | "gate" | "committing" | "gate_running")
}

/// The web UI's word and colour for an engine phase.
fn phase(p: &str) -> (&str, Color) {
    match p {
        "idle" => ("Queued", MOON),
        "worker" => ("Working", MOON),
        "gate" | "gate_running" => ("Checking", MOON),
        "committing" => ("Saving", MOON),
        "paused" => ("Paused", WARN),
        "awaiting_plan_approval" => ("Plan review", WARN),
        "complete" => ("Done", OK),
        "gate_finished" => ("Checked", OK),
        "failed" => ("Failed", BAD),
        "interrupted" => ("Interrupted", BAD),
        "invalid" => ("Unreadable", BAD),
        "stopped" => ("Stopped", DIM),
        _ => (p, DIM),
    }
}

fn state_of(r: &RunSummary) -> (String, Color) {
    let (word, color) = phase(&r.phase);
    if r.owner_lost {
        return (format!("{word}, worker lost"), BAD);
    }
    match r.pending_controls.first() {
        Some(c) => (format!("{word}, {} sent", c.to_lowercase()), WARN),
        None => (word.into(), color),
    }
}

fn ago(unix: u64) -> String {
    match now_unix().saturating_sub(unix) {
        s @ 0..90 => format!("{s}s ago"),
        s @ 90..5400 => format!("{}m ago", s / 60),
        s @ 5400..172_800 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86400),
    }
}

fn progress(r: &RunSummary) -> String {
    match r.sessions_started {
        Some(n) => format!("{} commits, {n} sessions", r.tasks_done),
        None if r.tasks_total > 0 => format!("{}/{} tasks", r.tasks_done, r.tasks_total),
        None => String::new(),
    }
}

fn name(r: &RunSummary) -> String {
    r.repo_label.clone().unwrap_or_else(|| r.run_id.clone())
}

fn fg(c: Color) -> Style {
    Style::new().fg(c)
}

fn bold(c: Color) -> Style {
    fg(c).add_modifier(Modifier::BOLD)
}

pub fn draw(f: &mut Frame, app: &mut App) {
    f.render_widget(Block::new().style(fg(TEXT).bg(INK)), f.area());
    let [head, main, foot] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(2),
    ])
    .areas(f.area());
    draw_head(f, app, head);
    if app.open {
        draw_run(f, app, main);
    } else {
        draw_table(f, app, main);
    }
    draw_foot(f, app, foot);
    draw_popup(f, app);
}

fn draw_head(f: &mut Frame, app: &App, area: Rect) {
    let count = |p: fn(&str) -> bool| app.runs.iter().filter(|r| p(&r.phase)).count();
    let waiting = count(|p| matches!(p, "paused" | "awaiting_plan_approval"));
    let mut spans = vec![
        Span::styled(" ☾ lmloop", bold(MOON)),
        Span::styled(format!("   {} running", count(running)), fg(TEXT)),
    ];
    if waiting > 0 {
        spans.push(Span::styled(
            format!("   {waiting} waiting for you"),
            bold(WARN),
        ));
    }
    spans.push(Span::styled(format!("   {} runs", app.runs.len()), fg(DIM)));
    f.render_widget(Line::from(spans), area);
    let root = format!("{} ", clean(&app.root.display().to_string(), false));
    if area.width as usize > root.chars().count() + 60 {
        f.render_widget(
            Line::styled(root, fg(DIM)).alignment(Alignment::Right),
            area,
        );
    }
}

fn panel(title: Line<'static>) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(fg(RULE))
        .padding(Padding::horizontal(1))
        .title(title)
}

fn draw_table(f: &mut Frame, app: &App, area: Rect) {
    let block = panel(Line::styled(" Runs ", bold(MOON)));
    if app.runs.is_empty() {
        let hint = Paragraph::new("\nNo runs yet. Press n to start one.")
            .style(fg(DIM))
            .alignment(Alignment::Center);
        return f.render_widget(hint.block(block), area);
    }
    let wide = area.width >= 110;
    let narrow = area.width < 90;
    let rows = app.runs.iter().map(|r| {
        let (state, color) = state_of(r);
        let quiet = if active(&r.phase) { TEXT } else { DIM };
        let mut cells = vec![
            Line::styled(
                name(r),
                if active(&r.phase) {
                    bold(TEXT)
                } else {
                    fg(TEXT)
                },
            ),
            Line::styled(format!("● {state}"), fg(color)),
            Line::styled(progress(r), fg(quiet)),
            Line::styled(r.updated_at_unix.map_or(String::new(), ago), fg(DIM)),
        ];
        if narrow {
            cells.remove(2);
        }
        if wide {
            cells.push(Line::styled(r.run_id.clone(), fg(DIM)));
        }
        Row::new(cells)
    });
    let mut widths = vec![
        Constraint::Fill(2),
        Constraint::Length(24),
        Constraint::Length(26),
        Constraint::Length(9),
    ];
    let mut header = vec!["PROJECT", "STATE", "PROGRESS", "UPDATED"];
    if narrow {
        widths.remove(2);
        header.remove(2);
    }
    if wide {
        widths.push(Constraint::Fill(3));
        header.push("RUN");
    }
    let table = Table::new(rows, widths)
        .header(Row::new(header).style(fg(DIM)))
        .row_highlight_style(Style::new().bg(RAISE))
        .highlight_symbol(Line::styled("▌ ", fg(MOON)))
        .column_spacing(2)
        .block(block);
    let mut state = TableState::default().with_selected(Some(app.sel));
    f.render_stateful_widget(table, area, &mut state);
}

fn draw_run(f: &mut Frame, app: &mut App, area: Rect) {
    let mut title = vec![Span::raw(" ")];
    if let Some(r) = app.runs.get(app.sel) {
        let (state, color) = state_of(r);
        title.push(Span::styled(name(r), bold(MOON)));
        title.push(Span::styled(format!("  ● {state} "), fg(color)));
    }
    let mut block = panel(Line::from(title));
    if let (LOGS, Some(v), Some(t)) = (app.tab, &app.view, &app.log) {
        let n = v.logs.iter().position(|l| *l == t.name).unwrap_or(0) + 1;
        let cut = if t.truncated { ", end only" } else { "" };
        let at = format!(" {}, {n} of {}{cut} ", t.name, v.logs.len());
        block = block.title_bottom(Line::styled(at, fg(DIM)));
    }
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [tabs, _, body] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(inner);
    let mut spans = Vec::new();
    for (i, t) in TABS.iter().enumerate() {
        let style = if i == app.tab {
            bold(INK).bg(MOON)
        } else {
            fg(DIM)
        };
        spans.push(Span::styled(format!(" {} {t} ", i + 1), style));
    }
    f.render_widget(Line::from(spans), tabs);

    let lines = match &app.view {
        Some(v) => tab_lines(v, app.tab, app.log.as_ref()),
        None => vec![Line::styled("This run cannot be read.", fg(BAD))],
    };
    let lines = wrap(lines, body.width as usize);
    app.max_scroll = lines.len().saturating_sub(body.height as usize);
    app.scroll = app.scroll.min(app.max_scroll);
    let shown: Vec<Line> = lines
        .into_iter()
        .skip(app.scroll)
        .take(body.height as usize)
        .collect();
    f.render_widget(Paragraph::new(shown), body);
    if app.max_scroll > 0 && area.height > 2 {
        let at = format!(" {}% ", app.scroll * 100 / app.max_scroll);
        let edge = Rect::new(area.x, area.bottom() - 1, area.width.saturating_sub(2), 1);
        f.render_widget(Line::styled(at, fg(DIM)).alignment(Alignment::Right), edge);
    }
}

fn tab_lines(v: &RunView, tab: usize, log: Option<&LogTail>) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    match TABS[tab] {
        "Overview" => overview(v, &mut out),
        "Plan" => plan(v, &mut out),
        "Activity" => activity(v, usize::MAX, &mut out),
        "Notes" => {
            section(&mut out, "Model's notes", v.findings.as_deref());
            section(&mut out, "Handoff", v.handoff.as_deref());
        }
        "Events" => {
            for e in v.events.iter().rev() {
                let bad = ["fail", "error", "refus", "stop"]
                    .iter()
                    .any(|w| e.kind.contains(w));
                let task = e.task.as_ref().map_or(String::new(), |t| format!(" {t}"));
                let data = e.data.replace(['{', '}', '"'], "");
                out.push(Line::from(vec![
                    Span::styled(format!("{:>8}  ", ago(e.at_unix)), fg(DIM)),
                    Span::styled(e.kind.replace('_', " "), bold(if bad { BAD } else { TEXT })),
                    Span::raw(task),
                    Span::styled(format!("  {}", data.replace(',', ", ")), fg(DIM)),
                ]));
            }
        }
        _ => {
            let text = log.map_or("", |t| &t.text);
            out.extend(text.lines().map(|l| Line::from(l.to_string())));
        }
    }
    if out.is_empty() {
        out.push(Line::styled("Nothing here yet.", fg(DIM)));
    }
    out
}

fn heading(out: &mut Vec<Line<'static>>, title: &str) {
    if !out.is_empty() {
        out.push(Line::default());
    }
    out.push(Line::styled(title.to_string(), bold(MOON)));
}

/// A titled block of worker text; nothing at all when there is none.
fn section(out: &mut Vec<Line<'static>>, title: &str, text: Option<&str>) {
    let Some(text) = text.map(str::trim).filter(|t| !t.is_empty()) else {
        return;
    };
    heading(out, title);
    for l in text.lines() {
        let body = l.trim_start();
        let pad = &l[..l.len() - body.len()];
        out.push(if let Some(t) = body.strip_prefix("- [ ] ") {
            Line::from(format!("{pad}○ {t}"))
        } else if let Some(t) = body.strip_prefix("- [x] ").or(body.strip_prefix("- [X] ")) {
            Line::from(vec![
                Span::styled(format!("{pad}✓ "), fg(OK)),
                Span::styled(t.to_string(), fg(DIM)),
            ])
        } else if body.starts_with('#') {
            Line::styled(body.trim_start_matches('#').trim().to_string(), bold(TEXT))
        } else {
            Line::from(l.to_string())
        });
    }
}

fn overview(v: &RunView, out: &mut Vec<Line<'static>>) {
    let s = &v.summary;
    for bad in s.failure.iter().chain(&s.problem) {
        out.push(Line::styled(format!("✗ {bad}"), bold(BAD)));
    }
    for w in &v.warnings {
        out.push(Line::styled(format!("! {w}"), fg(WARN)));
    }
    if v.plan_review.as_ref().is_some_and(|p| p.pending) {
        out.push(Line::styled(
            "The plan is waiting for you: 2 reads it, a approves, c asks for changes.",
            bold(WARN),
        ));
    }
    if !out.is_empty() {
        out.push(Line::default());
    }
    let mut fact = |k: &str, val: String| {
        if !val.is_empty() {
            out.push(Line::from(vec![
                Span::styled(format!("{k:<10}"), fg(DIM)),
                Span::raw(val),
            ]));
        }
    };
    fact("Run", s.run_id.clone());
    fact("Progress", progress(s));
    if let Some(list) = &v.checklist {
        let count = |m: &[&str]| {
            list.lines()
                .filter(|l| m.iter().any(|m| l.trim_start().starts_with(m)))
                .count()
        };
        let done = count(&["- [x]", "- [X]"]);
        fact(
            "Checklist",
            format!("{done}/{} done", done + count(&["- [ ]"])),
        );
    }
    fact("Working on", s.active_task.clone().unwrap_or_default());
    if running(&s.phase) {
        fact("Started", v.task_started_unix.map_or(String::new(), ago));
    }
    fact("Updated", s.updated_at_unix.map_or(String::new(), ago));
    fact("Branch", v.branch.clone().unwrap_or_default());
    let watchdog = v.watchdog.as_ref();
    if let Some(w) = watchdog.filter(|w| w.trip.is_some() || w.warning.is_some()) {
        fact("Watchdog", clean(&crate::serial::watchdog_line(w), false));
    }
    if let Some(d) = &v.decision {
        let word = match d.decision {
            Decision::Approved => "approved",
            Decision::ChangesRequested => "changes requested",
        };
        fact("Decision", format!("{word} {}", d.note));
    }
    section(out, "Objective", v.objective.as_deref());
    if !v.activity.is_empty() {
        heading(out, "Latest activity");
        activity(v, 8, out);
    }
    if !v.tasks.is_empty() {
        heading(out, "Tasks");
    }
    for t in &v.tasks {
        let (mark, color) = match t.state {
            TaskState::Committed => ("✓", OK),
            TaskState::Running => ("●", MOON),
            TaskState::Failed => ("✗", BAD),
            TaskState::Pending => ("○", DIM),
        };
        let commit: String = t.commit.iter().flat_map(|c| c.chars().take(8)).collect();
        out.push(Line::from(vec![
            Span::styled(format!("{mark} "), fg(color)),
            Span::raw(t.id.clone()),
            Span::styled(format!("  {commit}  {}", t.changed.join(", ")), fg(DIM)),
        ]));
    }
}

fn plan(v: &RunView, out: &mut Vec<Line<'static>>) {
    let Some(p) = &v.plan_review else {
        return section(out, "Checklist", v.checklist.as_deref());
    };
    let (word, color) = match (p.pending, p.approved) {
        (true, _) => ("waiting for you: a approves, c asks for changes", WARN),
        (_, true) => ("approved", OK),
        _ => ("changes requested", DIM),
    };
    out.push(Line::styled(
        format!("Revision {}, {word}", p.revision),
        bold(color),
    ));
    section(out, "Your last feedback", p.prior_feedback.as_deref());
    section(out, "Your feedback", p.feedback.as_deref());
    section(out, "Approach", Some(&p.approach));
    let decisions: String = p.decisions.iter().map(|d| format!("• {d}\n")).collect();
    section(out, "Decisions", Some(&decisions));
    section(out, "Left out", Some(&p.exclusions));
    // Once building starts the live checklist replaces the reviewed one.
    let live = v.checklist.as_deref().filter(|_| !p.pending);
    section(out, "Checklist", live.or(Some(&p.plan)));
}

fn activity(v: &RunView, max: usize, out: &mut Vec<Line<'static>>) {
    for a in v.activity.iter().rev().take(max) {
        out.push(Line::from(vec![
            Span::styled(format!("{:>8}  ", ago(a.at_unix)), fg(DIM)),
            Span::styled(format!("{:<6} ", a.tool), fg(MOON)),
            Span::raw(a.target.clone().unwrap_or_default()),
        ]));
    }
}

/// Word-wrap to `width` cells, keeping styles and indentation. ratatui's own wrapping cannot
/// say how many lines it made, which scrolling to the end needs.
fn wrap(lines: Vec<Line<'static>>, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut out = Vec::new();
    for line in lines {
        let mut cells: Vec<(char, Style)> = Vec::new();
        for s in &line.spans {
            let style = line.style.patch(s.style);
            for c in s.content.chars() {
                match c {
                    '\t' => cells.extend([(' ', style); 4]),
                    _ => cells.push((c, style)),
                }
            }
        }
        let indent = cells.iter().take_while(|c| c.0 == ' ').count();
        let indent = if indent < width / 2 { indent } else { 0 };
        let (mut from, mut pad) = (0, 0);
        loop {
            let (mut end, mut used, mut space) = (from, pad, None);
            while let Some((c, _)) = cells.get(end) {
                let w = Span::raw(c.encode_utf8(&mut [0; 4]) as &str).width();
                if used + w > width && end > from {
                    break;
                }
                if *c == ' ' && end > from + indent {
                    space = Some(end);
                }
                used += w;
                end += 1;
            }
            let rest = end < cells.len();
            if rest && cells[end].0 != ' ' {
                end = space.unwrap_or(end);
            }
            let mut spans = vec![Span::raw(" ".repeat(pad))];
            for run in cells[from..end].chunk_by(|a, b| a.1 == b.1) {
                let text: String = run.iter().map(|c| c.0).collect();
                spans.push(Span::styled(text, run[0].1));
            }
            out.push(Line::from(spans));
            if !rest {
                break;
            }
            from = end + usize::from(cells[end].0 == ' ');
            pad = indent;
        }
    }
    out
}

fn draw_foot(f: &mut Frame, app: &App, area: Rect) {
    let mut keys: Vec<(&str, &str)> = Vec::new();
    match &app.mode {
        Mode::Help => keys.push(("any key", "close")),
        Mode::Confirm { .. } => keys.extend([("y", "yes"), ("any other key", "cancel")]),
        Mode::Edit { what, .. } => {
            keys.extend([("ctrl-y", "send"), ("esc", "cancel")]);
            if let For::New { .. } = what {
                keys.push(("↑↓", "project"));
            }
        }
        Mode::Normal => {
            keys.extend(if app.open {
                [("esc", "back"), ("tab", "next tab"), ("j/k", "scroll")]
            } else {
                [("enter", "open"), ("j/k", "move"), ("n", "new run")]
            });
            if app.open && app.tab == LOGS {
                keys.push(("[ ]", "other log"));
            }
            if let Some(v) = &app.view {
                let a = &v.actions;
                let review = app.pending_plan().is_some();
                for (on, key, what) in [
                    (review, "a", "approve plan"),
                    (review, "c", "change plan"),
                    (!review && a.approve.available, "a", "approve"),
                    (
                        !review && a.request_changes.available,
                        "c",
                        "request changes",
                    ),
                    (a.pause.available, "p", "pause"),
                    (a.stop.available, "s", "stop"),
                    (a.stop_now.available, "S", "stop now"),
                    (a.resume.available, "R", "resume"),
                ] {
                    if on {
                        keys.push((key, what));
                    }
                }
            }
            keys.extend([("?", "help"), ("q", "quit")]);
        }
    }
    let mut spans = vec![Span::raw(" ")];
    for (k, what) in keys {
        spans.push(Span::styled(k.to_string(), bold(MOON)));
        spans.push(Span::styled(format!(" {what}   "), fg(DIM)));
    }
    let color = if app.bad { BAD } else { OK };
    let status = clean(&app.status, false);
    f.render_widget(
        Paragraph::new(vec![
            Line::styled(format!(" {status}"), fg(color)),
            Line::from(spans),
        ]),
        area,
    );
}

fn draw_popup(f: &mut Frame, app: &App) {
    let plain = |s: &str| Line::from(s.to_string());
    match &app.mode {
        Mode::Normal => {}
        Mode::Help => popup(f, " Keys ", HELP.lines().map(plain).collect(), 72, false),
        Mode::Confirm { ask, .. } => popup(f, " Are you sure? ", vec![plain(ask)], 64, false),
        Mode::Edit { what, text } => {
            let mut lines = Vec::new();
            let (title, hint) = match what {
                For::New { projects, sel } => {
                    let p = &projects[*sel];
                    let get = |k: &str| clean(p[k].as_str().unwrap_or_default(), false);
                    lines.push(Line::from(vec![
                        Span::styled("Project  ", fg(DIM)),
                        Span::styled(format!("‹ {} ›", get("label")), bold(MOON)),
                        Span::styled(format!("  {} of {}", sel + 1, projects.len()), fg(DIM)),
                    ]));
                    if p["eligible"] != true {
                        lines.push(Line::styled(get("reason"), fg(BAD)));
                    }
                    (
                        " New run ",
                        "What should it achieve? Ctrl-B fills in the next ready bead.",
                    )
                }
                For::Decide { decision, .. } => match decision {
                    Decision::Approved => (
                        " Approve this run ",
                        "Optional note. Recorded for good; Git is not touched.",
                    ),
                    Decision::ChangesRequested => (
                        " Request changes ",
                        "What should change? Recorded for good; Git is not touched.",
                    ),
                },
                For::ChangePlan { .. } => (
                    " Change the plan ",
                    "What should change? The plan is rewritten and comes back to you.",
                ),
            };
            if !lines.is_empty() {
                lines.push(Line::default());
            }
            lines.push(Line::styled(hint, fg(DIM)));
            lines.extend(format!("{text}▏").split('\n').map(plain));
            popup(f, title, lines, 84, true);
        }
    }
}

const HELP: &str = "\
j k  ↑ ↓     move, or scroll an open run
d u  g G     by ten, to the top, to the end
enter  esc   open a run, go back
tab  1-6     switch tab
[ ]          previous or next log
n            start a new run
r            refresh now (it does so every 2 seconds anyway)

a            approve the plan, or a finished run
c            ask for changes to either
p            pause after the current task
s            stop after the current task
S            stop now, ending the worker
R            resume

q            quit; runs keep going without the console";

/// Centred over the page and as tall as its text; `tail` keeps the end in view when it is cut.
fn popup(f: &mut Frame, title: &'static str, lines: Vec<Line<'static>>, w: u16, tail: bool) {
    let a = f.area();
    let w = w.min(a.width);
    let lines = wrap(lines, w.saturating_sub(4) as usize);
    let h = (lines.len() as u16).saturating_add(2).min(a.height);
    let r = Rect::new(a.x + (a.width - w) / 2, a.y + (a.height - h) / 2, w, h);
    let cut = lines.len().saturating_sub(h.saturating_sub(2) as usize);
    let skip = if tail { cut } else { 0 };
    let block = panel(Line::styled(title, bold(MOON)))
        .borders(Borders::ALL)
        .border_style(fg(MOON))
        .style(fg(TEXT).bg(INK));
    f.render_widget(Clear, r);
    let shown: Vec<Line> = lines.into_iter().skip(skip).collect();
    f.render_widget(Paragraph::new(shown).block(block), r);
}

struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = crossterm::execute!(io::stdout(), event::DisableBracketedPaste);
        ratatui::restore();
    }
}

/// Run the console until the operator quits. The terminal is restored on every path.
pub fn run(root: &Path) -> io::Result<()> {
    // The web server's registry, else where `lmloop project new` is documented to keep it.
    let registry = std::env::var_os("LMLOOP_LAUNCH_REGISTRY").map_or_else(
        || PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("lmloop/registry.json"),
        PathBuf::from,
    );
    let _restore = Restore;
    let mut term = ratatui::try_init()?; // also installs the restoring panic hook
    crossterm::execute!(io::stdout(), event::EnableBracketedPaste)?;
    let mut app = App::new(root, &registry);
    app.refresh();
    while !app.quit {
        if std::mem::take(&mut app.repaint) {
            // Not `clear`: that asks the terminal where its cursor is and fails on a slow answer.
            let size = term.size()?;
            term.resize(size.into())?;
        }
        term.draw(|f| draw(f, &mut app))?;
        if event::poll(TICK)? {
            match event::read()? {
                Event::Key(k) => app.handle_key(k),
                Event::Paste(t) => app.handle_paste(&t),
                _ => {}
            }
        }
        app.tick();
    }
    Ok(())
}
