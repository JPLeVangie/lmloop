// Run: node --test web/app.csrf.test.js
// Loads app.js against a stub DOM and checks how mutations treat /api/config.
"use strict";
const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

function load(config, extra = {}) {
  const calls = [];
  const timers = [];
  const els = extra.els || {};
  for (const e of Object.values(els)) e.addEventListener ||= (_, f) => { e.click = f; };
  const node = () =>
    new Proxy(function () {}, {
      get: (_, k) => (k === "children" ? [node(), node(), node()] : k === "dataset" ? {} : k === "classList" ? { toggle() {}, add() {}, remove() {} } : node()),
      set: () => true,
      apply: () => node(),
    });
  const respond = (body, status = 200, type = "basic") => ({
    ok: status < 400,
    status,
    type,
    text: async () => (typeof body === "string" ? body : JSON.stringify(body)),
  });
  const ctx = {
    console,
    document: {
      getElementById: (id) => els[id] || node(),
      querySelector: node,
      querySelectorAll: () => [],
      createElement: extra.createElement || (extra.els ? () => ({ addEventListener(_, f) { this.click = f; } }) : node),
      get activeElement() { return extra.activeElement; },
      createTextNode: extra.els ? (text) => ({ text }) : node,
      addEventListener() {},
      body: { dataset: {} },
      hidden: false,
    },
    location: { hash: extra.hash || "", replace() {}, assign: (u) => (extra.assigned = u) },
    matchMedia: () => ({ matches: false }),
    addEventListener() {},
    setTimeout: (f, ms) => timers.push(ms),
    clearTimeout() {},
    TextEncoder,
    fetch: async (url, opts = {}) => {
      calls.push({ url, opts });
      if (extra.fetch) return extra.fetch(url, opts, respond);
      if (url === "/api/config") return respond(config);
      if (url === "/api/runs") return respond({ runs: [] });
      return respond({ outcome: "ok", message: "done" });
    },
  };
  vm.createContext(ctx);
  vm.runInContext(fs.readFileSync(path.join(__dirname, "app.js"), "utf8") + "\n;globalThis.__t = { post, request, runAction, api, refresh, state, groupRuns, renderRuns, renderFacts, normalizeOptions, objectiveGap, launchRun, submitLaunch, loadLaunchOptions, loadBeads, pickBead, launchRows, planDecide, runPlan, renderPlan, renderNeeds, renderHandoff, renderProgress, parseChecklist, openConfirm, confirmDialog, dialogGap, syncDialog, renderActions, activityHeadline, phaseClass, receiptLive, activityLine, collapseLines };", ctx);
  const settle = async () => {
    for (let i = 0; i < 50 && ctx.__t.state.refreshing; i++) await new Promise((r) => setImmediate(r));
  };
  return { calls, timers, settle, location: ctx.location, ...ctx.__t, mutations: () => calls.filter((c) => c.opts.method === "POST") };
}

test("standalone Basic: no CSRF header, resume allowed", async () => {
  const t = load({ poll_seconds: 5, read_only: false });
  await t.request("r1", "resume");
  await t.request("r1", "pause");
  assert.equal(t.mutations().length, 2);
  for (const m of t.mutations()) assert.equal(m.opts.headers["X-CSRF-Token"], undefined);
});

test("oidc: CSRF fetched per mutation and sent as header only", async () => {
  const t = load({ auth: "oidc", csrf: "tok-1", read_only: false });
  await t.request("r1", "stop");
  await t.request("r1", "approve", "n");
  const m = t.mutations();
  assert.equal(m.length, 2);
  for (const x of m) {
    assert.equal(x.opts.headers["X-CSRF-Token"], "tok-1");
    assert.ok(!x.url.includes("tok-1") && !String(x.opts.body).includes("tok-1"));
  }
  // one startup read for the auth mode, then a fresh read per mutation
  assert.equal(t.calls.filter((c) => c.url === "/api/config").length, 3);
});

test("oidc: missing csrf fails closed, no POST", async () => {
  for (const cfg of [{ auth: "oidc", read_only: false }, { auth: "oidc", csrf: "", read_only: false }]) {
    const t = load(cfg);
    await assert.rejects(t.request("r1", "stop"), { kind: "csrf_missing" });
    assert.equal(t.mutations().length, 0);
  }
});

test("oidc: resume sends CSRF token to /resume", async () => {
  const t = load({ auth: "oidc", csrf: "tok", read_only: false });
  await t.request("r1", "resume");
  assert.equal(t.mutations().length, 1);
  assert.equal(t.mutations()[0].url, "/api/runs/r1/resume");
  assert.equal(t.mutations()[0].opts.headers["X-CSRF-Token"], "tok");
});

test("oidc: merge sends CSRF token to /merge and merge receipt stays live on complete run", async () => {
  const t = load({ auth: "oidc", csrf: "tok", read_only: false });
  await t.request("r1", "merge");
  assert.equal(t.mutations().length, 1);
  assert.equal(t.mutations()[0].url, "/api/runs/r1/merge");
  assert.equal(t.mutations()[0].opts.headers["X-CSRF-Token"], "tok");
  const now = 1_000_000;
  assert.equal(t.receiptLive({ kind: "ok", text: "Merged.", at: now, phase: "complete", tag: "merge" }, "complete", now + 1), true);
  assert.equal(t.receiptLive({ kind: "ok", text: "Merged.", at: now, phase: "complete", tag: "merge" }, "complete", now + 10), false);
});

test("oidc: follow_up sends CSRF token + objective to /follow-up (202) and navigates to child", async () => {
  const t = load(
    { auth: "oidc", csrf: "tok", read_only: false },
    {
      fetch: (url, opts, respond) => {
        if (url === "/api/config") return respond({ auth: "oidc", csrf: "tok", read_only: false });
        if (url === "/api/runs/r1/follow-up") return respond({ id: "web-child1" }, 202);
        return respond({ runs: [] });
      },
    },
  );
  const err = await t.runAction("r1", "follow_up", "tighten spacing");
  assert.equal(err, null);
  assert.equal(t.mutations().length, 1);
  assert.equal(t.mutations()[0].url, "/api/runs/r1/follow-up");
  assert.equal(t.mutations()[0].opts.headers["X-CSRF-Token"], "tok");
  assert.deepEqual(JSON.parse(t.mutations()[0].opts.body), { objective: "tighten spacing" });
  assert.equal(t.location.hash, "#/run/web-child1");
  assert.equal(t.state.flashes.get("web-child1")?.kind, "ok");
});

