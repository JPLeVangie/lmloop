#!/usr/bin/python3 -I
"""Pinned worker launcher for Rust lmloop. Stdlib only; no shell, no sourced config.

Manifest worker.argv:
  [launcher.py, --config, /abs/runner.json, --project-dir, /abs/project-cfg,
   --progress-file, "{progress_file}", [--plan-file, "{plan_file}",
   --findings-file, "{findings_file}"]]  (lmloop appends PROMPT as final arg)

Containment & readiness:
- Rust arms PR_SET_PDEATHSIG=SIGKILL on this process before exec using its pre-fork PID.
- Every child (vault helper, bridge, bwrap) is launched via pdeath.py with this process's PID.
- bwrap --unshare-all --die-with-parent runs relay.py + worker in a dedicated PID namespace, so
  SIGKILL of owner/launcher/bwrap kills every descendant including setsid() grandchildren.
- Bridge signals readiness on an inherited pipe fd only after bind/listen/log-open; worker never
  starts until exact 'ready\\n' arrives.
- Worker gets --clearenv + non-credential allowlist only, no base .git, no progress path, and
  optional --bind of the private per-run plan dir at its exact host path.
ponytail: a SIGKILL of this launcher skips finally and can leave the empty 0700 /tmp bridge dir;
all child processes still die via kernel PDEATHSIG + PID namespace teardown. Same-UID host writers
remain an infrastructure boundary (see docs/design.md).
"""
import argparse, hashlib, hmac, json, os, re, select, shutil, signal, stat, subprocess, sys, tempfile, time
from urllib.parse import urlsplit

PYTHON = "/usr/bin/python3"
BWRAP = "/usr/bin/bwrap"
CFG_KEYS = {"opencode", "node", "upstream", "model", "vault_env", "vault_profile", "sha256"}
PIN_KEYS = {"opencode", "node", "vault_env", "sse_progress", "bridge", "relay", "guard", "pdeath", "opencode_config", "passwd", "group"}
RESERVED_SANDBOX_PREFIXES = (
    "/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc", "/proc", "/dev",
    "/opt", "/work", "/bridge", "/sbhome", "/relay.py",
)
HEX64 = re.compile(r"^[0-9a-f]{64}$")
PROFILE_RE = re.compile(r"^[A-Za-z0-9._-]{1,64}$")
BRIDGE_READY_TIMEOUT = 30.0
VAULT_TIMEOUT = 15.0


def fail(code, msg):
    print(f"launcher: {msg}", file=sys.stderr)
    sys.exit(code)


def _no_dup_keys(pairs):
    out = {}
    for k, v in pairs:
        if k in out:
            raise ValueError(f"duplicate JSON key: {k}")
        out[k] = v
    return out


def check_private_dir(path, what):
    if not path or "\x00" in path or not os.path.isabs(path) or os.path.realpath(path) != path:
        fail(76, f"{what} must be an absolute canonical path")
    try:
        st = os.lstat(path)
    except OSError:
        fail(76, f"{what} missing")
    if not stat.S_ISDIR(st.st_mode) or st.st_uid != os.geteuid() or (st.st_mode & 0o077):
        fail(76, f"{what} must be a private 0700 directory owned by this user")
    return path


def read_private_file(path, what, cap=16384):
    if not path or "\x00" in path or not os.path.isabs(path) or os.path.realpath(path) != path:
        fail(76, f"{what} must be an absolute canonical path")
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
    except OSError:
        fail(76, f"cannot open {what}")
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode) or st.st_uid != os.geteuid() or st.st_nlink != 1 or (st.st_mode & 0o077):
            fail(76, f"{what} must be a private 0600/0400 regular file, owned by us, one link")
        with os.fdopen(fd, "rb") as f:
            fd = -1
            data = f.read(cap + 1)
    finally:
        if fd >= 0:
            os.close(fd)
    if len(data) > cap:
        fail(76, f"{what} too large")
    return data


