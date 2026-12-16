//! Pre-sandbox checkout guard for isolated worktrees under an approved root.
//!
//! Pure `std` validation with no Git subprocess invocation: verifies canonical
//! non-overlapping paths, private 0700 directories, bounded `.git` pointer and
//! config allowlist, absent dangerous Git metadata, no symlinks/hardlinks/remote
//! refs, and bounded `.git` tree size.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const MAX_NODES: usize = 50_000;
const ABSENT: &[&str] = &[
    "commondir",
    "gitdir",
    "config.worktree",
    "shallow",
    "objects/info/alternates",
    "objects/info/http-alternates",
    "info/grafts",
    "modules",
    "remotes",
];

use libc::{O_CLOEXEC, O_NOFOLLOW, O_NONBLOCK};

fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn read_small(path: &Path, cap: usize) -> Result<Vec<u8>, String> {
    let label = file_label(path);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        .open(path)
        .map_err(|_| format!("cannot read {label}"))?;
    let meta = file
        .metadata()
        .map_err(|_| format!("cannot read {label}"))?;
    if !meta.file_type().is_file() {
        return Err(format!("{label} is not a regular file"));
    }
    let mut buf = Vec::new();
    file.take((cap + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|_| format!("cannot read {label}"))?;
    if buf.len() > cap {
        return Err(format!("{label} too large"));
    }
    Ok(buf)
}

fn private_dir(path: &Path, what: &str) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|_| format!("{what} missing"))?;
    if !meta.file_type().is_dir() {
        return Err(format!("{what} is not a plain directory"));
    }
    if meta.uid() != unsafe { libc::geteuid() } || (meta.mode() & 0o077) != 0 {
        return Err(format!("{what} is not private to this user"));
    }
    Ok(())
}

fn is_canonical_normal(path: &Path) -> bool {
    fs::canonicalize(path).is_ok_and(|p| p.as_os_str() == path.as_os_str())
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn config_allowed(sec: &str, key: &str, val: &str) -> bool {
    match (sec, key) {
        ("core", "repositoryformatversion") => val == "0",
        ("core", "filemode") => val == "true" || val == "false",
        ("core", "bare") => val == "false",
        ("core", "logallrefupdates") => val == "true",
        ("core", "hookspath") => val == "/dev/null",
        ("user", "name") | ("user", "email") => true,
        _ => false,
    }
}

fn check_config(path: &Path) -> Result<(), String> {
    let data = read_small(path, 4096)?;
    let mut sec: Option<String> = None;
    for raw in data.split(|&b| b == b'\n') {
        let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
        let line_bytes = raw.trim_ascii();
        if line_bytes.is_empty() || line_bytes[0] == b'#' || line_bytes[0] == b';' {
            continue;
        }
        if !line_bytes.is_ascii() || line_bytes.ends_with(b"\\") {
            return Err("config has continuation or non-ASCII text".into());
        }
        let line = std::str::from_utf8(line_bytes)
            .map_err(|_| "config has continuation or non-ASCII text".to_string())?;
        if line.starts_with('[') && line.ends_with(']') {
            let inner = &line[1..line.len() - 1];
            if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_alphabetic()) {
                return Err("config line not allowed".into());
            }
            let s = inner.to_ascii_lowercase();
            if s != "core" && s != "user" {
                return Err(format!("config section [{s}] not allowed"));
            }
            sec = Some(s);
            continue;
        }
        let Some(cur_sec) = sec.as_deref() else {
            return Err("config line not allowed".into());
        };
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            return Err("config line not allowed".into());
        };
        let key_trimmed = raw_key.trim_end();
        if key_trimmed.is_empty() || !key_trimmed.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Err("config line not allowed".into());
        }
        let key = key_trimmed.to_ascii_lowercase();
        let val = raw_val.trim();
        if !config_allowed(cur_sec, &key, val) {
            return Err(format!("config key {cur_sec}.{key} not allowed"));
        }
    }
    Ok(())
}