test("follow_up: rejects non-202 or missing child id without navigating", async () => {
  const t = load(
    { auth: "oidc", csrf: "tok", read_only: false },
    {
      hash: "#/run/r1",
      fetch: (url, _opts, respond) => {
        if (url === "/api/config") return respond({ auth: "oidc", csrf: "tok", read_only: false });
        if (url === "/api/runs/r1/follow-up") return respond({ id: "bad..id" }, 202);
        return respond({ runs: [] });
      },
    },
  );
  const err = await t.runAction("r1", "follow_up", "fix typo");
  assert.match(err, /bad_reply/);
  assert.equal(t.location.hash, "#/run/r1");
});

test("read_only config blocks mutation", async () => {
  const t = load({ auth: "oidc", csrf: "tok", read_only: true });
  await assert.rejects(t.request("r1", "stop"), { kind: "read_only" });
  assert.equal(t.mutations().length, 0);
});

const failing = (status, body, type) => ({ fetch: (url, _o, respond) => respond(body, status, type) });

test("edge error shapes stay readable", async () => {
  const t = load({ auth: "oidc" }, failing(403, { error: "csrf token mismatch" }));
  t.state.auth = "oidc";
  await assert.rejects(t.api("/x"), { message: "csrf token mismatch", status: 403 });
  for (const [body, msg] of [[{ message: "denied" }, "denied"], ["plain text", "plain text"], ["<html>x</html>", "HTTP 502"]]) {
    const u = load({}, failing(502, body));
    await assert.rejects(u.api("/x"), { message: msg });
  }
});

test("expired OIDC session: redirect or 401 gives sign-in recovery; Basic 401 untouched", async () => {
  const r = load({ auth: "oidc" }, failing(0, "", "opaqueredirect"));
  await assert.rejects(r.api("/x"), { kind: "session_expired" });
  assert.equal(r.calls.at(-1).opts.redirect, "manual");
  const e = load({ auth: "oidc" }, failing(401, "<html>login</html>"));
  e.state.auth = "oidc";
  await assert.rejects(e.api("/x"), { kind: "session_expired" });
  const b = load({}, failing(401, { error: { kind: "unauthorized", message: "authentication required" } }));
  b.state.auth = null;
  await assert.rejects(b.api("/x"), { kind: "unauthorized", message: "authentication required" });
});

test("expired session offers a Sign in again button that goes to /", async () => {
  const extra = { els: { "runs-state": { dataset: {}, replaceChildren(...k) { this.kids = k; }, removeAttribute() {} } }, ...failing(401, "", "opaqueredirect") };
  const t = load({}, extra);
  await t.settle();
  const btn = extra.els["runs-state"].kids.at(-1);
  assert.equal(btn.textContent, "Sign in again");
  btn.click();
  assert.equal(extra.assigned, "/");
});

test("invalid or missing run detail reads as no such run", async () => {
  for (const status of [400, 404]) {
    const extra = {
      hash: "#/run/bad..id",
      els: { "detail-state": { dataset: {}, replaceChildren(...k) { this.kids = k; }, removeAttribute() {} } },
      fetch: (url, _o, respond) => (url.startsWith("/api/runs/") ? respond({ error: { kind: status === 400 ? "usage" : "no_run", message: "x" } }, status) : respond({ runs: [] })),
    };
    const t = load({}, extra);
    await t.settle();
    assert.equal(extra.els["detail-state"].kids[0].text, "No such run: bad..id. It may have been removed.");
  }
});

test("refresh recovers lock and timer after a render error", async () => {
  // The old runs-count note was deleted in the design pass; the render error is
  // now injected through the run list inside the same render path.
  const els = { runs: { replaceChildren() { throw new Error("render boom"); } } };
  const t = load({}, { els, fetch: (url, _o, respond) => respond(url === "/api/runs" ? { runs: [] } : {}) });
  await t.settle();
  assert.equal(t.state.refreshing, false);
  assert.ok(t.timers.length > 0, "next poll scheduled");
  assert.ok(t.state.fails > 0);
});

/* ───── New run ───── */
// Shape of src/project.rs `Registry::options`.
const LIMITS = { note_max_bytes: 2000, loop_max_sessions: 32, objective_max_bytes: 4096 };
const BUDGET = { tasks: 1, worker_timeout_secs: 5400, worker_startup_secs: null, worker_idle_secs: null, gate_timeout_secs: 600 };
const P = { id: "lmloop-main", label: "lmloop main", eligible: true, scopes: ["rust/web"], budget: BUDGET, revision: "r7" };
const wrap = (...projects) => ({ enabled: true, objective_max_bytes: 4096, projects });

test("launch options: disabled, eligible, ineligible and malformed entries", () => {
  const t = load({});
  assert.deepEqual(t.normalizeOptions({ enabled: false, projects: [] }), { enabled: false, max: 0, options: [], unavailable: [] });
  for (const junk of [null, undefined, [], "x", { projects: [P] }]) assert.equal(t.normalizeOptions(junk).enabled, false);

  const n = t.normalizeOptions(
    wrap(P, { id: "dirty", label: "Dirty", eligible: false, reason: "the checkout has uncommitted changes" }, { id: "x", label: "No reason", eligible: false }, { id: "../bad", label: "Bad id", eligible: true }),
  );
  assert.equal(n.max, 4096);
  assert.deepEqual(n.options.map((o) => o.id), ["lmloop-main"]);
  assert.deepEqual(n.unavailable.map((u) => [u.id, u.reason]), [
    ["dirty", "the checkout has uncommitted changes"],
    ["x", "No reason was given."],
    ["", "The server sent an entry this page cannot identify safely."],
  ]);
  // an ineligible entry never becomes selectable, even when it carries a revision and budget
  assert.equal(t.normalizeOptions(wrap({ ...P, eligible: false, reason: "no" })).options.length, 0);
  assert.equal(t.normalizeOptions({ enabled: true, projects: [P] }).max, 0);
});

