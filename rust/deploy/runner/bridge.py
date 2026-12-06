#!/usr/bin/env python3
"""Pinned one-endpoint relay: Unix socket -> one upstream URL. Stdlib only.
Allows exactly POST <path> with JSON body whose "model" == pinned model; caps body size,
request count, concurrency, per-request time and response size. Injects the upstream key
(read from stdin, never argv/env/disk), forwards no client headers, hides upstream error
bodies, logs metadata only (never headers, bodies or the key)."""
import argparse, http.client, json, os, socket, stat, sys, threading, time
from http.server import BaseHTTPRequestHandler, HTTPServer
from socketserver import ThreadingMixIn
from urllib.parse import urlsplit


class Deny(Exception):
    pass


def classify(j):
    """Metadata only (counts and booleans; no prompt text is kept). The worker agent always sends tools;
    OpenCode's hidden title/summary/compaction agents send none."""
    m = j.get("messages") if isinstance(j.get("messages"), list) else []
    sysmsg = " ".join(str(x.get("content"))[:4000].lower() for x in m if isinstance(x, dict) and x.get("role") == "system")
    hint = next((k for k in ("title", "summar", "compact") if k in sysmsg), None)
    nt = len(j["tools"]) if isinstance(j.get("tools"), list) else 0
    return {"kind": "main" if nt else "aux", "tools": nt, "msgs": len(m), "stream": j.get("stream") is True, "hint": hint}


