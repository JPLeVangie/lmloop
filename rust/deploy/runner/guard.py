"""Pinned pre-sandbox checkout guard for isolated worktrees under an approved root."""
import os, re, stat, sys

ALLOW = {
    "core": {
        "repositoryformatversion": {"0"},
        "filemode": {"true", "false"},
        "bare": {"false"},
        "logallrefupdates": {"true"},
        "hookspath": {"/dev/null"},
    },
    "user": {"name": None, "email": None},
}
ABSENT = ("commondir", "gitdir", "config.worktree", "shallow",
          "objects/info/alternates", "objects/info/http-alternates",
          "info/grafts", "modules", "remotes")
MAX_NODES = 50000


def refuse(why):
    print("REFUSED: " + why, file=sys.stderr)
    sys.exit(76)


def read_small(path, cap=4096):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
        with os.fdopen(fd, "rb") as f:
            if not stat.S_ISREG(os.fstat(f.fileno()).st_mode):
                refuse(f"{os.path.basename(path)} is not a regular file")
            data = f.read(cap + 1)
    except OSError:
        refuse(f"cannot read {os.path.basename(path)}")
    if len(data) > cap:
        refuse(f"{os.path.basename(path)} too large")
    return data


def private_dir(path, what):
    try:
        st = os.lstat(path)
    except OSError:
        refuse(f"{what} missing")
    if not stat.S_ISDIR(st.st_mode):
        refuse(f"{what} is not a plain directory")
    if st.st_uid != os.geteuid() or st.st_mode & 0o077:
        refuse(f"{what} is not private to this user")


def check_config(path):
    sec = None
    for raw in read_small(path).decode("ascii", "replace").splitlines():
        line = raw.strip()
        if not line or line[0] in "#;":
            continue
        if line.endswith("\\") or "\ufffd" in line:
            refuse("config has continuation or non-ASCII text")
        m = re.fullmatch(r"\[([A-Za-z]+)\]", line)
        if m:
            sec = m.group(1).lower()
            if sec not in ALLOW:
                refuse(f"config section [{sec}] not allowed")
            continue
        m = re.fullmatch(r"([A-Za-z]+)\s*=\s*(.*)", line)
        if not sec or not m:
            refuse("config line not allowed")
        key, val = m.group(1).lower(), m.group(2).strip()
        if key not in ALLOW[sec] or (ALLOW[sec][key] is not None and val not in ALLOW[sec][key]):
            refuse(f"config key {sec}.{key} not allowed")


def main(base, wt_root, cwd):
    for label, p in (("base", base), ("wt_root", wt_root)):
        if not os.path.isabs(p) or os.path.realpath(p) != p:
            refuse(f"{label} is not absolute and normal")
    if os.path.dirname(cwd) != wt_root or os.path.realpath(cwd) != cwd:
        refuse("checkout is not a direct child of the approved worktree root")
    private_dir(wt_root, "worktree root")
    private_dir(cwd, "worktree checkout")
    gitfile = read_small(cwd + "/.git", 1024).decode("ascii", "replace").strip()
    prefix = f"gitdir: {base}/.git/worktrees/"
    if not gitfile.startswith(prefix) or "\n" in gitfile:
        refuse("worktree .git pointer does not point into approved base repo")
    wt_name = gitfile[len(prefix):]
    if not re.fullmatch(r"[A-Za-z0-9._-]+", wt_name) or wt_name in (".", ".."):
        refuse("worktree .git pointer name is not safe")
    private_dir(base, "base checkout")
    git = base + "/.git"
    private_dir(git, "base .git")
    for name in ABSENT:
        if os.path.lexists(git + "/" + name):
            refuse(f".git/{name} present")
    check_config(git + "/config")
    if os.path.lexists(git + "/packed-refs") and b" refs/remotes/" in read_small(git + "/packed-refs", 65536):
        refuse("packed remote-tracking refs")
    n = 0
    for top, dirs, files in os.walk(git, followlinks=False):
        for name in dirs + files:
            n += 1
            p = top + "/" + name
            st = os.lstat(p)
            if n > MAX_NODES:
                refuse(".git too large")
            if stat.S_ISLNK(st.st_mode):
                refuse(".git contains a symlink")
            if stat.S_ISREG(st.st_mode) and st.st_nlink > 1:
                refuse(".git contains a hardlinked file")
            if p.startswith(git + "/refs/remotes/") and stat.S_ISREG(st.st_mode):
                refuse("remote-tracking ref present")


if __name__ == "__main__":
    if len(sys.argv) != 4:
        refuse("usage")
    main(sys.argv[1], sys.argv[2], sys.argv[3])
