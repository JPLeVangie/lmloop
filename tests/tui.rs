//! Operator console: fixed-size buffer renders and keys against real fixture runs, and the real
//! binary on a PTY wherever a detached worker is started.

mod common;

use common::{git_in, init_git, mkdir_private, scratch_dir, write_private};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use lmloop::tui::{App, draw};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let s = Self(scratch_dir("tui", name));
        fs::create_dir_all(s.repo()).unwrap();
        mkdir_private(&s.state());
        init_git(&s.repo());
        fs::write(s.repo().join("README"), "base\n").unwrap();
        git_in(&s.repo(), &["add", "-A"]);
        git_in(&s.repo(), &["commit", "-q", "-m", "base"]);
        s
    }

    fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    fn repo(&self) -> PathBuf {
        self.0.join("repo")
    }

    fn run_dir(&self, id: &str) -> PathBuf {
        self.state().join("v1/runs").join(id)
    }

    fn app(&self) -> App {
        let mut app = App::new(&self.state(), &self.0.join("registry.json"));
        app.refresh();
        app
    }

    /// A registry offering the scratch repo as "Demo project", with a fake worker and gate.
    fn register(&self) {
        let bin = self.0.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::copy(fixture("fake-opencode"), bin.join("opencode")).unwrap();
        let template = self.0.join("template.json");
        let manifest = json!({
            "manifest_version": 1,
            "repo": self.repo(),
            "worker": { "argv": [bin.join("opencode")], "timeout_secs": 30 },
            "gate": { "argv": [fixture("gate-no-fail")], "timeout_secs": 30 },
            "tasks": [{ "id": "t1", "prompt": "ok|src/one.txt|x", "scopes": ["src/one.txt"] }],
        });
        write_private(&template, &manifest.to_string());
        let registry = json!({
            "registry_version": 1,
            "projects": [{ "id": "demo", "label": "Demo project", "manifest": template }],
        });
        write_private(&self.0.join("registry.json"), &registry.to_string());
    }

    /// Run a fixture manifest that is expected to park.
    fn park(&self, id: &str, manifest: &Value) {
        let path = self.0.join("manifest.json");
        fs::write(&path, manifest.to_string()).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_lmloop"))
            .arg("--state-root")
            .arg(self.state())
            .args(["fixture-run", id, "--manifest"])
            .arg(&path)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(12), "{out:?}");
    }

    /// Two tasks whose first worker drops PAUSE: ends `paused` after task one.
    fn start_paused(&self, id: &str) {
        let first = format!(
            "ctl|src/one.txt|{}",
            self.run_dir(id).join("PAUSE").display()
        );
        self.park(
            id,
            &json!({
                "manifest_version": 1,
                "repo": self.repo(),
                "worker": { "argv": [fixture("fake-opencode")], "timeout_secs": 30 },
                "gate": { "argv": [fixture("gate-no-fail")], "timeout_secs": 30 },
                "tasks": [
                    { "id": "t1", "prompt": first, "scopes": ["src/one.txt"] },
                    { "id": "t2", "prompt": "ok|docs/two.txt|second", "scopes": ["docs/two.txt"] },
                ],
            }),
        );
    }

    /// A planned run parked on its plan. Every session plans until one is told to build.
    fn start_plan_review(&self, id: &str) {
        mkdir_private(&self.0.join("plans"));
        let worker = self.0.join("worker");
        let script = r#"#!/bin/sh
root=$1 plan=$2
n=$(($(cat "$root/count" 2>/dev/null || echo 0) + 1)); echo $n > "$root/count"
if [ $n -lt 3 ]; then
  printf -- '- [ ] step %s\n' $n > "$plan"
  printf '{"decisions":["a","b","c"],"approach":"approach %s","exclusions":"y"}' $n > "$(dirname "$plan")/review.json"
else
  mkdir -p src; echo ok > src/a.txt; printf -- '- [x] step 2\n' > "$plan"; echo expected ok, observed ok > "$3"
fi
printf '{"type":"step_start","sessionID":"ses_%s"}\n' $n
printf '{"type":"step_finish","sessionID":"ses_%s","part":{"reason":"stop"}}\n' $n
"#;
        fs::write(&worker, script).unwrap();
        fs::set_permissions(&worker, fs::Permissions::from_mode(0o700)).unwrap();
        self.park(
            id,
            &json!({
                "manifest_version": 1,
                "repo": self.repo(),
                "objective": "ship one step",
                "plan": { "dir": self.0.join("plans") },
                "worker": {
                    "argv": [worker, self.0, "{plan_file}", "{findings_file}"],
                    "timeout_secs": 30
                },
                "gate": { "argv": [fixture("gate-no-fail")], "timeout_secs": 30 },
                "loop": {
                    "max_sessions": 5,
                    "prompt": "do work",
                    "scopes": ["src/a.txt"],
                    "require_plan_approval": true
                }
            }),
        );
    }

    fn phase(&self, id: &str) -> String {
        let run = fs::read(self.run_dir(id).join("run.json")).unwrap_or_default();
        let run: Value = serde_json::from_slice(&run).unwrap_or_default();
        run["phase"].as_str().unwrap_or_default().into()
    }

    fn wait_phase(&self, id: &str, want: &str) {
        let t = Instant::now();
        while self.phase(id) != want {
            assert!(t.elapsed() < Duration::from_secs(60), "{}", self.phase(id));
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// `lmloop tui` on a 200x40 PTY: send each `[keys, pause_secs]`, then `q`. Returns the bytes
    /// it wrote. The console must have exited cleanly.
    fn pty(&self, steps: Value) -> String {
        let out = Command::new("python3")
            .args(["-c", PTY, env!("CARGO_BIN_EXE_lmloop")])
            .arg(self.state())
            .arg(steps.to_string())
            .env("LMLOOP_LAUNCH_REGISTRY", self.0.join("registry.json"))
            .env("LMLOOP_NO_SYSTEMD_RUN", "1")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const PTY: &str = r#"
import fcntl, json, os, pty, select, struct, sys, termios, time
binary, state, steps = sys.argv[1:4]
pid, fd = pty.fork()
if pid == 0:
    os.execv(binary, [binary, "--state-root", state, "tui"])
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 200, 0, 0))
out = b""
def pump(seconds):
    global out
    end = time.time() + seconds
    while time.time() < end:
        if select.select([fd], [], [], 0.05)[0]:
            try:
                out += os.read(fd, 65536)
            except OSError:  # the console closed its side
                time.sleep(0.05)
pump(1)
for keys, pause in json.loads(steps):
    os.write(fd, keys.encode())
    pump(pause)
for _ in range(60):
    done, status = os.waitpid(pid, os.WNOHANG)
    if done:
        code = os.waitstatus_to_exitcode(status)
        assert code == 0, (code, out[-600:])
        sys.stdout.buffer.write(out)
        sys.exit()
    os.write(fd, b"q")
    pump(0.25)
sys.exit("the console did not quit")
"#;

fn text(app: &mut App, w: u16, h: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| draw(f, app)).unwrap();
    let buf = term.backend().buffer();
    let row = |y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>();
    (0..h).map(row).collect::<Vec<_>>().join("\n")
}