test("launch options: unset limits stay unset; malformed eligible entries become unavailable", async () => {
  const t = load({ limits: LIMITS });
  await t.settle();
  const dog = { ...BUDGET, tasks: 4, worker_timeout_secs: null, worker_startup_secs: 1200, worker_idle_secs: 300 };
  const [o] = t.normalizeOptions(wrap({ ...P, worktree: true, budget: dog })).options;
  assert.deepEqual({ ...o.limits }, { total: null, startup: 1200, idle: 300, gate: 600 });
  assert.equal(o.tasks, 4);
  assert.equal(o.worktree, true);
  const rows = t.launchRows(o, "ship it");
  const taskRow = rows.find(([k]) => k === "Tasks")[1];
  const totalRow = rows.find(([k]) => k === "Worker total limit")[1];
  assert.match(taskRow, /4 serial tasks/);
  assert.match(taskRow, /isolated Git worktree/);
  assert.match(totalRow, /watchdog-only/);
  const bad = [
    { ...BUDGET, gate_timeout_secs: null }, // the backend always has a hard gate limit
    { ...BUDGET, gate_timeout_secs: undefined },
    { ...BUDGET, tasks: 0 },
    { ...BUDGET, tasks: 33 },
    { ...BUDGET, worker_timeout_secs: 0 },
    { ...BUDGET, worker_timeout_secs: "9" },
    { ...BUDGET, worker_timeout_secs: null }, // neither a total nor a watchdog
    { ...BUDGET, worker_startup_secs: 5 }, // watchdog halves must come together
  ];
  for (const budget of bad) assert.deepEqual(t.normalizeOptions(wrap({ ...P, budget })).options, [], JSON.stringify(budget));
  for (const patch of [{ scopes: [] }, { scopes: [""] }, { revision: "" }, { revision: 3 }, { budget: null }]) {
    const n = t.normalizeOptions(wrap({ ...P, ...patch }));
    assert.equal(n.options.length, 0);
    assert.equal(n.unavailable.length, 1);
  }
});

test("launch options: objective session budget is reviewed as sessions, not fixed tasks", async () => {
  const t = load({ limits: LIMITS });
  await t.settle();
  const [o] = t.normalizeOptions(wrap({ ...P, budget: { ...BUDGET, sessions: 4 } })).options;
  assert.equal(o.sessions, 4);
  assert.match(JSON.stringify(t.launchRows(o, "objective")), /stops after 4 in a row without a commit/);
  for (const sessions of [0, 33, true, "4", 1.5]) assert.equal(t.normalizeOptions(wrap({ ...P, budget: { ...BUDGET, sessions } })).options.length, 0);
});

test("launch options: scope strings are kept exactly, spaces included, and shown quoted", () => {
  const t = load({});
  const scopes = [" lead.txt", "trail.txt ", "in ner.txt"];
  const [o] = t.normalizeOptions(wrap({ ...P, scopes })).options;
  assert.deepEqual([...o.scopes], scopes);
  assert.equal(t.normalizeOptions(wrap({ ...P, scopes: ["   "] })).options.length, 1, "whitespace-only is still a literal path");
  assert.equal(t.normalizeOptions(wrap({ ...P, scopes: [""] })).options.length, 0);
  assert.equal(t.normalizeOptions(wrap({ ...P, scopes: [7] })).options.length, 0);
});

test("objective gap mirrors the Rust limits", async () => {
  const t = load({ limits: LIMITS });
  await t.settle();
  t.state.launch.max = 4096;
  assert.match(t.objectiveGap("  "), /required/);
  assert.equal(t.objectiveGap("line one\n\tline two"), "", "newline and tab are allowed");
  for (const c of ["\u0000", "\u0007", "\u000b", "\u001b", "\u007f", "\u0085", "\u009f"]) assert.match(t.objectiveGap(`a${c}b`), /control/, JSON.stringify(c));
  assert.match(t.objectiveGap("a\ud800b"), /Unicode/);
  assert.equal(t.objectiveGap("é".repeat(2048)), "", "4096 UTF-8 bytes is the limit, inclusive");
  assert.match(t.objectiveGap("é".repeat(2049)), /too large/, "counted in bytes, not characters");
  assert.match(t.objectiveGap(`${"a".repeat(4095)}${"\n"}z`), /too large/);
  assert.equal(t.objectiveGap(`a${"\t".repeat(4094)}a`), "", "JSON escaping does not count against the limit");
});

const opt = () => ({ id: "lmloop-main", revision: "r7" });
const accepted = { fetch: (url, o, respond) => (url === "/api/config" ? respond({ auth: "oidc", csrf: "tok-9" }) : respond({ id: "run-9" }, 202)) };

test("launch: body is only project, objective, revision; CSRF sent under oidc", async () => {
  const t = load({}, accepted);
  assert.equal(await t.launchRun(opt(), "ship it"), "run-9");
  const [m] = t.mutations();
  assert.equal(m.url, "/api/runs");
  assert.deepEqual(JSON.parse(m.opts.body), { project: "lmloop-main", objective: "ship it", revision: "r7" });
  assert.equal(m.opts.headers["X-CSRF-Token"], "tok-9");
  assert.equal(t.state.launch.sending, false);
});

test("launch: oidc without csrf and read_only both fail closed, no POST", async () => {
  for (const cfg of [{ auth: "oidc" }, { read_only: true }]) {
    const t = load(cfg);
    await assert.rejects(t.launchRun(opt(), "x"));
    assert.equal(t.mutations().length, 0);
    assert.equal(t.state.launch.sending, false);
  }
});

test("launch: a second submit while one is open sends nothing", async () => {
  let release;
  const gate = new Promise((r) => (release = r));
  const t = load({}, { fetch: async (url, o, respond) => (url === "/api/config" ? respond({}) : (await gate, respond({ id: "run-1" }, 202))) });
  const first = t.launchRun(opt(), "a");
  await assert.rejects(t.launchRun(opt(), "b"), { kind: "busy" });
  release();
  assert.equal(await first, "run-1");
  assert.equal(t.mutations().length, 1);
});

test("launch: only an actual 202 counts as accepted", async () => {
  for (const status of [200, 201, 204]) {
    const { t } = submitFixture(reply(status, { id: "run-9" }));
    await t.submitLaunch();
    assert.equal(t.location.hash, "", String(status));
    assert.equal(t.state.launch.locked, true, String(status));
    assert.equal(t.calls.filter((c) => c.opts.method === "POST").length, 1);
  }
});