fn check_with_limit(
    base: &Path,
    wt_root: &Path,
    cwd: &Path,
    max_nodes: usize,
) -> Result<(), String> {
    for (label, p) in [("base", base), ("wt_root", wt_root)] {
        if !is_canonical_normal(p) {
            return Err(format!("{label} is not absolute and normal"));
        }
    }
    if cwd.parent() != Some(wt_root) || !is_canonical_normal(cwd) {
        return Err("checkout is not a direct child of the approved worktree root".into());
    }
    if paths_overlap(base, wt_root) {
        return Err("base and worktree root must not overlap".into());
    }

    private_dir(wt_root, "worktree root")?;
    private_dir(cwd, "worktree checkout")?;

    let gitfile_bytes = read_small(&cwd.join(".git"), 1024)?;
    if !gitfile_bytes.is_ascii() {
        return Err("worktree .git pointer does not point into approved base repo".into());
    }
    let gitfile = std::str::from_utf8(&gitfile_bytes)
        .map_err(|_| "worktree .git pointer does not point into approved base repo".to_string())?
        .trim();
    let base_str = base
        .to_str()
        .ok_or_else(|| "base is not valid UTF-8".to_string())?;
    let prefix = format!("gitdir: {base_str}/.git/worktrees/");
    if !gitfile.starts_with(&prefix) || gitfile.contains('\n') || gitfile.contains('\r') {
        return Err("worktree .git pointer does not point into approved base repo".into());
    }
    let wt_name = &gitfile[prefix.len()..];
    if wt_name.is_empty()
        || wt_name == "."
        || wt_name == ".."
        || !wt_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("worktree .git pointer name is not safe".into());
    }

    private_dir(base, "base checkout")?;
    let git = base.join(".git");
    private_dir(&git, "base .git")?;

    for name in ABSENT {
        match fs::symlink_metadata(git.join(name)) {
            Ok(_) => return Err(format!(".git/{name} present")),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot inspect .git/{name}: {e}")),
        }
    }

    check_config(&git.join("config"))?;

    let packed_refs = git.join("packed-refs");
    match fs::symlink_metadata(&packed_refs) {
        Ok(_) => {
            let data = read_small(&packed_refs, 65_536)?;
            if data
                .windows(b" refs/remotes/".len())
                .any(|w| w == b" refs/remotes/")
            {
                return Err("packed remote-tracking refs".into());
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot inspect .git/packed-refs: {e}")),
    }

    let remotes_dir = git.join("refs/remotes");
    let mut stack: Vec<PathBuf> = vec![git];
    let mut n: usize = 0;
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).map_err(|e| format!("cannot read .git directory: {e}"))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("cannot read .git entry: {e}"))?;
            n += 1;
            if n > max_nodes {
                return Err(".git too large".into());
            }
            let p = entry.path();
            let st =
                fs::symlink_metadata(&p).map_err(|e| format!("cannot stat .git entry: {e}"))?;
            let ft = st.file_type();
            if ft.is_symlink() {
                return Err(".git contains a symlink".into());
            }
            if ft.is_file() {
                if st.nlink() > 1 {
                    return Err(".git contains a hardlinked file".into());
                }
                if p.starts_with(&remotes_dir) {
                    return Err("remote-tracking ref present".into());
                }
            } else if ft.is_dir() {
                stack.push(p);
            } else if ft.is_fifo() || ft.is_socket() || ft.is_char_device() || ft.is_block_device()
            {
                return Err(".git contains a special file".into());
            }
        }
    }

    Ok(())
}