def verify_pinned_file(path, expected_hex, what, executable=False):
    if not path or "\x00" in path or not os.path.isabs(path) or os.path.realpath(path) != path:
        fail(76, f"{what} must be an absolute canonical path")
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK)
    except OSError:
        fail(76, f"cannot open pinned {what}")
    h = hashlib.sha256()
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            fail(76, f"pinned {what} is not a regular file")
        if st.st_mode & 0o022:
            fail(76, f"pinned {what} must not be group/other writable")
        if executable and not (st.st_mode & 0o111):
            fail(76, f"pinned {what} is not executable")
        while chunk := os.read(fd, 65536):
            h.update(chunk)
    finally:
        os.close(fd)
    if not hmac.compare_digest(h.hexdigest(), expected_hex):
        fail(76, f"sha256 mismatch for {what}")
    return path


def overlap(a, b):
    return a == b or a.startswith(b + "/") or b.startswith(a + "/")


def load_config(path, runner_dir):
    raw = read_private_file(path, "runner config", cap=16384)
    try:
        cfg = json.loads(raw.decode("utf-8"), object_pairs_hook=_no_dup_keys)
    except (UnicodeDecodeError, ValueError) as e:
        fail(76, f"invalid runner config JSON: {e}")
    if not isinstance(cfg, dict) or set(cfg) != CFG_KEYS:
        fail(76, "runner config must be a JSON object with the exact required keys")
    for k in ("opencode", "node", "upstream", "model", "vault_env", "vault_profile"):
        if not isinstance(cfg[k], str) or not cfg[k] or "\x00" in cfg[k]:
            fail(76, f"invalid runner config field: {k}")
    pins = cfg["sha256"]
    if not isinstance(pins, dict) or set(pins) != PIN_KEYS:
        fail(76, "runner config sha256 must contain exact required tool digests")
    for k, v in pins.items():
        if not isinstance(v, str) or not HEX64.fullmatch(v):
            fail(76, f"invalid sha256 digest for {k}")
    u = urlsplit(cfg["upstream"])
    if (
        u.scheme not in ("https", "http")
        or not u.hostname
        or not u.path
        or u.username is not None
        or u.password is not None
        or u.query
        or u.fragment
        or any(ch.isspace() or ord(ch) < 33 or ord(ch) > 126 for ch in cfg["upstream"])
    ):
        fail(76, "upstream URL is not valid")
    if u.scheme == "http" and u.hostname not in ("127.0.0.1", "::1", "localhost"):
        fail(76, "plaintext http upstream is allowed only on loopback")
    if len(cfg["model"]) > 128 or any(ord(ch) < 33 or ord(ch) > 126 for ch in cfg["model"]):
        fail(76, "model name must be printable ASCII without whitespace")
    if not PROFILE_RE.fullmatch(cfg["vault_profile"]):
        fail(76, "invalid vault_profile")

    tools = {
        "opencode": verify_pinned_file(cfg["opencode"], pins["opencode"], "opencode", executable=True),
        "node": verify_pinned_file(cfg["node"], pins["node"], "node", executable=True),
        "vault_env": verify_pinned_file(cfg["vault_env"], pins["vault_env"], "vault_env", executable=True),
        "pdeath": verify_pinned_file(os.path.join(runner_dir, "pdeath.py"), pins["pdeath"], "pdeath.py"),
        "guard": verify_pinned_file(os.path.join(runner_dir, "guard.py"), pins["guard"], "guard.py"),
        "bridge": verify_pinned_file(os.path.join(runner_dir, "bridge.py"), pins["bridge"], "bridge.py"),
        "relay": verify_pinned_file(os.path.join(runner_dir, "relay.py"), pins["relay"], "relay.py"),
        "sse_progress": verify_pinned_file(
            os.path.realpath(os.path.join(runner_dir, "..", "..", "tools", "sse_progress.py")),
            pins["sse_progress"],
            "sse_progress.py",
        ),
        "passwd": verify_pinned_file(os.path.join(runner_dir, "passwd"), pins["passwd"], "passwd"),
        "group": verify_pinned_file(os.path.join(runner_dir, "group"), pins["group"], "group"),
    }
    return cfg, tools