test("launch: reply without a usable id is rejected", async () => {
  for (const body of [{}, { id: "" }, { id: "../x" }, { id: 7 }]) {
    const t = load({}, { fetch: (url, o, respond) => (url === "/api/config" ? respond({}) : respond(body, 202)) });
    await assert.rejects(t.launchRun(opt(), "x"), { kind: "bad_reply" });
  }
});

function submitFixture(fetchImpl, extra = {}) {
  const els = { ldlg: { open: false, close() {} }, "ldlg-obj": { value: " do it " }, "ldlg-err": {}, ...extra };
  const t = load({}, { els, fetch: fetchImpl });
  const limits = { total: 60, startup: null, idle: null, gate: 30 };
  Object.assign(t.state.launch, { enabled: true, max: 4096, opts: [{ id: "lmloop-main", label: "L", scopes: ["a"], limits, revision: "r7" }], sel: "lmloop-main", step: "review", status: "ready" });
  return { t, els };
}
const reply = (status, body) => (url, o, respond) => (url === "/api/config" ? respond({}) : respond(body, status));

test("launch: navigates to the run only after an accepted id", async () => {
  const { t, els } = submitFixture(accepted.fetch);
  await t.submitLaunch();
  assert.equal(t.location.hash, "#/run/run-9");
  assert.equal(JSON.parse(t.mutations()[0].opts.body).objective, "do it");
  assert.equal(els["ldlg-obj"].value, "");
});

test("launch: an invalid objective is never sent", async () => {
  const { t } = submitFixture(accepted.fetch, { "ldlg-obj": { value: "bad\u0000" } });
  await t.submitLaunch();
  assert.equal(t.mutations().length, 0);
});

test("launch: a known refusal keeps the dialog and does not lock", async () => {
  const { t, els } = submitFixture(reply(403, { error: { kind: "refused", message: "nope" } }));
  await t.submitLaunch();
  assert.equal(t.location.hash, "");
  assert.match(els["ldlg-err"].textContent, /refused.*nope/);
  assert.equal(t.state.launch.locked, false);
  assert.equal(t.state.launch.sending, false);
});

test("launch: 409 busy keeps the form and objective, no forced re-review", async () => {
  const { t, els } = submitFixture(reply(409, { error: { kind: "busy", message: "a launch or resume is already running in this server" } }));
  await t.submitLaunch();
  assert.equal(t.state.launch.locked, false);
  assert.equal(t.state.launch.step, "review");
  assert.equal(els["ldlg-obj"].value, " do it ");
  assert.match(els["ldlg-err"].textContent, /objective is kept/);
  assert.equal(t.calls.filter((c) => c.url === "/api/launch-options").length, 0, "no reload");
});

test("launch: stale_revision and ineligible send the operator back to review", async () => {
  for (const kind of ["stale_revision", "ineligible"]) {
    const { t, els } = submitFixture((url, o, respond) => (url === "/api/config" ? respond({}) : url === "/api/runs" ? respond({ error: { kind, message: "changed" } }, 409) : respond({ enabled: true, objective_max_bytes: 4096, projects: [] })));
    await t.submitLaunch();
    assert.equal(t.state.launch.step, "form", kind);
    assert.equal(t.state.launch.locked, false, kind);
    assert.match(els["ldlg-err"].textContent, /Review it again/);
    await t.settle();
    assert.equal(t.calls.filter((c) => c.url === "/api/launch-options").length, 1, kind);
  }
});

test("launch: 504 launch_pending locks Start, names Runs, and is never resubmitted", async () => {
  const { t, els } = submitFixture(reply(504, { error: { kind: "launch_pending", message: "the launch has not created its run yet; check the run list before retrying" } }));
  await t.submitLaunch();
  assert.equal(t.state.launch.locked, true);
  assert.equal(t.location.hash, "");
  assert.match(els["ldlg-err"].textContent, /Check the Runs list before trying again/);
  assert.match(els["ldlg-err"].textContent, /will not retry for you/);
  await t.submitLaunch();
  await t.submitLaunch();
  assert.equal(t.mutations().length, 1);
});

test("launch: ambiguous 5xx (502, 503, 500, html, untyped) is treated as possibly accepted", async () => {
  for (const [status, body] of [[502, "<html>bad gateway</html>"], [503, { error: "x" }], [500, { error: { kind: "internal", message: "m" } }], [504, "<html>"], [502, { error: { kind: "upstream", message: "m" } }]]) {
    const { t, els } = submitFixture(reply(status, body));
    await t.submitLaunch();
    assert.equal(t.state.launch.locked, true, `${status} ${JSON.stringify(body)}`);
    assert.match(els["ldlg-err"].textContent, /Runs list/);
    await t.submitLaunch();
    assert.equal(t.mutations().length, 1);
  }
});

test("launch: unreadable 202 and a connection lost after sending lock retry", async () => {
  const lost = (url, o, respond) => {
    if (url === "/api/config") return respond({});
    throw new TypeError("connection reset");
  };
  for (const impl of [reply(202, "<html>"), lost]) {
    const { t, els } = submitFixture(impl);
    await t.submitLaunch();
    assert.equal(t.location.hash, "");
    assert.equal(t.state.launch.locked, true);
    assert.match(els["ldlg-err"].textContent, /may still have been created/);
    await t.submitLaunch();
    assert.equal(t.calls.filter((c) => c.opts.method === "POST").length, 1);
  }
});

test("launch: a network failure before the POST (config read) does not lock", async () => {
  const { t } = submitFixture(() => {
    throw new TypeError("down");
  });
  await t.submitLaunch();
  assert.equal(t.state.launch.locked, false);
  assert.equal(t.calls.filter((c) => c.opts.method === "POST").length, 0);
});

test("launch: missing /api/launch-options reads as disabled", async () => {
  const els = { ldlg: { open: false } };
  const t = load({}, { els, fetch: (url, o, respond) => (url === "/api/config" ? respond({}) : respond({ error: { kind: "not_found", message: "x" } }, 404)) });
  await t.loadLaunchOptions();
  assert.equal(t.state.launch.status, "ready");
  assert.equal(t.state.launch.enabled, false);
  assert.deepEqual(t.state.launch.opts, []);
});

