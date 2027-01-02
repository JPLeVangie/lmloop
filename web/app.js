// lmloop operator console (M3 shared vertical slice). No framework, no remote
// assets. Every datum from the API is written with textContent / createTextNode
// only; no HTML-string sink is used anywhere in this file.
"use strict";

const POLL_MS = 5000;
const POLL_MAX_MS = 30000;
const $ = (id) => document.getElementById(id);
const enc = encodeURIComponent;

const state = {
  runs: null, // null until the first answer
  selected: null,
  view: null, // latest RunView for `selected`
  fails: 0,
  lastGood: 0,
  timer: 0,
  refreshing: false,
  again: false,
  autoPicked: false,
  log: null, // { name, seq, loadedAt }
  logSeq: 0,
  inflight: new Map(), // `${run}:${action}` -> true
  flashes: new Map(), // run -> receipt { kind, text, at, phase, tag?, dismissed? }
  dlg: null, // { id, action, invoker, view?, plan?, revision? }
  plan: new Map(), // `${run}:${revision}` -> { st, decision, error }; a key is never reused for a second decision POST
  auth: undefined, // undefined until /api/config answers; then "oidc" (edge) or null (standalone)
  limits: {}, // populated from /api/config `limits`
  bar: { id: null, view: null, open: false }, // mobile current-run bar
  // New run. Filled from /api/launch-options; sending is the duplicate-submit guard and
  // locked blocks a retry whose first attempt may have created a run.
  launch: { enabled: false, max: 0, opts: [], unavail: [], dropped: 0, status: "idle", error: null, readOnly: false, sel: null, beads: [], beadErr: "", step: "form", sending: false, locked: false, done: false, invoker: null, seq: 0 },
};

/* ───── small helpers ───── */
function el(tag, cls, text) {
  const n = document.createElement(tag);
  if (cls) n.className = cls;
  if (text != null) n.textContent = text;
  return n;
}
const pad = (n) => String(n).padStart(2, "0");
function clock(unix) {
  const d = new Date(unix * 1000);
  return `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}
function stamp(unix) {
  if (!unix) return "unknown time";
  const d = new Date(unix * 1000);
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${clock(unix)}`;
}
function ago(unix) {
  const s = Math.max(0, Math.round(Date.now() / 1000 - unix));
  if (s < 90) return `${s}s ago`;
  if (s < 5400) return `${Math.round(s / 60)}m ago`;
  if (s < 172800) return `${Math.round(s / 3600)}h ago`;
  return `${Math.round(s / 86400)}d ago`;
}
function duration(secs) {
  const s = Math.max(0, Math.floor(secs || 0));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m ${pad(s % 60)}s`;
  const h = Math.floor(m / 60);
  return `${h}h ${pad(m % 60)}m`;
}
function bytesLabel(n) {
  if (n < 1024) return `${n} B`;
  if (n < 1048576) return `${(n / 1024).toFixed(1)} KiB`;
  return `${(n / 1048576).toFixed(1)} MiB`;
}
const words = (s) => String(s || "").replace(/_/g, " ");
const utf8 = (s) => new TextEncoder().encode(s).length;

/** Rebuild `box` only when `sig` changed, keeping keyboard focus on the same logical control. */
function rebuild(box, sig, build) {
  if (box._sig === sig) return;
  box._sig = sig;
  const active = document.activeElement;
  const key = active && box.contains(active) ? active.dataset.fk : null;
  const top = box.scrollTop;
  box.replaceChildren(...build());
  box.scrollTop = top;
  if (key) {
    const again = [...box.querySelectorAll("[data-fk]")].find((n) => n.dataset.fk === key);
    if (again) again.focus({ preventScroll: true });
  }
}

class ApiError extends Error {
  constructor(kind, message, status) {
    super(message);
    this.kind = kind;
    this.status = status || 0;
  }
}

const SESSION_EXPIRED = "Your sign-in session has expired. Reload and sign in again.";

// `expect` (opt-in): the one success status the caller accepts; any other 2xx is a bad_reply.
async function api(path, { expect, ...opts } = {}) {
  let r;
  try {
    // "manual": an expired OIDC session answers with a cross-origin redirect to the IdP,
    // which fetch would otherwise report as an unreadable network failure.
    r = await fetch(path, { cache: "no-store", redirect: "manual", ...opts });
  } catch (_) {
    throw new ApiError("network", "Cannot reach the lmloop server.");
  }
  if (r.type === "opaqueredirect") throw new ApiError("session_expired", SESSION_EXPIRED, 401);
  let raw = "";
  try {
    raw = await r.text();
  } catch (_) {
    /* unreadable body */
  }
  let body = null;
  try {
    body = JSON.parse(raw);
  } catch (_) {
    /* not JSON */
  }
  if (!r.ok) {
    // The Rust server sends {error:{kind,message}}; the OIDC edge may send {error:"text"},
    // {message:"text"} or plain text/HTML.
    const e = body && body.error;
    const str = (v) => (typeof v === "string" && v.trim() ? v.trim().slice(0, 200) : "");
    const plain = raw && !/^\s*</.test(raw) && body === null ? str(raw) : "";
    const kind = (e && e.kind) || "";
    // Basic keeps its own {kind:"unauthorized"} reply and the browser's credential prompt.
    if (r.status === 401 && (edge() || (!kind && state.auth === undefined))) throw new ApiError("session_expired", SESSION_EXPIRED, 401);
    throw new ApiError(str(kind) || `http_${r.status}`, str(e && e.message) || str(e) || str(body && body.message) || plain || `HTTP ${r.status}`, r.status);
  }
  if (body === null) throw new ApiError("bad_reply", "The server sent a reply this page cannot read.");
  if (expect && r.status !== expect) throw new ApiError("bad_reply", `The server answered ${r.status} where ${expect} was expected.`, r.status);
  return body;
}
// Standalone Basic config has no `auth`/`csrf`. The OIDC edge adds `auth: "oidc"`
// and a per-session `csrf`; the token is read per mutation and never stored or put
// in a URL, so an expired session fails at /api/config instead of using a stale one.
const edge = () => state.auth === "oidc";
const posInt = (v) => (Number.isInteger(v) && v > 0 ? v : null);
const noteMaxBytes = () => posInt(state.limits.note_max_bytes);
const loopMaxSessions = () => posInt(state.limits.loop_max_sessions);
const objectiveMaxBytes = () => posInt(state.launch.max) || posInt(state.limits.objective_max_bytes);

function applyConfig(cfg) {
  if (!cfg || typeof cfg !== "object") return;
  state.auth = cfg.auth || null;
  if (cfg.limits && typeof cfg.limits === "object") state.limits = { ...state.limits, ...cfg.limits };
}

async function post(path, body, action, expect) {
  const cfg = await api("/api/config");
  applyConfig(cfg);
  const headers = { "Content-Type": "application/json" };
  if (cfg.read_only === true) throw new ApiError("read_only", "This console is read-only.");
  if (edge()) {
    if (typeof cfg.csrf !== "string" || !cfg.csrf) throw new ApiError("csrf_missing", "The session has no CSRF token; reload and sign in again.");
  }
  if (typeof cfg.csrf === "string" && cfg.csrf) headers["X-CSRF-Token"] = cfg.csrf;
  try {
    return await api(path, { method: "POST", headers, body: JSON.stringify(body || {}), expect });
  } catch (e) {
    // Only errors raised after the POST left tell the caller the server may have acted.
    if (e instanceof ApiError) e.sent = true;
    throw e;
  }
}

/* ───── status vocabulary ───── */
function phaseClass(p) {
  if (["worker", "gate", "committing", "idle", "gate_running"].includes(p)) return "live";
  if (p === "paused" || p === "awaiting_plan_approval") return "warn";
  if (["complete", "gate_finished"].includes(p)) return "ok";
  if (["failed", "invalid", "interrupted"].includes(p)) return "bad";
  if (p === "stopped") return "stop";
  return "neutral";
}
function badge(text, cls) {
  return el("span", `badge ${cls || ""}`.trim(), text);
}
const PHASE_LABEL = {
  idle: "Queued", worker: "Working", gate: "Checking", gate_running: "Checking", gate_finished: "Checked",
  committing: "Saving", paused: "Paused", stopped: "Stopped", complete: "Done", failed: "Failed",
  interrupted: "Interrupted", awaiting_plan_approval: "Plan review", invalid: "Unreadable",
};
const phaseLabel = (p) => PHASE_LABEL[p] || words(p);
function phaseBadge(r) {
  return badge(phaseLabel(r.phase), phaseClass(r.phase));
}
function leaseText(l) {
  if (!l) return "unknown";
  if (l.state === "held") return `held${l.pid ? ` by pid ${l.pid}` : ""}`;
  if (l.state === "stale") return `stale${l.pid ? ` (was pid ${l.pid})` : ""}`;
  return "free";
}
const KIND = { serial_fixture: "Serial fixture run", serial_pilot: "Run", diagnostic_gate: "Diagnostic gate run", invalid: "Unreadable run" };
// A graceful stop can wait a whole session; the chip says when it lands.
const CONTROL_PENDING = { PAUSE: "Pausing after this session", STOP: "Stopping after this session", "STOP-NOW": "Stopping now" };

/* ───── sync indicator (a dot; words live in the title and for assistive tech) ───── */
function renderSync(mode) {
  const box = $("sync");
  if (!box._built) {
    box.replaceChildren(el("span", "sync-dot"), el("span", "vh"));
    box._built = true;
  }
  box.dataset.state = mode;
  const msg =
    mode === "live" ? `Live · updated ${clock(state.lastGood)}`
    : mode === "offline" ? `Offline · retrying${state.lastGood ? `, stale since ${clock(state.lastGood)}` : ""}`
    : "Connecting…";
  box.children[1].textContent = msg;
  box.title = msg;
  box.querySelector(".sync-dot").setAttribute("aria-hidden", "true");
}

/* ───── routing ───── */
function parseHash() {
  // Android's `#lmloop/<runId>` alias: only project "lmloop", and only an ID the
  // Rust side would itself accept (state::validate_run_id).
  const a = /^#lmloop\/([A-Za-z0-9][A-Za-z0-9_-]{0,63})$/.exec(location.hash);
  if (a) return a[1];
  const m = /^#\/run\/([^/]+)$/.exec(location.hash);
  if (!m) return null;
  try {
    return decodeURIComponent(m[1]);
  } catch (_) {
    return null;
  }
}