fn key(app: &mut App, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
}

fn ctrl_y(app: &mut App) {
    app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
}

fn keys(app: &mut App, s: &str) {
    for c in s.chars() {
        key(app, KeyCode::Char(c));
    }
}

#[track_caller]
fn has(screen: &str, wants: &[&str]) {
    for want in wants {
        assert!(screen.contains(want), "missing {want:?}:\n{screen}");
    }
}

#[test]
fn table_and_run_page_fit_any_terminal() {
    let s = Scratch::new("render");
    has(&text(&mut s.app(), 80, 12), &["No runs yet", "0 runs"]);
    s.start_paused("r1");
    fs::create_dir_all(s.run_dir("zz")).unwrap(); // unreadable, but still listed
    let mut app = s.app();

    let table = text(&mut app, 140, 20);
    has(
        &table,
        &["2 runs", "1 waiting for you", "PROJECT", "PROGRESS"],
    );
    has(
        &table,
        &["● Paused", "1/2 tasks", "r1", "● Unreadable", "R resume"],
    );
    assert!(!table.contains("p pause"), "offers what it would refuse");
    has(&text(&mut app, 60, 12), &["PROJECT", "● Paused", "UPDATED"]);

    key(&mut app, KeyCode::Enter);
    has(
        &text(&mut app, 100, 30),
        &["1 Overview", "✓ t1", "○ t2", "1/2 tasks"],
    );
    keys(&mut app, "5");
    has(&text(&mut app, 100, 30), &["run paused", "task committed"]);
    keys(&mut app, "6");
    has(&text(&mut app, 100, 30), &[".log, "]);
    // Scrolling stops at both ends however far it is pushed.
    keys(&mut app, "5");
    let top = text(&mut app, 60, 10);
    keys(&mut app, "G");
    has(&text(&mut app, 60, 10), &["100%"]);
    keys(&mut app, "ddddg");
    assert_eq!(text(&mut app, 60, 10), top);

    key(&mut app, KeyCode::Esc);
    has(&text(&mut app, 100, 20), &["PROJECT"]);
    s.register();
    for (w, h) in [(1, 1), (10, 3), (20, 6), (30, 8)] {
        for open in ["?", "n", "1", "6"] {
            keys(&mut app, open);
            text(&mut app, w, h);
            key(&mut app, KeyCode::Esc);
        }
    }
}