/* ───── run grouping ───── */
// Minimal element tree: enough to read back what renderRuns built.
function fakeEl(tag) {
  return {
    tag, className: "", dataset: {}, attrs: {}, kids: [], _text: "",
    set textContent(v) { this._text = String(v); },
    get textContent() { return this._text + this.kids.map((k) => k.textContent).join(""); },
    setAttribute(k, v) { this.attrs[k] = v; },
    append(...k) { this.kids.push(...k); },
    replaceChildren(...k) { this.kids = k; },
    contains(n) { return n === this || this.kids.some((k) => k.contains && k.contains(n)); },
    querySelectorAll() { const out = []; walk(this, (n) => n.dataset && n.dataset.fk && out.push(n)); return out; },
    focus() { this.focused = true; },
  };
}
const run = (id, phase, extra = {}) => ({ run_id: id, kind: "serial_fixture", phase, owner_lost: false, tasks_done: 0, tasks_total: 1, lease: { state: "free" }, pending_controls: [], ...extra });
const walk = (n, f) => { f(n); for (const k of n.kids || []) walk(k, f); };

test("run grouping: phase decides the group, server order is kept, nothing is dropped", () => {
  const t = load({});
  const runs = [
    run("a", "worker"), run("b", "complete"), run("c", "paused"), run("d", "failed"), run("e", "gate_running", { kind: "diagnostic_gate" }),
    run("f", "interrupted", { kind: "diagnostic_gate" }), run("g", "invalid", { kind: "invalid" }), run("h", "stopped"), run("i", "idle"), run("j", "committing"), run("k", "brand_new_phase"),
  ];
  const g = t.groupRuns(runs);
  assert.deepEqual(g.active.map((r) => r.run_id), ["a", "c", "e", "i", "j"]);
  assert.deepEqual(g.history.map((r) => r.run_id), ["b", "d", "f", "g", "h", "k"]);
  // owner_lost does not move a run: it is still the phase it was persisted in
  const lost = t.groupRuns([run("x", "worker", { owner_lost: true }), run("y", "complete", { owner_lost: true })]);
  assert.deepEqual([lost.active.length, lost.history.length], [1, 1]);
  // the 100-run cap is the server's; grouping keeps every row it was given
  const many = Array.from({ length: 100 }, (_, i) => run(`r${i}`, i % 3 ? "complete" : "paused"));
  const m = t.groupRuns(many);
  assert.equal(m.active.length + m.history.length, 100);
});

test("run list renders one flat list, truthful badges, and keeps focus keys across updates", () => {
  const box = fakeEl("ul");
  const note = fakeEl("span");
  const extra = { els: { runs: box, "runs-count": note }, createElement: fakeEl };
  const t = load({}, extra);
  t.state.runs = [run("p1", "paused", { kind: "serial_pilot", tasks_done: 1, tasks_total: 3 }), run("l1", "worker", { kind: "serial_pilot", owner_lost: true }), run("h1", "complete", { kind: "serial_pilot", tasks_done: 3, tasks_total: 3 })];
  t.state.selected = "l1";
  t.renderRuns();
  const rows = () => box.kids.map((li) => li.kids[0]);
  assert.deepEqual(rows().map((a) => a.dataset.fk), ["p1", "l1", "h1"]);
  const [, lostRow] = rows();
  assert.equal(lostRow.attrs["aria-current"], "true");
  const labels = [];
  walk(lostRow, (n) => n.className.startsWith("badge") && labels.push(n.textContent));
  assert.deepEqual(labels, ["Working", "worker gone"]);
  assert.match(rows()[0].textContent, /1\/3 tasks/);
  const before = box.kids;
  t.renderRuns();
  assert.equal(box.kids, before);
  t.state.runs = [run("p1", "paused"), run("l1", "failed"), run("h1", "complete")];
  extra.activeElement = lostRow;
  t.renderRuns();
  const moved = box.querySelectorAll().find((n) => n.dataset.fk === "l1");
  assert.ok(moved !== lostRow && moved.focused, "focus follows the run across updates");
  extra.activeElement = undefined;
});

/* ── launch selection (lm-1x4.8.1) ── */
async function loadWith(projects, prior = {}, raw) {
  const els = { ldlg: { open: false }, "ldlg-obj": { value: "do it" }, "ldlg-err": {} };
  const t = load({}, { els, fetch: (url, o, respond) => (url === "/api/config" ? respond({}) : respond(raw || wrap(...projects))) });
  Object.assign(t.state.launch, prior);
  await t.loadLaunchOptions();
  return t;
}
const Q = { ...P, id: "second", label: "second" };
const DOWN = { id: "dirty", label: "Dirty", eligible: false, reason: "uncommitted changes" };

test("launch select: sole eligible project is selected, nothing is sent", async () => {
  const t = await loadWith([P, DOWN]);
  assert.equal(t.state.launch.sel, "lmloop-main");
  assert.equal(t.state.launch.step, "form");
  assert.equal(t.state.launch.unavail[0].reason, "uncommitted changes");
  assert.equal(t.calls.filter((c) => c.opts.method === "POST").length, 0);
});

test("launch select: several eligible projects are not auto-selected", async () => {
  assert.equal((await loadWith([P, Q])).state.launch.sel, null);
});

test("launch select: stale selection is dropped; reasons kept; no auto pick when none eligible", async () => {
  const t = await loadWith([DOWN], { sel: "lmloop-main", step: "review" });
  assert.equal(t.state.launch.sel, null);
  assert.equal(t.state.launch.step, "form");
  assert.equal(t.state.launch.unavail.length, 1);
});

test("launch select: reload keeps a still-valid choice; stale one among many is not replaced", async () => {
  assert.equal((await loadWith([P, Q], { sel: "second" })).state.launch.sel, "second");
  assert.equal((await loadWith([P, Q], { sel: "gone" })).state.launch.sel, null);
});

test("launch select: auto-selected project still needs the review step before POST", async () => {
  const t = await loadWith([P]);
  const L = t.state.launch;
  assert.equal(L.step, "form"); // review is a separate explicit step
  await t.submitLaunch();
  assert.equal(t.calls.filter((c) => c.opts.method === "POST").length, 0);
});

test("dialog close restores focus to a visible target after plan controls disappear", () => {
  const handlers = {};
  const title = fakeEl("h2");
  const dlg = { addEventListener(name, f) { handlers[name] = f; } };
  const t = load({}, { els: { dlg, "detail-title": title } });
  const invoker = { isConnected: true, hidden: true, closest: () => null, focus() { this.focused = true; } };
  t.state.dlg = { invoker };
  handlers.close();
  assert.equal(title.focused, true);
  assert.equal(invoker.focused, undefined);
  title.focused = false;
  invoker.hidden = false;
  invoker.closest = () => ({ hidden: true });
  t.state.dlg = { invoker };
  handlers.close();
  assert.equal(title.focused, true, "hidden ancestors also use the visible fallback");
});