function route(userInitiated) {
  const id = parseHash();
  const changed = id !== state.selected;
  state.selected = id;
  document.body.dataset.view = id ? "detail" : "list";
  if (changed) {
    state.view = null;
    state.log = null;
    state.logSeq++;
    toggleRunbar(false);
    $("detail").hidden = true;
    $("detail")._sig = null;
    if (id) setState("detail-state", "loading", `Loading run ${id}…`);
    else setState("detail-state", "empty", "Select a run to inspect its tasks, gate, evidence and events.");
    renderRuns();
    refresh();
    if (userInitiated && id) {
      // Focus lands on the heading once the run has rendered (see applyDetail).
      state.focusTitle = true;
    }
  }
  if (!id && userInitiated) {
    const cur = document.querySelector('.run[aria-current="true"]');
    (cur || $("runs").querySelector(".run") || $("new-run")).focus();
  }
}

function setState(id, kind, text, retry) {
  const box = $(id);
  if (!kind) {
    box.replaceChildren();
    box.removeAttribute("data-kind");
    return;
  }
  box.dataset.kind = kind;
  const kids = [document.createTextNode(text)];
  if (retry) {
    const expired = retry === "signin";
    const b = el("button", "btn ghost small", expired ? "Sign in again" : "Retry");
    b.type = "button";
    b.addEventListener("click", () => (expired ? location.assign("/") : refresh()));
    kids.push(document.createElement("br"), b);
  }
  box.replaceChildren(...kids);
}

/* ───── polling ───── */
async function refresh() {
  if (state.refreshing) {
    state.again = true;
    return;
  }
  state.refreshing = true;
  clearTimeout(state.timer);
  try {
    const id = state.selected;
    // The auth mode decides whether Resume is offered, so it is known before the first render.
    const [l, d] = await Promise.allSettled([
      api("/api/runs"),
      id ? api(`/api/runs/${enc(id)}`) : Promise.resolve(null),
      state.auth === undefined ? api("/api/config").then(applyConfig) : null,
    ]);
    let ok = true;
    const expired = [l, d].some((x) => x.status === "rejected" && x.reason.kind === "session_expired");
    if (l.status === "fulfilled") {
      applyList(l.value.runs || []);
    } else {
      ok = false;
      if (state.runs === null) setState("runs-state", "error", `Could not load runs: ${l.reason.message}`, expired ? "signin" : true);
    }
    if (id === state.selected && id) {
      if (d.status === "fulfilled") {
        applyDetail(d.value);
      } else if (d.reason.kind === "no_run" || d.reason.status === 404 || (d.reason.kind === "usage" && d.reason.status === 400)) {
        // An ID the server rejects as malformed is, to the operator, a run that does not exist.
        setState("detail-state", "error", `No such run: ${id}. It may have been removed.`);
        $("detail").hidden = true;
      } else {
        ok = false;
        if (!state.view || expired) setState("detail-state", "error", `Could not load run ${id}: ${d.reason.message}`, expired ? "signin" : true);
      }
    }
    if (ok) {
      state.fails = 0;
      state.lastGood = Math.floor(Date.now() / 1000);
    } else {
      state.fails++;
    }
    renderSync(ok ? "live" : "offline");
  } catch (e) {
    // A render bug must not leave the lock held and the poll timer dead.
    state.fails++;
    console.error("lmloop: refresh failed", e);
    try {
      renderSync("offline");
    } catch (_) {
      /* keep recovering */
    }
  } finally {
    state.refreshing = false;
    if (state.again) {
      state.again = false;
      refresh();
    } else {
      schedule();
    }
  }
}

function schedule() {
  clearTimeout(state.timer);
  if (document.hidden) return; // resumed by visibilitychange
  const wait = state.fails ? Math.min(POLL_MAX_MS, POLL_MS * 2 ** state.fails) : POLL_MS;
  state.timer = setTimeout(refresh, wait);
}

/* ───── runs list ───── */
function applyList(runs) {
  state.runs = runs;
  setState("runs-state", runs.length ? null : "empty", "No runs in this state root yet. Use New run to start one from an approved policy, or use the CLI.");
  if (!state.autoPicked && !state.selected && runs.length && matchMedia("(min-width: 960px)").matches) {
    state.autoPicked = true;
    location.replace(`#/run/${enc(runs[0].run_id)}`);
    route(false);
    return;
  }
  renderRuns();
  renderRunbar();
}

const ACTIVE_PHASES = new Set(["idle", "worker", "gate", "committing", "paused", "gate_running", "awaiting_plan_approval"]);
const RUNNING_PHASES = new Set(["worker", "gate", "committing", "gate_running"]);
function groupRuns(runs) {
  const g = { active: [], history: [] };
  for (const r of runs) g[ACTIVE_PHASES.has(r.phase) ? "active" : "history"].push(r);
  return g;
}

function runRow(r) {
  const li = el("li");
  const a = el("a", "run");
  a.href = `#/run/${enc(r.run_id)}`;
  a.dataset.fk = r.run_id;
  if (r.run_id === state.selected) a.setAttribute("aria-current", "true");
  const head = el("span", "run-id", r.repo_label || r.run_id);
  // The phase is a coloured dot; its name travels as visually-hidden text.
  const badges = el("span", "run-badges");
  const dot = el("span", `badge dot ${phaseClass(r.phase)}`.trim());
  dot.setAttribute("title", phaseLabel(r.phase));
  dot.append(el("span", "vh", phaseLabel(r.phase)));
  badges.append(dot);
  if (r.owner_lost) badges.append(badge("worker gone", "lost"));
  const meta = el("span", "run-meta");
  if (r.kind && r.kind.startsWith("serial_")) meta.append(el("span", null, r.max_sessions != null ? `${r.tasks_done} commits` : `${r.tasks_done}/${r.tasks_total} tasks`));
  else if (r.kind) meta.append(el("span", null, KIND[r.kind] || words(r.kind)));
  if (r.updated_at_unix) meta.append(el("span", null, ago(r.updated_at_unix)));
  const total = r.tasks_total || 0;
  const prog = el("progress", "run-prog");
  prog.hidden = total === 0; // a loop has no fixed total
  prog.max = Math.max(1, total);
  prog.value = r.tasks_done || 0;
  prog.setAttribute("aria-label", `${r.tasks_done || 0} of ${total} tasks done`);
  a.append(head, badges, meta, prog);
  li.append(a);
  return li;
}

function renderRuns() {
  const box = $("runs");
  const runs = state.runs || [];
  const g = groupRuns(runs); // live runs first; server order kept inside each group
  const ordered = [...g.active, ...g.history];
  rebuild(box, JSON.stringify([runs, state.selected]), () => ordered.map(runRow));
}

/* ───── mobile current-run bar ───── */
// ponytail: the sheet's RunView is fetched once per open; refresh it on reopen.
const isLive = (r) => ACTIVE_PHASES.has(r.phase) || (r.pending_controls || []).length > 0;
function barPick() {
  const runs = state.runs || [];
  return runs.find((r) => r.run_id === state.selected && isLive(r)) || runs.find(isLive) || null;
}
function toggleRunbar(open) {
  state.bar.open = open;
  renderRunbar();
}
function renderRunbar() {
  const bar = $("runbar");
  const r = barPick();
  document.body.dataset.hasRunbar = r ? "1" : "";
  if (!r) {
    bar.hidden = true;
    return;
  }
  bar.hidden = false;
  if (state.bar.id !== r.run_id) state.bar = { id: r.run_id, view: null, open: false };
  if (state.view && state.view.run_id === r.run_id) state.bar.view = state.view;
  $("runbar-dot").className = "badge dot " + phaseClass(r.phase);
  $("runbar-dot").title = phaseLabel(r.phase);
  $("runbar-text").textContent = `${r.repo_label || r.run_id} · ${phaseLabel(r.phase)}`;
  const total = r.tasks_total || 0;
  $("runbar-count").textContent = r.sessions_started != null ? `Session ${r.sessions_started} · ${r.tasks_done || 0} commits` : total ? `Session ${Math.min((r.tasks_done || 0) + 1, total)} · ${r.tasks_done || 0}/${total}` : "";
  $("runbar-strip").setAttribute("aria-expanded", String(state.bar.open));
  $("runbar-panel").hidden = !state.bar.open;
  bar.classList.toggle("open", state.bar.open);
  $("bar-open").href = `#/run/${enc(r.run_id)}`;
  const v = state.bar.view && state.bar.view.run_id === r.run_id ? state.bar.view : null;
  rebuild($("bar-acts"), JSON.stringify([r.run_id, v && v.actions, v && v.pending_controls, [...state.inflight.keys()]]), () =>
    v ? buildActionButtons(v) : [el("p", "dim", "Open the run to see its controls.")],
  );
}
async function openRunbar() {
  const id = state.bar.id;
  if (!id) return;
  if (!state.bar.view || state.bar.view.run_id !== id) {
    try {
      state.bar.view = await api(`/api/runs/${enc(id)}`);
    } catch (_) {
      state.bar.view = null;
    }
  }
  renderRunbar();
}

/* ───── run detail ───── */
function applyDetail(v) {
  state.view = v;
  setState("detail-state", null);
  const first = $("detail").hidden;
  $("detail").hidden = false;

  // 1. Header
  $("detail-title").textContent = v.repo_label || v.run_id;
  const ph = $("d-phase");
  const sig = JSON.stringify([v.phase, v.owner_lost, v.decision && v.decision.decision]);
  rebuild(ph, sig, () => {
    const out = [phaseBadge(v)];
    if (v.owner_lost) out.push(badge("worker gone", "lost"));
    if (v.decision) out.push(badge(words(v.decision.decision), v.decision.decision === "approved" ? "ok" : "warn"));
    return out;
  });
  $("d-status").textContent = activityHeadline(v);
  const obj = typeof v.objective === "string" ? v.objective.trim() : "";
  // Goal collapses to its first sentence; the rest opens on tap (short on mobile).
  const goal1 = (obj.match(/^[^\n]*?[.!?](?=\s|$)/) || [obj.split("\n")[0]])[0];
  const rest = obj.slice(goal1.length).trim();
  $("d-objective").hidden = !obj;
  $("d-objective").dataset.single = rest ? "" : "1";
  $("d-goal").textContent = goal1;
  $("d-goal-rest").textContent = rest;
  const warns = v.warnings || [];
  $("d-warnings").hidden = !warns.length;
  rebuild($("d-warnings"), JSON.stringify(warns), () => warns.map((w) => el("li", null, w)));

  // 2. Needs you
  renderNeeds(v);
  // 3. Progress (checklist primary, fallback to tasks)
  renderProgress(v);
  // 4. Live activity
  renderActivity(v);
  // 5. Run controls (sticky bar under the header)
  renderActions(v);
  // 6. Details (sessions, handoff, logs, events, facts)
  renderTasks(v, $("tasks"));
  $("tasks-empty").hidden = (v.tasks || []).length > 0;
  $("tasks").hidden = (v.tasks || []).length === 0;
  $("tasks-note").textContent = (v.tasks || []).length ? `${v.tasks_done}/${(v.tasks || []).length} done` : "";
  renderHandoff(v);
  renderFacts(v);
  renderLogs(v);
  renderEvents(v);
  const tally = [];
  if ((v.tasks || []).length) tally.push(`${v.tasks.length} sessions`);
  if ((v.logs || []).length) tally.push(`${v.logs.length} logs`);
  if ((v.events || []).length) tally.push(`${v.events.length} events`);
  $("details-tally").textContent = tally.join(" · ");
  renderFlash();
  renderRunbar();

  if (state.focusTitle) {
    state.focusTitle = false;
    $("detail-title").focus({ preventScroll: false });
  } else if (first && !document.activeElement.closest?.("main, aside")) {
    /* leave focus alone on background renders */
  }
}

