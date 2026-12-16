#![allow(dead_code)]

use std::fs::{self, DirBuilder};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn scratch_dir(prefix: &str, name: &str) -> PathBuf {
    let base = std::env::var_os("LMLOOP_TEST_TMP")
        .map_or_else(|| PathBuf::from("/tmp/opencode"), PathBuf::from);
    let dir = base.join(format!("lmloop-{prefix}-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    dir
}

pub fn mkdir_private(p: &Path) {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
        .unwrap();
}

pub fn write_private(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

pub fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

pub fn init_git(repo: &Path) {
    git_in(repo, &["init", "-q", "-b", "main"]);
    git_in(repo, &["config", "user.name", "t"]);
    git_in(repo, &["config", "user.email", "t@example.com"]);
}

pub fn lmloop_cmd(work_dir: &Path, state_dir: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_lmloop"));
    c.env_remove("LMLOOP_RUST_STATE_ROOT")
        .arg("--state-root")
        .arg(state_dir)
        .current_dir(work_dir);
    c
}