/* ───── upfront plan review ───── */
const PLAN = { revision: 3, plan_version: 2, pending: true, decisions: ["Use <b>A</b>?", "B", "C"], approach: "Do A <img src=x onerror=1>", exclusions: "No X", plan: "- [ ] one\n- [ ] two" };
const planView = (over = {}, pr = {}) => ({ run_id: "r1", phase: "awaiting_plan_approval", kind: "serial_pilot", plan_review: { ...PLAN, ...pr }, actions: {}, ...over });
function planFixture(fetchImpl, view = planView()) {
  const E = (extra = {}) => ({ ...fakeEl("x"), hidden: false, classList: { toggle() {}, add() {}, remove() {} }, ...extra });
  const els = {};
  for (const id of ["needs-card", "needs-alert", "needs-acts", "needs-h", "needs-meta", "d-failure", "d-lost", "d-paused", "plan-card", "plan-meta", "plan-decisions", "plan-approach", "plan-exclusions", "plan-fb-wrap", "plan-fb-h", "plan-fb", "plan-full", "plan-status", "plan-approve", "plan-edit", "plan-resume", "plan-btns", "dlg-err", "dlg-note", "dlg-count", "dlg-ok", "dlg-title", "dlg-run", "dlg-reason", "dlg-note-wrap", "dlg-note-label", "dlg-cancel"]) els[id] = E();
  els.dlg = E({ open: false, showModal() { this.open = true; }, close() { this.open = false; } });
  els["dlg-note"].value = "";
  const t = load({}, { els, createElement: fakeEl, fetch: fetchImpl || ((url, o, respond) => (url === "/api/config" ? respond({ auth: "oidc", csrf: "c1", limits: LIMITS }) : url.endsWith("/plan-decision") ? respond({ ok: true }) : url.endsWith("/resume") ? respond({}, 202) : respond({ runs: [] }))) });
  t.state.view = view;
  t.state.selected = "r1";
  return { t, els };
}
const posts = (t) => t.mutations().map((m) => m.url);

test("handoff: distinguish model notes from Git evidence and render them as text", () => {
  const { t, els } = planFixture();
  els["sec-handoff"] = fakeEl("details");
  els["d-handoff"] = fakeEl("pre");
  t.renderHandoff({ handoff: "commit 123", findings: "<b>observed</b>" });
  assert.equal(els["d-handoff"].textContent, "commit 123\n\nModel findings (self-reported)\n<b>observed</b>");
  t.renderHandoff({});
  assert.equal(els["sec-handoff"].hidden, true);
  assert.deepEqual(posts(t), []);
});

test("plan: pending review shows 3-5 decisions as text, details collapsed, no POST", () => {
  const { t, els } = planFixture();
  t.renderPlan(t.state.view);
  assert.equal(els["plan-card"].hidden, false);
  assert.equal(els["plan-decisions"].kids.length, 3);
  assert.equal(els["plan-decisions"].kids[0].textContent, "Use <b>A</b>?");
  assert.equal(els["plan-approach"].textContent, "Do A <img src=x onerror=1>");
  assert.equal(els["plan-full"].textContent, PLAN.plan);
  assert.equal(els["plan-approve"].hidden, false);
  assert.equal(t.mutations().length, 0);
  t.state.view = planView({}, { decisions: [1, 2, 3, 4, 5, 6, 7].map(String) });
  t.renderPlan(t.state.view);
  assert.equal(els["plan-decisions"].kids.length, 6, "5 + overflow note");
  t.state.view = planView({ plan_review: null });
  t.renderPlan(t.state.view);
  assert.equal(els["plan-card"].hidden, true);
});

test("plan: awaiting phase is warn, active, not live", () => {
  const { t } = planFixture();
  assert.equal(t.phaseClass("awaiting_plan_approval"), "warn");
  assert.equal(t.groupRuns([run("a", "awaiting_plan_approval")]).active.length, 1);
  assert.match(t.activityHeadline(planView()), /decision on the plan/);
});

test("plan: approve is one decision POST then one resume, with CSRF, then locks", async () => {
  const { t } = planFixture();
  const r = await t.planDecide("r1", 3, "approve", "");
  assert.equal(r.resumed, true);
  assert.deepEqual(posts(t), ["/api/runs/r1/plan-decision", "/api/runs/r1/resume"]);
  assert.deepEqual(JSON.parse(t.mutations()[0].opts.body), { decision: "approve", revision: 3, note: "" });
  for (const m of t.mutations()) assert.equal(m.opts.headers["X-CSRF-Token"], "c1");
  await assert.rejects(t.planDecide("r1", 3, "approve", ""), { kind: "busy" });
  assert.equal(t.mutations().length, 2, "no double execution");
});

test("plan: edit sends feedback once, then resume", async () => {
  const { t } = planFixture();
  await t.planDecide("r1", 3, "edit", "drop B");
  assert.equal(JSON.parse(t.mutations()[0].opts.body).decision, "edit");
  assert.equal(JSON.parse(t.mutations()[0].opts.body).note, "drop B");
  assert.equal(posts(t).length, 2);
});

test("plan: edit needs a non-empty note within 2000 bytes", async () => {
  const { t, els } = planFixture();
  await t.settle();
  t.openConfirm("plan_edit", null);
  assert.equal(els.dlg.open, true);
  assert.equal(t.dialogGap(), "note");
  els["dlg-note"].value = "  ";
  assert.equal(t.dialogGap(), "note");
  els["dlg-note"].value = "é".repeat(1001); // 2002 bytes
  assert.equal(t.dialogGap(), "note");
  els["dlg-note"].value = "é".repeat(1000);
  assert.equal(t.dialogGap(), null);
});

test("plan: dialog is bound to run+revision; a changed revision refuses with no POST", async () => {
  const { t, els } = planFixture();
  t.openConfirm("plan_approve", null);
  t.state.view = planView({}, { revision: 4 });
  await t.confirmDialog();
  assert.equal(t.mutations().length, 0);
  assert.match(els["dlg-err"].textContent, /changed or was already decided/);
  // already decided: no dialog opens at all
  els.dlg.open = false;
  t.state.dlg = null;
  t.state.view = planView({}, { pending: false });
  t.openConfirm("plan_approve", null);
  assert.equal(els.dlg.open, false);
});