pub(crate) fn check(base: &Path, wt_root: &Path, cwd: &Path) -> Result<(), String> {
    check_with_limit(base, wt_root, cwd, MAX_NODES)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let base = std::env::temp_dir();
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = base.join(format!(
                "lmloop-guard-{label}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            Self {
                path: fs::canonicalize(&path).unwrap(),
            }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn mkdir_700(p: &Path) {
        let mut missing = Vec::new();
        let mut cur = p;
        while !cur.exists() {
            missing.push(cur.to_path_buf());
            let Some(parent) = cur.parent() else { break };
            cur = parent;
        }
        for dir in missing.into_iter().rev() {
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::set_permissions(p, fs::Permissions::from_mode(0o700)).unwrap();
    }

    struct Fixture {
        _tmp: TempDir,
        base: PathBuf,
        wt_root: PathBuf,
        cwd: PathBuf,
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            let tmp = TempDir::new(label);
            let base = tmp.path.join("base");
            let wt_root = tmp.path.join("worktrees");
            let cwd = wt_root.join("run1");
            mkdir_700(&base.join(".git/worktrees/run1"));
            mkdir_700(&base.join(".git/refs/heads"));
            mkdir_700(&base.join(".git/objects"));
            mkdir_700(&cwd);
            fs::write(
                base.join(".git/config"),
                "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\tlogallrefupdates = true\n\thookspath = /dev/null\n[user]\n\tname = tester\n\temail = t@example.invalid\n",
            )
            .unwrap();
            fs::write(
                cwd.join(".git"),
                format!("gitdir: {}/.git/worktrees/run1\n", base.display()),
            )
            .unwrap();
            Self {
                _tmp: tmp,
                base,
                wt_root,
                cwd,
            }
        }
    }

    #[test]
    fn valid_linked_checkout_passes() {
        let fx = Fixture::new("ok");
        check(&fx.base, &fx.wt_root, &fx.cwd).unwrap();
    }

    #[test]
    fn rejects_non_canonical_or_non_child_paths() {
        let fx = Fixture::new("paths");
        assert!(check(Path::new("relative"), &fx.wt_root, &fx.cwd).is_err());
        assert!(check(&fx.base.join("."), &fx.wt_root, &fx.cwd).is_err());
        let trailing = PathBuf::from(format!("{}/", fx.base.display()));
        assert!(check(&trailing, &fx.wt_root, &fx.cwd).is_err());

        let nested = fx.cwd.join("sub");
        mkdir_700(&nested);
        assert!(check(&fx.base, &fx.wt_root, &nested).is_err());

        let sym_wt = fx._tmp.path.join("sym-wt");
        symlink(&fx.wt_root, &sym_wt).unwrap();
        assert!(check(&fx.base, &sym_wt, &sym_wt.join("run1")).is_err());
    }

    #[test]
    fn rejects_overlapping_base_and_wt_root() {
        let tmp = TempDir::new("overlap");
        let base = tmp.path.join("repo");
        let wt_root = base.join("wts");
        let cwd = wt_root.join("r1");
        mkdir_700(&base.join(".git/worktrees/r1"));
        mkdir_700(&cwd);
        fs::write(base.join(".git/config"), "[core]\n\tbare = false\n").unwrap();
        fs::write(
            cwd.join(".git"),
            format!("gitdir: {}/.git/worktrees/r1\n", base.display()),
        )
        .unwrap();
        let err = check(&base, &wt_root, &cwd).unwrap_err();
        assert!(err.contains("overlap"), "{err}");
    }

    #[test]
    fn rejects_non_private_directories() {
        let fx = Fixture::new("perms");
        fs::set_permissions(&fx.cwd, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(check(&fx.base, &fx.wt_root, &fx.cwd).is_err());
        fs::set_permissions(&fx.cwd, fs::Permissions::from_mode(0o700)).unwrap();

        fs::set_permissions(fx.base.join(".git"), fs::Permissions::from_mode(0o710)).unwrap();
        assert!(check(&fx.base, &fx.wt_root, &fx.cwd).is_err());
    }

    #[test]
    fn rejects_bad_worktree_git_pointer() {
        let fx = Fixture::new("gitptr");
        // Traversal
        fs::write(
            fx.cwd.join(".git"),
            format!(
                "gitdir: {}/.git/worktrees/../../escape\n",
                fx.base.display()
            ),
        )
        .unwrap();
        assert!(check(&fx.base, &fx.wt_root, &fx.cwd).is_err());

        // Dot name
        fs::write(
            fx.cwd.join(".git"),
            format!("gitdir: {}/.git/worktrees/.\n", fx.base.display()),
        )
        .unwrap();
        assert!(check(&fx.base, &fx.wt_root, &fx.cwd).is_err());

        // Multiline
        fs::write(
            fx.cwd.join(".git"),
            format!("gitdir: {}/.git/worktrees/run1\nextra\n", fx.base.display()),
        )
        .unwrap();
        assert!(check(&fx.base, &fx.wt_root, &fx.cwd).is_err());

        // Symlink .git file
        fs::remove_file(fx.cwd.join(".git")).unwrap();
        let target = fx._tmp.path.join("ptr");
        fs::write(
            &target,
            format!("gitdir: {}/.git/worktrees/run1\n", fx.base.display()),
        )
        .unwrap();
        symlink(&target, fx.cwd.join(".git")).unwrap();
        assert!(check(&fx.base, &fx.wt_root, &fx.cwd).is_err());
    }

    #[test]
    fn rejects_absent_metadata_even_as_dangling_symlink() {
        let fx = Fixture::new("absent");
        symlink("/nonexistent/target", fx.base.join(".git/commondir")).unwrap();
        let err = check(&fx.base, &fx.wt_root, &fx.cwd).unwrap_err();
        assert!(err.contains("commondir"), "{err}");
    }

    #[test]
    fn rejects_disallowed_config_sections_keys_and_syntax() {
        let fx = Fixture::new("cfg");
        let cfg = fx.base.join(".git/config");
        for bad in [
            "[remote \"origin\"]\n\turl = https://example.com\n",
            "[remote]\n\turl = https://example.com\n",
            "bare = false\n",
            "[core]\n\tfsmonitor = true\n",
            "[core]\n\thookspath = /tmp/hooks\n",
            "[core]\n\tbare = true\n",
            "[core]\n\tbare = false \\\n",
            "[user]\n\tname = \u{00e9}\n",
        ] {
            fs::write(&cfg, bad).unwrap();
            assert!(
                check(&fx.base, &fx.wt_root, &fx.cwd).is_err(),
                "accepted: {bad}"
            );
        }
    }

    #[test]
    fn rejects_symlinks_hardlinks_and_remote_refs() {
        let fx = Fixture::new("tree");
        let outside = fx._tmp.path.join("outside");
        fs::write(&outside, "x").unwrap();

        // Symlink inside .git
        let sym = fx.base.join(".git/objects/sym");
        symlink(&outside, &sym).unwrap();
        assert!(check(&fx.base, &fx.wt_root, &fx.cwd).is_err());
        fs::remove_file(&sym).unwrap();

        // Hardlink inside .git
        let hl = fx.base.join(".git/objects/hl");
        fs::hard_link(&outside, &hl).unwrap();
        assert!(check(&fx.base, &fx.wt_root, &fx.cwd).is_err());
        fs::remove_file(&hl).unwrap();

        // Loose remote-tracking ref
        mkdir_700(&fx.base.join(".git/refs/remotes/origin"));
        fs::write(fx.base.join(".git/refs/remotes/origin/main"), "deadbeef\n").unwrap();
        assert!(check(&fx.base, &fx.wt_root, &fx.cwd).is_err());
        fs::remove_dir_all(fx.base.join(".git/refs/remotes")).unwrap();

        // Packed remote-tracking ref
        fs::write(
            fx.base.join(".git/packed-refs"),
            "deadbeef refs/heads/main\ndeadbeef refs/remotes/origin/main\n",
        )
        .unwrap();
        assert!(check(&fx.base, &fx.wt_root, &fx.cwd).is_err());

        // Local-only packed-refs passes
        fs::write(
            fx.base.join(".git/packed-refs"),
            "deadbeef refs/heads/main\n",
        )
        .unwrap();
        check(&fx.base, &fx.wt_root, &fx.cwd).unwrap();
    }

    #[test]
    fn enforces_max_nodes_bound() {
        let fx = Fixture::new("bound");
        let err = check_with_limit(&fx.base, &fx.wt_root, &fx.cwd, 2).unwrap_err();
        assert!(err.contains("too large"), "{err}");
    }
}