function activityHeadline(v) {
  const t = v.active_task || (v.watchdog && v.watchdog.task) || "";
  if (v.owner_lost) return t ? `Worker exited during ${t}` : "Worker exited unexpectedly";
  const rp = replanOf(v);
  if (rp && (v.phase === "worker" || v.phase === "awaiting_plan_approval")) return `Revising the plan from your feedback (revision ${rp.revision} → ${rp.revision + 1})`;
  if (v.phase === "worker") return t ? `Working on ${t}` : "Worker running";
  if (v.phase === "gate" || v.phase === "gate_running") return t ? `Running verification gate on ${t}` : "Running verification gate";
  if (v.phase === "committing") return t ? `Committing ${t}` : "Committing changes";
  if (v.phase === "complete") return v.tasks_total ? `Completed all ${v.tasks_total} tasks` : "Run complete";
  if (v.phase === "failed") return t ? `Failed on ${t}` : "Run failed";
  if (v.phase === "awaiting_plan_approval") return "Waiting for your decision on the plan";
  if (v.phase === "paused") return t ? `Paused before ${t}` : "Paused";
  if (v.phase === "stopped") return v.tasks_total ? `Stopped (${v.tasks_done} of ${v.tasks_total} tasks done)` : "Stopped";
  if (v.phase === "interrupted") return "Interrupted";
  return phaseLabel(v.phase);
}

function activityMode(v) {
  if (v.owner_lost) return "bad";
  return phaseClass(v.phase);
}

function tickLive() {
  const v = state.view;
  if (!v || $("detail").hidden || document.hidden) return;
  const live = RUNNING_PHASES.has(v.phase) && !v.owner_lost;
  const w = v.watchdog;
  const now = Math.floor(Date.now() / 1000);
  const start = v.task_started_unix || (w && w.started_unix) || 0;
  const elBox = $("act-elapsed");
  if (live && start) {
    elBox.textContent = duration(now - start);
  } else if (w && w.started_unix && w.updated_at_unix && w.updated_at_unix >= w.started_unix) {
    elBox.textContent = duration(w.updated_at_unix - w.started_unix);
  } else {
    elBox.textContent = "";
  }
  const hb = $("act-heartbeat");
  if (!w) {
    if (live && start) {
      hb.hidden = false;
      hb.dataset.stale = "false";
      hb.textContent = `Running for ${duration(now - start)}`;
    } else {
      hb.hidden = true;
    }
    return;
  }
  hb.hidden = false;
  const parts = [];
  let stale = false;
  if (live) {
    if (w.last_pulse_unix) {
      const age = Math.max(0, now - w.last_pulse_unix);
      stale = age > 60 || !!w.warning;
      parts.push(`Last model activity ${age}s ago`);
    } else if (w.started_unix) {
      const wait = Math.max(0, now - w.started_unix);
      stale = wait > 60 || !!w.warning;
      parts.push(`Waiting for model response (${duration(wait)})`);
    }
  } else if (w.last_pulse_unix) {
    parts.push(`Last activity ${ago(w.last_pulse_unix)}`);
  }
  if (w.model_pulses) parts.push(`${w.model_pulses} pulse${w.model_pulses === 1 ? "" : "s"}`);
  if (w.tools_completed) parts.push(`${w.tools_completed} tool${w.tools_completed === 1 ? "" : "s"}`);
  if (w.warning) parts.push(w.warning);
  if (w.trip) parts.push(`Tripped: ${w.trip}`);
  hb.dataset.stale = String(stale);
  hb.textContent = parts.join(" · ");
}

/* ───── live activity (human lines) ───── */
const TOOL_VERB = {
  read: ["Read", (t) => t || "a file"],
  bash: ["Ran", (t) => t || "a command"],
  ls: ["Listed", (t) => t || "a folder"],
  grep: ["Searched", (t) => t || ""],
  glob: ["Searched", (t) => t || ""],
  find: ["Searched", (t) => t || ""],
  edit: ["Edited", (t) => t || "a file"],
  write: ["Wrote", (t) => t || "a file"],
  webfetch: ["Fetched", (t) => t || "a page"],
  todowrite: ["Updated checklist", () => ""],
  todo: ["Updated checklist", () => ""],
};
/** [verb sentence, target] for one tool call; the target may be "". */
function activityParts(tool, target) {
  const k = String(tool || "").toLowerCase();
  const t = typeof target === "string" && target.trim() ? target.trim() : "";
  const v = TOOL_VERB[k];
  if (!v) return [words(tool || "unknown"), t];
  return [v[0], v[1](t)];
}
function activityLine(tool, target) {
  return activityParts(tool, target).filter(Boolean).join(" ");
}
/** Consecutive identical calls collapse into one entry with a repeat count. */
function collapseLines(items) {
  const out = [];
  for (const it of items) {
    const last = out[out.length - 1];
    if (last && last.tool === it.tool && last.target === it.target) last.n++;
    else out.push({ ...it, n: 1 });
  }
  return out;
}

function renderActivity(v) {
  const card = $("activity-card");
  const running = RUNNING_PHASES.has(v.phase) && !v.owner_lost;
  card.hidden = !running && !(v.activity || []).length;
  card.dataset.mode = activityMode(v);
  $("act-h").textContent = running ? "Live activity" : "Last activity";
  tickLive();

  const items = collapseLines((v.activity || []).slice().reverse()).slice(0, 8);
  const feed = $("act-feed");
  const empty = $("act-empty");
  feed.hidden = items.length === 0;
  if (items.length) {
    empty.hidden = true;
    rebuild(feed, JSON.stringify(items.map((it) => [it.tool, it.target, it.at_unix, it.n])), () =>
      items.map((it) => {
        const li = el("li");
        const [verb, target] = activityParts(it.tool, it.target);
        const line = el("span", "af-line");
        line.append(el("span", "af-verb", verb));
        if (target) line.append(el("span", String(it.tool).toLowerCase() === "bash" ? "af-target af-cmd" : "af-target", target));
        const meta = el("span", "af-meta");
        if (it.at_unix) meta.append(el("span", "af-time", ago(it.at_unix)));
        if (it.n > 1) meta.append(el("span", "af-n", `×${it.n}`));
        li.append(line, meta);
        return li;
      }),
    );
  } else {
    const live = RUNNING_PHASES.has(v.phase) && !v.owner_lost;
    empty.hidden = !live;
    empty.textContent = live ? "No completed tool calls yet — waiting for the worker's first action." : "";
  }
}

function renderHandoff(v) {
  const box = $("sec-handoff");
  const text = [
    v.diffstat && `Changes (${v.branch || "worktree"} vs base)\n${v.diffstat}`,
    v.handoff,
    v.findings && `Model findings (self-reported)\n${v.findings}`,
  ].filter(Boolean).join("\n\n");
  box.hidden = !text;
  if (text) $("d-handoff").textContent = text;
}

const ACTIONS = ["pause", "stop", "stop_now", "resume", "approve", "request_changes", "follow_up", "merge"];
const DECISIONS = new Set(["approve", "request_changes"]);
const LABEL = { pause: "Pause", stop: "Stop", stop_now: "Stop now", resume: "Resume", approve: "Approve", request_changes: "Request changes", follow_up: "Follow-up edit", merge: "Merge to main" };
const BUSY_LABEL = { resume: "Resuming…", approve: "Recording…", request_changes: "Recording…", pause: "Sending…", stop: "Sending…", stop_now: "Sending…", follow_up: "Starting…", merge: "Merging…" };
const PENDING_TOKEN = { pause: "PAUSE", stop: "STOP", stop_now: "STOP-NOW" };

function busyFor(id, action) {
  if (state.inflight.has(`${id}:${action}`)) return true;
  // One decision at a time per run; every other action stays independent so Stop
  // remains usable while a long Resume request is still open.
  return DECISIONS.has(action) && [...DECISIONS].some((d) => state.inflight.has(`${id}:${d}`));
}

function actionInfo(v, a) {
  return (v.actions && v.actions[a]) || { available: false, reason: "not reported by the server" };
}

/** Control bar buttons and calm pending chips for one run. */
function buildActionButtons(v) {
  const out = [];
  const pr = planOf(v);
  const pending = v.pending_controls || [];
  for (const a of ACTIONS) {
    const tok = PENDING_TOKEN[a];
    if (tok && pending.includes(tok)) {
      out.push(el("span", "chip-pending", CONTROL_PENDING[tok] || `${words(tok)} pending`));
      continue;
    }
    const info = actionInfo(v, a);
    const busy = busyFor(v.run_id, a);
    const planHide = pr && (DECISIONS.has(a) || (a === "resume" && pr.pending === true));
    if (planHide || (!info.available && !busy)) continue;
    // One moon primary per view: Approve or Merge is primary (btn); Stop now is the
    // danger outline (btn risk); Pause/Stop/Resume are plain ghost buttons.
    const cls = a === "stop_now" ? "btn risk" : (a === "approve" || a === "merge") ? "btn" : "btn ghost";
    const b = el("button", cls, busy ? BUSY_LABEL[a] : LABEL[a]);
    b.type = "button";
    b.dataset.action = a;
    b.dataset.fk = `act:${a}`;
    b.setAttribute("aria-disabled", info.available && !busy ? "false" : "true");
    b.title = info.reason || "";
    if (busy) b.setAttribute("aria-busy", "true");
    out.push(b);
  }
  return out;
}