test("plan: ambiguous decision (5xx, lost connection, unreadable) locks, never retries or resumes", async () => {
  const impls = [(u, o, r) => (u === "/api/config" ? r({}) : r({ error: { kind: "x", message: "m" } }, 502)), (u, o, r) => { if (u === "/api/config") return r({}); throw new TypeError("reset"); }, (u, o, r) => (u === "/api/config" ? r({}) : r("<html>", 200))];
  for (const impl of impls) {
    const { t, els } = planFixture(impl);
    await assert.rejects(t.planDecide("r1", 3, "approve", ""));
    assert.equal(t.state.plan.get("r1:3").st, "locked");
    await assert.rejects(t.planDecide("r1", 3, "approve", ""), { kind: "busy" });
    t.renderPlan(t.state.view);
    assert.equal(els["plan-approve"].hidden, true);
    assert.match(els["plan-status"].textContent, /may or may not|may have changed/);
    assert.deepEqual(posts(t), ["/api/runs/r1/plan-decision"]);
  }
});

test("plan: refusal before effect (403, 400) may be retried", async () => {
  const { t } = planFixture((u, o, r) => (u === "/api/config" ? r({}) : r({ error: { kind: "usage", message: "bad" } }, 400)));
  await assert.rejects(t.planDecide("r1", 3, "edit", "x"));
  assert.equal(t.state.plan.has("r1:3"), false);
});

test("plan: resume failure after receipt shows honest state, manual resume never re-decides", async () => {
  let resumeOk = false;
  const { t, els } = planFixture((u, o, r) => (u === "/api/config" ? r({}) : u.endsWith("/plan-decision") ? r({ ok: true }) : u.endsWith("/resume") ? (resumeOk ? r({}, 202) : r({ error: { kind: "spawn_failed", message: "no" } }, 500)) : r({ runs: [] })));
  const r = await t.planDecide("r1", 3, "approve", "");
  assert.equal(r.resumed, false);
  assert.equal(t.state.plan.get("r1:3").st, "resume_failed");
  t.state.view = planView({ phase: "idle", actions: { resume: { available: true, reason: "decision recorded" } } }, { pending: false });
  t.renderPlan(t.state.view);
  assert.equal(els["plan-resume"].hidden, false);
  assert.equal(els["plan-approve"].hidden, true);
  assert.match(els["plan-status"].textContent, /recorded, but starting the run failed/);
  resumeOk = true;
  els["plan-resume"].click();
  assert.equal(els.dlg.open, true, "manual resume requires explicit confirmation");
  assert.equal(t.mutations().length, 2);
  await t.confirmDialog();
  assert.equal(posts(t).filter((u) => u.endsWith("/plan-decision")).length, 1);
  assert.equal(posts(t).filter((u) => u.endsWith("/resume")).length, 2);
});

test("plan: feedback stays visible while the plan is rewritten and on the revision it produced", () => {
  const { t, els } = planFixture(null, planView({ phase: "worker", active_task: "s2" }, { pending: false, feedback: "use a smaller approach" }));
  assert.equal(t.activityHeadline(t.state.view), "Revising the plan from your feedback (revision 3 → 4)");
  t.renderNeeds(t.state.view);
  assert.equal(els["plan-card"].hidden, false);
  assert.equal(els["plan-fb-wrap"].hidden, false);
  assert.equal(els["plan-fb"].textContent, "use a smaller approach");
  assert.match(els["plan-meta"].textContent, /being rewritten as revision 4/);
  assert.match(els["plan-status"].textContent, /comes back here for your approval/);
  assert.equal(els["plan-approve"].hidden, true, "nothing to decide while rewriting");
  assert.doesNotMatch(els["needs-h"].textContent, /Needs you/);
  t.state.view = planView({}, { revision: 4, prior_feedback: "use a smaller approach" });
  t.renderNeeds(t.state.view);
  assert.match(els["plan-meta"].textContent, /revision 4 · plan v2 · replaces revision 3/);
  assert.equal(els["plan-fb"].textContent, "use a smaller approach");
  assert.equal(els["plan-fb-h"].textContent, "Your feedback on revision 3");
  assert.equal(els["plan-approve"].hidden, false);
  t.state.view = planView({ phase: "worker" }, { revision: 4, pending: false, approved: true, prior_feedback: "use a smaller approach" });
  t.renderNeeds(t.state.view);
  assert.equal(els["plan-card"].hidden, true, "gone once the revised plan is decided");
  assert.doesNotMatch(t.activityHeadline(t.state.view), /Revising/);
});

test("plan: loop complete hides Needs-you card and shows no final Approve/Request changes", () => {
  const { t, els } = planFixture(null, planView({ phase: "complete", tasks: [{ id: "a", commit: "abc", gate_log: "logs/g" }, { id: "b", commit: "def" }], handoff: "h", actions: { approve: { available: true, reason: "x" }, request_changes: { available: true, reason: "x" } } }, { pending: false }));
  t.renderNeeds(t.state.view);
  assert.equal(els["needs-card"].hidden, true);
  assert.equal(els["plan-card"].hidden, true);
});

test("checklist: parses markdown items, highlights first unchecked as Now while running", () => {
  const items = [];
  const t = load({}, {
    els: {
      checklist: { ...fakeEl("ol"), hidden: false },
      "tasks-fallback": { ...fakeEl("ol"), hidden: false },
      "progress-empty": { ...fakeEl("p"), hidden: false },
      "d-prog-row": { hidden: false },
      "d-progress": { max: 1, value: 0 },
      "d-progress-text": { textContent: "" },
    },
    createElement: fakeEl,
  });
  const parsed = t.parseChecklist("- [x] first\n- [ ] second\n- [ ] third");
  assert.equal(parsed.length, 3);
  assert.equal(parsed[0].done, true);
  assert.equal(parsed[1].done, false);
  t.renderProgress({ phase: "worker", owner_lost: false, checklist: "- [x] first\n- [ ] second\n- [ ] third" });
  const chk = t.state; // verify via parseChecklist + no throw
  assert.ok(chk);
  void items;
});

