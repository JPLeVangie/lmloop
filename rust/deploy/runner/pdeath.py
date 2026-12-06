"""exec CMD with PR_SET_PDEATHSIG=SIGKILL, failing closed if the parent is not EXPECTED_PPID.

usage: pdeath.py EXPECTED_PPID CMD [ARG...]   (EXPECTED_PPID captured by the caller before spawn)
       pdeath.py --is-armed                   (exit 0 iff this process already has pdeathsig KILL)
Order matters: arm first, then compare getppid(); a parent that dies after arming sends SIGKILL,
one that died before arming is caught by the compare. PID is unchanged across exec.
ponytail: only catches a dead parent whose children were reparented to init (ppid 1) or anywhere
!= EXPECTED; a caller that captures EXPECTED after it was already orphaned to a subreaper cannot be
detected here -- the spawner must supply the pid. Parent = creating thread (Linux semantics).
"""
import ctypes, os, signal, sys

PR_SET_PDEATHSIG, PR_GET_PDEATHSIG = 1, 2


def _libc():
    return ctypes.CDLL(None, use_errno=True)


def armed():
    v = ctypes.c_int(0)
    return _libc().prctl(PR_GET_PDEATHSIG, ctypes.byref(v), 0, 0, 0) == 0 and v.value == signal.SIGKILL


def arm(expected):
    if expected <= 1:
        raise SystemExit("pdeath: refusing expected parent <= 1")
    if _libc().prctl(PR_SET_PDEATHSIG, signal.SIGKILL, 0, 0, 0) != 0:
        raise SystemExit("pdeath: prctl failed")
    if os.getppid() != expected:
        raise SystemExit("pdeath: parent %d is not expected %d" % (os.getppid(), expected))


if __name__ == "__main__":
    a = sys.argv[1:]
    if a == ["--is-armed"]:
        sys.exit(0 if armed() else 1)
    if len(a) < 2 or not a[0].isdigit():
        sys.exit("usage: pdeath.py EXPECTED_PPID CMD [ARG...]")
    try:
        arm(int(a[0]))
    except SystemExit as e:
        print(e, file=sys.stderr)
        os._exit(77)
    os.execv(a[1], a[1:])
