"""Offline runner integration & security fixtures (no external network/model).

Covers docs/design.md scenarios 10-13, safe bridge log opening, SHA-256 pinning,
plan/findings sandbox binding, and real lmloop SIGKILL whole-tree teardown
(including setsid grandchildren inside bwrap).
Run: python3 -m unittest discover -s rust/deploy/runner -p 'test_*.py'
"""
import hashlib, http.server, json, os, shutil, signal, socket, socketserver, subprocess, sys, tempfile, threading, time, unittest

RUNNER_DIR = os.path.realpath(os.path.dirname(os.path.abspath(__file__)))
RUST_DIR = os.path.realpath(os.path.join(RUNNER_DIR, "..", ".."))
LAUNCHER = os.path.join(RUNNER_DIR, "launcher.py")
BRIDGE = os.path.join(RUNNER_DIR, "bridge.py")
GUARD = os.path.join(RUNNER_DIR, "guard.py")
PDEATH = os.path.join(RUNNER_DIR, "pdeath.py")
RELAY = os.path.join(RUNNER_DIR, "relay.py")
OPENCODE_POLICY = os.path.join(RUNNER_DIR, "opencode.json")
SSE_PROGRESS = os.path.realpath(os.path.join(RUST_DIR, "tools", "sse_progress.py"))
LMLOOP_BIN = os.path.join(RUST_DIR, "target", "debug", "lmloop")
GATE_OK = os.path.join(RUST_DIR, "tests", "fixtures", "gate-no-fail")
HAS_BWRAP = os.path.exists("/usr/bin/bwrap")
SECRET_KEY = "test-vault-key-never-leak-987654"


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        while chunk := f.read(65536):
            h.update(chunk)
    return h.hexdigest()


def wait_until(pred, timeout=5.0):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if pred():
            return True
        time.sleep(0.03)
    return False


def proc_info(pid):
    try:
        with open(f"/proc/{pid}/stat", encoding="utf-8", errors="replace") as f:
            fields = f.read().rsplit(")", 1)[1].split()
        if fields[0] == "Z":
            return None
        with open(f"/proc/{pid}/cmdline", "rb") as f:
            return int(fields[1]), fields[19], f.read()
    except OSError:
        return None


def find_procs(needle):
    enc = needle.encode("utf-8")
    return [pid for pid in map(int, filter(str.isdigit, os.listdir("/proc")))
            if pid != os.getpid() and (info := proc_info(pid)) and enc in info[2]]


def descendants(root):
    found = {}
    parents = {root}
    while parents:
        children = {pid: info for pid in map(int, filter(str.isdigit, os.listdir("/proc")))
                    if (info := proc_info(pid)) and info[0] in parents and pid not in found}
        found.update(children)
        parents = set(children)
    return found


def gone(snapshot):
    return all((info := proc_info(pid)) is None or info[1] != start for pid, (_, start, _) in snapshot.items())


def git(cwd, *args):
    env = dict(os.environ, GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_NOSYSTEM="1")
    r = subprocess.run(["git", *args], cwd=cwd, env=env, capture_output=True, text=True)
    assert r.returncode == 0, f"git {args} failed: {r.stderr}"
    return r.stdout.strip()


class FakeUpstream(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True

    def __init__(self):
        self.received_auth = []
        self.received_models = []
        super().__init__(("127.0.0.1", 0), _UpstreamHandler)


class _UpstreamHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        n = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(n).decode("utf-8"))
        self.server.received_auth.append(self.headers.get("Authorization"))
        self.server.received_models.append(body.get("model"))
        sse = (
            'data: {"choices":[{"delta":{"content":"hello"}}]}\n\n'
            "data: [DONE]\n\n"
        ).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(sse)))
        self.end_headers()
        self.wfile.write(sse)