function renderActions(v) {
  const mine = [...state.inflight.keys()].filter((k) => k.startsWith(`${v.run_id}:`)).map((k) => k.split(":")[1]);
  const kids = buildActionButtons(v);
  rebuild($("acts"), JSON.stringify([kids.map((k) => k.textContent), mine]), () => kids);
  const b = $("act-busy");
  b.hidden = !mine.length;
  if (mine.length) {
    b.textContent = mine.includes("resume")
      ? "Starting resumed run in the background…"
      : mine.includes("follow_up")
        ? "Starting follow-up run in the background…"
        : `Sending ${mine.map((m) => LABEL[m]).join(", ")}…`;
  }
  $("acts-wrap").hidden = kids.length === 0 && !mine.length;
}

function parseChecklist(md) {
  if (typeof md !== "string" || !md.trim()) return [];
  return md.split(/\r?\n/).flatMap((l) => {
    const m = /^\s*[-*]\s+\[([ xX])\]\s+(.+)$/.exec(l);
    return m ? [{ done: m[1].toLowerCase() === "x", text: m[2].trim() }] : [];
  });
}

function renderProgress(v) {
  const items = parseChecklist(v.checklist || (v.plan_review && v.plan_review.plan) || "");
  const running = RUNNING_PHASES.has(v.phase) && !v.owner_lost;
  const chk = $("checklist"), fb = $("tasks-fallback"), empty = $("progress-empty");
  if (items.length) {
    const done = items.filter((i) => i.done).length;
    $("d-prog-row").hidden = false;
    $("d-progress").max = items.length;
    $("d-progress").value = done;
    $("d-progress-text").textContent = `${done} of ${items.length} items`;
    chk.hidden = false; fb.hidden = true; empty.hidden = true;
    let firstOpen = false;
    rebuild(chk, JSON.stringify([items, running]), () => items.map((it) => {
      const now = !it.done && !firstOpen && ((firstOpen = true), running);
      const li = el("li", "chk-item");
      li.dataset.done = String(it.done);
      if (now) li.dataset.now = "true";
      const box = el("span", "chk-box", it.done ? "✓" : now ? "▸" : "");
      box.setAttribute("aria-hidden", "true");
      li.append(box, el("span", "chk-text", it.text));
      if (now) li.append(el("span", "badge live chk-now", "Now"));
      return li;
    }));
    return;
  }
  chk.hidden = true;
  const tasks = v.tasks || [], total = v.tasks_total || 0;
  $("d-prog-row").hidden = total === 0;
  $("d-progress").max = Math.max(1, total);
  $("d-progress").value = v.tasks_done || 0;
  $("d-progress-text").textContent = total ? `${v.tasks_done} of ${total} tasks` : "";
  fb.hidden = tasks.length === 0;
  empty.hidden = tasks.length > 0;
  if (tasks.length) renderTasks(v, fb);
}

function renderNeeds(v) {
  const planShown = renderPlan(v);
  const fail = v.failure || v.problem, paused = v.phase === "paused", alertNeeded = !!(fail || v.owner_lost || paused);
  $("needs-alert").hidden = !alertNeeded;
  $("d-failure").hidden = !fail;
  $("d-failure").textContent = fail ? `${v.problem ? "Problem" : "Failure"}: ${fail}` : "";
  $("d-lost").hidden = !v.owner_lost;
  $("d-paused").hidden = !paused || !!fail || !!v.owner_lost;
  const card = $("needs-card");
  card.hidden = !planShown && !alertNeeded;
  card.dataset.kind = fail || v.owner_lost ? "bad" : "";
  $("needs-h").textContent = planShown && !alertNeeded ? (replanOf(v) ? "Plan · revising from your feedback" : "Needs you · Plan review") : "Needs you";
  $("needs-meta").textContent = planShown ? $("plan-meta").textContent : alertNeeded ? phaseLabel(v.phase) : "";
}