#[test]
fn irreversible_stop_needs_confirmation() {
    let s = Scratch::new("stop");
    s.start_paused("r1");
    // Make the run look live: hold its lease and put it mid-task.
    let dir = s.run_dir("r1");
    let run = fs::read_to_string(dir.join("run.json")).unwrap();
    let live = run.replace("\"phase\": \"paused\"", "\"phase\": \"worker\"");
    fs::write(dir.join("run.json"), live).unwrap();
    let lease = lmloop::lease::claim(&dir, "test").unwrap();
    assert!(matches!(lease, lmloop::lease::Claim::Won(_)));
    let mut app = s.app();

    // What the engine would refuse is refused here too, with its reason.
    keys(&mut app, "R");
    has(&app.status, &["not available"]);
    // Pause is a single keystroke: it only parks at a boundary.
    keys(&mut app, "p");
    assert!(dir.join("PAUSE").exists(), "{}", app.status);
    has(&text(&mut app, 140, 20), &["Working, pause sent"]);

    keys(&mut app, "S");
    has(
        &text(&mut app, 100, 24),
        &["Are you sure?", "Stop now: r1?"],
    );
    keys(&mut app, "n");
    assert!(!dir.join("STOP-NOW").exists(), "cancel must write nothing");
    keys(&mut app, "Sy");
    assert!(dir.join("STOP-NOW").exists());
    assert!(!dir.join("STOP").exists());
}

#[test]
fn new_run_form_sends_nothing_by_accident() {
    let s = Scratch::new("form");
    let mut app = s.app();
    keys(&mut app, "n");
    assert!(!app.status.is_empty(), "no registry must say so");

    s.register();
    keys(&mut app, "n");
    has(&text(&mut app, 100, 24), &["New run", "Demo project"]);
    ctrl_y(&mut app);
    has(&app.status, &["say what the run should achieve"]);
    // Neither a paste ending in a newline nor the key that sends, pasted, sends.
    app.handle_paste("first\r\nsecond\n\u{19}y\n");
    has(&text(&mut app, 100, 24), &["first", "second"]);
    // Too long is refused whole, never cut short.
    app.handle_paste(&"x".repeat(lmloop::serial::MAX_OBJECTIVE_BYTES));
    has(&app.status, &["not pasted"]);
    assert!(!text(&mut app, 100, 24).contains("xxx"));
    // Leaving keeps the text for next time.
    key(&mut app, KeyCode::Esc);
    keys(&mut app, "n");
    has(&text(&mut app, 100, 24), &["first", "second"]);
    key(&mut app, KeyCode::Esc);

    // A project that cannot run says why, and cannot be sent.
    fs::write(s.repo().join("README"), "dirty\n").unwrap();
    keys(&mut app, "n");
    has(&text(&mut app, 100, 24), &["uncommitted changes"]);
    ctrl_y(&mut app);
    has(&app.status, &["not available", "uncommitted changes"]);
    assert!(!s.state().join("v1/runs").exists());
}

#[test]
fn a_started_run_outlives_the_console() {
    let s = Scratch::new("launch");
    s.register();
    let out = s.pty(json!([["n", 0.5], ["add one", 0.3], ["\u{19}", 0.1]]));
    let id = fs::read_dir(s.state().join("v1/runs"))
        .unwrap()
        .map(|d| d.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    assert!(id.len() == 1 && id[0].starts_with("tui-"), "{id:?}");
    s.wait_phase(&id[0], "complete");
    let log = git_in(&s.repo(), &["log", "--format=%s"]);
    assert_eq!(log, "lmloop: t1\nbase");
    // The alternate screen was entered and left again.
    has(&out, &["\x1b[?1049h", "\x1b[?1049l"]);
}

#[test]
fn a_paused_run_resumes_and_is_decided_once() {
    let s = Scratch::new("resume");
    s.start_paused("r1");
    s.pty(json!([]));
    assert_eq!(s.phase("r1"), "paused", "looking and quitting changed it");
    s.pty(json!([["R", 0.1]]));
    s.wait_phase("r1", "complete");

    let mut app = s.app();
    keys(&mut app, "c");
    ctrl_y(&mut app); // asking for changes without saying which is refused, and the form stays
    has(&app.status, &["not recorded"]);
    keys(&mut app, "tidy up");
    ctrl_y(&mut app);
    key(&mut app, KeyCode::Enter);
    has(&text(&mut app, 100, 24), &["changes requested tidy up"]);
    assert!(s.run_dir("r1").join("decision.json").exists());
    keys(&mut app, "a");
    has(&app.status, &["not available"]);
}

#[test]
fn a_plan_is_changed_then_approved() {
    let s = Scratch::new("plan");
    s.start_plan_review("r1");
    let mut app = s.app();
    keys(&mut app, "2");
    let plan = text(&mut app, 120, 30);
    has(
        &plan,
        &[
            "Plan review",
            "Revision 1",
            "approach 1",
            "○ step 1",
            "a approve plan",
        ],
    );

    s.pty(json!([["c", 0.3], ["smaller", 0.3], ["\u{19}", 0.5]]));
    let t = Instant::now();
    while !text(&mut app, 120, 30).contains("approach 2") {
        assert!(t.elapsed() < Duration::from_secs(60), "never replanned");
        std::thread::sleep(Duration::from_millis(100));
        app.refresh();
    }
    has(&text(&mut app, 120, 30), &["Revision 2", "smaller"]);
    s.wait_phase("r1", "awaiting_plan_approval");
    s.pty(json!([["a", 0.3], ["y", 0.5]]));
    s.wait_phase("r1", "complete");
}