def fetch_key(my_pid, pdeath_path, vault_env, profile):
    try:
        res = subprocess.run(
            [PYTHON, "-I", "-S", pdeath_path, str(my_pid), vault_env, "--profile", profile],
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=VAULT_TIMEOUT,
        )
    except subprocess.TimeoutExpired:
        fail(75, "vault helper timed out")
    except OSError:
        fail(75, "failed to launch vault helper")
    if res.returncode != 0:
        fail(75, f"vault helper failed (rc={res.returncode})")
    matches = []
    for raw in res.stdout.splitlines():
        if raw.startswith(b"NINE_ROUTER_API_KEY="):
            matches.append(raw[len(b"NINE_ROUTER_API_KEY="):].rstrip(b"\r"))
    if len(matches) != 1 or not matches[0]:
        fail(75, "vault helper did not provide a single NINE_ROUTER_API_KEY")
    try:
        key = matches[0].decode("ascii")
    except UnicodeDecodeError:
        fail(75, "vault key is not ASCII")
    if any(ord(ch) < 33 or ord(ch) > 126 for ch in key):
        fail(75, "vault key contains invalid characters")
    return key


def wait_bridge_ready(r_fd, proc, timeout):
    deadline = time.monotonic() + timeout
    buf = bytearray()
    try:
        while len(buf) < 16:
            left = deadline - time.monotonic()
            if left <= 0:
                return False
            rlist, _, _ = select.select([r_fd], [], [], min(left, 0.25))
            if rlist:
                chunk = os.read(r_fd, 16 - len(buf))
                if not chunk:
                    break
                buf += chunk
                if b"\n" in buf:
                    break
            elif proc.poll() is not None:
                return False
    finally:
        os.close(r_fd)
    return bytes(buf) == b"ready\n" and proc.poll() is None


def kill_proc(proc):
    if proc is None or proc.poll() is not None:
        return
    try:
        proc.kill()
    except OSError:
        pass
    try:
        proc.wait(timeout=3)
    except (OSError, subprocess.TimeoutExpired):
        pass


def validate_plan_dir(plan_file, findings_file, forbidden):
    if findings_file and not plan_file:
        fail(76, "--findings-file requires --plan-file")
    if not plan_file:
        return None
    if "\x00" in plan_file or not os.path.isabs(plan_file) or os.path.basename(plan_file) != "plan.md":
        fail(76, "plan file must be an absolute path ending in /plan.md")
    plan_dir = check_private_dir(os.path.dirname(plan_file), "plan directory")
    if findings_file:
        if (
            "\x00" in findings_file
            or not os.path.isabs(findings_file)
            or os.path.basename(findings_file) != "findings.md"
            or os.path.dirname(findings_file) != plan_dir
        ):
            fail(76, "findings file must be findings.md in the same plan directory")
    if plan_dir in ("/", "/tmp"):
        fail(76, "plan directory cannot be / or /tmp")
    for prefix in RESERVED_SANDBOX_PREFIXES:
        if overlap(plan_dir, prefix):
            fail(76, f"plan directory overlaps reserved sandbox path {prefix}")
    for other in forbidden:
        if overlap(plan_dir, other):
            fail(76, "plan directory overlaps protected host path")
    return plan_dir