class Bridge(ThreadingMixIn, HTTPServer):
    address_family = socket.AF_UNIX
    daemon_threads = True
    request_queue_size = 8

    def server_bind(self):  # HTTPServer's version assumes (host, port)
        self.socket.bind(self.server_address)
        os.chmod(self.server_address, 0o600)
        self.server_name, self.server_port = "bridge", 0

    def log(self, r):  # bounded: past max_log bytes only one marker line is ever written
        if self.logf is None:
            return
        line = json.dumps(r) + "\n"
        with self.loglock:
            if self.log_full:
                return
            if self.log_bytes + len(line) > self.max_log:
                self.log_full, line = True, json.dumps({"log": "cap reached; further lines dropped"}) + "\n"
            self.logf.write(line)
            self.log_bytes += len(line)

    def reject(self, why):  # every refusal spends one unit; at the budget the bridge goes silent and closes every connection
        with self.lock:
            self.rejects += 1
            trip = self.rejects == self.max_rejects
            self.closed = self.closed or trip
        if trip:
            self.log({"closed": "reject budget", "last": why, "ts": round(time.time(), 3)})

    def process_request(self, request, client_address):  # shed load before a thread exists
        if self.closed:
            return self.shutdown_request(request)
        if not self.conns.acquire(blocking=False):
            self.reject("connection cap")
            return self.shutdown_request(request)
        super().process_request(request, client_address)

    def process_request_thread(self, request, client_address):
        try:
            super().process_request_thread(request, client_address)
        finally:
            self.conns.release()

    def handle_error(self, request, client_address):  # default prints a traceback per failure to stderr
        pass


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"  # close-delimited body: SSE streams straight through
    server_version, sys_version = "bridge", ""
    timeout = 10  # per-recv ceiling; also bounds a write to a peer that stopped reading

    def log_message(self, *a):
        pass

    def log_error(self, *a):  # http.server's own refusals (bad request line, 414, 431, 501, request timeout)
        self.server.reject("parse")
        self.server.log({"err": "parse", "ts": round(time.time(), 3)})

    def handle_one_request(self):  # absolute deadline for request line + headers + body, trickle-proof
        self.rd = threading.Timer(self.server.read_secs, self.expire)
        self.rd.daemon = True
        self.rd.start()
        try:
            super().handle_one_request()
        finally:
            self.rd.cancel()

    def expire(self):
        self.server.reject("read deadline")
        try:
            self.connection.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass

    def reply(self, code, msg):
        b = json.dumps({"error": msg}).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    def go(self):
        s, t0 = self.server, time.monotonic()
        r = {"status": 0, "model_ok": None, "in": 0, "out": 0}
        try:
            self.forward(s, t0, r)
        except Deny as d:
            r["status"] = d.args[0]
            s.reject(d.args[1])
            self.reply(*d.args)
        except Exception as e:  # never echo exception text: it can carry URLs/headers
            r["err"] = type(e).__name__
            if "kind" not in r:  # failed while reading the request, before anything was forwarded
                s.reject(r["err"])
            if not r["status"]:
                r["status"] = 502
                self.reply(502, "bridge error")
        finally:
            r.update(ts=round(time.time(), 3), method=self.command[:8], path=self.path[:80],
                     ms=int((time.monotonic() - t0) * 1000))
            s.log(r)

    do_GET = do_HEAD = do_PUT = do_DELETE = do_PATCH = do_OPTIONS = do_POST = go

    def forward(self, s, t0, r):
        if self.command != "POST":
            raise Deny(405, "method not allowed")
        if self.path != s.path:
            raise Deny(403, "path not allowed")
        if "Transfer-Encoding" in self.headers:
            raise Deny(411, "content-length required")
        try:
            n = int(self.headers["Content-Length"])
        except (TypeError, ValueError):
            raise Deny(411, "content-length required")
        if not 0 <= n <= s.max_body:
            raise Deny(413, "body too large")
        body = self.rfile.read(n)
        self.rd.cancel()
        r["in"] = len(body)
        if len(body) != n:
            raise Deny(400, "short body")
        try:
            model = json.loads(body)["model"]
        except (ValueError, KeyError, TypeError):
            raise Deny(400, "bad body")
        r["model_ok"] = model == s.model
        if not r["model_ok"]:
            raise Deny(403, "model not allowed")
        r.update(classify(json.loads(body)))
        if r["kind"] != "main" and s.block_aux:  # local refusal: never counted, never sent upstream
            r["blocked"] = True
            raise Deny(403, "auxiliary request blocked")
        with s.lock:
            if s.timed_out:  # fail closed: after one upstream timeout nothing else is ever forwarded
                r["blocked"] = "latched"
                raise Deny(403, "forwarding closed after upstream timeout")
            if s.count >= s.max_requests:
                raise Deny(429, "request budget exhausted")
            if s.active >= s.max_concurrent:
                raise Deny(429, "busy")
            if s.tin + len(body) > s.max_total_in:
                raise Deny(429, "input budget exhausted")
            s.count += 1
            s.active += 1
            s.tin += len(body)
        try:
            self.relay(s, None if s.idle_secs else t0 + s.max_secs, body, r)
        finally:
            with s.lock:
                s.active -= 1

    def relay(self, s, deadline, body, r):
        u = s.upstream
        C = http.client.HTTPSConnection if u.scheme == "https" else http.client.HTTPConnection
        c = C(u.hostname, u.port, timeout=s.idle_secs or s.max_secs)  # idle mode: this is the per-recv timeout, renewed by every read
        try:
            h = {"Content-Type": "application/json", "Accept": "*/*"}
            if s.key:
                h["Authorization"] = "Bearer " + s.key
            c.request("POST", u.path, body, h)
            resp = c.getresponse()
            if resp.status != 200:
                st = resp.status if 400 <= resp.status < 600 else 502
                r["status"] = st
                raise Deny(st, "upstream error")
            r["status"] = 200
            self.send_response(200)
            self.send_header("Content-Type", resp.getheader("Content-Type", "application/json"))
            self.send_header("Cache-Control", "no-cache")
            self.end_headers()
            while True:
                if r["out"] >= s.max_out or s.tout >= s.max_total_out:  # cut the stream and close forwarding for good
                    r["err"] = "out_cap"
                    s.timed_out = True
                    break
                if deadline:
                    left = deadline - time.monotonic()
                    if left <= 0:
                        r["err"] = "deadline"
                        s.timed_out = True
                        break
                    c.sock.settimeout(left)
                chunk = resp.read1(8192)
                if not chunk:
                    break
                self.wfile.write(chunk)
                self.wfile.flush()
                r["out"] += len(chunk)
                with s.lock:
                    s.tout += len(chunk)
        except (OSError, http.client.HTTPException):  # idle timeout, reset, truncated body: latch, never retry
            s.timed_out = True
            raise
        finally:
            c.close()


