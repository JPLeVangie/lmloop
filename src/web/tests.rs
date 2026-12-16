use super::*;
use crate::lease::LeaseInfo;

fn sum(
    kind: RunKind,
    phase: &str,
    done: usize,
    failure: Option<&str>,
    held: bool,
    ctl: &[&str],
) -> RunSummary {
    RunSummary {
        run_id: "r".into(),
        kind,
        phase: phase.into(),
        lease: Some(LeaseInfo {
            state: if held {
                LeaseState::Held
            } else {
                LeaseState::Free
            },
            pid: None,
            command: None,
            started_at_unix: None,
        }),
        owner_lost: false,
        tasks_done: done,
        tasks_total: 2,
        sessions_started: None,
        max_sessions: None,
        failure: failure.map(Into::into),
        pending_controls: ctl.iter().map(|c| c.to_string()).collect(),
        problem: None,
        repo_label: None,
        active_task: None,
        updated_at_unix: None,
    }
}

#[test]
fn android_state_never_fabricates_completion() {
    use RunKind::*;
    let cases = [
        (
            sum(SerialFixture, "complete", 2, None, false, &[]),
            "completed",
        ),
        (
            sum(SerialPilot, "complete", 2, None, false, &[]),
            "completed",
        ),
        (
            sum(SerialFixture, "complete", 1, None, false, &[]),
            "unknown",
        ),
        (
            sum(SerialFixture, "complete", 2, Some("t: x (y)"), false, &[]),
            "unknown",
        ),
        (
            sum(SerialFixture, "failed", 1, Some("t: x (y)"), false, &[]),
            "stopped",
        ),
        (
            sum(SerialFixture, "stopped", 1, None, false, &[]),
            "stopped",
        ),
        (sum(SerialFixture, "paused", 1, None, false, &[]), "paused"),
        (
            sum(SerialFixture, "worker", 1, None, true, &["STOP"]),
            "stopping",
        ),
        (
            sum(SerialFixture, "worker", 1, None, true, &["PAUSE"]),
            "running",
        ),
        (sum(SerialFixture, "worker", 1, None, false, &[]), "stale"),
        (
            sum(DiagnosticGate, "gate_finished", 0, None, false, &[]),
            "stopped",
        ),
        (
            sum(DiagnosticGate, "interrupted", 0, None, false, &[]),
            "stopped",
        ),
        (
            sum(DiagnosticGate, "gate_running", 0, None, true, &[]),
            "running",
        ),
        (
            sum(DiagnosticGate, "gate_running", 0, None, true, &["STOP-NOW"]),
            "stopping",
        ),
        (sum(Invalid, "invalid", 0, None, false, &[]), "unknown"),
        (sum(Invalid, "complete", 2, None, false, &[]), "unknown"),
    ];
    for (s, want) in cases {
        assert_eq!(android_state(&s), want, "{:?} {}", s.kind, s.phase);
    }
}
