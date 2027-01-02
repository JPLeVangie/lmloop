//! Detached runs: start or resume a run in its own `lmloop _worker` process, so it outlives the
//! web server or console that asked for it. The caller writes the job to a private handshake file
//! and waits briefly for the worker to report ready or refused; the engine does the rest.

use crate::operator::Operator;
use crate::project::{Registry, Shot};
use crate::serial;
use crate::state::{self, Error, Result as StateResult};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{IsTerminal, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// How long a start may take before the caller is told the outcome is unknown (it may still
/// happen later).
const VISIBLE: Duration = Duration::from_secs(10);

/// Continue a run in a detached worker. BLOCKING until the worker reports, at most `VISIBLE`.
/// `resume_pending` means it was still starting when the wait ended.
pub fn resume(root: &Path, id: &str) -> StateResult<()> {
    let view = Operator::new(root).view(id)?;
    if !view.actions.resume.available {
        return Err(Error::new("unavailable", view.actions.resume.reason));
    }
    let job = WorkerJob::Resume { run_id: id.into() };
    start(root, &job, || false)?.ok_or_else(|| {
        Error::new(
            "resume_pending",
            "the resume is still starting; check the run list before retrying",
        )
    })
}

/// Start one registry-template run in a detached worker and return its id once it exists.
/// BLOCKING like `resume`; `launch_pending` means it may still appear.
pub fn launch(
    root: &Path,
    registry: &Registry,
    prefix: &str,
    project: &str,
    objective: &str,
    revision: &str,
) -> StateResult<String> {
    let (policy, shot) = registry.prepare(root, project, objective, revision)?;
    let (project_id, one_shot) = shot.parts();
    let id = new_id(prefix);
    let job = WorkerJob::Launch {
        run_id: id.clone(),
        policy: Box::new(policy),
        project_id: project_id.to_owned(),
        one_shot,
    };
    start(root, &job, || published(root, &id))?.ok_or_else(|| {
        Error::new(
            "launch_pending",
            "the launch has not created its run yet; check the run list before retrying",
        )
    })?;
    Ok(id)
}

/// Start a follow-up run adopting `parent_id`'s completed, unmerged worktree in a detached worker
/// and return the child run id once parent and child are durably linked.
/// BLOCKING like `launch`; `launch_pending` means it may still appear.
pub fn follow_up(
    root: &Path,
    prefix: &str,
    parent_id: &str,
    objective: &str,
) -> StateResult<String> {
    let parent_id = state::validate_run_id(parent_id).map_err(|m| Error::new("usage", m))?;
    let objective = serial::validate_follow_up_objective(objective)?;
    let view = Operator::new(root).view(&parent_id)?;
    if !view.actions.follow_up.available {
        return Err(Error::new("unavailable", view.actions.follow_up.reason));
    }
    let id = new_id(prefix);
    let job = WorkerJob::FollowUp {
        parent_id,
        run_id: id.clone(),
        objective,
    };
    start(root, &job, || false)?.ok_or_else(|| {
        Error::new(
            "launch_pending",
            "the follow-up has not created its run yet; check the run list before retrying",
        )
    })?;
    Ok(id)
}

fn published(root: &Path, id: &str) -> bool {
    state::Store::new(root)
        .run_dir(id, false)
        .ok()
        .flatten()
        .is_some_and(|d| d.join("run.json").exists())
}

/// Hand `job` to a new worker and wait until it reports or `begun` holds; `None` on timeout.
fn start(root: &Path, job: &WorkerJob, begun: impl Fn() -> bool) -> StateResult<Option<()>> {
    let token = new_id("w");
    let dir = handshake_dir(root)?;
    let (req, res) = (
        dir.join(format!("{token}.req")),
        dir.join(format!("{token}.res")),
    );
    write_private_json(&req, job)?;
    let exited = spawn(root, &token).inspect_err(|_| {
        let _ = fs::remove_file(&req);
    })?;
    let t0 = Instant::now();
    while t0.elapsed() < VISIBLE {
        // Read before the files: a worker writes its answer, then exits.
        let done = exited.as_ref().is_some_and(|f| f.load(Ordering::SeqCst));
        if begun() {
            let _ = fs::remove_file(&res);
            return Ok(Some(()));
        }
        match read_ready(&res) {
            Some(WorkerReady::Ok) => return Ok(Some(())),
            Some(WorkerReady::Err { kind, message }) => return Err(static_err(&kind, message)),
            None if done => {
                return Err(Error::new("internal", "the worker exited before starting"));
            }
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    }
    Ok(None)
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WorkerJob {
    Resume {
        run_id: String,
    },
    Launch {
        run_id: String,
        policy: Box<serial::Policy>,
        project_id: String,
        one_shot: bool,
    },
    FollowUp {
        parent_id: String,
        run_id: String,
        objective: String,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum WorkerReady {
    Ok,
    Err { kind: String, message: String },
}

fn handshake_dir(root: &Path) -> StateResult<PathBuf> {
    let base = state::Store::new(root).base().to_path_buf();
    let dir = base.join("handshakes");
    state::ensure_private_dir(&base, true)?;
    state::ensure_private_dir(&dir, false)?;
    Ok(dir)
}

/// `<prefix>-<unix millis>-<pid>-<n>`: sortable, never client-chosen, unique per process by the
/// counter. `launch` accepts on any published run.json for the id, so it relies on that.
fn new_id(prefix: &str) -> String {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    format!(
        "{prefix}-{ms}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

fn write_private_json<T: Serialize>(path: &Path, val: &T) -> StateResult<()> {
    let io = |e: std::io::Error| Error::new("io", format!("{}: {e}", path.display()));
    let bytes = serde_json::to_vec(val)
        .map_err(|e| Error::new("io", format!("serialize handshake: {e}")))?;
    let tmp = path.with_extension("tmp");
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)
        .map_err(io)?;
    f.write_all(&bytes).map_err(io)?;
    f.sync_all().map_err(io)?;
    drop(f);
    fs::rename(&tmp, path).map_err(io)?;
    Ok(())
}

fn read_ready(path: &Path) -> Option<WorkerReady> {
    let text = state::read_bounded(path).ok().flatten()?;
    let _ = fs::remove_file(path);
    serde_json::from_str(&text).ok()
}

fn static_err(kind: &str, message: String) -> Error {
    let k = match kind {
        "usage" => "usage",
        "note_required" => "note_required",
        "no_run" => "no_run",
        "no_log" => "no_log",
        "no_project" => "no_project",
        "unavailable" => "unavailable",
        "ineligible" => "ineligible",
        "stale_revision" => "stale_revision",
        "busy" => "busy",
        "unsafe_path" => "unsafe_path",
        "io" => "io",
        _ => "internal",
    };
    Error::new(k, message)
}

fn use_systemd_run() -> bool {
    std::env::var_os("INVOCATION_ID").is_some()
        && std::env::var_os("LMLOOP_NO_SYSTEMD_RUN").is_none()
        && Path::new("/usr/bin/systemd-run").is_file()
        && std::env::var_os("XDG_RUNTIME_DIR")
            .is_some_and(|d| PathBuf::from(d).join("bus").exists())
}

/// Never a terminal: a worker would write over the console that started it.
fn stderr() -> Stdio {
    if std::io::stderr().is_terminal() {
        Stdio::null()
    } else {
        Stdio::inherit()
    }
}

/// Spawn a detached `lmloop --state-root <root> _worker <token>` process. Under a systemd user
/// service the worker gets its own transient unit; elsewhere it detaches via `setsid` with a
/// reaper thread.
fn spawn(root: &Path, token: &str) -> StateResult<Option<Arc<AtomicBool>>> {
    let io = |e: std::io::Error| Error::new("io", format!("spawn worker: {e}"));
    let exe = std::env::current_exe().map_err(io)?;
    if use_systemd_run() {
        let unit = format!("lmloop-run-{token}");
        let status = Command::new("/usr/bin/systemd-run")
            .args([
                "--user",
                "--collect",
                "--no-block",
                &format!("--unit={unit}"),
                "--description=lmloop detached run",
                "--property=UMask=0077",
                "--property=NoNewPrivileges=true",
                "--",
            ])
            .arg(&exe)
            .arg("--state-root")
            .arg(root)
            .args(["_worker", token])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr())
            .status()
            .map_err(io)?;
        if !status.success() {
            return Err(Error::new(
                "io",
                format!("systemd-run exited with {status}"),
            ));
        }
        return Ok(None);
    }

    let mut cmd = Command::new(&exe);
    cmd.arg("--state-root")
        .arg(root)
        .args(["_worker", token])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr());
    // SAFETY: `setsid` is async-signal-safe and places the child in a new session so stopping
    // the caller (or its process group) never terminates active workers.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(io)?;
    let exited = Arc::new(AtomicBool::new(false));
    let flag = exited.clone();
    std::thread::spawn(move || {
        let _ = child.wait();
        flag.store(true, Ordering::SeqCst);
    });
    Ok(Some(exited))
}

/// Entrypoint for hidden `lmloop _worker <token>`: runs one resume or launch
/// in its own process, writing its pre-flight readiness/refusal back through the handshake file.
pub fn run(root: &Path, token: &str) -> StateResult<u8> {
    let dir = handshake_dir(root)?;
    let req_path = dir.join(format!("{token}.req"));
    let res_path = dir.join(format!("{token}.res"));
    let text = state::read_bounded(&req_path)?
        .ok_or_else(|| Error::new("usage", "worker handshake request not found"))?;
    let _ = fs::remove_file(&req_path);
    let job: WorkerJob = serde_json::from_str(&text)
        .map_err(|e| Error::new("usage", format!("invalid worker handshake: {e}")))?;

    match job {
        WorkerJob::Resume { run_id } => {
            let ready = AtomicBool::new(false);
            let res = Operator::new(root).resume_with_ready(&run_id, || {
                ready.store(true, Ordering::SeqCst);
                let _ = write_private_json(&res_path, &WorkerReady::Ok);
            });
            if !ready.load(Ordering::SeqCst) {
                let (kind, message) = match res {
                    Err(e) => (e.kind.to_string(), e.message),
                    Ok(o) => {
                        let kind = match o.outcome {
                            "checkout_busy" | "owned_elsewhere" => "busy",
                            "no_run" => "no_run",
                            _ => "unavailable",
                        };
                        (kind.to_string(), o.message)
                    }
                };
                let _ = write_private_json(&res_path, &WorkerReady::Err { kind, message });
                return Ok(1);
            }
            Ok(0)
        }
        WorkerJob::Launch {
            run_id,
            policy,
            project_id,
            one_shot,
        } => {
            let shot = Shot::from_parts(root.to_path_buf(), project_id, one_shot);
            let res = Operator::new(root).launch_pilot_guarded(&run_id, *policy, |p| shot.claim(p));
            let published = published(root, &run_id);
            if !published {
                let (kind, message) = match res {
                    Ok(o) if o.outcome == "checkout_busy" => (
                        "busy".to_string(),
                        "another run holds this checkout; nothing was started".to_string(),
                    ),
                    Ok(o) => (
                        o.outcome.to_string(),
                        "the launch was refused before a run was created".to_string(),
                    ),
                    Err(e) => (e.kind.to_string(), e.message),
                };
                let _ = write_private_json(&res_path, &WorkerReady::Err { kind, message });
                return Ok(1);
            }
            Ok(0)
        }
        WorkerJob::FollowUp {
            parent_id,
            run_id,
            objective,
        } => {
            let ready = AtomicBool::new(false);
            let res =
                Operator::new(root).follow_up_with_ready(&parent_id, &run_id, &objective, || {
                    ready.store(true, Ordering::SeqCst);
                    let _ = write_private_json(&res_path, &WorkerReady::Ok);
                });
            if !ready.load(Ordering::SeqCst) {
                let (kind, message) = match res {
                    Err(e) => (e.kind.to_string(), e.message),
                    Ok(o) => {
                        let kind = match o.outcome {
                            "checkout_busy" | "owned_elsewhere" => "busy",
                            "no_run" => "no_run",
                            "usage" => "usage",
                            _ => "unavailable",
                        };
                        (kind.to_string(), o.message)
                    }
                };
                let _ = write_private_json(&res_path, &WorkerReady::Err { kind, message });
                return Ok(1);
            }
            Ok(0)
        }
    }
}