function renderTasks(v, box = $("tasks")) {
  const tasks = v.tasks || [];
  rebuild(box, JSON.stringify(tasks), () => tasks.map((t, i) => {
    const li = el("li", "task"); li.dataset.state = t.state;
    const pip = el("span", "pip"); pip.setAttribute("aria-hidden", "true");
    const id = el("span", "task-id"); id.append(pip, document.createTextNode(t.id));
    const sb = badge(words(t.state), t.state === "committed" ? "ok" : t.state === "running" ? "live" : t.state === "failed" ? "bad" : "neutral");
    const sub = el("span", "task-sub");
    if (t.commit) {
      const ch = Array.isArray(t.changed) ? t.changed : [];
      const prev = ch.length ? ` · ${ch.slice(0, 3).join(", ")}${ch.length > 3 ? ` +${ch.length - 3}` : ""}` : "";
      sub.append(el("span", "task-files", `${t.commit.slice(0, 8)}${prev}`));
    } else sub.append(el("span", null, t.state === "running" ? "in progress" : t.state === "pending" ? "queued" : "no commit"));
    if (t.gate_log) {
      const b = el("button", "linkbtn", "Gate log"); b.type = "button"; b.dataset.fk = `gate:${t.id}`;
      b.addEventListener("click", () => { $("drawer-details").open = true; $("drawer-logs").open = true; selectLog(t.gate_log.replace(/^logs\//, "")); $("drawer-logs").scrollIntoView({ block: "nearest" }); });
      sub.append(b);
    }
    li.append(el("span", "task-n", String(i + 1).padStart(2, "0")), id, sb, sub);
    return li;
  }));
}

function watchdogRows(w) {
  if (!w) return [];
  const at = (t) => (t ? stamp(t) : "never");
  const model = w.last_pulse_unix
    ? `${w.state === "watching" ? "Generating" : "Generated"}: ${w.model_pulses} complete model record${w.model_pulses === 1 ? "" : "s"}, last ${at(w.last_pulse_unix)}`
    : `${w.state === "watching" ? "Waiting" : "No output"}: no complete model record seen (startup limit ${w.startup_secs}s)`;
  const rows = [
    ["Watchdog", `${words(w.state)} · task ${w.task}\nrecorded ${at(w.updated_at_unix)} · idle limit ${w.idle_secs}s`],
    ["Model", model],
    ["Last tool", w.last_tool ? `${w.last_tool} (completed) · ${at(w.last_tool_unix)}\n${w.tools_completed} completed, in-flight tools are not tracked` : `No tool completed yet\n${w.tools_completed} completed, in-flight tools are not tracked`, !w.last_tool],
  ];
  if (w.repeat_count > 1) rows.push(["Repeats", `${w.repeat_count} identical completed calls over unchanged files`]);
  if (w.warning) rows.push(["Warning", `${w.warning}\nAdvisory only; it does not stop the worker.`]);
  if (w.trip) rows.push(["Tripped", w.trip]);
  return rows;
}

function renderFacts(v) {
  const dec = v.decision;
  $("tech-tally").textContent = dec ? words(dec.decision) : words(v.kind);
  const rows = [
    ["Run ID", v.run_id], ["Phase", words(v.phase)], ["Kind", KIND[v.kind] || words(v.kind)],
    ...(v.branch ? [["Worktree branch", v.branch]] : []),
    ...(v.parent_run ? [["Follow-up of", v.parent_run, false, `#/run/${enc(v.parent_run)}`]] : []),
    ...(v.followed_by ? [["Continued by", v.followed_by, false, `#/run/${enc(v.followed_by)}`]] : []),
    ["Lease", leaseText(v.lease) + (v.lease && v.lease.command ? ` · ${v.lease.command}` : "") + (v.lease && v.lease.started_at_unix ? ` · since ${stamp(v.lease.started_at_unix)}` : "")],
    ["Complete", v.complete ? (v.plan_review ? "Yes: checklist complete" : "Yes: every task committed") : "No"],
    ["Pending", (v.pending_controls || []).map((c) => CONTROL_PENDING[c] || words(c)).join(", ") || "none"],
    ["Decision", dec ? `${words(dec.decision)} · ${stamp(dec.at_unix)}\n${dec.note ? `Note: ${dec.note}\n` : ""}Effect: ${words(dec.effect)}` : "None recorded.", !dec],
    ...watchdogRows(v.watchdog),
  ];
  rebuild($("facts"), JSON.stringify(rows), () => rows.map(([k, val, dim, href]) => {
    const r = el("div");
    const dd = el("dd", dim ? "dim" : null);
    if (href) { const a = el("a", "linkbtn", val); a.href = href; dd.append(a); } else dd.textContent = val;
    r.append(el("dt", null, k), dd);
    return r;
  }));
}

const EVENT_LABEL = {
  run_started: "Run started", run_completed: "Run completed", run_failed: "Run failed",
  task_started: "Task started", task_committed: "Task committed", task_failed: "Task failed",
  plan_recorded: "Plan recorded", plan_decided: "Plan decided",  decision_recorded: "Decision recorded", worktree_closed: "Merged to base branch", follow_up_started: "Follow-up started",
  control_requested: "Control requested", watchdog_warning: "Watchdog warning", watchdog_trip: "Watchdog tripped",
};
const eventLabel = (k) => EVENT_LABEL[k] || words(String(k || "")).replace(/\b[a-z]/g, (c) => c.toUpperCase());

function renderEvents(v) {
  const evs = (v.events || []).slice().reverse();
  $("events-tally").textContent = `${evs.length} event${evs.length === 1 ? "" : "s"}`;
  rebuild($("events"), JSON.stringify(evs.map((e) => [e.seq, e.kind, e.data])), () => {
    if (!evs.length) return [el("li", "term-empty", "No events recorded for this run.")];
    return evs.map((e) => {
      const li = el("li");
      const when = el("span", "ev-time", clock(e.at_unix));
      when.title = stamp(e.at_unix);
      const kind = el("span", /fail|error|refus|stop/.test(e.kind) ? "ev-kind warn" : "ev-kind", eventLabel(e.kind));
      if (e.task) kind.append(el("span", "ev-task", ` · ${e.task}`));
      li.append(el("span", "ev-seq", `#${e.seq}`), when, kind);
      if (e.data && e.data !== "null") li.append(el("span", "ev-data", e.data));
      return li;
    });
  });
  $("events-label").textContent = `events.jsonl · ${evs.length} shown`;
}

/* ───── logs ───── */
function renderLogs(v) {
  const names = (v.logs || []).slice().reverse();
  $("logs-tally").textContent = `${names.length} file${names.length === 1 ? "" : "s"}`;
  $("logs-empty").hidden = names.length > 0;
  $("log-chips").hidden = names.length === 0;
  let sel = state.log && state.log.name;
  if (sel && !names.includes(sel)) {
    state.log = null;
    state.logSeq++;
    sel = null;
    $("log-info").dataset.kind = "";
    $("log-info").textContent = names.length ? "Select a log file to read its tail." : "";
    $("log-text").hidden = true;
  }
  rebuild($("log-chips"), JSON.stringify([names, sel]), () =>
    names.map((n) => {
      const b = el("button", "chip", n);
      b.type = "button";
      b.dataset.fk = n;
      b.setAttribute("aria-pressed", String(n === sel));
      b.addEventListener("click", () => selectLog(n));
      return b;
    }),
  );
  $("log-reload").setAttribute("aria-disabled", String(!sel));
  if (!sel) {
    $("log-info").dataset.kind = "";
    $("log-info").textContent = names.length ? "Select a log file to read its tail." : "";
    $("log-text").hidden = true;
  }
  // Follow a live log only when the raw-logs drawer is actually open.
  const last = (v.events || []).at(-1);
  const stamp2 = `${v.phase}|${last ? last.seq : 0}|${names.length}`;
  if (sel && state.log.stamp !== stamp2) {
    state.log.stamp = stamp2;
    if (state.log.loaded && $("drawer-logs").open) loadLog(sel, true);
  } else if (sel && !state.log.stamp) {
    state.log.stamp = stamp2;
  }
}

function selectLog(name) {
  state.log = { name, stamp: null, loaded: false };
  const v = state.view;
  if (v) {
    const last = (v.events || []).at(-1);
    state.log.stamp = `${v.phase}|${last ? last.seq : 0}|${(v.logs || []).length}`;
  }
  for (const c of $("log-chips").children) c.setAttribute("aria-pressed", String(c.dataset.fk === name));
  $("log-reload").setAttribute("aria-disabled", "false");
  loadLog(name, false);
}

async function loadLog(name, quiet) {
  const run = state.selected;
  const seq = ++state.logSeq;
  const info = $("log-info");
  const pre = $("log-text");
  if (!quiet) {
    info.dataset.kind = "loading";
    info.textContent = `Loading ${name}…`;
  }
  try {
    const bytes = $("log-bytes").value;
    const t = await api(`/api/runs/${enc(run)}/logs/${enc(name)}?bytes=${bytes}`);
    if (seq !== state.logSeq || run !== state.selected || state.log?.name !== name) return;
    const atEnd = pre.scrollHeight - pre.scrollTop - pre.clientHeight < 24 || pre.hidden;
    pre.textContent = t.text || "";
    pre.hidden = false;
    pre.setAttribute("aria-label", `Log ${t.name}`);
    if (atEnd) pre.scrollTop = pre.scrollHeight;
    info.dataset.kind = "";
    const shown = utf8(t.text || "");
    info.textContent = `${t.name} · ${t.truncated ? `last ${bytesLabel(shown)} of ${bytesLabel(t.size)}; earlier bytes omitted` : `complete, ${bytesLabel(t.size)}`}${t.text ? "" : " (empty)"} · loaded ${clock(Math.floor(Date.now() / 1000))}`;
    if (state.log) state.log.loaded = true;
  } catch (e) {
    if (seq !== state.logSeq || run !== state.selected || state.log?.name !== name) return;
    info.dataset.kind = "error";
    info.textContent = `Could not load ${name}: ${e.message}`;
    if (!quiet) pre.hidden = true;
  }
}

/* ───── upfront plan review ─────
   RunView.plan_review is null or {revision, plan_version, pending, decisions[], approach, exclusions, plan}.
   One decision POST per run+revision; the existing /resume then starts the worker. Nothing is
   sent on load or poll, and an unreadable decision reply locks the revision for good. */
const STALE_PLAN = "This plan changed or was already decided. Close this dialog and review the current plan.";
const planOf = (v) => (v && v.plan_review && typeof v.plan_review === "object" ? v.plan_review : null);
// The plan review whose feedback a planning session is (or will be) turning into the next revision.
const replanOf = (v) => {
  const p = planOf(v);
  return p && !p.approved && typeof p.feedback === "string" && p.feedback ? p : null;
};
const planKey = (id, rev) => `${id}:${rev}`;
function planLive(id, rev) {
  const v = state.view;
  const p = v && v.run_id === id ? planOf(v) : null;
  return !!p && p.revision === rev && p.pending === true && v.phase === "awaiting_plan_approval";
}
// After these the server may already have recorded the decision: lock, never retry.
const planUncertain = (e) => e.sent === true && (e.status >= 500 || e.status === 409 || e.kind === "bad_reply" || e.kind === "network");

async function planResume(id, S) {
  S.st = "resuming";
  renderPlan(state.view);
  try {
    await post(`/api/runs/${enc(id)}/resume`, {}, "resume", 202);
    S.st = "done";
    S.error = "";
  } catch (e) {
    S.st = "resume_failed";
    S.error = `${e.kind}: ${e.message}`;
  }
  renderPlan(state.view);
  refresh();
  return S.st === "done";
}

/** Sends the one decision, then the existing resume. Throws only when the decision itself failed. */
async function planDecide(id, rev, decision, note) {
  const key = planKey(id, rev);
  if (state.plan.has(key)) throw new ApiError("busy", "A decision for this plan revision was already sent.");
  const S = { st: "deciding", decision, error: "" };
  state.plan.set(key, S);
  renderPlan(state.view);
  try {
    await post(`/api/runs/${enc(id)}/plan-decision`, { decision, revision: rev, note }, "plan", 200);
  } catch (e) {
    if (planUncertain(e)) {
      S.st = "locked";
      S.error = e.status === 409 ? `The server refused this decision (${e.kind}): ${e.message}. The plan may have changed or been decided already.` : `The decision may or may not have been recorded (${e.kind}). Check the run before doing anything else; this page will not retry or resume for you.`;
      e.locked = true;
    } else state.plan.delete(key); // refused before it could take effect: the operator may try again
    renderPlan(state.view);
    refresh();
    throw e;
  }
  S.st = "receipt";
  renderPlan(state.view);
  return { resumed: await planResume(id, S), error: S.error };
}

async function runPlan(d, note) {
  d.sent = true;
  try {
    const r = await planDecide(d.id, d.revision, d.plan, note);
    flash(d.id, r.resumed ? "ok" : "bad", r.resumed ? (d.plan === "approve" ? "Plan approved; the run is starting." : "Feedback sent; the plan is being rewritten for your approval.") : `Decision recorded, but the run did not start (${r.error}). Use Resume run; the decision is not sent again.`, r.resumed ? "start" : undefined);
    return null;
  } catch (e) {
    d.sent = !!e.locked;
    const m = e.locked ? state.plan.get(planKey(d.id, d.revision)).error : `${CONFIRM[d.action].title} failed (${e.kind}): ${e.message}`;
    flash(d.id, "bad", m);
    return m;
  }
}

function renderPlan(v) {
  const p = planOf(v);
  const S = p ? state.plan.get(planKey(v.run_id, p.revision)) : null;
  const pendingNow = p && p.pending === true && v.phase === "awaiting_plan_approval";
  const rp = replanOf(v) && v.phase !== "complete" ? p : null;
  const show = !!(p && (pendingNow || S || rp));
  const card = $("plan-card");
  card.hidden = !show;
  if (!show) return false;
  const put = (id, t) => {
    const n = $(id);
    if (n.textContent !== t) n.textContent = t;
  };
  const strs = (a) => (Array.isArray(a) ? a.filter((x) => typeof x === "string" && x) : []);
  const all = strs(p.decisions);
  const decisions = all.slice(0, 5);
  const prior = pendingNow && typeof p.prior_feedback === "string" && p.prior_feedback ? p.prior_feedback : "";
  put("plan-meta", `revision ${p.revision} · plan v${p.plan_version}${rp ? ` · being rewritten as revision ${p.revision + 1}` : prior ? ` · replaces revision ${p.revision - 1}, rewritten from your feedback` : ""}`);
  const fb = rp ? p.feedback : prior;
  $("plan-fb-wrap").hidden = !fb;
  put("plan-fb-h", rp ? "Your feedback (being applied)" : `Your feedback on revision ${p.revision - 1}`);
  put("plan-fb", fb);
  rebuild($("plan-decisions"), JSON.stringify([decisions, all.length]), () => [...decisions.map((d) => el("li", null, d)), ...(all.length > 5 ? [el("li", "dim", `+${all.length - 5} more in the full checklist`)] : [])]);
  put("plan-approach", typeof p.approach === "string" ? p.approach : "");
  put("plan-exclusions", typeof p.exclusions === "string" && p.exclusions ? p.exclusions : "None stated.");
  put("plan-full", typeof p.plan === "string" ? p.plan : ""); // <details> stays static so its open state survives polls
  let msg = "";
  if (S) {
    msg = { deciding: "Recording your decision…", locked: S.error, receipt: "Decision recorded. Starting the run…", resuming: "Decision recorded. Starting the run…", done: S.decision === "edit" ? "Feedback recorded. A planning session is rewriting the plan; it comes back here for your approval before anything is built." : "Decision recorded and the run is starting.", resume_failed: `Your decision was recorded, but starting the run failed (${S.error}). Use Resume run to start it. The decision will not be sent again.` }[S.st];
  } else if (rp) msg = "A planning session is rewriting this plan from your feedback. The new revision comes back here for your approval; nothing is built until then.";
  else if (!p.pending) msg = "A decision on this plan is already recorded.";
  const status = $("plan-status");
  status.hidden = !msg;
  put("plan-status", msg);
  status.dataset.kind = S && (S.st === "locked" || S.st === "resume_failed") ? "bad" : "";
  const canDecide = p.pending === true && v.phase === "awaiting_plan_approval" && !S;
  $("plan-approve").hidden = !canDecide;
  $("plan-edit").hidden = !canDecide;
  const canResume = S && S.st === "resume_failed" && actionInfo(v, "resume").available;
  $("plan-resume").hidden = !canResume;
  $("plan-btns").hidden = !canDecide && !canResume;
  const d = state.dlg;
  if (d && d.plan && $("dlg").open && $("dlg").dataset.sending !== "1") {
    if (!planLive(d.id, d.revision) && !S) {
      $("dlg-err").textContent = STALE_PLAN;
      $("dlg-err").hidden = false;
    }
    syncDialog();
  }
  return true;
}

/* ───── actions and confirmation ───── */
const CONFIRM = {
  pause: { title: "Pause run", ok: "Pause run", warn: "" },
  stop: { title: "Stop run", ok: "Stop run", warn: "Completed tasks stay committed; you can resume later from the next task." },
  stop_now: {
    title: "Stop now",
    ok: "Stop now",
    warn: "Completed tasks stay committed. Resuming later keeps the interrupted task's uncommitted work and continues it.",
  },
  resume: { title: "Resume run", ok: "Resume run", warn: "Runs in the background from the next unfinished task; if hard-stopped mid-task, that task's uncommitted edits are kept and continued in a fresh session." },
  follow_up: {
    title: "Follow-up edit",
    ok: "Start follow-up",
    warn: "Continues on the same worktree and branch with a fresh session budget. Drafts a short plan for your approval before building.",
    note: "What to change or add (required)",
    needNote: true,
  },
  merge: { title: "Merge to main", ok: "Merge to main", warn: "This fast-forwards the base branch to the run's commits and removes the isolated worktree and run branch. If the base branch moved or the worktree is dirty, nothing is changed." },
  plan_approve: {
    title: "Approve plan",
    ok: "Approve and start",
    warn: "Approving starts bounded implementation of this plan. It is not approval of the result.",
    note: "Note (optional)",
    plan: "approve",
  },
  plan_edit: {
    title: "Edit plan",
    ok: "Send feedback",
    warn: "Your feedback is applied in a fresh planning session that spends planning budget. Nothing is built until you approve the new plan.",
    note: "What should change, in plain language (required)",
    needNote: true,
    plan: "edit",
  },
  approve: {
    title: "Approve run",
    ok: "Record approval",
    warn: "Nothing is merged.",
    note: "Note (optional)",
  },
  request_changes: {
    title: "Request changes",
    ok: "Record request",
    warn: "",
    note: "What needs to change (required)",
    needNote: true,
  },
};

function openConfirm(action, invoker, view) {
  const v = view || state.view;
  if (!v || $("dlg").open) return;
  const c = CONFIRM[action];
  const pr = planOf(v);
  if (c.plan && !(pr && planLive(v.run_id, pr.revision) && !state.plan.has(planKey(v.run_id, pr.revision)))) return;
  const info = c.plan ? { reason: `plan revision ${pr.revision} is waiting for your decision` } : actionInfo(v, action);
  state.dlg = { id: v.run_id, action, invoker, view: v, ...(c.plan ? { plan: c.plan, revision: pr.revision } : {}) };
  $("dlg-title").textContent = c.title;
  $("dlg-run").textContent = `Run ${v.run_id}${c.plan ? ` · plan revision ${pr.revision}` : ""}`;
  const why = info.reason.charAt(0).toUpperCase() + info.reason.slice(1);
  $("dlg-reason").textContent = `${why}.${c.warn ? ` ${c.warn}` : ""}`;
  $("dlg-note-wrap").hidden = !c.note;
  $("dlg-note").value = "";
  if (c.note) $("dlg-note-label").textContent = c.note;
  $("dlg-err").hidden = true;
  $("dlg-ok").textContent = c.ok;
  $("dlg-cancel").disabled = false;
  syncDialog();
  $("dlg").showModal();
  (c.note ? $("dlg-note") : $("dlg-ok")).focus();
}

function dialogGap() {
  const c = CONFIRM[state.dlg.action];
  const note = $("dlg-note").value;
  const max = noteMaxBytes();
  if (c.plan && (!planLive(state.dlg.id, state.dlg.revision) || state.plan.has(planKey(state.dlg.id, state.dlg.revision)))) return "stale";
  if (c.note && max && utf8(note) > max) return "note";
  if (c.needNote && !note.trim()) return "note";
  return null;
}

function syncDialog() {
  const c = CONFIRM[state.dlg.action];
  const n = utf8($("dlg-note").value);
  const max = noteMaxBytes();
  const count = $("dlg-count");
  count.textContent = c.note ? `${max ? `${n} / ${max} bytes` : `${n} bytes`}${c.needNote && !$("dlg-note").value.trim() ? " · a note is required" : ""}` : "";
  count.classList.toggle("over", !!max && n > max);
  $("dlg-ok").setAttribute("aria-disabled", String(dialogGap() !== null || $("dlg").dataset.sending === "1"));
}

/* ───── action receipts (transient toasts) ───── */
const FLASH_SECS = 4;
const TERMINAL = new Set(["complete", "failed", "stopped", "interrupted", "invalid"]);
/**
 * May this receipt still be shown for a run now in `phase`, at time `now` (unix seconds)?
 * Receipts age out on their own and never outlive the run phase they were recorded in;
 * a start/approval receipt is never shown on a terminal run (lm-0f0.1). Errors stay
 * until the operator dismisses them.
 */
function receiptLive(f, phase, now) {
  if (!f) return false;
  if (f.kind === "bad") return f.dismissed !== true;
  if (f.phase && phase && phase !== f.phase) return false; // the run moved on
  if (TERMINAL.has(phase) && f.tag !== "merge") return false; // a finished run never shows a start/approval receipt
  return now - (f.at || 0) < FLASH_SECS;
}

function flash(id, kind, text, tag) {
  const v = state.view && state.view.run_id === id ? state.view : null;
  const barV = state.bar.view && state.bar.view.run_id === id ? state.bar.view : null;
  state.flashes.set(id, { kind, text, at: Math.floor(Date.now() / 1000), phase: (v || barV || {}).phase || null, tag });
  renderFlash();
  if (kind !== "bad") setTimeout(renderFlash, FLASH_SECS * 1000 + 300);
}

function renderFlash() {
  const now = Math.floor(Date.now() / 1000);
  const live = [];
  for (const [id, f] of state.flashes) {
    const phase = state.view && state.view.run_id === id ? state.view.phase : f.phase;
    if (!receiptLive(f, phase, now)) {
      state.flashes.delete(id);
      continue;
    }
    live.push([id, f]);
  }
  // The #toasts container is aria-live="polite"; errors add role="alert" and use
  // a delegated dismiss listener (see wiring) so rebuilds never lose clicks.
  rebuild($("toasts"), JSON.stringify(live.map(([id, f]) => [id, f.kind, f.text, f.dismissed])), () =>
    live.map(([id, f]) => {
      const t = el("div", `toast ${f.kind}`);
      if (f.kind === "bad") t.setAttribute("role", "alert");
      t.append(el("p", "toast-text", f.text));
      if (f.kind === "bad") {
        const b = el("button", "toast-x", "Dismiss");
        b.type = "button";
        b.dataset.fk = `toast:${id}`;
        b.dataset.dismiss = id;
        t.append(b);
      }
      return t;
    }),
  );
}

function request(id, action, note) {
  const base = `/api/runs/${enc(id)}`;
  if (action === "resume") return post(`${base}/resume`, {}, action);
  if (action === "merge") return post(`${base}/merge`, {}, action);
  if (action === "follow_up") return post(`${base}/follow-up`, { objective: note }, action, 202);
  if (DECISIONS.has(action)) return post(`${base}/decision`, { decision: action === "approve" ? "approved" : "changes_requested", note }, action);
  return post(`${base}/control`, { control: action }, action);
}

// One plain sentence per action; the server's long caveats live in the confirm
// dialog, never in the receipt, and no raw control token is ever shown.
const RECEIPT = {
  pause: "Pause requested. The run pauses after this session.",
  stop: "Stop requested. The run ends after this session.",
  stop_now: "Stopping now.",
  resume: "Resuming the run.",
  approve: "Approval recorded.",
  request_changes: "Changes requested and recorded.",
  follow_up: "Follow-up started on the same branch.",
  merge: "Merged to base branch and removed the worktree.",
};
function describe(action, r) {
  const o = r && typeof r.outcome === "string" ? r.outcome : "";
  const base = RECEIPT[action] || `${LABEL[action]} requested.`;
  // ponytail: only an exceptional outcome (already/not/refused/failed) is added; the
  // full server message stays out of the receipt. Upgrade to a structured outcome map
  // if the API ever grows one.
  return /already|not |refus|fail/i.test(o) ? `${words(o)}. ${base}` : base;
}

async function runAction(id, action, note) {
  const key = `${id}:${action}`;
  state.inflight.set(key, true);
  if (state.view && state.view.run_id === id) renderActions(state.view);
  try {
    const r = await request(id, action, note);
    if (action === "follow_up") {
      if (!r || typeof r.id !== "string" || !RUN_ID.test(r.id)) {
        throw new ApiError("bad_reply", "The server did not return a usable run id.");
      }
      flash(r.id, "ok", describe(action, r), "start");
      location.hash = `#/run/${enc(r.id)}`;
      route(true);
      return null;
    }
    flash(id, "ok", describe(action, r), action === "resume" ? "start" : action === "merge" ? "merge" : "action");
    return null;
  } catch (e) {
    const m = `${LABEL[action]} failed (${e.kind}): ${e.message}`;
    flash(id, "bad", m);
    return m;
  } finally {
    state.inflight.delete(key);
    if (state.view && state.view.run_id === id) renderActions(state.view);
    refresh();
  }
}

async function confirmDialog() {
  const d = state.dlg;
  if (!d || $("dlg").dataset.sending === "1") return;
  const gap = dialogGap();
  if (gap === "stale") {
    $("dlg-err").textContent = STALE_PLAN;
    $("dlg-err").hidden = false;
    return;
  }
  if (gap) {
    syncDialog();
    $("dlg-note").focus();
    return;
  }
  // Last check against the newest poll: never send what the server now refuses.
  const v = state.view && state.view.run_id === d.id ? state.view : d.view;
  const live = !d.plan && v && v.run_id === d.id && actionInfo(v, d.action);
  if (d.plan ? !planLive(d.id, d.revision) : !live || !live.available) {
    $("dlg-err").textContent = d.plan ? STALE_PLAN : `No longer available: ${live ? live.reason : "run changed"}.`;
    $("dlg-err").hidden = false;
    return;
  }
  const note = $("dlg-note").value;
  $("dlg").dataset.sending = "1";
  $("dlg-ok").textContent = "Sending…";
  $("dlg-ok").setAttribute("aria-disabled", "true");
  $("dlg-err").hidden = true;
  const err = d.plan ? await runPlan(d, note) : await runAction(d.id, d.action, note);
  $("dlg").dataset.sending = "";
  if (err) {
    $("dlg-err").textContent = err;
    $("dlg-err").hidden = false;
    $("dlg-ok").textContent = CONFIRM[d.action].ok;
    syncDialog();
  } else {
    closeDialog();
  }
}

function closeDialog() {
  if ($("dlg").open) $("dlg").close();
}

/* ───── new run (operator-approved checkout policies) ─────
   The server owns every authority: the page sends only the chosen policy's id, its
   revision and the objective. It never accepts or sends a path, command, worker or budget.
   GET /api/launch-options is {enabled, objective_max_bytes, projects[]}; the API names no
   worker, so none is shown. */
const RUN_ID = /^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$/;
const LAUNCH_EMPTY = "No projects are configured. Add an approved project in the server setup before starting a run.";
const LAUNCH_OFF = "Starting runs is not configured on this server.";
const LAUNCH_NONE = "No projects are available to start. See the reasons below.";
const INCOMPLETE = "The server sent incomplete review data for this policy, so it cannot be started from here.";
const UNNAMED = "The server sent an entry this page cannot identify safely.";

function budgetLabel(s) {
  if (s > 0 && s % 3600 === 0) return `${s / 3600} h`;
  if (s > 0 && s % 60 === 0) return `${s / 60} min`;
  return `${s} s`;
}
// null is "unset" (the manifest left it out); that is a fact to show, not a zero.
const secsLabel = (s, why) => (s == null ? `unset${why ? ` (${why})` : ""}` : budgetLabel(s));
const reasonText = (v) => (typeof v === "string" ? v.replace(/[\u0000-\u001f\u007f-\u009f]+/g, " ").trim().slice(0, 200) : "") || "No reason was given.";

// The only place that knows the option schema (src/project.rs `Registry::options`).
// An eligible entry the operator cannot fully review becomes unavailable, never half-filled.
function normalizeOptions(raw) {
  const out = { enabled: false, max: 0, options: [], unavailable: [] };
  if (!raw || raw.enabled !== true) return out;
  out.enabled = true;
  out.max = Number.isInteger(raw.objective_max_bytes) && raw.objective_max_bytes > 0 ? raw.objective_max_bytes : 0;
  const str = (v) => (typeof v === "string" ? v.trim() : "");
  const secs = (v) => (v == null ? null : Number.isInteger(v) && v > 0 ? v : NaN);
  for (const p of Array.isArray(raw.projects) ? raw.projects : []) {
    const id = str(p && p.id);
    const label = str(p && p.label);
    if (!RUN_ID.test(id) || !label) {
      out.unavailable.push({ id: "", label: label || "Unnamed policy", reason: UNNAMED });
      continue;
    }
    if (p.eligible !== true) {
      out.unavailable.push({ id, label, reason: reasonText(p.reason) });
      continue;
    }
    const b = p.budget && typeof p.budget === "object" ? p.budget : {};
    // Scopes are literal Git paths: never trim, so what is reviewed is what the policy holds.
    const scopes = Array.isArray(p.scopes) ? p.scopes : [];
    const limits = { total: secs(b.worker_timeout_secs), startup: secs(b.worker_startup_secs), idle: secs(b.worker_idle_secs), gate: secs(b.gate_timeout_secs) };
    const revision = typeof p.revision === "string" ? p.revision : "";
    const tasks = Number.isInteger(b.tasks) ? b.tasks : 0;
    const maxSessions = loopMaxSessions();
    const sessions = b.sessions == null ? null : Number.isInteger(b.sessions) && b.sessions > 0 && (!maxSessions || b.sessions <= maxSessions) ? b.sessions : NaN;
    const worktree = p.worktree === true;
    // Unset limits are shown as unset, not rejected: the server is the authority. Only a
    // malformed value, or a worker with neither a total nor a watchdog, is not reviewable.
    const ok =
      revision &&
      tasks >= 1 &&
      (!maxSessions || tasks <= maxSessions) &&
      !Number.isNaN(sessions) &&
      scopes.length > 0 &&
      scopes.every((s) => typeof s === "string" && s.length > 0) &&
      limits.gate !== null && // the engine always runs a hard gate limit, so a missing one is not reviewable
      Object.values(limits).every((v) => !Number.isNaN(v)) &&
      (limits.startup === null) === (limits.idle === null) &&
      (limits.total !== null || limits.startup !== null);
    if (!ok) out.unavailable.push({ id, label, reason: INCOMPLETE });
    else out.options.push({ id, label, scopes, limits, revision, tasks, sessions, worktree });
  }
  return out;
}

/** "" when the server would accept this objective, else why not. Mirrors project.rs `prepare`
 *  (trim, non-empty, UTF-8 byte cap, C0/C1 controls refused except \n and \t). */
function objectiveGap(text) {
  const t = text.trim();
  if (!t) return "an objective is required";
  try {
    encodeURIComponent(t); // throws on a lone surrogate, which serde_json would refuse
  } catch (_) {
    return "the objective is not valid Unicode text";
  }
  if (/[\u0000-\u0008\u000b-\u001f\u007f-\u009f]/.test(t)) return "the objective contains control characters";
  const objMax = objectiveMaxBytes();
  if (objMax && utf8(t) > objMax) return "the objective is too large";
  return "";
}

// A 409 that names one of these is a known refusal before any run was created.
const REFUSED_409 = new Set(["busy", "stale_revision", "ineligible", "unavailable"]);
// After these the server may already have created the run, so a blind retry could start two:
// any 5xx (a gateway may answer for a server that went on), an unreadable reply, a lost
// connection after the POST left, or a 409 whose kind is not a known refusal.
const launchUncertain = (e) =>
  e.status >= 500 || e.kind === "bad_reply" || (e.kind === "network" && e.sent === true) || (e.status === 409 && !REFUSED_409.has(e.kind));

async function launchRun(opt, objective) {
  const L = state.launch;
  if (L.sending) throw new ApiError("busy", "A start request is already open.");
  L.sending = true;
  try {
    const r = await post("/api/runs", { project: opt.id, objective, revision: opt.revision }, "launch", 202);
    if (!r || typeof r.id !== "string" || !RUN_ID.test(r.id)) throw new ApiError("bad_reply", "The server did not return a usable run id.");
    return r.id;
  } finally {
    L.sending = false;
  }
}

const selectedOption = () => state.launch.opts.find((o) => o.id === state.launch.sel) || null;

const scopeText = (scopes, sep) => scopes.map((s) => JSON.stringify(s)).join(sep);
const workerLimits = (o) => `worker total ${secsLabel(o.limits.total)}, startup ${secsLabel(o.limits.startup)}, idle ${secsLabel(o.limits.idle)} · gate ${secsLabel(o.limits.gate)}`;

function launchRows(o, objective) {
  const l = o.limits;
  const taskWord = o.sessions ? `Fresh sessions until the plan is done; stops after ${o.sessions} in a row without a commit; one upfront plan review` : o.tasks === 1 ? "1 task" : `${o.tasks} serial tasks (fresh worker session each, with committed-task handoff)`;
  const checkoutMode = o.worktree
    ? "The run uses an isolated Git worktree. It keeps the branch and worktree for review or resume. Completion does not merge into the base checkout."
    : "The worker makes changes in the approved checkout in place; edits from a failed or stopped run are kept, not rolled back.";
  return [
    ["Policy", o.label],
    ["Allowed commit scope", `${scopeText(o.scopes, "\n")}\nExact paths tasks may commit, quoted so spaces show. This is not a filesystem sandbox.`],
    ["Tasks", `${taskWord}. Your objective is appended to each task prompt. ${checkoutMode}`],
    ["Worker total limit", secsLabel(l.total, l.startup !== null ? "watchdog-only, no overall cap" : "no overall cap")],
    ["Worker startup limit", secsLabel(l.startup, "no watchdog")],
    ["Worker idle limit", secsLabel(l.idle, "no watchdog")],
    ["Gate limit", secsLabel(l.gate)],
    ["Policy revision", o.revision],
    ["Objective", objective],
  ];
}

function renderLaunch() {
  const L = state.launch;
  const nr = $("new-run");
  nr.setAttribute("aria-disabled", String(L.sending));
  nr.textContent = L.sending ? "Starting…" : "New run";
  if (!$("ldlg").open) return;
  const loaded = L.status === "ready" && !L.readOnly && L.enabled && L.max > 0;
  const ready = loaded && L.opts.length > 0;
  $("ldlg-lede").textContent = ready ? "" : "Starting a run is not possible right now.";
  if (L.status === "loading") setState("ldlg-state", "loading", "Loading approved policies…");
  else if (L.status === "error") {
    const b = el("button", "btn ghost small", "Retry");
    b.type = "button";
    b.addEventListener("click", loadLaunchOptions);
    $("ldlg-state").dataset.kind = "error";
    $("ldlg-state").replaceChildren(document.createTextNode(`Could not load approved policies: ${L.error ? L.error.message : "unknown error"}`), document.createElement("br"), b);
  } else if (L.readOnly) setState("ldlg-state", "empty", "This console is read-only; runs cannot be started from it.");
  else if (!L.enabled) setState("ldlg-state", "empty", LAUNCH_OFF);
  else if (L.max <= 0) setState("ldlg-state", "empty", "The server did not report an objective size limit, so this page cannot check one. Reload and try again.");
  else if (!L.opts.length && !L.unavail.length) setState("ldlg-state", "empty", LAUNCH_EMPTY);
  else if (!L.opts.length) setState("ldlg-state", "empty", LAUNCH_NONE);
  else setState("ldlg-state", null);

  $("ldlg-form").hidden = !loaded;
  $("ldlg-opts").hidden = !ready;
  $("ldlg-objwrap").hidden = !ready;
  $("ldlg-beadwrap").hidden = !ready || !(L.beads.length || L.beadErr);
  rebuild($("ldlg-bead"), JSON.stringify([L.sel, L.beads, L.beadErr]), () =>
    [{ id: "", title: L.beadErr || `Choose from ${L.beads.length} ready` }, ...L.beads].map((b) => {
      const o = el("option", null, b.id ? `${b.id} · ${b.title}` : b.title);
      o.value = b.id;
      return o;
    }),
  );
  $("ldlg-offwrap").hidden = !loaded || !L.unavail.length;
  if (loaded) {
    rebuild($("ldlg-optlist"), JSON.stringify(L.opts), () =>
      L.opts.map((o) => {
        const lab = el("label", "opt");
        const r = el("input");
        r.type = "radio";
        r.name = "ldlg-opt";
        r.value = o.id;
        r.dataset.fk = o.id;
        r.checked = o.id === L.sel;
        const taskCount = o.sessions ? `until done (stops after ${o.sessions} misses in a row)` : o.tasks === 1 ? "1 task" : `${o.tasks} serial tasks`;
        const wtTag = o.worktree ? " · isolated worktree" : "";
        lab.append(r, document.createTextNode(o.label), el("span", "opt-meta", `${taskCount}${wtTag}`));
        return lab;
      }),
    );
    rebuild($("ldlg-off"), JSON.stringify(L.unavail), () =>
      L.unavail.map((u) => {
        const li = el("li", "off");
        li.append(el("span", "off-name", u.label), badge("not selectable", "warn"), el("span", "opt-meta", u.reason));
        return li;
      }),
    );
  }
  const obj = $("ldlg-obj").value;
  const gap = L.max > 0 ? objectiveGap(obj) : "";
  const shown = !!obj.trim() && !!gap;
  const n = utf8(obj.trim());
  $("ldlg-count").hidden = !(shown || n >= Math.floor(L.max * 0.8));
  $("ldlg-count").textContent = `${n} / ${L.max} bytes${shown ? ` · ${gap}` : ""}`;
  $("ldlg-count").classList.toggle("over", shown);
  $("ldlg-obj").setAttribute("aria-invalid", String(shown));
  // The full review facts (scope, budgets, revision) live behind "More options".
  const o = selectedOption();
  $("ldlg-more").hidden = !o;
  if (o) {
    rebuild($("ldlg-facts"), JSON.stringify([o, obj.trim()]), () =>
      launchRows(o, obj.trim()).map(([k, v]) => {
        const row = el("div");
        row.append(el("dt", null, k), el("dd", null, v));
        return row;
      }),
    );
  }
  const p = $("ldlg-primary");
  p.hidden = !ready;
  p.textContent = L.sending ? "Starting…" : L.locked ? "Start locked" : "Start run";
  const blocked = L.sending || L.locked || !selectedOption() || !!gap;
  p.setAttribute("aria-disabled", String(blocked));
  $("ldlg-cancel").textContent = L.locked ? "Close and check Runs" : "Cancel";
}

// The chosen project's ready beads. Only a way to fill the objective: a failure never blocks Start.
async function loadBeads() {
  const L = state.launch;
  const id = L.sel;
  Object.assign(L, { beads: [], beadErr: "" });
  renderLaunch();
  if (!id) return;
  let beads = [];
  let beadErr = "";
  try {
    const r = await api(`/api/beads/${enc(id)}`);
    beads = (Array.isArray(r.beads) ? r.beads : []).filter((b) => b && [b.id, b.title, b.text].every((s) => typeof s === "string"));
  } catch (e) {
    beadErr = `Could not load beads: ${e.message}`;
  }
  if (L.sel !== id) return;
  Object.assign(L, { beads, beadErr });
  renderLaunch();
}

// Replaces an empty objective or another bead's text; anything typed is kept above the bead.
function pickBead(id) {
  const { beads } = state.launch;
  const b = beads.find((x) => x.id === id);
  if (!b) return;
  const typed = $("ldlg-obj").value.trim();
  $("ldlg-obj").value = !typed || beads.some((x) => x.text.trim() === typed) ? b.text : `${typed}\n\n${b.text}`;
  renderLaunch();
}

async function loadLaunchOptions() {
  const L = state.launch;
  const seq = ++L.seq;
  L.status = "loading";
  renderLaunch();
  try {
    const [cfg, raw] = await Promise.all([api("/api/config"), api("/api/launch-options").catch((e) => (e.status === 404 ? null : Promise.reject(e)))]);
    if (seq !== L.seq) return;
    applyConfig(cfg);
    L.readOnly = cfg.read_only === true;
    const n = normalizeOptions(raw);
    Object.assign(L, { enabled: n.enabled, max: n.max, opts: n.options, unavail: n.unavailable, status: "ready" });
    if (L.sel && !L.opts.some((o) => o.id === L.sel)) {
      L.sel = null;
      L.step = "form";
    }
    // Exactly one eligible project is chosen for the operator; with several they must pick.
    // Review is still required before anything is sent.
    if (!L.sel && L.opts.length === 1) L.sel = L.opts[0].id;
  } catch (e) {
    if (seq !== L.seq) return;
    L.status = "error";
    L.error = e;
  }
  loadBeads(); // renders
  const a = document.activeElement;
  if ($("ldlg").open && L.status === "ready" && (a === $("ldlg-title") || a === $("ldlg"))) {
    (document.querySelector('#ldlg input[name="ldlg-opt"]:checked') || document.querySelector('#ldlg input[name="ldlg-opt"]') || $("ldlg-title")).focus();
  }
}

function openLaunch(invoker) {
  const L = state.launch;
  if (L.sending || $("ldlg").open) return;
  Object.assign(L, { invoker, step: "form", locked: false, done: false });
  $("ldlg-err").hidden = true;
  $("ldlg").showModal();
  $("ldlg-title").focus();
  loadLaunchOptions();
}

function closeLaunch() {
  if ($("ldlg").open) $("ldlg").close();
}

async function submitLaunch() {
  const L = state.launch;
  const o = selectedOption();
  const objective = $("ldlg-obj").value.trim();
  if (!o || L.sending || L.locked || L.step !== "review" || objectiveGap(objective)) return;
  $("ldlg-err").hidden = true;
  const p = launchRun(o, objective); // sets L.sending synchronously
  renderLaunch();
  try {
    const id = await p;
    L.done = true;
    $("ldlg-obj").value = "";
    L.sel = null;
    closeLaunch();
    renderLaunch();
    location.hash = `#/run/${enc(id)}`; // hashchange routes, refreshes and focuses the run
    return;
  } catch (e) {
    // 504 launch_pending and every other outcome we cannot read leave the run's existence
    // unknown: lock Start and send the operator to the Runs list. Nothing is resubmitted here.
    const pending = e.status === 504;
    const unsure = pending || launchUncertain(e);
    if (unsure) L.locked = true;
    let msg;
    if (pending) {
      msg = `The server has not confirmed the run yet (${e.kind === "launch_pending" ? "launch_pending" : `HTTP 504, ${e.kind}`}). It may still start. Check the Runs list before trying again; this page will not retry for you.`;
    } else {
      msg = `Start failed (${e.kind}): ${e.message}`;
      if (unsure) msg += " The run may still have been created. Check the Runs list before trying again.";
    }
    if (unsure) msg += " Start stays locked until you close this dialog and open it again.";
    else if (e.kind === "stale_revision" || e.kind === "ineligible") {
      msg += " The approved policy list was reloaded. Review it again.";
      L.step = "form";
      loadLaunchOptions();
    } else if (e.kind === "busy") msg += " Your objective is kept; try again once it finishes.";
    else if (e.status === 413) msg += " Shorten the objective.";
    $("ldlg-err").textContent = msg;
    $("ldlg-err").hidden = false;
    renderLaunch();
    if (unsure) refresh();
  }
}

/* ───── wiring ───── */
$("new-run").addEventListener("click", (ev) => {
  if (ev.currentTarget.getAttribute("aria-disabled") !== "true") openLaunch(ev.currentTarget);
});
$("ldlg-optlist").addEventListener("change", (ev) => {
  state.launch.sel = ev.target.value;
  loadBeads();
});
$("ldlg-bead").addEventListener("change", (ev) => pickBead(ev.target.value));
$("ldlg-obj").addEventListener("input", renderLaunch);
$("ldlg-primary").addEventListener("click", (ev) => {
  const L = state.launch;
  if (ev.currentTarget.getAttribute("aria-disabled") === "true") return;
  if (L.sending || L.locked) return;
  // One visible step: Start runs it. `submitLaunch` keeps its review gate for
  // anyone calling it directly, and all the uncertainty handling is unchanged.
  L.step = "review";
  $("ldlg-err").hidden = true;
  submitLaunch();
});
$("ldlg-cancel").addEventListener("click", () => {
  if (!state.launch.sending) closeLaunch();
});
$("ldlg").addEventListener("cancel", (ev) => {
  if (state.launch.sending) ev.preventDefault();
});
$("ldlg").addEventListener("close", () => {
  const L = state.launch;
  L.seq++; // drop any option load still in flight
  if (L.done) return;
  // The invoker can be hidden by the time the dialog closes (list pane at <960px); fall back to New run.
  L.invoker?.focus({ preventScroll: true });
  if (document.activeElement !== L.invoker) $("new-run").focus({ preventScroll: true });
});
for (const id of ["acts", "bar-acts"]) {
  $(id).addEventListener("click", (ev) => {
    const btn = ev.target.closest("[data-action]");
    if (!btn || btn.getAttribute("aria-disabled") === "true") return;
    openConfirm(btn.dataset.action, btn, id === "bar-acts" ? state.bar.view : state.view);
  });
}
$("plan-approve").addEventListener("click", (ev) => openConfirm("plan_approve", ev.currentTarget));
$("plan-edit").addEventListener("click", (ev) => openConfirm("plan_edit", ev.currentTarget));
$("plan-resume").addEventListener("click", () => {
  const v = state.view;
  const p = planOf(v);
  const S = p && state.plan.get(planKey(v.run_id, p.revision));
  if (S && S.st === "resume_failed" && actionInfo(v, "resume").available) openConfirm("resume", $("plan-resume"));
});
$("dlg-ok").addEventListener("click", confirmDialog);
$("dlg-cancel").addEventListener("click", () => {
  if ($("dlg").dataset.sending !== "1") closeDialog();
});
$("dlg").addEventListener("cancel", (ev) => {
  if ($("dlg").dataset.sending === "1") ev.preventDefault();
});
$("dlg").addEventListener("close", () => {
  const d = state.dlg;
  state.dlg = null;
  const invoker = d && d.invoker;
  const back = invoker && invoker.isConnected && !invoker.hidden && !invoker.closest("[hidden]") ? invoker : $("detail-title");
  back.focus({ preventScroll: true });
});
$("dlg-note").addEventListener("input", syncDialog);

$("runbar-strip").addEventListener("click", () => {
  const open = !state.bar.open;
  state.bar.open = open;
  if (open) openRunbar();
  else renderRunbar();
});
$("toasts").addEventListener("click", (ev) => {
  const b = ev.target && ev.target.closest && ev.target.closest("[data-dismiss]");
  const f = b && state.flashes.get(b.dataset.dismiss);
  if (f) {
    f.dismissed = true;
    renderFlash();
  }
});
$("bar-open").addEventListener("click", () => toggleRunbar(false));

$("drawer-logs").addEventListener("toggle", () => {
  if (!$("drawer-logs").open) return;
  const names = (state.view && state.view.logs) || [];
  if (!state.log && names.length) selectLog(names[names.length - 1]);
  else if (state.log) loadLog(state.log.name, true);
});
$("log-bytes").addEventListener("change", () => state.log && loadLog(state.log.name, false));
$("log-reload").addEventListener("click", (ev) => {
  if (ev.currentTarget.getAttribute("aria-disabled") === "true" || !state.log) return;
  loadLog(state.log.name, false);
});
addEventListener("hashchange", () => route(true));
document.addEventListener("visibilitychange", () => {
  if (!document.hidden) {
    tickLive();
    renderFlash();
    refresh();
  } else {
    clearTimeout(state.timer);
  }
});
if (typeof setInterval === "function") setInterval(tickLive, 1000);
if (typeof navigator !== "undefined" && "serviceWorker" in navigator) {
  navigator.serviceWorker.register("/sw.js").catch(() => {});
}

renderSync("loading");
setState("runs-state", "loading", "Loading runs…");
route(false);
// route() only refreshes when the selection changes; a bare "/" load needs the first fetch too.
if (!state.refreshing) refresh();
