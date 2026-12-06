# Runs INSIDE the no-network sandbox: 127.0.0.1:PORT -> one fixed Unix socket. No policy here; the host bridge enforces it.
# This side only keeps itself bounded: few simultaneous connections, idle sockets time out.
# Optional `-- CMD [ARG...]` runs the worker only after 127.0.0.1:PORT is bound and listening, avoiding shell races.
import socket, subprocess, sys, threading

if len(sys.argv) < 3:
    sys.exit("usage: relay.py UNIX_SOCK PORT [-- CMD [ARG...]]")
U, P = sys.argv[1], int(sys.argv[2])
CMD = None
if len(sys.argv) > 3:
    if sys.argv[3] != "--" or len(sys.argv) < 5:
        sys.exit("usage: relay.py UNIX_SOCK PORT [-- CMD [ARG...]]")
    CMD = sys.argv[4:]
CAP, IDLE = 4, 90
slots = threading.BoundedSemaphore(CAP)
def pump(a, b):
    try:
        while d := a.recv(65536):
            b.sendall(d)
    except OSError:
        pass
    try:
        b.shutdown(socket.SHUT_WR)
    except OSError:
        pass
def serve(c):
    u = socket.socket(socket.AF_UNIX)
    c.settimeout(IDLE); u.settimeout(IDLE)
    try:
        u.connect(U)
        t = threading.Thread(target=pump, args=(u, c), daemon=True); t.start()
        pump(c, u); t.join()
    except OSError:
        pass
    finally:
        c.close(); u.close(); slots.release()
def accept_loop(l):
    while True:
        try:
            c, _ = l.accept()
        except OSError:
            break
        if slots.acquire(blocking=False):
            threading.Thread(target=serve, args=(c,), daemon=True).start()
        else:
            c.close()
l = socket.socket(); l.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
l.bind(("127.0.0.1", P)); l.listen(8)
if CMD is None:
    accept_loop(l)
else:
    threading.Thread(target=accept_loop, args=(l,), daemon=True).start()
    rc = subprocess.run(CMD).returncode
    l.close()
    sys.exit(128 - rc if rc < 0 else rc)
