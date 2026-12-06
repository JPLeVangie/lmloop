"""Local process fixtures, no network/model. Run: python3 rust/deploy/runner/test_pdeath.py"""
import os, signal, subprocess, sys, tempfile, time, unittest

D = os.path.dirname(os.path.abspath(__file__))
PD = os.path.join(D, "pdeath.py")
SH = ["/bin/sh", "-c"]


def alive(pid):
    try:
        os.kill(pid, 0)
        with open("/proc/%d/stat" % pid) as f:
            return f.read().rsplit(")", 1)[1].split()[0] != "Z"
    except OSError:
        return False


def wait(cond, t=5):
    end = time.time() + t
    while time.time() < end:
        if cond():
            return True
        time.sleep(0.02)
    return False


def read_pid(path):
    def complete():
        try:
            with open(path) as f:
                return f.read().endswith("\n")
        except FileNotFoundError:
            return False
    assert wait(complete), f"pid file not ready: {path}"
    with open(path) as f:
        return int(f.read())


class T(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.d = self.tmp.name
        self.kill = []

    def tearDown(self):
        for p in self.kill:
            try: os.kill(p, signal.SIGKILL)
            except OSError: pass
        self.tmp.cleanup()

    def f(self, n): return os.path.join(self.d, n)

    def test_rejects_bad_expected(self):
        for exp in ("0", "1", "x"):
            r = subprocess.run([sys.executable, PD, exp, "/bin/true"], capture_output=True)
            self.assertNotEqual(r.returncode, 0, exp)

    def test_wrong_ancestry(self):
        r = subprocess.run([sys.executable, PD, str(os.getpid() + 1), "/bin/true"], timeout=5)
        self.assertEqual(r.returncode, 77)
        # The deterministic non-init subreaper race is tested against Rust's pre_exec hook.

    def test_live_parent_exec_keeps_pid(self):
        code = ('import ctypes,os; s=ctypes.c_int(); '
                'assert ctypes.CDLL(None).prctl(2,ctypes.byref(s),0,0,0)==0; '
                'print(os.getpid(),s.value,flush=True)')
        with subprocess.Popen([sys.executable, PD, str(os.getpid()),
                               sys.executable, "-c", code], stdout=subprocess.PIPE,
                              text=True) as child:
            output, _ = child.communicate(timeout=5)
            self.assertEqual(child.returncode, 0)
            self.assertEqual(tuple(map(int, output.split())), (child.pid, signal.SIGKILL))

    def test_parent_death_kills_direct_child_but_descendant_needs_group_sweep(self):
        env = dict(os.environ, PD=PD, PY=sys.executable, C=self.f("c"), G=self.f("g"))
        # P -> pdeath(expected=P, backgrounded so ppid is P) -> exec sh C -> sleep G
        body = ('"$PY" "$PD" $$ /bin/sh -c \'echo $$ > "$C"; sleep 60 & echo $! > "$G"; wait\' & wait')
        p = subprocess.Popen(SH + [body], env=env, start_new_session=True)
        c = read_pid(self.f("c")); g = read_pid(self.f("g")); self.kill += [c, g]
        self.assertTrue(alive(c))
        os.kill(p.pid, signal.SIGKILL); p.wait()
        self.assertTrue(wait(lambda: not alive(c)), "child survived parent death")
        self.assertTrue(alive(g))  # bare descendant has no pdeathsig; launcher relies on group kill
        os.killpg(p.pid, signal.SIGKILL)
        self.assertTrue(wait(lambda: not alive(g)))

    def test_launcher_has_no_environment_marker_bypass(self):
        lp = os.path.join(D, "launcher.py")
        with open(lp) as source:
            src = source.read()
            self.assertNotIn("LMLOOP_PDEATH", src)
            self.assertNotIn("LMLOOP_RUNNER_CONF", src)
        r = subprocess.run([lp], capture_output=True, timeout=5)
        self.assertEqual(r.returncode, 2)


if __name__ == "__main__":
    unittest.main()