def main(argv=None):
    ap = argparse.ArgumentParser(prog="launcher.py")
    ap.add_argument("--config", required=True)
    ap.add_argument("--project-dir", required=True)
    ap.add_argument("--progress-file", required=True)
    ap.add_argument("--plan-file", default=None)
    ap.add_argument("--findings-file", default=None)
    ap.add_argument("--bridge-log", default=None, help="metadata log path (default: <progress>.bridge.log; empty disables)")
    ap.add_argument("prompt")
    args = ap.parse_args(argv)

    runner_dir = os.path.realpath(os.path.dirname(os.path.abspath(__file__)))
    cfg, tools = load_config(args.config, runner_dir)
    proj_dir = check_private_dir(args.project_dir, "project directory")
    approved_base = read_private_file(os.path.join(proj_dir, "approved_base"), "approved_base", 4096).decode("utf-8").strip()
    approved_wt_root = read_private_file(os.path.join(proj_dir, "approved_wt_root"), "approved_wt_root", 4096).decode("utf-8").strip()
    opencode_cfg = os.path.join(proj_dir, "opencode.jsonc")
    config_bytes = read_private_file(opencode_cfg, "opencode.jsonc", 65536)
    verify_pinned_file(opencode_cfg, cfg["sha256"]["opencode_config"], "opencode config")
    # Fixed reviewed bridge-only configuration; no plugins, other providers or credentials.
    config_template = verify_pinned_file(os.path.join(runner_dir, "opencode.json"),
                                         cfg["sha256"]["opencode_config"], "reviewed OpenCode policy")
    with open(config_template, "rb") as f:
        expected_config = json.load(f)
    try:
        worker_config = json.loads(config_bytes, object_pairs_hook=_no_dup_keys)
    except ValueError:
        fail(76, "OpenCode config must be strict JSON")
    if worker_config != expected_config or cfg["model"] != "agent-local":
        fail(76, "OpenCode config must match the reviewed bridge-only policy")

    repo = os.path.realpath(os.getcwd())
    g = subprocess.run(
        [PYTHON, "-I", "-S", tools["guard"], approved_base, approved_wt_root, repo],
        stdin=subprocess.DEVNULL,
    )
    if g.returncode != 0:
        sys.exit(76)

    prog_dir = check_private_dir(os.path.dirname(args.progress_file), "progress directory")
    read_private_file(args.progress_file, "progress file", cap=4 << 20)
    bridge_log = f"{args.progress_file}.bridge.log" if args.bridge_log is None else args.bridge_log
    if bridge_log:
        if bridge_log != args.progress_file + ".bridge.log":
            fail(76, "bridge log must be disabled or use the default progress-file suffix")
        check_private_dir(os.path.dirname(bridge_log), "bridge log directory")
        protected = [args.config, opencode_cfg, args.progress_file,
                     os.path.join(proj_dir, "approved_base"), os.path.join(proj_dir, "approved_wt_root")]
        if bridge_log in protected:
            fail(76, "bridge log aliases a protected input")

    plan_dir = validate_plan_dir(
        args.plan_file,
        args.findings_file,
        [repo, approved_base, approved_wt_root, proj_dir, prog_dir],
    )

    my_pid = os.getpid()
    key = fetch_key(my_pid, tools["pdeath"], tools["vault_env"], cfg["vault_profile"])

    sock_dir = tempfile.mkdtemp(prefix="lmloop-bridge.")
    os.chmod(sock_dir, 0o700)
    if plan_dir is not None and overlap(plan_dir, os.path.realpath(sock_dir)):
        shutil.rmtree(sock_dir, ignore_errors=True)
        fail(76, "plan directory overlaps bridge socket directory")

    bridge = None
    worker = None

    def cleanup():
        kill_proc(worker)
        kill_proc(bridge)
        shutil.rmtree(sock_dir, ignore_errors=True)

    def on_sig(signum, _frame):
        cleanup()
        sys.exit(128 + signum)

    for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(sig, on_sig)

    try:
        r_ready, w_ready = os.pipe()
        os.set_inheritable(w_ready, True)
        bridge_argv = [
            PYTHON, "-I", "-S", tools["pdeath"], str(my_pid),
            PYTHON, "-I", tools["sse_progress"],
            "--progress-file", args.progress_file,
            "--bridge", tools["bridge"], "--",
            "--sock", os.path.join(sock_dir, "b.sock"),
            "--ready-fd", str(w_ready),
            "--upstream", cfg["upstream"],
            "--model", cfg["model"],
            "--log", bridge_log,
            "--key-stdin",
            "--idle-secs", "600",
            "--block-aux",
            "--lifetime", "43200",
            "--max-requests", "800",
            "--max-body", "4194304",
            "--max-out", "33554432",
            "--max-total-in", "134217728",
            "--max-total-out", "134217728",
        ]
        try:
            bridge = subprocess.Popen(
                bridge_argv,
                stdin=subprocess.PIPE,
                stdout=subprocess.DEVNULL,
                pass_fds=(w_ready,),
            )
        finally:
            os.close(w_ready)
        try:
            bridge.stdin.write((key + "\n").encode("ascii"))
            bridge.stdin.flush()
            bridge.stdin.close()
        except OSError:
            pass
        key = ""

        if not wait_bridge_ready(r_ready, bridge, BRIDGE_READY_TIMEOUT):
            fail(75, "bridge did not report ready")

        bwrap_argv = [
            PYTHON, "-I", "-S", tools["pdeath"], str(my_pid),
            BWRAP, "--unshare-all", "--die-with-parent", "--new-session",
            "--ro-bind", "/usr", "/usr",
            "--symlink", "usr/lib", "/lib",
            "--symlink", "usr/lib64", "/lib64",
            "--symlink", "usr/bin", "/bin",
            "--symlink", "usr/sbin", "/sbin",
            "--ro-bind", "/etc/ld.so.cache", "/etc/ld.so.cache",
            "--ro-bind", tools["passwd"], "/etc/passwd",
            "--ro-bind", tools["group"], "/etc/group",
            "--proc", "/proc",
            "--dev", "/dev",
            "--tmpfs", "/tmp",
            "--clearenv",
            "--setenv", "PATH", "/opt/node-bin:/usr/bin:/bin",
            "--setenv", "SHELL", "/bin/sh",
            "--setenv", "HOME", "/sbhome",
            "--setenv", "XDG_CONFIG_HOME", "/sbhome/.config",
            "--setenv", "XDG_DATA_HOME", "/sbhome/.local/share",
            "--setenv", "XDG_CACHE_HOME", "/sbhome/.cache",
            "--setenv", "XDG_STATE_HOME", "/sbhome/.local/state",
            # Non-secret provider placeholder: real upstream key exists only in host bridge.
            "--setenv", "NINEROUTER_API_KEY", "synthetic",
            "--setenv", "OPENCODE_DISABLE_MODELS_FETCH", "1",
            "--setenv", "OPENCODE_DISABLE_AUTOUPDATE", "1",
            "--setenv", "OPENCODE_DISABLE_FREE_MODELS", "1",
            "--setenv", "OPENCODE_DISABLE_FILEWATCHER", "1",
            "--setenv", "OPENCODE_DISABLE_CLAUDE_CODE_SKILLS", "1",
            "--ro-bind", tools["opencode"], "/opt/opencode",
            "--ro-bind", tools["node"], "/opt/node-bin/node",
            "--ro-bind", tools["relay"], "/relay.py",
            "--ro-bind", sock_dir, "/bridge",
            "--tmpfs", "/sbhome",
            "--dir", "/sbhome/.config/opencode",
            "--ro-bind", opencode_cfg, "/sbhome/.config/opencode/opencode.jsonc",
            "--bind", repo, "/work/site",
            "--ro-bind", os.path.join(repo, ".git"), "/work/site/.git",
            "--chdir", "/work/site",
        ]
        if plan_dir is not None:
            bwrap_argv += ["--bind", plan_dir, plan_dir]
        bwrap_argv += [
            "--",
            PYTHON, "-I", "/relay.py", "/bridge/b.sock", "18080", "--",
            "/opt/opencode", "run", "--standalone", "--format", "json", "--archived",
            "--model", f"9router/{cfg['model']}", "--log-level", "info", args.prompt,
        ]
        worker = subprocess.Popen(bwrap_argv, stdin=subprocess.DEVNULL)
        while worker.poll() is None:
            if bridge.poll() is not None:
                fail(75, "bridge exited while the worker was running")
            time.sleep(0.05)
        rc = worker.returncode
        sys.exit(128 - rc if rc < 0 else rc)
    finally:
        cleanup()


if __name__ == "__main__":
    main()