def open_log(path):
    """Create/append private 0600 regular file without following symlinks."""
    parent = os.path.dirname(os.path.abspath(path))
    if os.path.realpath(parent) != parent:
        sys.exit("log rejected: parent directory must not traverse symlinks")
    flags = os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK
    try:
        fd = os.open(path, flags, 0o600)
    except OSError as e:
        sys.exit(f"log rejected: {e.strerror or e}")
    try:
        st = os.fstat(fd)
        if (
            not stat.S_ISREG(st.st_mode)
            or st.st_uid != os.geteuid()
            or st.st_nlink != 1
            or (st.st_mode & 0o177) != 0
        ):
            raise ValueError("must be private 0600 regular file, owned by us, one link")
        return os.fdopen(fd, "a", buffering=1, encoding="utf-8")
    except BaseException:
        os.close(fd)
        raise


def main():
    a = argparse.ArgumentParser()
    a.add_argument("--sock", required=True)
    a.add_argument("--upstream", required=True, help="full URL incl. path, e.g. https://host/v1/chat/completions")
    a.add_argument("--model", required=True)
    a.add_argument("--path", default="/v1/chat/completions")
    a.add_argument("--log", default="", help="metadata log path (empty disables logging)")
    a.add_argument("--ready-fd", type=int, default=None, help="inherited writable fd receiving 'ready\\n' once listening")
    a.add_argument("--key-stdin", action="store_true", help="read upstream bearer key from stdin")
    a.add_argument("--max-body", type=int, default=1 << 20)
    a.add_argument("--max-out", type=int, default=16 << 20)
    a.add_argument("--max-requests", type=int, default=200)
    a.add_argument("--max-concurrent", type=int, default=2)
    a.add_argument("--max-secs", type=float, default=300, help="per-request wall time")
    a.add_argument("--idle-secs", type=float, default=0, help="if >0: no absolute per-request deadline; fail after this many seconds without upstream bytes")
    a.add_argument("--block-aux", action="store_true", help="refuse requests that carry no tools (title/summary/compaction)")
    a.add_argument("--lifetime", type=float, default=3600, help="bridge exits after this many seconds")
    a.add_argument("--max-total-in", type=int, default=8 << 20, help="request bytes forwarded, all requests")
    a.add_argument("--max-total-out", type=int, default=8 << 20, help="response bytes relayed, all requests")
    a.add_argument("--max-rejects", type=int, default=20, help="refusals (and malformed/stalled requests) before the bridge closes everything")
    a.add_argument("--max-conns", type=int, default=4, help="simultaneous connections handled; extras are closed unread")
    a.add_argument("--read-secs", type=float, default=10, help="absolute deadline to receive one whole request")
    a.add_argument("--max-log-bytes", type=int, default=65536)
    o = a.parse_args()
    key = sys.stdin.read().strip() if o.key_stdin else ""
    if o.key_stdin and not key:
        sys.exit("key rejected: empty")
    if any(ord(ch) < 33 or ord(ch) > 126 for ch in key):
        sys.exit("key rejected: must be printable ASCII, no whitespace")
    if o.ready_fd is not None and o.ready_fd < 3:
        sys.exit("ready-fd rejected: must be >= 3")
    logf = open_log(o.log) if o.log else None
    s = Bridge(o.sock, H)
    s.upstream, s.key, s.model, s.path = urlsplit(o.upstream), key, o.model, o.path
    s.max_body, s.max_out, s.max_requests = o.max_body, o.max_out, o.max_requests
    s.max_concurrent, s.max_secs, s.idle_secs = o.max_concurrent, o.max_secs, o.idle_secs
    s.block_aux = o.block_aux
    s.count = s.active = s.tin = s.tout = s.rejects = s.log_bytes = 0
    s.max_total_in, s.max_total_out, s.max_rejects, s.read_secs, s.max_log = o.max_total_in, o.max_total_out, o.max_rejects, o.read_secs, o.max_log_bytes
    s.timed_out = s.closed = s.log_full = False
    s.conns = threading.BoundedSemaphore(o.max_conns)
    s.lock, s.loglock = threading.Lock(), threading.Lock()
    s.logf = logf
    t = threading.Timer(o.lifetime, s.shutdown)
    t.daemon = True
    t.start()
    if o.ready_fd is not None:
        os.write(o.ready_fd, b"ready\n")
        os.close(o.ready_fd)
    print("bridge ready", flush=True)
    s.serve_forever()


if __name__ == "__main__":
    main()