class RunnerFixture:
    def __init__(self, upstream_url, opencode_script):
        self.tmp = tempfile.TemporaryDirectory(prefix="lmloop-runner-test.")
        self.root = os.path.realpath(self.tmp.name)
        os.chmod(self.root, 0o700)

        self.base = os.path.join(self.root, "base")
        self.wt_root = os.path.join(self.root, "worktrees")
        self.proj_dir = os.path.join(self.root, "project-cfg")
        self.prog_dir = os.path.join(self.root, "progress")
        self.plan_root = os.path.join(self.root, "plans")
        self.bin_dir = os.path.join(self.root, "bin")
        self.state_dir = os.path.join(self.root, "state")
        for d in (self.base, self.wt_root, self.proj_dir, self.prog_dir, self.plan_root, self.bin_dir, self.state_dir):
            os.mkdir(d, 0o700)

        git(self.base, "init", "-q", "-b", "main")
        git(self.base, "config", "user.name", "tester")
        git(self.base, "config", "user.email", "tester@example.invalid")
        git(self.base, "config", "core.hookspath", "/dev/null")
        with open(os.path.join(self.base, "README"), "w", encoding="utf-8") as f:
            f.write("base\n")
        git(self.base, "add", "-A")
        git(self.base, "commit", "-q", "-m", "init")
        os.chmod(os.path.join(self.base, ".git"), 0o700)

        self.wt = os.path.join(self.wt_root, "run1")
        git(self.base, "worktree", "add", "-q", "-b", "lm/run1", self.wt, "HEAD")
        os.chmod(self.wt, 0o700)

        self._write_private(os.path.join(self.proj_dir, "approved_base"), self.base + "\n", 0o600)
        self._write_private(os.path.join(self.proj_dir, "approved_wt_root"), self.wt_root + "\n", 0o600)
        with open(OPENCODE_POLICY, encoding="utf-8") as f:
            self._write_private(os.path.join(self.proj_dir, "opencode.jsonc"), f.read(), 0o600)

        self.opencode = os.path.join(self.bin_dir, "fake-opencode")
        self._write_private(self.opencode, opencode_script, 0o700)
        self.node = os.path.join(self.bin_dir, "fake-node")
        self._write_private(self.node, "#!/bin/sh\nexit 0\n", 0o700)
        self.vault_env = os.path.join(self.bin_dir, "fake-vault-env")
        self._write_private(
            self.vault_env,
            f"#!/bin/sh\nprintf 'OTHER=1\\nNINE_ROUTER_API_KEY={SECRET_KEY}\\n'\n",
            0o700,
        )

        self.progress = os.path.join(self.prog_dir, "run1.progress")
        self._write_private(self.progress, "", 0o600)
        self.plan_dir = os.path.join(self.plan_root, "run1")
        os.mkdir(self.plan_dir, 0o700)
        self.plan_file = os.path.join(self.plan_dir, "plan.md")
        self.findings_file = os.path.join(self.plan_dir, "findings.md")

        self.config_path = os.path.join(self.root, "runner.json")
        self.cfg = {
            "opencode": self.opencode,
            "node": self.node,
            "upstream": upstream_url,
            "model": "agent-local",
            "vault_env": self.vault_env,
            "vault_profile": "apps",
            "sha256": {
                "opencode": sha256_file(self.opencode),
                "node": sha256_file(self.node),
                "vault_env": sha256_file(self.vault_env),
                "sse_progress": sha256_file(SSE_PROGRESS),
                "bridge": sha256_file(BRIDGE),
                "relay": sha256_file(RELAY),
                "guard": sha256_file(GUARD),
                "pdeath": sha256_file(PDEATH),
                "passwd": sha256_file(os.path.join(RUNNER_DIR, "passwd")),
                "group": sha256_file(os.path.join(RUNNER_DIR, "group")),
                "opencode_config": sha256_file(os.path.join(self.proj_dir, "opencode.jsonc")),
            },
        }
        self.write_config(self.cfg)

    def _write_private(self, path, text, mode):
        with open(path, "w", encoding="utf-8") as f:
            f.write(text)
        os.chmod(path, mode)

    def write_config(self, obj):
        self._write_private(self.config_path, json.dumps(obj, indent=2), 0o600)

    def launcher_argv(self, prompt="hello", plan=True):
        argv = [
            LAUNCHER,
            "--config", self.config_path,
            "--project-dir", self.proj_dir,
            "--progress-file", self.progress,
        ]
        if plan:
            argv += ["--plan-file", self.plan_file, "--findings-file", self.findings_file]
        argv.append(prompt)
        return argv

    def close(self):
        self.tmp.cleanup()


class BridgeSafetyTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="lmloop-bridge-safe.")
        self.d = os.path.realpath(self.tmp.name)
        os.chmod(self.d, 0o700)

    def tearDown(self):
        self.tmp.cleanup()

    def _run_bridge(self, log_path, extra=()):
        sock = os.path.join(self.d, f"b-{time.time_ns()}.sock")
        return subprocess.run(
            [
                sys.executable, "-I", BRIDGE,
                "--sock", sock,
                "--upstream", "http://127.0.0.1:1/v1/chat/completions",
                "--model", "agent-local",
                "--log", log_path,
                "--key-stdin",
                *extra,
            ],
            input=b"secret\n",
            capture_output=True,
            timeout=5,
        )

    def test_bridge_rejects_symlink_fifo_hardlink_bad_mode_and_bad_ready_fd(self):
        victim = os.path.join(self.d, "victim")
        with open(victim, "w", encoding="utf-8") as f:
            f.write("untouched\n")
        os.chmod(victim, 0o600)

        # Symlink log
        sym = os.path.join(self.d, "sym.log")
        os.symlink(victim, sym)
        self.assertNotEqual(self._run_bridge(sym).returncode, 0)
        with open(victim, encoding="utf-8") as f:
            self.assertEqual(f.read(), "untouched\n")

        # FIFO log
        fifo = os.path.join(self.d, "fifo.log")
        os.mkfifo(fifo, 0o600)
        self.assertNotEqual(self._run_bridge(fifo).returncode, 0)

        # Hardlink log
        hl = os.path.join(self.d, "hardlink.log")
        os.link(victim, hl)
        self.assertNotEqual(self._run_bridge(hl).returncode, 0)
        os.unlink(hl)

        # Group/world readable log
        wide = os.path.join(self.d, "wide.log")
        with open(wide, "w", encoding="utf-8") as f:
            f.write("")
        os.chmod(wide, 0o644)
        self.assertNotEqual(self._run_bridge(wide).returncode, 0)

        # Symlinked parent dir
        real_sub = os.path.join(self.d, "real_sub")
        os.mkdir(real_sub, 0o700)
        sym_sub = os.path.join(self.d, "sym_sub")
        os.symlink(real_sub, sym_sub)
        self.assertNotEqual(self._run_bridge(os.path.join(sym_sub, "b.log")).returncode, 0)

        # ready-fd < 3 refused
        self.assertNotEqual(self._run_bridge("", extra=("--ready-fd", "1")).returncode, 0)

    def test_bridge_ready_fd_fires_only_once_listening_and_log_is_0600(self):
        sock = os.path.join(self.d, "ok.sock")
        log_path = os.path.join(self.d, "ok.log")
        r_fd, w_fd = os.pipe()
        os.set_inheritable(w_fd, True)
        p = subprocess.Popen(
            [
                sys.executable, "-I", BRIDGE,
                "--sock", sock,
                "--ready-fd", str(w_fd),
                "--upstream", "http://127.0.0.1:1/v1/chat/completions",
                "--model", "agent-local",
                "--log", log_path,
                "--key-stdin",
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            pass_fds=(w_fd,),
        )
        os.close(w_fd)
        try:
            p.stdin.write(b"secret\n")
            p.stdin.close()
            data = os.read(r_fd, 16)
            self.assertEqual(data, b"ready\n")
            # Socket is immediately connectable upon ready signal
            c = socket.socket(socket.AF_UNIX)
            c.settimeout(2)
            c.connect(sock)
            c.close()
            self.assertEqual(os.stat(log_path).st_mode & 0o777, 0o600)
        finally:
            os.close(r_fd)
            p.kill()
            p.wait(timeout=3)
            if p.stderr:
                p.stderr.close()

    def test_guard_rejects_worktree_gitdir_traversal(self):
        base = os.path.join(self.d, "base")
        wt_root = os.path.join(self.d, "wt")
        wt = os.path.join(wt_root, "r1")
        for p in (base, os.path.join(base, ".git"), wt_root, wt):
            os.mkdir(p, 0o700)
        with open(os.path.join(wt, ".git"), "w", encoding="utf-8") as f:
            f.write(f"gitdir: {base}/.git/worktrees/../../escape\n")
        r = subprocess.run([sys.executable, "-I", "-S", GUARD, base, wt_root, wt], capture_output=True)
        self.assertEqual(r.returncode, 76)


class LauncherConfigAndReadinessTests(unittest.TestCase):
    def setUp(self):
        self.fx = RunnerFixture(
            "http://127.0.0.1:1/v1/chat/completions",
            "#!/bin/sh\necho ran\n",
        )

    def tearDown(self):
        self.fx.close()

    def test_refuses_bad_config_tampered_digest_and_bad_paths(self):
        # 1. Tampered opencode fails sha256 pin before running anything
        with open(self.fx.opencode, "a", encoding="utf-8") as f:
            f.write("# tamper\n")
        r = subprocess.run(self.fx.launcher_argv(), cwd=self.fx.wt, capture_output=True)
        self.assertEqual(r.returncode, 76)
        self.fx.cfg["sha256"]["opencode"] = sha256_file(self.fx.opencode)
        self.fx.write_config(self.fx.cfg)

        # 2. Extra config key refused
        bad = dict(self.fx.cfg, extra="nope")
        self.fx.write_config(bad)
        self.assertEqual(subprocess.run(self.fx.launcher_argv(), cwd=self.fx.wt, capture_output=True).returncode, 76)

        # 3. Duplicate JSON key refused
        with open(self.fx.config_path, "w", encoding="utf-8") as f:
            f.write('{"model":"a","model":"b"}')
        self.assertEqual(subprocess.run(self.fx.launcher_argv(), cwd=self.fx.wt, capture_output=True).returncode, 76)

        # 4. Non-loopback plaintext http upstream refused
        bad_http = dict(self.fx.cfg, upstream="http://example.com/v1/chat/completions")
        self.fx.write_config(bad_http)
        self.assertEqual(subprocess.run(self.fx.launcher_argv(), cwd=self.fx.wt, capture_output=True).returncode, 76)

        # 5. World-readable runner.json refused
        self.fx.write_config(self.fx.cfg)
        os.chmod(self.fx.config_path, 0o644)
        self.assertEqual(subprocess.run(self.fx.launcher_argv(), cwd=self.fx.wt, capture_output=True).returncode, 76)
        os.chmod(self.fx.config_path, 0o600)

        # 6. Findings file without plan file refused; plan dir overlapping repo refused
        argv_no_plan = [
            LAUNCHER, "--config", self.fx.config_path,
            "--project-dir", self.fx.proj_dir,
            "--progress-file", self.fx.progress,
            "--findings-file", self.fx.findings_file, "hi",
        ]
        self.assertEqual(subprocess.run(argv_no_plan, cwd=self.fx.wt, capture_output=True).returncode, 76)

        argv_overlap = [
            LAUNCHER, "--config", self.fx.config_path,
            "--project-dir", self.fx.proj_dir,
            "--progress-file", self.fx.progress,
            "--plan-file", os.path.join(self.fx.wt, "plan.md"), "hi",
        ]
        self.assertEqual(subprocess.run(argv_overlap, cwd=self.fx.wt, capture_output=True).returncode, 76)

    def test_worker_does_not_start_when_bridge_fails_before_ready(self):
        # Scenario 12: symlink at bridge log makes bridge fail closed before ready_fd;
        # worker must NEVER start.
        marker = os.path.join(self.fx.plan_dir, "worker_started")
        self.fx._write_private(self.fx.opencode, f"#!/bin/sh\necho ran > '{marker}'\n", 0o700)
        self.fx.cfg["sha256"]["opencode"] = sha256_file(self.fx.opencode)
        self.fx.write_config(self.fx.cfg)

        sym_log = self.fx.progress + ".bridge.log"
        os.symlink("/dev/null", sym_log)
        r = subprocess.run(self.fx.launcher_argv(), cwd=self.fx.wt, capture_output=True)
        self.assertEqual(r.returncode, 75, r.stderr)
        self.assertFalse(os.path.exists(marker))

    def test_bridge_log_must_be_default_or_disabled(self):
        for bridge_log in (self.fx.progress, os.path.join(self.fx.root, "other.log")):
            r = subprocess.run(self.fx.launcher_argv()[:-1] + ["--bridge-log", bridge_log, "hello"], cwd=self.fx.wt, capture_output=True)
            self.assertEqual(r.returncode, 76)
        # Empty is accepted as the disabled spelling; later policy validation is outside this alias guard.
        self.assertNotIn(b"bridge log must be disabled", subprocess.run(self.fx.launcher_argv()[:-1] + ["--bridge-log", "", "hello"], cwd=self.fx.wt, capture_output=True).stderr)


@unittest.skipUnless(HAS_BWRAP, "bubblewrap required")
class SandboxedLauncherTests(unittest.TestCase):
    def setUp(self):
        self.srv = FakeUpstream()
        self.srv_thread = threading.Thread(target=self.srv.serve_forever, daemon=True)
        self.srv_thread.start()
        self.url = f"http://127.0.0.1:{self.srv.server_address[1]}/v1/chat/completions"

    def tearDown(self):
        self.srv.shutdown()
        self.srv.server_close()

    def test_sandboxed_run_clean_env_bridge_sse_plan_bind_and_isolation(self):
        # Scenarios 10, 12, 13 + plan/findings/review.json sandbox binding + zero key leakage
        worker_script = """#!/usr/bin/python3 -I
import json, os, sys, urllib.request
plan_dir = sys.argv[-1].strip()
# Scenario 13: only the documented non-secret provider placeholder may be present.
bad_env = {k: v for k, v in os.environ.items() if any(tok in k.upper() for tok in ("KEY", "TOKEN", "SECRET", "PASS", "VAULT", "AUTH")) and (k, v) != ("NINEROUTER_API_KEY", "synthetic")}
assert not bad_env, f"credential vars leaked: {bad_env}"
assert os.environ.get("NINEROUTER_API_KEY") == "synthetic"
# Sandbox isolation: .git is read-only; progress file and runner.json unreachable
try:
    open("/work/site/.git", "a").write("x")
    raise SystemExit("writable .git")
except OSError:
    pass
# Call upstream through in-sandbox relay -> host bridge (no auth header from worker)
req = urllib.request.Request(
    "http://127.0.0.1:18080/v1/chat/completions",
    data=json.dumps({"model": "agent-local", "tools": [{"name": "t"}], "messages": [{"role": "user", "content": "hi"}], "stream": True}).encode(),
    headers={"Content-Type": "application/json"},
    method="POST",
)
with urllib.request.urlopen(req, timeout=5) as resp:
    body = resp.read().decode("utf-8")
assert '"hello"' in body, body
# Plan dir bound at exact host path
with open(os.path.join(plan_dir, "plan.md"), "w", encoding="utf-8") as f:
    f.write("- [ ] step one\\n")
with open(os.path.join(plan_dir, "review.json"), "w", encoding="utf-8") as f:
    json.dump({"decisions": ["d1", "d2", "d3"], "approach": "a", "exclusions": "e"}, f)
with open(os.path.join(plan_dir, "findings.md"), "w", encoding="utf-8") as f:
    f.write("found one thing\\n")
with open("/work/site/output.txt", "w", encoding="utf-8") as f:
    f.write("sandbox-ok\\n")
print('{"type":"step_start","sessionID":"ses_1"}')
print('{"type":"step_finish","sessionID":"ses_1","part":{"reason":"stop"}}')
"""
        fx = RunnerFixture(self.url, worker_script)
        self.addCleanup(fx.close)

        poisoned = dict(
            os.environ,
            NINE_ROUTER_API_KEY="host-real-secret",
            NINEROUTER_API_KEY="host-other-secret",
            OPENAI_API_KEY="sk-host",
            VAULT_TOKEN="s.host",
            AWS_SECRET_ACCESS_KEY="aws-host",
            GH_TOKEN="ghp-host",
        )
        r = subprocess.run(fx.launcher_argv(prompt=fx.plan_dir), cwd=fx.wt, env=poisoned, capture_output=True, text=True, timeout=30)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(self.srv.received_auth, [f"Bearer {SECRET_KEY}"])
        self.assertEqual(self.srv.received_models, ["agent-local"])
        with open(fx.progress, encoding="utf-8") as f:
            self.assertIn("model\n", f.read())
        with open(fx.progress + ".bridge.log", encoding="utf-8") as f:
            blog = f.read()
        self.assertIn('"status": 200', blog)
        self.assertNotIn(SECRET_KEY, blog)
        self.assertEqual(os.stat(fx.progress + ".bridge.log").st_mode & 0o777, 0o600)
        with open(fx.plan_file, encoding="utf-8") as f:
            self.assertEqual(f.read(), "- [ ] step one\n")
        with open(fx.findings_file, encoding="utf-8") as f:
            self.assertEqual(f.read(), "found one thing\n")
        with open(os.path.join(fx.wt, "output.txt"), encoding="utf-8") as f:
            self.assertEqual(f.read(), "sandbox-ok\n")

    def test_bridge_loss_kills_worker_and_setsid_descendant(self):
        script = """#!/usr/bin/python3 -I
import os, subprocess, time
subprocess.Popen(['/usr/bin/python3', '-I', '-c', 'import time; time.sleep(90)'], start_new_session=True)
with open('/work/site/started', 'w') as f: f.write('ready')
time.sleep(90)
"""
        fx = RunnerFixture(self.url, script)
        self.addCleanup(fx.close)
        launcher = subprocess.Popen(fx.launcher_argv(), cwd=fx.wt, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            self.assertTrue(wait_until(lambda: os.path.exists(os.path.join(fx.wt, 'started'))), 'worker never started')
            tree = descendants(launcher.pid)
            bridge = [pid for pid, info in tree.items() if b'--progress-file' in info[2]]
            self.assertEqual(len(bridge), 1, tree)
            self.assertGreaterEqual(len(tree), 4, tree)
            os.kill(bridge[0], signal.SIGKILL)
            _, stderr = launcher.communicate(timeout=5)
            self.assertEqual(launcher.returncode, 75, stderr)
            self.assertTrue(wait_until(lambda: gone(tree)), tree)
        finally:
            if launcher.poll() is None:
                launcher.kill()
                launcher.wait(timeout=5)
            for stream in (launcher.stdout, launcher.stderr):
                stream.close()

    def test_two_sessions_have_independent_progress_files(self):
        script = """#!/usr/bin/python3 -I
import json, urllib.request
req = urllib.request.Request('http://127.0.0.1:18080/v1/chat/completions',
    data=json.dumps({'model': 'agent-local', 'messages': [{'role':'user','content':'fixture'}], 'stream':True, 'tools':[{'name':'t'}]}).encode(),
    headers={'Content-Type':'application/json'})
with urllib.request.urlopen(req, timeout=5) as response: response.read()
"""
        fx = RunnerFixture(self.url, script)
        self.addCleanup(fx.close)
        first = fx.progress
        for run_id in ('run1', 'run2'):
            fx.progress = os.path.join(fx.prog_dir, run_id + '.progress')
            fx._write_private(fx.progress, '', 0o600)
            result = subprocess.run(fx.launcher_argv(plan=False), cwd=fx.wt, capture_output=True, timeout=15)
            self.assertEqual(result.returncode, 0, result.stderr)
            with open(fx.progress) as f: self.assertEqual(f.read(), 'model\n')
        with open(first) as f: self.assertEqual(f.read(), 'model\n')
        self.assertNotEqual(os.stat(first).st_ino, os.stat(fx.progress).st_ino)

    @unittest.skipUnless(os.path.exists(LMLOOP_BIN), "built rust/target/debug/lmloop required")
    def test_owner_sigkill_kills_full_runner_tree_including_setsid_grandchild(self):
        self._assert_owner_teardown(stop_now=False)

    @unittest.skipUnless(os.path.exists(LMLOOP_BIN), "built rust/target/debug/lmloop required")
    def test_stop_now_kills_full_runner_tree_including_setsid_grandchild(self):
        self._assert_owner_teardown(stop_now=True)

    def _assert_owner_teardown(self, stop_now):
        # Scenario 11 & lm-1x4.8.2: real lmloop owner -> launcher.py -> bridge + bwrap + relay + setsid grandchild.
        # SIGKILL of lmloop must leave ZERO survivors across bridge, bwrap, relay, worker, and setsid grandchild.
        marker = f"lmloop_s11_setsid_{os.getpid()}_{time.time_ns()}"
        worker_script = f"""#!/usr/bin/python3 -I
import os, re, subprocess, sys, time
prompt = sys.argv[-1]
m = re.search(r"(/\\S+)/plan\\.md", prompt)
assert m, prompt
pdir = m.group(1)
subprocess.Popen(["/usr/bin/python3", "-I", "-c", "import time; time.sleep(120)", "{marker}"], start_new_session=True)
with open(os.path.join(pdir, "spawned"), "w", encoding="utf-8") as f:
    f.write("alive\\n")
time.sleep(120)
"""
        fx = RunnerFixture(self.url, worker_script)
        self.addCleanup(fx.close)
        manifest = {
            "manifest_version": 1,
            "repo": fx.base,
            "objective": "verify whole-tree sigkill teardown",
            "worktree": {"root": fx.wt_root, "branch_prefix": "lm"},
            "plan": {"dir": fx.plan_root},
            "worker": {
                "argv": [
                    LAUNCHER,
                    "--config", fx.config_path,
                    "--project-dir", fx.proj_dir,
                    "--progress-file", "{progress_file}",
                    "--plan-file", "{plan_file}",
                    "--findings-file", "{findings_file}",
                ],
                "watchdog": {
                    "progress_file": os.path.join(fx.prog_dir, "{run_id}"),
                    "startup_secs": 60,
                    "idle_secs": 60,
                },
            },
            "gate": {"argv": [GATE_OK], "timeout_secs": 30},
            "loop": {
                "max_sessions": 2,
                "prompt": "work",
                "scopes": ["src/a.txt"],
                "require_plan_approval": True,
            },
        }
        mpath = os.path.join(fx.root, "manifest.json")
        fx._write_private(mpath, json.dumps(manifest), 0o600)

        owner = subprocess.Popen(
            [LMLOOP_BIN, "--state-root", fx.state_dir, "fixture-run", "rkill", "--manifest", mpath],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        tree = {}
        spawned_flag = os.path.join(fx.plan_root, "rkill", "spawned")
        try:
            self.assertTrue(
                wait_until(lambda: os.path.exists(spawned_flag) and bool(find_procs(marker)), timeout=15.0),
                "setsid grandchild never appeared",
            )
            self.assertTrue(find_procs(fx.prog_dir + "/rkill.progress"), "bridge process not observed")
            self.assertTrue(wait_until(lambda: len(descendants(owner.pid)) >= 4, timeout=5.0), "runner tree incomplete")
            tree = descendants(owner.pid)
            cmdlines = b"\0".join(info[2] for info in tree.values())
            self.assertIn(b"bwrap", cmdlines)
            self.assertIn(os.path.basename(RELAY).encode(), cmdlines)
            if stop_now:
                fx._write_private(os.path.join(fx.state_dir, "v1", "runs", "rkill", "STOP-NOW"), "", 0o600)
            else:
                os.kill(owner.pid, signal.SIGKILL)
            owner.wait(timeout=5)
            if stop_now:
                self.assertEqual(owner.returncode, 11)
                with open(os.path.join(fx.state_dir, "v1", "runs", "rkill", "run.json")) as f:
                    self.assertEqual(json.load(f)["done"], [])
            self.assertTrue(wait_until(lambda: gone(tree), timeout=5.0), f"descendants survived: {tree}")
        finally:
            for stream in (owner.stdout, owner.stderr):
                if stream:
                    stream.close()
            if owner.poll() is None:
                owner.kill()
                owner.wait(timeout=3)
            for pid in tree:
                try:
                    os.kill(pid, signal.SIGKILL)
                except OSError:
                    pass

    @unittest.skipUnless(os.path.exists(LMLOOP_BIN), "built rust/target/debug/lmloop required")
    def test_real_lmloop_with_sandboxed_runner_plan_approve_and_complete(self):
        # End-to-end: real Rust lmloop + launcher.py + bridge + sse_progress + bwrap + relay
        # across planning -> awaiting_plan_approval -> approve -> resume -> exact-tree complete.
        worker_script = """#!/usr/bin/python3 -I
import json, os, re, sys, urllib.request
prompt = sys.argv[-1]
m = re.search(r"(/\\S+)/plan\\.md", prompt)
assert m, prompt
pdir = m.group(1)
req = urllib.request.Request(
    "http://127.0.0.1:18080/v1/chat/completions",
    data=json.dumps({"model": "agent-local", "tools": [{"name": "t"}], "messages": [{"role": "user", "content": "hi"}], "stream": True}).encode(),
    headers={"Content-Type": "application/json"},
    method="POST",
)
with urllib.request.urlopen(req, timeout=5) as resp:
    resp.read()
if "PLANNING ONLY:" in prompt:
    with open(os.path.join(pdir, "plan.md"), "w", encoding="utf-8") as f:
        f.write("- [ ] write src/a.txt\\n")
    with open(os.path.join(pdir, "review.json"), "w", encoding="utf-8") as f:
        json.dump({"decisions": ["write src/a.txt", "keep base clean", "run gate"], "approach": "single edit", "exclusions": "no other files"}, f)
    sid = "ses_plan"
else:
    os.makedirs("/work/site/src", exist_ok=True)
    with open("/work/site/src/a.txt", "w", encoding="utf-8") as f:
        f.write("from-sandbox\\n")
    with open(os.path.join(pdir, "plan.md"), "w", encoding="utf-8") as f:
        f.write("- [x] write src/a.txt\\n")
    with open(os.path.join(pdir, "findings.md"), "w", encoding="utf-8") as f:
        f.write("wrote src/a.txt inside bwrap\\n")
    sid = "ses_impl"
print(json.dumps({"type": "step_start", "sessionID": sid}))
print(json.dumps({"type": "step_finish", "sessionID": sid, "part": {"reason": "stop"}}))
"""
        fx = RunnerFixture(self.url, worker_script)
        self.addCleanup(fx.close)
        manifest = {
            "manifest_version": 1,
            "repo": fx.base,
            "objective": "ship src/a.txt inside sandbox",
            "worktree": {"root": fx.wt_root, "branch_prefix": "lm"},
            "plan": {"dir": fx.plan_root},
            "worker": {
                "argv": [
                    LAUNCHER,
                    "--config", fx.config_path,
                    "--project-dir", fx.proj_dir,
                    "--progress-file", "{progress_file}",
                    "--plan-file", "{plan_file}",
                    "--findings-file", "{findings_file}",
                ],
                "watchdog": {
                    "progress_file": os.path.join(fx.prog_dir, "{run_id}"),
                    "startup_secs": 30,
                    "idle_secs": 30,
                },
            },
            "gate": {"argv": [GATE_OK], "timeout_secs": 30},
            "loop": {
                "max_sessions": 3,
                "prompt": "do work",
                "scopes": ["src/a.txt"],
                "require_plan_approval": True,
            },
        }
        mpath = os.path.join(fx.root, "manifest.json")
        fx._write_private(mpath, json.dumps(manifest), 0o600)

        r1 = subprocess.run(
            [LMLOOP_BIN, "--state-root", fx.state_dir, "fixture-run", "rfull", "--manifest", mpath],
            capture_output=True, text=True, timeout=30,
        )
        self.assertEqual(r1.returncode, 12, r1.stderr)
        dec = subprocess.run(
            [LMLOOP_BIN, "--state-root", fx.state_dir, "plan-decision", "rfull", "approve", "1"],
            capture_output=True, text=True, timeout=15,
        )
        self.assertEqual(dec.returncode, 0, dec.stderr)
        r2 = subprocess.run(
            [LMLOOP_BIN, "--state-root", fx.state_dir, "fixture-resume", "rfull"],
            capture_output=True, text=True, timeout=30,
        )
        self.assertEqual(r2.returncode, 0, r2.stderr)
        with open(os.path.join(fx.state_dir, "v1", "runs", "rfull", "run.json"), encoding="utf-8") as f:
            st = json.load(f)
        self.assertEqual(st["phase"], "complete")
        self.assertEqual(len(st["done"]), 1)
        self.assertEqual(st["loop_state"]["sessions_started"], 2)
        with open(os.path.join(fx.prog_dir, "rfull.progress"), encoding="utf-8") as f:
            self.assertGreaterEqual(f.read().count("model\n"), 2)

    @unittest.skipUnless(os.path.exists(LMLOOP_BIN), "built rust/target/debug/lmloop required")
    def test_gate_failure_keeps_edit_then_same_run_id_resumes(self):
        worker_script = """#!/usr/bin/python3 -I
import json, os, re, sys
m = re.search(r"(/\\S+)/plan\\.md", sys.argv[-1]); assert m
pdir = m.group(1)
if "PLANNING ONLY:" in sys.argv[-1]:
    with open(os.path.join(pdir, "plan.md"), "w") as f: f.write("- [ ] edit\\n")
    with open(os.path.join(pdir, "review.json"), "w") as f: json.dump({"decisions": ["edit", "gate", "resume"], "approach": "fixture", "exclusions": "none"}, f)
    sid = "ses_plan"
else:
    n = os.path.join(pdir, "attempt")
    attempt = int(open(n).read()) + 1 if os.path.exists(n) else 1
    with open(n, "w") as f: f.write(str(attempt))
    os.makedirs("/work/site/src", exist_ok=True)
    with open("/work/site/src/a.txt", "w") as f: f.write("FAIL\\n" if attempt == 1 else "fixed\\n")
    if attempt > 1:
        with open(os.path.join(pdir, "plan.md"), "w") as f: f.write("- [x] edit\\n")
        with open(os.path.join(pdir, "findings.md"), "w") as f: f.write("Fixed failed edit; gate verifies it.\\n")
    sid = "ses_impl" + str(attempt)
print('{"type":"step_start","sessionID":"%s"}' % sid)
print('{"type":"step_finish","sessionID":"%s","part":{"reason":"stop"}}' % sid)
"""
        fx = RunnerFixture(self.url, worker_script)
        self.addCleanup(fx.close)
        manifest = {
            "manifest_version": 1, "repo": fx.base, "objective": "retain failed edit",
            "worktree": {"root": fx.wt_root, "branch_prefix": "lm"}, "plan": {"dir": fx.plan_root},
            "worker": {"argv": [LAUNCHER, "--config", fx.config_path, "--project-dir", fx.proj_dir,
                "--progress-file", "{progress_file}", "--plan-file", "{plan_file}", "--findings-file", "{findings_file}"],
                "watchdog": {"progress_file": os.path.join(fx.prog_dir, "{run_id}"), "startup_secs": 30, "idle_secs": 30}},
            "gate": {"argv": [GATE_OK], "timeout_secs": 30},
            "loop": {"max_sessions": 3, "prompt": "edit", "scopes": ["src/a.txt"], "require_plan_approval": True},
        }
        mpath = os.path.join(fx.root, "manifest.json")
        fx._write_private(mpath, json.dumps(manifest), 0o600)
        run = lambda *args: subprocess.run([LMLOOP_BIN, "--state-root", fx.state_dir, *args], capture_output=True, text=True, timeout=30)
        self.assertEqual(run("fixture-run", "retain", "--manifest", mpath).returncode, 12)
        self.assertEqual(run("plan-decision", "retain", "approve", "1").returncode, 0)
        failed = run("fixture-resume", "retain")
        self.assertEqual(failed.returncode, 10, failed.stderr)
        with open(os.path.join(fx.wt_root, "retain", "src", "a.txt"), encoding="utf-8") as f:
            self.assertEqual(f.read(), "FAIL\n")
        resumed = run("fixture-resume", "retain")
        self.assertEqual(resumed.returncode, 0, resumed.stderr)
        with open(os.path.join(fx.state_dir, "v1", "runs", "retain", "run.json"), encoding="utf-8") as f:
            self.assertEqual(json.load(f)["phase"], "complete")
        # This fake worker emits step events, not model SSE. Verify its own durable attempt record.
        with open(os.path.join(fx.plan_root, "retain", "attempt"), encoding="utf-8") as f:
            self.assertEqual(f.read(), "2")
        self.assertTrue(os.path.isfile(os.path.join(fx.prog_dir, "retain.progress")))


if __name__ == "__main__":
    unittest.main()