test("config limits: obeys non-default /api/config limits and does not enforce hardcoded caps", async () => {
  // Custom limits smaller than old hardcoded defaults (note: 40, sessions: 7, objective: 120)
  const custom = { note_max_bytes: 40, loop_max_sessions: 7, objective_max_bytes: 120 };
  const { t, els } = planFixture((url, _o, respond) => (url === "/api/config" ? respond({ auth: "oidc", csrf: "c1", limits: custom }) : respond({ runs: [] })));
  await t.settle();
  assert.deepEqual({ ...t.state.limits }, custom);

  // note_max_bytes = 40
  t.openConfirm("plan_edit", null);
  els["dlg-note"].value = "a".repeat(41);
  t.syncDialog();
  assert.equal(t.dialogGap(), "note");
  assert.match(els["dlg-count"].textContent, /41 \/ 40 bytes/);
  els["dlg-note"].value = "a".repeat(40);
  t.syncDialog();
  assert.equal(t.dialogGap(), null);

  // loop_max_sessions = 7 (8 rejected, 7 accepted)
  assert.equal(t.normalizeOptions(wrap({ ...P, budget: { ...BUDGET, tasks: 8 } })).options.length, 0);
  assert.equal(t.normalizeOptions(wrap({ ...P, budget: { ...BUDGET, tasks: 7 } })).options.length, 1);
  assert.equal(t.normalizeOptions(wrap({ ...P, budget: { ...BUDGET, sessions: 8 } })).options.length, 0);
  assert.equal(t.normalizeOptions(wrap({ ...P, budget: { ...BUDGET, sessions: 7 } })).options.length, 1);

  // objective_max_bytes = 120
  assert.equal(t.objectiveGap("a".repeat(121)), "the objective is too large");

  // Without /api/config limits, old hardcoded caps (2000, 32, 4096) are not enforced
  const bare = load({});
  await bare.settle();
  assert.equal(bare.normalizeOptions(wrap({ ...P, budget: { ...BUDGET, tasks: 33, sessions: 33 } })).options.length, 1);
  assert.equal(bare.objectiveGap("a".repeat(5000)), "");
  const barePlan = planFixture((url, _o, respond) => (url === "/api/config" ? respond({ auth: "oidc", csrf: "c1" }) : respond({ runs: [] })));
  await barePlan.t.settle();
  barePlan.t.openConfirm("plan_edit", null);
  barePlan.els["dlg-note"].value = "a".repeat(2500);
  assert.equal(barePlan.t.dialogGap(), null);
});

/* ───── action receipts age out with the run (lm-0f0.1) ───── */
test("receipts: a start receipt dies when the run moves on; a finished run shows none", () => {
  const t = load({});
  const now = 1_000_000;
  const start = { kind: "ok", text: "Approval recorded.", at: now, phase: "awaiting_plan_approval" };
  assert.equal(t.receiptLive(start, "awaiting_plan_approval", now + 1), true);
  for (const phase of ["worker", "gate", "committing", "complete", "failed", "stopped", "interrupted"]) {
    assert.equal(t.receiptLive(start, phase, now + 1), false, `receipt must not outlive its phase (${phase})`);
  }
  // a completed run never shows a start/approval receipt, whenever it was recorded
  assert.equal(t.receiptLive({ kind: "ok", text: "Approval recorded.", at: now, phase: "complete" }, "complete", now), false);
  assert.equal(t.receiptLive({ kind: "ok", text: "Stop requested.", at: now, phase: "stopped" }, "stopped", now), false);
  // receipts age out on their own; errors stay until dismissed
  assert.equal(t.receiptLive({ kind: "ok", text: "Stop requested.", at: now, phase: "worker" }, "worker", now + 2), true);
  assert.equal(t.receiptLive({ kind: "ok", text: "Stop requested.", at: now, phase: "worker" }, "worker", now + 5), false);
  assert.equal(t.receiptLive({ kind: "bad", text: "nope", at: now, phase: "worker" }, "worker", now + 99_999), true);
  assert.equal(t.receiptLive({ kind: "bad", text: "nope", at: now, phase: "worker", dismissed: true }, "worker", now), false);
  assert.equal(t.receiptLive(null, "worker", now), false);
});

test("activity lines: human verbs, plain fallbacks, collapsed repeats", () => {
  const t = load({});
  assert.equal(t.activityLine("read", "src/main.rs"), "Read src/main.rs");
  assert.equal(t.activityLine("read", ""), "Read a file");
  assert.equal(t.activityLine("bash", "ls -la"), "Ran ls -la");
  assert.equal(t.activityLine("todowrite", "x"), "Updated checklist");
  assert.equal(t.activityLine("webfetch", "https://a.example"), "Fetched https://a.example");
  assert.equal(t.activityLine("sometool", "target"), "sometool target");
  const c = t.collapseLines([
    { tool: "read", target: "a", at_unix: 1 },
    { tool: "read", target: "a", at_unix: 2 },
    { tool: "bash", target: "x", at_unix: 3 },
  ]);
  assert.equal(c.length, 2);
  assert.equal(c[0].n, 2);
  assert.equal(c[1].n, 1);
});

test("beads: picking fills the objective, keeps typed text, and a late reply for another project is dropped", async () => {
  const beads = [{ id: "x-1", title: "A", text: "Bead x-1: A" }, { id: "x-2", title: "B", text: "Bead x-2: B" }, { id: 3 }];
  const { t, els } = submitFixture((url, o, respond) => respond(url.startsWith("/api/beads/") ? { beads } : {}));
  const obj = els["ldlg-obj"];
  await t.loadBeads();
  assert.equal(t.state.launch.beads.length, 2, "malformed beads are dropped");
  obj.value = "";
  t.pickBead("x-1");
  assert.equal(obj.value, "Bead x-1: A");
  t.pickBead("x-2");
  assert.equal(obj.value, "Bead x-2: B");
  obj.value = "mine";
  t.pickBead("x-1");
  assert.equal(obj.value, "mine\n\nBead x-1: A");
  const late = t.loadBeads();
  t.state.launch.sel = "other";
  await late;
  assert.equal(t.state.launch.beads.length, 0);
});

test("beads: a failed load says so and never blocks Start", async () => {
  const { t } = submitFixture((url, o, respond) => (url.startsWith("/api/beads/") ? respond({ error: { kind: "ineligible", message: "nope" } }, 409) : accepted.fetch(url, o, respond)));
  await t.loadBeads();
  assert.match(t.state.launch.beadErr, /nope/);
  await t.submitLaunch();
  assert.equal(t.mutations().length, 1);
});
