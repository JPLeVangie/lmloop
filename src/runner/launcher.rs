//! Pinned worker launcher (`lmloop runner launch`): Pi default + OpenCode option.
//!
//! No shell, no sourced config. Verifies pinned binaries/trees, runs checkout
//! guard, fetches upstream key from vault helper, spawns host bridge, then runs
//! the worker inside `bwrap --unshare-all --die-with-parent --new-session`.

use crate::strict_json::deserialize_strict_json;
use clap::Args;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::FromRawFd;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering, compiler_fence};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const BWRAP: &str = "/usr/bin/bwrap";
const CRITIC_UPSTREAM: &str = "https://9router.levangie.dev/v1/chat/completions";
const CRITIC_MODEL_PREFIX: &str = "pc-llama-swap/";
const RESERVED_SANDBOX_PREFIXES: &[&str] = &[
    "/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc", "/proc", "/dev", "/opt", "/work", "/bridge",
    "/sbhome", "/sbcfg",
];
const PI_TOOLS_ALLOWLIST: &[&str] = &["read", "bash", "edit", "write", "grep", "find", "ls"];
/// Max output tokens for the shared 96 Ki-token slot (pi `maxTokens`), paired with
/// `protocol::CONTEXT_WINDOW`.
pub const MAX_TOKENS: u64 = 16_384;
const BRIDGE_READY_TIMEOUT: Duration = Duration::from_secs(30);
const VAULT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_DIR_ENTRIES: usize = 10_000;
const MAX_DIR_BYTES: u64 = 512 * 1024 * 1024; // the optional browser is ~290 MiB
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
static SIGNAL_NUM: AtomicI32 = AtomicI32::new(0);
const SIGNALS: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];

#[derive(Args)]
pub struct LaunchArgs {
    /// Private 0600/0400 runner.json config
    #[arg(long, value_name = "PATH")]
    pub config: PathBuf,
    /// Private 0700 project config directory
    #[arg(long, value_name = "DIR")]
    pub project_dir: PathBuf,
    /// Private 0600/0400 progress file
    #[arg(long, value_name = "PATH")]
    pub progress_file: PathBuf,
    /// Optional plan.md path in a private per-run directory
    #[arg(long, value_name = "PATH")]
    pub plan_file: Option<PathBuf>,
    /// Optional findings.md path in the same plan directory
    #[arg(long, value_name = "PATH")]
    pub findings_file: Option<PathBuf>,
    /// Metadata log path (default: <progress_file>.bridge.log; empty disables)
    #[arg(long, value_name = "PATH")]
    pub bridge_log: Option<String>,
    /// Internal per-run context window override from trusted policy (32768..=1048576)
    #[arg(long, value_name = "TOKENS", hide = true)]
    pub context_window: Option<u64>,
    /// Internal local-only enforcement: require Pi harness, pc-llama-swap/<id> model,
    /// and https://9router.levangie.dev/v1/chat/completions upstream
    #[arg(long, hide = true)]
    pub local_only: bool,
    /// Internal read-only local critic model override (`pc-llama-swap/<id>`)
    #[arg(long, value_name = "MODEL", hide = true)]
    pub critic_model: Option<String>,
    /// Internal critic image-input opt-in (requires --critic-model)
    #[arg(long, hide = true)]
    pub critic_image: bool,
    /// Internal anonymous comparison peer worktree path (absolute sibling approved worktree)
    #[arg(long, value_name = "DIR", hide = true)]
    pub compare_peer: Option<PathBuf>,
    /// Internal swap of /work/site and /work/other mounts (requires --compare-peer)
    #[arg(long, hide = true)]
    pub swap_pair: bool,
    /// Worker prompt
    #[arg(allow_hyphen_values = true)]
    pub prompt: String,
}

type LResult<T> = Result<T, (u8, String)>;

fn fail76<T>(msg: impl Into<String>) -> LResult<T> {
    Err((76, msg.into()))
}

fn fail75<T>(msg: impl Into<String>) -> LResult<T> {
    Err((75, msg.into()))
}

fn digest_hex(h: Sha256) -> String {
    let mut out = String::with_capacity(64);
    for b in h.finalize() {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn hash_bytes(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    digest_hex(h)
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    if ab.len() != bb.len() {
        return false;
    }
    ab.iter()
        .zip(bb.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

// --- Path, permission & hash helpers ---

fn check_abs_canonical(path: &Path, what: &str) -> LResult<PathBuf> {
    let raw = path.as_os_str().as_bytes();
    if raw.is_empty() || raw.contains(&0) || !path.is_absolute() {
        return fail76(format!("{what} must be an absolute canonical path"));
    }
    let canon = fs::canonicalize(path)
        .map_err(|_| (76, format!("{what} must be an absolute canonical path")))?;
    if canon.as_os_str() != path.as_os_str() {
        return fail76(format!("{what} must be an absolute canonical path"));
    }
    Ok(canon)
}

fn check_private_dir(path: &Path, what: &str) -> LResult<PathBuf> {
    let canon = check_abs_canonical(path, what)?;
    let meta = fs::symlink_metadata(&canon).map_err(|_| (76, format!("{what} missing")))?;
    let euid = unsafe { libc::geteuid() };
    if !meta.file_type().is_dir() || meta.uid() != euid || (meta.mode() & 0o077) != 0 {
        return fail76(format!(
            "{what} must be a private 0700 directory owned by this user"
        ));
    }
    Ok(canon)
}

fn read_private_file(path: &Path, what: &str, cap: usize) -> LResult<Vec<u8>> {
    let canon = check_abs_canonical(path, what)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&canon)
        .map_err(|_| (76, format!("cannot open {what}")))?;
    let meta = file
        .metadata()
        .map_err(|_| (76, format!("cannot open {what}")))?;
    let euid = unsafe { libc::geteuid() };
    if !meta.file_type().is_file()
        || meta.uid() != euid
        || meta.nlink() != 1
        || (meta.mode() & 0o077) != 0
    {
        return fail76(format!(
            "{what} must be a private 0600/0400 regular file, owned by us, one link"
        ));
    }
    let mut buf = Vec::new();
    file.take((cap + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|_| (76, format!("cannot open {what}")))?;
    if buf.len() > cap {
        return fail76(format!("{what} too large"));
    }
    Ok(buf)
}

pub fn hash_file(path: &Path) -> Result<String, String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(digest_hex(h))
}

fn verify_pinned_file(
    path: &Path,
    expected_hex: &str,
    what: &str,
    executable: bool,
) -> LResult<PathBuf> {
    let canon = check_abs_canonical(path, what)?;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&canon)
        .map_err(|_| (76, format!("cannot open pinned {what}")))?;
    let meta = file
        .metadata()
        .map_err(|_| (76, format!("cannot open pinned {what}")))?;
    if !meta.file_type().is_file() {
        return fail76(format!("pinned {what} is not a regular file"));
    }
    if meta.mode() & 0o022 != 0 {
        return fail76(format!("pinned {what} must not be group/other writable"));
    }
    if executable && (meta.mode() & 0o111 == 0) {
        return fail76(format!("pinned {what} is not executable"));
    }
    let mut h = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|_| (76, format!("cannot read pinned {what}")))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    if !ct_eq(&digest_hex(h), expected_hex) {
        return fail76(format!("sha256 mismatch for {what}"));
    }
    Ok(canon)
}

pub fn hash_dir_tree(path: &Path) -> Result<String, String> {
    let root_meta =
        fs::symlink_metadata(path).map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
    if !root_meta.file_type().is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    if root_meta.mode() & 0o022 != 0 {
        return Err(format!(
            "{} must not be group/other writable",
            path.display()
        ));
    }
    let mut h = Sha256::new();
    let mut entries = 0usize;
    let mut total_bytes = 0u64;
    walk_dir_hash(path, Path::new(""), &mut h, &mut entries, &mut total_bytes)?;
    Ok(digest_hex(h))
}

fn walk_dir_hash(
    abs_dir: &Path,
    rel_dir: &Path,
    h: &mut Sha256,
    entries: &mut usize,
    total_bytes: &mut u64,
) -> Result<(), String> {
    let mut children: Vec<(Vec<u8>, PathBuf, PathBuf)> = Vec::new();
    for entry in
        fs::read_dir(abs_dir).map_err(|e| format!("read_dir {}: {e}", abs_dir.display()))?
    {
        let entry = entry.map_err(|e| format!("read_dir entry: {e}"))?;
        let name = entry.file_name();
        let abs_child = entry.path();
        let rel_child = if rel_dir.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            rel_dir.join(&name)
        };
        children.push((name.as_bytes().to_vec(), abs_child, rel_child));
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (_, abs_child, rel_child) in children {
        *entries += 1;
        if *entries > MAX_DIR_ENTRIES {
            return Err("pinned directory exceeds max entries".into());
        }
        let meta = fs::symlink_metadata(&abs_child)
            .map_err(|e| format!("stat {}: {e}", abs_child.display()))?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Err(format!(
                "symlink not allowed in pinned dir: {}",
                abs_child.display()
            ));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(format!(
                "group/other writable entry in pinned dir: {}",
                abs_child.display()
            ));
        }
        if ft.is_dir() {
            h.update(b"D\0");
            h.update(rel_child.as_os_str().as_bytes());
            h.update(b"\n");
            walk_dir_hash(&abs_child, &rel_child, h, entries, total_bytes)?;
        } else if ft.is_file() {
            let mut f = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(&abs_child)
                .map_err(|e| format!("open {}: {e}", abs_child.display()))?;
            let fmeta = f
                .metadata()
                .map_err(|e| format!("fstat {}: {e}", abs_child.display()))?;
            if !fmeta.file_type().is_file() || (fmeta.mode() & 0o022) != 0 {
                return Err(format!(
                    "non-regular or writable file in pinned dir: {}",
                    abs_child.display()
                ));
            }
            let len = fmeta.len();
            *total_bytes = total_bytes
                .checked_add(len)
                .ok_or_else(|| "pinned directory size overflow".to_string())?;
            if *total_bytes > MAX_DIR_BYTES {
                return Err("pinned directory exceeds 512 MiB limit".into());
            }
            h.update(rel_child.as_os_str().as_bytes());
            h.update(b"\0");
            h.update(len.to_le_bytes());
            h.update(b"\0");
            let mut buf = [0u8; 65536];
            let mut read_total = 0u64;
            loop {
                let n = f
                    .read(&mut buf)
                    .map_err(|e| format!("read {}: {e}", abs_child.display()))?;
                if n == 0 {
                    break;
                }
                read_total += n as u64;
                if read_total > len {
                    return Err("file grew during pinned dir hash".into());
                }
                h.update(&buf[..n]);
            }
            if read_total != len {
                return Err("file shrank during pinned dir hash".into());
            }
            h.update(b"\n");
        } else {
            return Err(format!(
                "non-regular entry in pinned dir: {}",
                abs_child.display()
            ));
        }
    }
    Ok(())
}

fn verify_pinned_dir(path: &Path, expected_hex: &str, what: &str) -> LResult<PathBuf> {
    let canon = check_abs_canonical(path, what)?;
    let cli_meta = fs::symlink_metadata(canon.join("cli.js"))
        .map_err(|_| (76, format!("{what} missing cli.js")))?;
    if !cli_meta.file_type().is_file() {
        return fail76(format!("{what}/cli.js is not a regular file"));
    }
    let digest = hash_dir_tree(&canon).map_err(|e| (76, format!("{what}: {e}")))?;
    if !ct_eq(&digest, expected_hex) {
        return fail76(format!("sha256 mismatch for {what}"));
    }
    Ok(canon)
}

fn overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

// --- Config & policy validation ---

#[derive(Debug, Clone, PartialEq, Eq)]
enum Harness {
    Pi {
        pi_bundle: PathBuf,
        pi_package_json: PathBuf,
        pi_tools: Vec<String>,
        pi_models_sha: String,
    },
    Opencode {
        opencode: PathBuf,
        opencode_config_sha: String,
    },
}

struct RunnerConfig {
    node: PathBuf,
    upstream: String,
    model: String,
    builder_model: Option<String>,
    vault_env: PathBuf,
    vault_profile: String,
    /// Optional pinned playwright-core tree with a browser inside, read-only at /opt/browser.
    browser: Option<PathBuf>,
    harness: Harness,
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_profile(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn validate_upstream(raw: &str) -> Result<(), String> {
    if raw.is_empty() || raw.bytes().any(|b| !(33..=126).contains(&b)) {
        return Err("upstream URL is not valid".into());
    }
    let u = reqwest::Url::parse(raw).map_err(|_| "upstream URL is not valid".to_string())?;
    if !matches!(u.scheme(), "https" | "http")
        || u.host_str().is_none()
        || u.path().is_empty()
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
    {
        return Err("upstream URL is not valid".into());
    }
    if u.scheme() == "http" {
        let host = u.host_str().unwrap_or("");
        if !matches!(host, "127.0.0.1" | "[::1]" | "localhost") {
            return Err("plaintext http upstream is allowed only on loopback".into());
        }
    }
    Ok(())
}

fn req_str<'a>(obj: &'a Map<String, Value>, key: &str) -> LResult<&'a str> {
    let s = obj
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| (76, format!("invalid runner config field: {key}")))?;
    if s.is_empty() || s.contains('\0') {
        return fail76(format!("invalid runner config field: {key}"));
    }
    Ok(s)
}

fn parse_runner_config(raw: &[u8]) -> LResult<(RunnerConfig, Map<String, Value>)> {
    let val = deserialize_strict_json(raw)
        .map_err(|e| (76, format!("invalid runner config JSON: {e}")))?;
    let obj = val
        .as_object()
        .ok_or_else(|| (76, "runner config must be a JSON object".to_string()))?;

    let harness_name = match obj.get("harness") {
        None => "pi",
        Some(v) => v
            .as_str()
            .ok_or_else(|| (76, "invalid runner config field: harness".to_string()))?,
    };
    if !matches!(harness_name, "pi" | "opencode") {
        return fail76(format!("unsupported harness: {harness_name}"));
    }

    let node_s = req_str(obj, "node")?;
    let upstream = req_str(obj, "upstream")?.to_string();
    let model = req_str(obj, "model")?.to_string();
    let builder_model = match obj.get("builder_model") {
        None => None,
        Some(Value::String(m)) if is_valid_local_critic_model(m) => Some(m.clone()),
        _ => return fail76("builder_model must be provider/id with safe characters"),
    };
    let vault_env_s = req_str(obj, "vault_env")?;
    let vault_profile = req_str(obj, "vault_profile")?.to_string();

    validate_upstream(&upstream).map_err(|e| (76, e))?;
    if model.len() > 128 || model.bytes().any(|b| !(33..=126).contains(&b)) {
        return fail76("model name must be printable ASCII without whitespace");
    }
    if !is_valid_profile(&vault_profile) {
        return fail76("invalid vault_profile");
    }

    let pins = obj
        .get("sha256")
        .and_then(Value::as_object)
        .ok_or_else(|| (76, "runner config sha256 must be an object".to_string()))?;
    for (k, v) in pins {
        let Some(hex) = v.as_str() else {
            return fail76(format!("invalid sha256 digest for {k}"));
        };
        if !is_hex64(hex) {
            return fail76(format!("invalid sha256 digest for {k}"));
        }
    }

    let pin_str = |k: &str| -> LResult<String> {
        pins.get(k)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| (76, format!("missing sha256 digest for {k}")))
    };

    let node = verify_pinned_file(Path::new(node_s), &pin_str("node")?, "node", true)?;
    let vault_env = verify_pinned_file(
        Path::new(vault_env_s),
        &pin_str("vault_env")?,
        "vault_env",
        true,
    )?;

    let mut keys: HashSet<&str> = obj.keys().map(String::as_str).collect();
    keys.remove("builder_model");
    let mut pin_keys: HashSet<&str> = pins.keys().map(String::as_str).collect();
    // Optional for either harness, but never unpinned.
    let browser = match (keys.remove("browser"), pin_keys.remove("browser")) {
        (false, false) => None,
        _ => Some(verify_pinned_dir(
            Path::new(req_str(obj, "browser")?),
            &pin_str("browser")?,
            "browser",
        )?),
    };

    let harness = if harness_name == "pi" {
        let required: HashSet<&str> = [
            "node",
            "upstream",
            "model",
            "vault_env",
            "vault_profile",
            "sha256",
            "pi_bundle",
            "pi_package_json",
        ]
        .into_iter()
        .collect();
        let allowed: HashSet<&str> = required
            .iter()
            .copied()
            .chain(["harness", "pi_tools"])
            .collect();
        if !required.is_subset(&keys) || !keys.is_subset(&allowed) {
            return fail76("runner config has missing or unknown keys for pi harness");
        }
        let req_pins: HashSet<&str> = [
            "node",
            "vault_env",
            "pi_bundle",
            "pi_package_json",
            "pi_models",
        ]
        .into_iter()
        .collect();
        if pin_keys != req_pins {
            return fail76("runner config sha256 must contain exact required pi digests");
        }
        let pi_tools = match obj.get("pi_tools") {
            None => PI_TOOLS_ALLOWLIST
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            Some(v) => {
                let arr = v
                    .as_array()
                    .ok_or_else(|| (76, "pi_tools must be an array".to_string()))?;
                if arr.is_empty() {
                    return fail76("pi_tools must not be empty");
                }
                let mut seen = HashSet::new();
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let s = item
                        .as_str()
                        .ok_or_else(|| (76, "pi_tools entries must be strings".to_string()))?;
                    if !PI_TOOLS_ALLOWLIST.contains(&s) || !seen.insert(s) {
                        return fail76(format!("invalid or duplicate pi_tools entry: {s}"));
                    }
                    out.push(s.to_string());
                }
                out
            }
        };
        let pi_bundle = verify_pinned_dir(
            Path::new(req_str(obj, "pi_bundle")?),
            &pin_str("pi_bundle")?,
            "pi_bundle",
        )?;
        let pi_package_json = verify_pinned_file(
            Path::new(req_str(obj, "pi_package_json")?),
            &pin_str("pi_package_json")?,
            "pi_package_json",
            false,
        )?;
        Harness::Pi {
            pi_bundle,
            pi_package_json,
            pi_tools,
            pi_models_sha: pin_str("pi_models")?,
        }
    } else {
        let exact: HashSet<&str> = [
            "harness",
            "opencode",
            "node",
            "upstream",
            "model",
            "vault_env",
            "vault_profile",
            "sha256",
        ]
        .into_iter()
        .collect();
        if keys != exact {
            return fail76("runner config must have exact required keys for opencode harness");
        }
        let req_pins: HashSet<&str> = ["opencode", "node", "vault_env", "opencode_config"]
            .into_iter()
            .collect();
        if pin_keys != req_pins {
            return fail76("runner config sha256 must contain exact required opencode digests");
        }
        let opencode = verify_pinned_file(
            Path::new(req_str(obj, "opencode")?),
            &pin_str("opencode")?,
            "opencode",
            true,
        )?;
        Harness::Opencode {
            opencode,
            opencode_config_sha: pin_str("opencode_config")?,
        }
    };

    Ok((
        RunnerConfig {
            node,
            upstream,
            model,
            builder_model,
            vault_env,
            vault_profile,
            browser,
            harness,
        },
        pins.clone(),
    ))
}

pub(crate) fn model_replacement(original: &Path, model: &str) -> LResult<Vec<u8>> {
    if !is_valid_local_critic_model(model) {
        return fail76("--model requires pc-llama-swap/<model-id>");
    }
    let bytes = read_private_file(original, "runner snapshot", 16384)?;
    let mut value = deserialize_strict_json(&bytes).map_err(|e| (76, e))?;
    if !value.is_object() {
        return fail76("invalid runner snapshot");
    }
    value["builder_model"] = json!(model);
    let replacement = serde_json::to_vec(&value).map_err(|e| (76, e.to_string()))?;
    if replacement.len() > 16384 {
        return fail76("oversized runner snapshot");
    }
    parse_runner_config(&replacement)?;
    Ok(replacement)
}

/// Validate the exact bytes that will become the new run-local snapshot. The old
/// OpenCode executable need no longer exist. No route or credential changes.
pub(crate) fn pi_replacement(original: &Path, project: &Path) -> LResult<Vec<u8>> {
    let project = check_private_dir(project, "project directory")?;
    if project.file_name().and_then(|p| p.to_str()) != Some("project") {
        return fail76("--pi requires a scaffolded project directory");
    }
    let cfg = check_private_dir(&project.with_file_name("cfg"), "config directory")?;
    let saved = read_private_file(original, "original snapshot", 16384)?;
    let old = deserialize_strict_json(&saved).map_err(|e| (76, e))?;
    // Older, unsnapshotted runs still point at cfg/runner.json. A migration
    // can leave that file in place and select runner-pi.json for new work.
    let manifest = read_private_file(&cfg.join("manifest.json"), "project manifest", 1 << 20)?;
    let manifest = deserialize_strict_json(&manifest).map_err(|e| (76, e))?;
    let argv = &manifest["worker"]["argv"];
    let profile = Path::new(argv[4].as_str().unwrap_or_default());
    if argv[1] != "runner"
        || argv[2] != "launch"
        || argv[3] != "--config"
        || argv[5] != "--project-dir"
        || argv[6] != json!(project)
        || (profile != cfg.join("runner.json") && profile != cfg.join("runner-pi.json"))
    {
        return fail76("--pi requires a matching project launcher and local profile");
    }
    let bytes = read_private_file(profile, "Pi config", 16384)?;
    let (new, _) = parse_runner_config(&bytes)?;
    let Harness::Pi { pi_models_sha, .. } = new.harness else {
        return fail76("switch this project to Pi before using --pi");
    };
    let candidate = deserialize_strict_json(&bytes).map_err(|e| (76, e))?;
    if old["harness"] != "opencode"
        || ["node", "vault_env", "vault_profile", "model", "upstream"]
            .iter()
            .any(|k| old[*k] != candidate[*k])
        || ["node", "vault_env"]
            .iter()
            .any(|k| old["sha256"][*k] != candidate["sha256"][*k])
    {
        return fail76(
            "--pi requires an OpenCode snapshot with matching model, upstream, node and Vault settings",
        );
    }
    let models = read_private_file(&project.join("pi-models.json"), "pi-models.json", 65536)?;
    if !ct_eq(&hash_bytes(&models), &pi_models_sha) {
        return fail76("sha256 mismatch for pi-models.json");
    }
    validate_pi_models(&models, &new.model).map_err(|e| (76, e))?;
    Ok(bytes)
}

fn validate_pi_models(bytes: &[u8], expected_model: &str) -> Result<(), String> {
    let val = deserialize_strict_json(bytes).map_err(|e| format!("pi-models.json: {e}"))?;
    let root = val
        .as_object()
        .ok_or_else(|| "pi-models.json must be an object".to_string())?;
    if root.len() != 1 || !root.contains_key("providers") {
        return Err("pi-models.json must contain only 'providers'".into());
    }
    let providers = root["providers"]
        .as_object()
        .ok_or_else(|| "pi-models.json providers must be an object".to_string())?;
    if providers.len() != 1 || !providers.contains_key("9router") {
        return Err("pi-models.json providers must contain only '9router'".into());
    }
    let r9 = providers["9router"]
        .as_object()
        .ok_or_else(|| "pi-models.json 9router must be an object".to_string())?;
    let r9_allowed: HashSet<&str> = ["baseUrl", "api", "apiKey", "models"].into_iter().collect();
    if r9.keys().any(|k| !r9_allowed.contains(k.as_str())) {
        return Err("pi-models.json 9router contains disallowed keys".into());
    }
    if r9.get("baseUrl").and_then(Value::as_str) != Some("http://127.0.0.1:18080/v1") {
        return Err("pi-models.json 9router.baseUrl must be http://127.0.0.1:18080/v1".into());
    }
    if r9.get("api").and_then(Value::as_str) != Some("openai-completions") {
        return Err("pi-models.json 9router.api must be openai-completions".into());
    }
    if r9.get("apiKey").and_then(Value::as_str) != Some("synthetic") {
        return Err("pi-models.json 9router.apiKey must be synthetic".into());
    }
    let models = r9
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| "pi-models.json 9router.models must be an array".to_string())?;
    if models.len() != 1 {
        return Err("pi-models.json 9router.models must have exactly 1 entry".into());
    }
    let m = models[0]
        .as_object()
        .ok_or_else(|| "pi-models.json model entry must be an object".to_string())?;
    if m.get("id").and_then(Value::as_str) != Some(expected_model) {
        return Err("pi-models.json model.id must match runner.json model".into());
    }
    let input = m
        .get("input")
        .and_then(Value::as_array)
        .ok_or_else(|| "pi-models.json model.input must be an array".to_string())?;
    if input.is_empty() || !input.iter().all(|v| v.as_str().is_some()) {
        return Err("pi-models.json model.input must be a non-empty array of strings".into());
    }
    for k in ["contextWindow", "maxTokens"] {
        if let Some(v) = m.get(k)
            && !matches!(v.as_u64(), Some(n) if n > 0)
        {
            return Err(format!(
                "pi-models.json model.{k} must be a positive integer"
            ));
        }
    }
    for forbidden in ["baseUrl", "apiKey", "headers", "api"] {
        if m.contains_key(forbidden) {
            return Err(format!(
                "pi-models.json model must not override {forbidden}"
            ));
        }
    }
    Ok(())
}

/// Sandbox copy of validated Pi `models.json` bytes: match the active window on the
/// model entry. Without an explicit override, a missing or excessive limit is capped at
/// `CONTEXT_WINDOW` and a smaller declared window stays. With an explicit override, raising
/// above a smaller pinned `contextWindow` is rejected to avoid a silent mismatch.
/// ponytail: whole-doc re-serialize (serde_json sorts keys); byte-splice only if
/// a sandbox-copy diff ever matters.
pub fn sandbox_pi_models(validated: &[u8], context_window: Option<u64>) -> Result<Vec<u8>, String> {
    if let Some(w) = context_window
        && !crate::protocol::CONTEXT_WINDOW_RANGE.contains(&w)
    {
        return Err(format!(
            "context_window must be {}-{}",
            crate::protocol::MIN_CONTEXT_WINDOW,
            crate::protocol::MAX_CONTEXT_WINDOW
        ));
    }
    let mut val = deserialize_strict_json(validated).map_err(|e| format!("pi-models.json: {e}"))?;
    let m = val
        .pointer_mut("/providers/9router/models/0")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| "pi-models.json model entry missing".to_string())?;
    let declared_window = m.get("contextWindow").and_then(Value::as_u64);
    let effective_window = match (context_window, declared_window) {
        (Some(w), Some(decl)) if w > decl => {
            return Err(format!(
                "context_window ({w}) exceeds pinned pi-models.json contextWindow ({decl})"
            ));
        }
        (Some(w), _) => w,
        (None, Some(decl)) => decl.min(crate::protocol::CONTEXT_WINDOW),
        (None, None) => crate::protocol::CONTEXT_WINDOW,
    };
    m.insert("contextWindow".to_string(), json!(effective_window));
    let capped_max_tokens = m
        .get("maxTokens")
        .and_then(Value::as_u64)
        .unwrap_or(MAX_TOKENS)
        .min(MAX_TOKENS);
    m.insert("maxTokens".to_string(), json!(capped_max_tokens));
    serde_json::to_vec(&val).map_err(|e| e.to_string())
}

/// Validate an explicit local critic/builder model ID (`pc-llama-swap/<safe_single_id>`).
/// No cloud aliases, no nested slashes, no dot segments, no whitespace or control bytes.
pub fn is_valid_local_critic_model(model: &str) -> bool {
    if model.len() > 128 {
        return false;
    }
    let Some(id) = model.strip_prefix(CRITIC_MODEL_PREFIX) else {
        return false;
    };
    !id.is_empty()
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
}

/// Derive a single sandbox Pi `models.json` for a local read-only critic session from
/// already-validated builder `pi-models.json` bytes: swaps `id`/`name` to `critic_model`,
/// sets `input` to `["text"]` or `["text", "image"]`, clamps `contextWindow` to `<= 98304`
/// (respecting any smaller explicit override or declared window), and keeps `maxTokens <= 16384`.
/// ponytail: reuses validated builder model entry via whole-doc re-serialize (same as
/// `sandbox_pi_models`); split into its own schema only if critic entries diverge further.
pub fn sandbox_pi_critic_models(
    validated: &[u8],
    critic_model: &str,
    critic_image: bool,
    context_window: Option<u64>,
) -> Result<Vec<u8>, String> {
    if !is_valid_local_critic_model(critic_model) {
        return Err(
            "critic_model must be an explicit pc-llama-swap/<safe_single_id> local model".into(),
        );
    }
    if let Some(w) = context_window
        && !crate::protocol::CONTEXT_WINDOW_RANGE.contains(&w)
    {
        return Err(format!(
            "context_window must be {}-{}",
            crate::protocol::MIN_CONTEXT_WINDOW,
            crate::protocol::MAX_CONTEXT_WINDOW
        ));
    }
    let mut val = deserialize_strict_json(validated).map_err(|e| format!("pi-models.json: {e}"))?;
    let m = val
        .pointer_mut("/providers/9router/models/0")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| "pi-models.json model entry missing".to_string())?;
    let declared_window = m.get("contextWindow").and_then(Value::as_u64);
    let effective_window = match (context_window, declared_window) {
        (Some(w), _) => w.min(crate::protocol::CONTEXT_WINDOW),
        (None, Some(decl)) => decl.min(crate::protocol::CONTEXT_WINDOW),
        (None, None) => crate::protocol::CONTEXT_WINDOW,
    };
    m.insert("id".to_string(), json!(critic_model));
    m.insert("name".to_string(), json!(critic_model));
    let input = if critic_image {
        json!(["text", "image"])
    } else {
        json!(["text"])
    };
    m.insert("input".to_string(), input);
    m.insert("contextWindow".to_string(), json!(effective_window));
    let capped_max_tokens = m
        .get("maxTokens")
        .and_then(Value::as_u64)
        .unwrap_or(MAX_TOKENS)
        .min(MAX_TOKENS);
    m.insert("maxTokens".to_string(), json!(capped_max_tokens));
    serde_json::to_vec(&val).map_err(|e| e.to_string())
}

/// Derive a sandbox OpenCode `opencode.jsonc` from the verified pinned policy bytes:
/// sets the active model (builder `cfg.model` or explicit local critic), clamps `context`
/// (`<= 98304` for critic sessions), sets input modalities for `--critic-image`, and keeps
/// `output <= 16384`. Preserves all pinned permissions, provider baseURL, and agent blocks.
/// ponytail: rewrites `providers.9router.models` to a single active entry; extend only if
/// OpenCode ever needs multiple models visible in one sandbox session.
pub fn sandbox_opencode_config(
    validated: &[u8],
    active_model: &str,
    critic_mode: bool,
    critic_image: bool,
    context_window: Option<u64>,
) -> Result<Vec<u8>, String> {
    if critic_mode && !is_valid_local_critic_model(active_model) {
        return Err(
            "critic_model must be an explicit pc-llama-swap/<safe_single_id> local model".into(),
        );
    }
    if let Some(w) = context_window
        && !crate::protocol::CONTEXT_WINDOW_RANGE.contains(&w)
    {
        return Err(format!(
            "context_window must be {}-{}",
            crate::protocol::MIN_CONTEXT_WINDOW,
            crate::protocol::MAX_CONTEXT_WINDOW
        ));
    }
    let expected: Value = serde_json::from_str(include_str!("opencode_policy.json"))
        .map_err(|_| "invalid embedded opencode_policy.json".to_string())?;
    let mut worker_cfg = deserialize_strict_json(validated)
        .map_err(|_| "OpenCode config must be strict JSON".to_string())?;
    if worker_cfg != expected {
        return Err("OpenCode config must match the reviewed bridge-only policy".into());
    }
    let effective_window = match context_window {
        Some(w) if critic_mode => w.min(crate::protocol::CONTEXT_WINDOW),
        Some(w) => w,
        None => crate::protocol::CONTEXT_WINDOW,
    };
    let mut model_entry = json!({
        "name": active_model,
        "limit": { "context": effective_window, "output": MAX_TOKENS }
    });
    if critic_image {
        model_entry["modalities"] = json!({ "input": ["text", "image"], "output": ["text"] });
    }
    worker_cfg["model"] = json!(format!("9router/{active_model}"));
    worker_cfg["providers"]["9router"]["models"] = json!({ active_model: model_entry });
    serde_json::to_vec(&worker_cfg).map_err(|e| e.to_string())
}

fn validate_plan_dir(
    plan_file: Option<&Path>,
    findings_file: Option<&Path>,
    forbidden: &[PathBuf],
) -> LResult<Option<PathBuf>> {
    if findings_file.is_some() && plan_file.is_none() {
        return fail76("--findings-file requires --plan-file");
    }
    let Some(pf) = plan_file else {
        return Ok(None);
    };
    let pf_bytes = pf.as_os_str().as_bytes();
    if pf_bytes.contains(&0) || !pf.is_absolute() || pf.file_name() != Some(OsStr::new("plan.md")) {
        return fail76("plan file must be an absolute path ending in /plan.md");
    }
    let parent = pf
        .parent()
        .ok_or_else(|| (76, "plan directory missing".to_string()))?;
    let plan_dir = check_private_dir(parent, "plan directory")?;
    if let Some(ff) = findings_file {
        let ff_bytes = ff.as_os_str().as_bytes();
        if ff_bytes.contains(&0)
            || !ff.is_absolute()
            || ff.file_name() != Some(OsStr::new("findings.md"))
            || ff.parent() != Some(plan_dir.as_path())
        {
            return fail76("findings file must be findings.md in the same plan directory");
        }
    }
    if plan_dir == Path::new("/") || plan_dir == Path::new("/tmp") {
        return fail76("plan directory cannot be / or /tmp");
    }
    for prefix in RESERVED_SANDBOX_PREFIXES {
        if overlap(&plan_dir, Path::new(prefix)) {
            return fail76(format!(
                "plan directory overlaps reserved sandbox path {prefix}"
            ));
        }
    }
    for other in forbidden {
        if overlap(&plan_dir, other) {
            return fail76("plan directory overlaps protected host path");
        }
    }
    Ok(Some(plan_dir))
}

// --- Vault, pipes, signals & supervision ---

fn fetch_key(vault_env: &Path, profile: &str) -> LResult<String> {
    let mut cmd = Command::new(vault_env);
    cmd.args(["--profile", profile])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::gate::bind_to_parent(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|_| (75, "failed to launch vault helper".to_string()))?;

    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(65536).read_to_end(&mut buf);
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.take(16384).read_to_end(&mut buf);
        buf
    });

    let deadline = Instant::now() + VAULT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return fail75("vault helper timed out");
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return fail75("vault helper wait failed");
            }
        }
    };
    let _ = err_handle.join();
    let mut out = out_handle.join().unwrap_or_default();
    let parsed = if !status.success() {
        fail75(format!(
            "vault helper failed (rc={})",
            status.code().unwrap_or(-1)
        ))
    } else {
        let mut matches: Vec<&[u8]> = Vec::new();
        for line in out.split(|&b| b == b'\n') {
            if let Some(rest) = line.strip_prefix(b"NINE_ROUTER_API_KEY=") {
                let trimmed = rest.strip_suffix(b"\r").unwrap_or(rest);
                matches.push(trimmed);
            }
        }
        if matches.len() != 1 || matches[0].is_empty() {
            fail75("vault helper did not provide a single NINE_ROUTER_API_KEY")
        } else if let Ok(key) = std::str::from_utf8(matches[0]) {
            if key.bytes().any(|b| !(33..=126).contains(&b)) {
                fail75("vault key contains invalid characters")
            } else {
                Ok(key.to_string())
            }
        } else {
            fail75("vault key is not ASCII")
        }
    };
    unsafe {
        for b in &mut out {
            std::ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
    out.clear();
    parsed
}

fn make_pipe_cloexec() -> LResult<(RawFd, RawFd)> {
    let mut fds = [0 as RawFd; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if rc != 0 {
        return fail75("pipe2 failed");
    }
    Ok((fds[0], fds[1]))
}

fn clear_cloexec(fd: RawFd) -> LResult<()> {
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, 0) };
    if rc != 0 {
        return fail75("fcntl F_SETFD failed");
    }
    Ok(())
}

fn make_data_pipe(content: &[u8]) -> LResult<RawFd> {
    let (r, w) = make_pipe_cloexec()?;
    let mut wf = unsafe { File::from_raw_fd(w) };
    // No reader exists until bwrap starts. Linux may shrink new pipes under load.
    let capacity = unsafe { libc::fcntl(w, libc::F_GETPIPE_SZ) };
    if capacity <= 0 || content.len() > capacity as usize || wf.write_all(content).is_err() {
        unsafe { libc::close(r) };
        return fail75("failed to write bwrap data pipe");
    }
    drop(wf);
    if let Err(e) = clear_cloexec(r) {
        unsafe { libc::close(r) };
        return Err(e);
    }
    Ok(r)
}

fn wait_bridge_ready(r_fd: RawFd, bridge: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::with_capacity(16);
    let ok = loop {
        if buf.len() >= 16 {
            break false;
        }
        let now = Instant::now();
        if now >= deadline {
            break false;
        }
        let left_ms = (deadline - now).min(Duration::from_millis(250)).as_millis() as i32;
        let mut pfd = libc::pollfd {
            fd: r_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let prc = unsafe { libc::poll(&mut pfd, 1, left_ms) };
        if prc > 0 && (pfd.revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
            let mut tmp = [0u8; 16];
            let n = unsafe {
                libc::read(
                    r_fd,
                    tmp.as_mut_ptr().cast(),
                    (16 - buf.len()).min(tmp.len()),
                )
            };
            if n <= 0 {
                break false;
            }
            buf.extend_from_slice(&tmp[..n as usize]);
            if buf.contains(&b'\n') {
                break buf == b"ready\n" && matches!(bridge.try_wait(), Ok(None));
            }
        } else if !matches!(bridge.try_wait(), Ok(None)) {
            break false;
        }
    };
    unsafe { libc::close(r_fd) };
    ok
}

fn create_private_sock_dir() -> LResult<PathBuf> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..16 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = base.join(format!("lmloop-bridge.{pid}.{nanos}.{seq}"));
        match DirBuilder::new().mode(0o700).create(&candidate) {
            Ok(()) => {
                return fs::canonicalize(&candidate)
                    .map_err(|_| (75, "failed to canonicalize bridge socket dir".to_string()));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return fail75(format!("failed to create bridge socket dir: {e}")),
        }
    }
    fail75("failed to allocate unique bridge socket dir")
}

extern "C" fn on_signal(sig: libc::c_int) {
    SIGNAL_NUM.store(sig, Ordering::SeqCst);
}

struct SignalScope(Vec<libc::sigaction>);

impl SignalScope {
    fn install() -> Self {
        SIGNAL_NUM.store(0, Ordering::SeqCst);
        let mut old = Vec::new();
        for sig in SIGNALS {
            unsafe {
                let mut act: libc::sigaction = std::mem::zeroed();
                act.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
                libc::sigemptyset(&mut act.sa_mask);
                let mut prev: libc::sigaction = std::mem::zeroed();
                libc::sigaction(sig, &act, &mut prev);
                old.push(prev);
            }
        }
        Self(old)
    }
}

impl Drop for SignalScope {
    fn drop(&mut self) {
        for (sig, prev) in SIGNALS.iter().zip(&self.0) {
            unsafe { libc::sigaction(*sig, prev, std::ptr::null_mut()) };
        }
    }
}

struct CleanupGuard {
    worker: Option<Child>,
    bridge: Option<Child>,
    sock_dir: PathBuf,
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        for child in [&mut self.worker, &mut self.bridge] {
            if let Some(c) = child
                && matches!(c.try_wait(), Ok(None))
            {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
        let _ = fs::remove_dir_all(&self.sock_dir);
    }
}

fn read_trimmed_private(path: &Path, what: &str) -> LResult<PathBuf> {
    let bytes = read_private_file(path, what, 4096)?;
    let s = std::str::from_utf8(&bytes)
        .map_err(|_| (76, format!("{what} must be valid UTF-8")))?
        .trim();
    Ok(PathBuf::from(s))
}

pub fn run(args: LaunchArgs) -> u8 {
    match run_inner(args) {
        Ok(code) => code,
        Err((code, msg)) => {
            eprintln!("launcher: {msg}");
            code
        }
    }
}

fn run_inner(args: LaunchArgs) -> LResult<u8> {
    if let Some(w) = args.context_window
        && !crate::protocol::CONTEXT_WINDOW_RANGE.contains(&w)
    {
        return fail76(format!(
            "context-window must be {}-{}",
            crate::protocol::MIN_CONTEXT_WINDOW,
            crate::protocol::MAX_CONTEXT_WINDOW
        ));
    }
    if args.critic_image && args.critic_model.is_none() {
        return fail76("--critic-image requires --critic-model");
    }
    if args.swap_pair && args.compare_peer.is_none() {
        return fail76("--swap-pair requires --compare-peer");
    }
    let critic_model = match args.critic_model.as_deref() {
        Some(m) => {
            if !is_valid_local_critic_model(m) {
                return fail76(
                    "--critic-model must be an explicit pc-llama-swap/<safe_single_id> local model",
                );
            }
            Some(m.to_string())
        }
        None => None,
    };
    let read_only_source = critic_model.is_some() || args.compare_peer.is_some();

    let self_exe = fs::canonicalize(
        std::env::current_exe().map_err(|_| (75, "cannot resolve current_exe".to_string()))?,
    )
    .map_err(|_| (75, "cannot canonicalize current_exe".to_string()))?;

    let cfg_bytes = read_private_file(&args.config, "runner config", 16384)?;
    let (cfg, _pins) = parse_runner_config(&cfg_bytes)?;
    let builder_model = cfg.builder_model.as_deref().unwrap_or(&cfg.model);
    if args.local_only || critic_model.is_some() {
        let flag = if critic_model.is_some() {
            "--critic-model"
        } else {
            "--local-only"
        };
        if !is_valid_local_critic_model(builder_model) {
            return fail76(format!(
                "{flag} requires a pinned pc-llama-swap/<safe_single_id> builder model"
            ));
        }
        if cfg.upstream != CRITIC_UPSTREAM {
            return fail76(format!("{flag} requires upstream {CRITIC_UPSTREAM}"));
        }
    }
    let active_model = critic_model.as_deref().unwrap_or(builder_model);
    let proj_dir = check_private_dir(&args.project_dir, "project directory")?;

    let approved_base = read_trimmed_private(&proj_dir.join("approved_base"), "approved_base")?;
    let approved_wt_root =
        read_trimmed_private(&proj_dir.join("approved_wt_root"), "approved_wt_root")?;

    let (harness_cfg_path, sandbox_cfg) = match &cfg.harness {
        Harness::Pi { pi_models_sha, .. } => {
            let p = proj_dir.join("pi-models.json");
            let bytes = read_private_file(&p, "pi-models.json", 65536)?;
            if !ct_eq(&hash_bytes(&bytes), pi_models_sha) {
                return fail76("sha256 mismatch for pi-models.json");
            }
            validate_pi_models(&bytes, &cfg.model).map_err(|e| (76, e))?;
            let derived = match critic_model.as_deref() {
                Some(cm) => {
                    sandbox_pi_critic_models(&bytes, cm, args.critic_image, args.context_window)
                }
                None => sandbox_pi_models(&bytes, args.context_window).and_then(|derived| {
                    if cfg.builder_model.is_none() {
                        return Ok(derived);
                    }
                    let mut val = deserialize_strict_json(&derived).map_err(|e| e.to_string())?;
                    val["providers"]["9router"]["models"][0]["id"] = json!(builder_model);
                    val["providers"]["9router"]["models"][0]["name"] = json!(builder_model);
                    serde_json::to_vec(&val).map_err(|e| e.to_string())
                }),
            }
            .map_err(|e| (76, e))?;
            (p, derived)
        }
        Harness::Opencode {
            opencode_config_sha,
            ..
        } => {
            let p = proj_dir.join("opencode.jsonc");
            let bytes = read_private_file(&p, "opencode.jsonc", 65536)?;
            if !ct_eq(&hash_bytes(&bytes), opencode_config_sha) {
                return fail76("sha256 mismatch for opencode config");
            }
            if cfg.model != "agent-local" && !is_valid_local_critic_model(&cfg.model) {
                return fail76(
                    "OpenCode config requires model agent-local or pc-llama-swap/<safe_single_id>",
                );
            }
            let derived = sandbox_opencode_config(
                &bytes,
                active_model,
                critic_model.is_some(),
                args.critic_image,
                args.context_window,
            )
            .map_err(|e| (76, e))?;
            (p, derived)
        }
    };

    let repo = fs::canonicalize(
        std::env::current_dir()
            .map_err(|_| (76, "cannot resolve current directory".to_string()))?,
    )
    .map_err(|_| (76, "cannot canonicalize current directory".to_string()))?;
    if let Err(msg) = crate::runner::guard::check(&approved_base, &approved_wt_root, &repo) {
        return fail76(format!("checkout guard rejected: {msg}"));
    }

    let compare_peer = match args.compare_peer.as_deref() {
        None => None,
        Some(raw_peer) => {
            let peer = check_private_dir(raw_peer, "compare peer")?;
            if let Err(msg) = crate::runner::guard::check(&approved_base, &approved_wt_root, &peer)
            {
                return fail76(format!("compare peer checkout guard rejected: {msg}"));
            }
            if peer == repo || overlap(&peer, &repo) {
                return fail76("compare peer must be a distinct non-overlapping worktree");
            }
            Some(peer)
        }
    };

    let prog_parent = args
        .progress_file
        .parent()
        .ok_or_else(|| (76, "progress directory missing".to_string()))?;
    let prog_dir = check_private_dir(prog_parent, "progress directory")?;
    read_private_file(&args.progress_file, "progress file", 4 << 20)?;

    let prog_str = args
        .progress_file
        .to_str()
        .ok_or_else(|| (76, "progress file path must be valid UTF-8".to_string()))?;
    let default_log = format!("{prog_str}.bridge.log");
    let bridge_log = match &args.bridge_log {
        None => default_log.clone(),
        Some(s) if s.is_empty() => String::new(),
        Some(s) if s == &default_log => s.clone(),
        Some(_) => {
            return fail76("bridge log must be disabled or use the default progress-file suffix");
        }
    };
    if !bridge_log.is_empty() {
        let log_parent = Path::new(&bridge_log)
            .parent()
            .ok_or_else(|| (76, "bridge log directory missing".to_string()))?;
        check_private_dir(log_parent, "bridge log directory")?;
        let log_path = Path::new(&bridge_log);
        let protected = [
            args.config.as_path(),
            harness_cfg_path.as_path(),
            args.progress_file.as_path(),
        ];
        if protected.contains(&log_path)
            || log_path == proj_dir.join("approved_base")
            || log_path == proj_dir.join("approved_wt_root")
        {
            return fail76("bridge log aliases a protected input");
        }
    }

    let mut forbidden_plan = vec![
        repo.clone(),
        approved_base,
        approved_wt_root,
        proj_dir,
        prog_dir,
    ];
    if let Some(ref peer) = compare_peer {
        forbidden_plan.push(peer.clone());
    }
    let plan_dir = validate_plan_dir(
        args.plan_file.as_deref(),
        args.findings_file.as_deref(),
        &forbidden_plan,
    )?;

    let mut key = fetch_key(&cfg.vault_env, &cfg.vault_profile)?;
    let sock_dir = create_private_sock_dir()?;
    if let Some(ref pd) = plan_dir
        && overlap(pd, &sock_dir)
    {
        let _ = fs::remove_dir_all(&sock_dir);
        return fail76("plan directory overlaps bridge socket directory");
    }

    let _signals = SignalScope::install();
    let mut guard = CleanupGuard {
        worker: None,
        bridge: None,
        sock_dir: sock_dir.clone(),
    };

    let (r_ready, w_ready) = make_pipe_cloexec()?;
    if let Err(e) = clear_cloexec(w_ready) {
        unsafe {
            libc::close(r_ready);
            libc::close(w_ready);
        }
        return Err(e);
    }

    let sock_path = sock_dir.join("b.sock");
    fs::write(sock_dir.join("jiti.js"), include_str!("pi-bash-timeout.js"))
        .map_err(|e| (75, format!("failed to write the Pi bash time limit: {e}")))?;
    let mut bridge_cmd = Command::new(&self_exe);
    bridge_cmd
        .args([
            "runner",
            "bridge",
            "--sock",
            sock_path.to_str().unwrap_or(""),
            "--ready-fd",
            &w_ready.to_string(),
            "--upstream",
            &cfg.upstream,
            "--model",
            active_model,
            "--progress-file",
            prog_str,
            "--log",
            &bridge_log,
            "--key-stdin",
            "--idle-secs",
            "600",
            "--block-aux",
            "--lifetime",
            "43200",
            "--max-requests",
            "800",
            "--max-body",
            "4194304",
            "--max-out",
            "33554432",
            "--max-total-in",
            "134217728",
            "--max-total-out",
            "134217728",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
    if args.local_only || critic_model.is_some() {
        bridge_cmd.arg("--enforce-upstream-model");
    }
    crate::gate::bind_to_parent(&mut bridge_cmd);

    let bridge_res = bridge_cmd.spawn();
    unsafe { libc::close(w_ready) };
    let mut bridge = match bridge_res {
        Ok(c) => c,
        Err(e) => {
            unsafe { libc::close(r_ready) };
            return fail75(format!("failed to spawn bridge: {e}"));
        }
    };

    if let Some(mut stdin) = bridge.stdin.take() {
        let _ = writeln!(stdin, "{key}");
        let _ = stdin.flush();
    }
    unsafe {
        for b in key.as_bytes_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
    key.clear();

    if !wait_bridge_ready(r_ready, &mut bridge, BRIDGE_READY_TIMEOUT) {
        guard.bridge = Some(bridge);
        return fail75("bridge did not report ready");
    }
    guard.bridge = Some(bridge);

    let uid = unsafe { libc::geteuid() };
    let gid = unsafe { libc::getegid() };
    let pw_fd = make_data_pipe(format!("sbx:x:{uid}:{gid}:sbx:/sbhome:/bin/sh\n").as_bytes())?;
    let gr_fd = match make_data_pipe(format!("sbx:x:{gid}:\n").as_bytes()) {
        Ok(fd) => fd,
        Err(e) => {
            unsafe { libc::close(pw_fd) };
            return Err(e);
        }
    };
    let sandbox_cfg_fd = match make_data_pipe(&sandbox_cfg) {
        Ok(fd) => fd,
        Err(e) => {
            unsafe {
                libc::close(pw_fd);
                libc::close(gr_fd);
            }
            return Err(e);
        }
    };

    let mut compare_git_fds: Option<(RawFd, RawFd)> = None;
    if compare_peer.is_some() {
        let fd_a = match make_data_pipe(b"") {
            Ok(fd) => fd,
            Err(e) => {
                unsafe {
                    libc::close(pw_fd);
                    libc::close(gr_fd);
                    libc::close(sandbox_cfg_fd);
                }
                return Err(e);
            }
        };
        let fd_b = match make_data_pipe(b"") {
            Ok(fd) => fd,
            Err(e) => {
                unsafe {
                    libc::close(pw_fd);
                    libc::close(gr_fd);
                    libc::close(sandbox_cfg_fd);
                    libc::close(fd_a);
                }
                return Err(e);
            }
        };
        compare_git_fds = Some((fd_a, fd_b));
    }

    let mut bwrap = Command::new(BWRAP);
    bwrap
        .args([
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--ro-bind",
            "/usr",
            "/usr",
            "--symlink",
            "usr/lib",
            "/lib",
            "--symlink",
            "usr/lib64",
            "/lib64",
            "--symlink",
            "usr/bin",
            "/bin",
            "--symlink",
            "usr/sbin",
            "/sbin",
            "--ro-bind",
            "/etc/ld.so.cache",
            "/etc/ld.so.cache",
            "--perms",
            "0444",
            "--ro-bind-data",
            &pw_fd.to_string(),
            "/etc/passwd",
            "--perms",
            "0444",
            "--ro-bind-data",
            &gr_fd.to_string(),
            "/etc/group",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
            "--clearenv",
            "--setenv",
            "PATH",
            "/opt/node-bin:/usr/bin:/bin",
            "--setenv",
            "SHELL",
            "/bin/sh",
            "--setenv",
            "HOME",
            "/sbhome",
            "--setenv",
            "XDG_CONFIG_HOME",
            "/sbhome/.config",
            "--setenv",
            "XDG_DATA_HOME",
            "/sbhome/.local/share",
            "--setenv",
            "XDG_CACHE_HOME",
            "/sbhome/.cache",
            "--setenv",
            "XDG_STATE_HOME",
            "/sbhome/.local/state",
            "--setenv",
            "GIT_CONFIG_NOSYSTEM",
            "1",
            "--setenv",
            "GIT_CONFIG_GLOBAL",
            "/dev/null",
            "--setenv",
            "GIT_TERMINAL_PROMPT",
            "0",
        ])
        .arg("--ro-bind")
        .arg(&self_exe)
        .arg("/opt/lmloop")
        .arg("--ro-bind")
        .arg(&cfg.node)
        .arg("/opt/node-bin/node")
        .arg("--ro-bind")
        .arg(&sock_dir)
        .arg("/bridge")
        .args(["--tmpfs", "/sbhome"]);

    if let Some(ref peer) = compare_peer {
        let (site_src, other_src) = if args.swap_pair {
            (peer.as_path(), repo.as_path())
        } else {
            (repo.as_path(), peer.as_path())
        };
        let (git_a_fd, git_b_fd) = compare_git_fds.expect("compare_git_fds initialized");
        // Mask both .git pointers identically with empty 0444 ro-bind-data so worktree
        // names in `gitdir: .../.git/worktrees/<name>` cannot leak which tree is newer.
        bwrap
            .arg("--ro-bind")
            .arg(site_src)
            .arg("/work/site")
            .args(["--perms", "0444", "--ro-bind-data"])
            .arg(git_a_fd.to_string())
            .arg("/work/site/.git")
            .arg("--ro-bind")
            .arg(other_src)
            .arg("/work/other")
            .args(["--perms", "0444", "--ro-bind-data"])
            .arg(git_b_fd.to_string())
            .arg("/work/other/.git")
            .args(["--chdir", "/work/site"]);
    } else {
        bwrap
            .arg(if read_only_source {
                "--ro-bind"
            } else {
                "--bind"
            })
            .arg(&repo)
            .arg("/work/site")
            .arg("--ro-bind")
            .arg(repo.join(".git"))
            .arg("/work/site/.git")
            .args(["--chdir", "/work/site"]);
    }

    if let Some(ref pd) = plan_dir {
        bwrap.arg("--bind").arg(pd).arg(pd);
    }
    if let Some(ref b) = cfg.browser {
        bwrap.arg("--ro-bind").arg(b).arg("/opt/browser");
    }

    match &cfg.harness {
        Harness::Pi {
            pi_bundle,
            pi_package_json,
            pi_tools,
            ..
        } => {
            bwrap
                .args([
                    "--setenv",
                    "PI_OFFLINE",
                    "1",
                    "--setenv",
                    "PI_CODING_AGENT_DIR",
                    "/sbcfg/pi-agent",
                    "--tmpfs",
                    "/sbcfg/pi-agent",
                    "--ro-bind",
                ])
                .arg(pi_bundle)
                .arg("/opt/pi/dist/bundle")
                .arg("--ro-bind")
                .arg(pi_package_json)
                .arg("/opt/pi/package.json")
                .args(["--symlink", "/bridge", "/opt/pi/node_modules"])
                .args(["--perms", "0444", "--ro-bind-data"])
                .arg(sandbox_cfg_fd.to_string())
                .arg("/sbcfg/pi-agent/models.json")
                .args([
                    "--",
                    "/opt/lmloop",
                    "runner",
                    "relay",
                    "/bridge/b.sock",
                    "18080",
                    "--",
                    "/opt/node-bin/node",
                    "/opt/pi/dist/bundle/cli.js",
                    "-p",
                    "--mode",
                    "json",
                    "--no-session",
                    "--agent-dir",
                    "/sbcfg/pi-agent",
                    "--no-extensions",
                    "--extension",
                    "/bridge/jiti.js",
                    "--no-skills",
                    "--no-mcp",
                    "--no-prompt-templates",
                    "--no-themes",
                    "-na",
                    "--offline",
                    "--tools",
                    &pi_tools.join(","),
                    "--model",
                    &format!("9router/{active_model}"),
                ]);
        }
        Harness::Opencode { opencode, .. } => {
            bwrap
                .args([
                    "--setenv",
                    "NINEROUTER_API_KEY",
                    "synthetic",
                    "--setenv",
                    "OPENCODE_DISABLE_MODELS_FETCH",
                    "1",
                    "--setenv",
                    "OPENCODE_DISABLE_AUTOUPDATE",
                    "1",
                    "--setenv",
                    "OPENCODE_DISABLE_FREE_MODELS",
                    "1",
                    "--setenv",
                    "OPENCODE_DISABLE_FILEWATCHER",
                    "1",
                    "--setenv",
                    "OPENCODE_DISABLE_CLAUDE_CODE_SKILLS",
                    "1",
                    "--ro-bind",
                ])
                .arg(opencode)
                .arg("/opt/opencode")
                .args([
                    "--dir",
                    "/sbhome/.config/opencode",
                    "--perms",
                    "0444",
                    "--ro-bind-data",
                ])
                .arg(sandbox_cfg_fd.to_string())
                .arg("/sbhome/.config/opencode/opencode.jsonc")
                .args([
                    "--",
                    "/opt/lmloop",
                    "runner",
                    "relay",
                    "/bridge/b.sock",
                    "18080",
                    "--",
                    "/opt/opencode",
                    "run",
                    "--standalone",
                    "--format",
                    "json",
                    "--archived",
                    "--model",
                    &format!("9router/{active_model}"),
                    "--log-level",
                    "info",
                    "--",
                    &args.prompt,
                ]);
        }
    }

    // Pi takes the prompt on stdin, never argv: a worker's own `pkill -f <path>`
    // matches every in-sandbox process whose command line holds the task text,
    // which SIGTERMed pi itself (exit 143). ponytail: OpenCode still gets argv;
    // move it to stdin once `opencode run` reading piped stdin is verified.
    let pi = matches!(cfg.harness, Harness::Pi { .. });
    bwrap.stdin(if pi { Stdio::piped() } else { Stdio::null() });
    crate::gate::bind_to_parent(&mut bwrap);
    let worker_res = bwrap.spawn();
    unsafe {
        libc::close(pw_fd);
        libc::close(gr_fd);
        libc::close(sandbox_cfg_fd);
        if let Some((fd_a, fd_b)) = compare_git_fds {
            libc::close(fd_a);
            libc::close(fd_b);
        }
    }
    guard.worker =
        Some(worker_res.map_err(|e| (75, format!("failed to spawn bwrap worker: {e}")))?);
    if let Some(mut stdin) = guard.worker.as_mut().and_then(|w| w.stdin.take()) {
        // A thread: a prompt past the pipe buffer must not block the supervise loop.
        let prompt = args.prompt.clone();
        thread::spawn(move || {
            let _ = stdin.write_all(prompt.as_bytes());
        });
    }

    loop {
        let sig = SIGNAL_NUM.load(Ordering::SeqCst);
        if sig != 0 {
            return Ok((128 + sig) as u8);
        }
        if let Some(ref mut w) = guard.worker {
            match w.try_wait() {
                Ok(Some(st)) => {
                    return Ok(if let Some(c) = st.code() {
                        c as u8
                    } else if let Some(s) = st.signal() {
                        (128 + s) as u8
                    } else {
                        1
                    });
                }
                Ok(None) => {}
                Err(e) => return fail75(format!("worker wait failed: {e}")),
            }
        }
        if let Some(ref mut b) = guard.bridge
            && !matches!(b.try_wait(), Ok(None))
        {
            return fail75("bridge exited while the worker was running");
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builder_model_requires_explicit_safe_provider_and_id() {
        for valid in ["pc-llama-swap/Qwen-3", "pc-llama-swap/Muse-Glimmer-1.5-30B"] {
            assert!(is_valid_local_critic_model(valid), "{valid}");
        }
        for invalid in [
            "",
            "model",
            "/model",
            "provider/",
            "provider/../model",
            "provider/..",
            "provider/a b",
            "provider/model/extra",
        ] {
            assert!(!is_valid_local_critic_model(invalid), "{invalid}");
        }
    }
    use std::os::unix::fs::{PermissionsExt, symlink};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "lmloop-launcher-{label}-{}-{nanos}-{seq}",
                std::process::id()
            ));
            DirBuilder::new().mode(0o700).create(&path).unwrap();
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

    fn write_exec(path: &Path, content: &[u8]) -> String {
        fs::write(path, content).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        hash_file(path).unwrap()
    }

    fn write_priv(path: &Path, content: &[u8]) -> String {
        fs::write(path, content).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        hash_file(path).unwrap()
    }

    #[test]
    fn sha256_nist_vectors() {
        assert_eq!(
            hash_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hash_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn duplicate_json_keys_rejected() {
        assert!(deserialize_strict_json(br#"{"a":1,"a":2}"#).is_err());
        assert!(deserialize_strict_json(br#"{"a":{"b":1,"b":2}}"#).is_err());
        assert!(deserialize_strict_json(br#"{"a":[{"x":1,"x":2}]}"#).is_err());
        assert!(deserialize_strict_json(br#"{"a":1,"b":{"c":2}}"#).is_ok());
    }

    #[test]
    fn runner_config_harness_selection() {
        let tmp = TempDir::new("harness");
        let node = tmp.path.join("node");
        let vault_env = tmp.path.join("vault_env");
        let opencode = tmp.path.join("opencode");
        let pi_pkg = tmp.path.join("package.json");
        let pi_bundle = tmp.path.join("bundle");
        DirBuilder::new().mode(0o755).create(&pi_bundle).unwrap();
        fs::write(pi_bundle.join("cli.js"), b"console.log(1);").unwrap();
        fs::set_permissions(pi_bundle.join("cli.js"), fs::Permissions::from_mode(0o644)).unwrap();

        let node_sha = write_exec(&node, b"#!/bin/sh\n");
        let vault_sha = write_exec(&vault_env, b"#!/bin/sh\n");
        let oc_sha = write_exec(&opencode, b"#!/bin/sh\n");
        let pkg_sha = write_priv(&pi_pkg, b"{}");
        let bundle_sha = hash_dir_tree(&pi_bundle).unwrap();
        let dummy_sha = "0".repeat(64);

        // Default harness is "pi" when omitted
        let pi_json = serde_json::json!({
            "node": node,
            "upstream": "https://api.example.com/v1/chat/completions",
            "model": "agent-local",
            "vault_env": vault_env,
            "vault_profile": "default",
            "pi_bundle": pi_bundle,
            "pi_package_json": pi_pkg,
            "sha256": {
                "node": node_sha,
                "vault_env": vault_sha,
                "pi_bundle": bundle_sha,
                "pi_package_json": pkg_sha,
                "pi_models": dummy_sha,
            }
        });
        let (cfg, _) = parse_runner_config(pi_json.to_string().as_bytes()).unwrap();
        assert!(matches!(cfg.harness, Harness::Pi { .. }));

        // Explicit "opencode" accepted
        let oc_json = serde_json::json!({
            "harness": "opencode",
            "opencode": opencode,
            "node": node,
            "upstream": "https://api.example.com/v1/chat/completions",
            "model": "agent-local",
            "vault_env": vault_env,
            "vault_profile": "default",
            "sha256": {
                "opencode": oc_sha,
                "node": node_sha,
                "vault_env": vault_sha,
                "opencode_config": dummy_sha,
            }
        });
        let (cfg, _) = parse_runner_config(oc_json.to_string().as_bytes()).unwrap();
        assert!(matches!(cfg.harness, Harness::Opencode { .. }));

        // Unknown harness rejected
        let mut bad = pi_json.clone();
        bad["harness"] = Value::String("unknown".into());
        assert!(parse_runner_config(bad.to_string().as_bytes()).is_err());
    }

    #[test]
    fn pi_models_validation() {
        let valid = br#"{
            "providers": {
                "9router": {
                    "baseUrl": "http://127.0.0.1:18080/v1",
                    "api": "openai-completions",
                    "apiKey": "synthetic",
                    "models": [{"id": "m1", "input": ["text"]}]
                }
            }
        }"#;
        validate_pi_models(valid, "m1").unwrap();

        // Extra provider
        let extra_prov = br#"{"providers":{"9router":{},"other":{}}}"#;
        assert!(validate_pi_models(extra_prov, "m1").is_err());

        // Non-bridge baseUrl
        let bad_url = br#"{"providers":{"9router":{"baseUrl":"https://evil.com","api":"openai-completions","apiKey":"synthetic","models":[{"id":"m1","input":["text"]}]}}}"#;
        assert!(validate_pi_models(bad_url, "m1").is_err());

        // Real apiKey
        let bad_key = br#"{"providers":{"9router":{"baseUrl":"http://127.0.0.1:18080/v1","api":"openai-completions","apiKey":"sk-real","models":[{"id":"m1","input":["text"]}]}}}"#;
        assert!(validate_pi_models(bad_key, "m1").is_err());

        // Mismatched model id
        assert!(validate_pi_models(valid, "other-model").is_err());

        // Missing input
        let no_input = br#"{"providers":{"9router":{"baseUrl":"http://127.0.0.1:18080/v1","api":"openai-completions","apiKey":"synthetic","models":[{"id":"m1"}]}}}"#;
        assert!(validate_pi_models(no_input, "m1").is_err());

        // Disallowed provider headers
        let bad_hdr = br#"{"providers":{"9router":{"baseUrl":"http://127.0.0.1:18080/v1","api":"openai-completions","apiKey":"synthetic","headers":{"X-Leak":"1"},"models":[{"id":"m1","input":["text"]}]}}}"#;
        assert!(validate_pi_models(bad_hdr, "m1").is_err());
    }

    #[test]
    fn hash_dir_tree_determinism_and_tamper_detection() {
        let tmp = TempDir::new("dirtree");
        let dir = tmp.path.join("bundle");
        DirBuilder::new().mode(0o755).create(&dir).unwrap();
        fs::write(dir.join("cli.js"), b"hello").unwrap();
        fs::set_permissions(dir.join("cli.js"), fs::Permissions::from_mode(0o644)).unwrap();

        let h1 = hash_dir_tree(&dir).unwrap();
        let h2 = hash_dir_tree(&dir).unwrap();
        assert_eq!(h1, h2);

        // Modified file changes hash
        fs::write(dir.join("cli.js"), b"world").unwrap();
        assert_ne!(hash_dir_tree(&dir).unwrap(), h1);

        // Added file changes hash
        let h3 = hash_dir_tree(&dir).unwrap();
        fs::write(dir.join("extra.js"), b"x").unwrap();
        fs::set_permissions(dir.join("extra.js"), fs::Permissions::from_mode(0o644)).unwrap();
        assert_ne!(hash_dir_tree(&dir).unwrap(), h3);

        // Group-writable file rejected
        fs::set_permissions(dir.join("extra.js"), fs::Permissions::from_mode(0o664)).unwrap();
        assert!(hash_dir_tree(&dir).is_err());
        fs::remove_file(dir.join("extra.js")).unwrap();

        // Symlink rejected
        symlink("/etc/passwd", dir.join("sym")).unwrap();
        assert!(hash_dir_tree(&dir).is_err());
    }

    #[test]
    fn validate_plan_dir_rules() {
        let tmp = TempDir::new("plandir");
        let plan_dir = tmp.path.join("plans/run1");
        fs::create_dir_all(tmp.path.join("plans")).unwrap();
        DirBuilder::new().mode(0o700).create(&plan_dir).unwrap();
        let plan_file = plan_dir.join("plan.md");
        let findings_file = plan_dir.join("findings.md");
        let repo = tmp.path.join("repo");
        DirBuilder::new().mode(0o700).create(&repo).unwrap();

        // Valid
        assert_eq!(
            validate_plan_dir(
                Some(&plan_file),
                Some(&findings_file),
                std::slice::from_ref(&repo)
            )
            .unwrap(),
            Some(plan_dir.clone())
        );

        // --findings-file without --plan-file
        assert!(
            validate_plan_dir(None, Some(&findings_file), std::slice::from_ref(&repo)).is_err()
        );

        // Reserved prefix
        assert!(
            validate_plan_dir(
                Some(Path::new("/sbcfg/plan.md")),
                None,
                std::slice::from_ref(&repo)
            )
            .is_err()
        );
        assert!(
            validate_plan_dir(
                Some(Path::new("/work/plan.md")),
                None,
                std::slice::from_ref(&repo)
            )
            .is_err()
        );

        // Overlap with repo
        assert!(validate_plan_dir(Some(&plan_file), None, &[plan_dir]).is_err());
    }

    #[test]
    fn validate_upstream_rules() {
        assert!(validate_upstream("http://127.0.0.1:18080/v1/chat/completions").is_ok());
        assert!(validate_upstream("http://[::1]:18080/v1/chat/completions").is_ok());
        assert!(validate_upstream("http://localhost:18080/v1/chat/completions").is_ok());
        assert!(validate_upstream("http://example.com/v1/chat/completions").is_err());
        assert!(validate_upstream("https://api.example.com/v1/chat/completions").is_ok());
        assert!(validate_upstream("https://api.example.com/v1?x=1").is_err());
        assert!(validate_upstream("https://user@api.example.com/v1").is_err());
    }

    #[test]
    fn local_critic_model_id_and_derivation_rules() {
        for ok in [
            "pc-llama-swap/qwen3-coder:30b",
            "pc-llama-swap/gemma-4-26b-a4b-it.gguf",
            "pc-llama-swap/model_1-a",
        ] {
            assert!(is_valid_local_critic_model(ok), "should accept {ok}");
        }
        for bad in [
            "",
            "agent-local",
            "openai/gpt-5",
            "pc-llama-swap/",
            "pc-llama-swap/.",
            "pc-llama-swap/..",
            "pc-llama-swap/a/b",
            "pc-llama-swap/bad space",
            "pc-llama-swap/bad?q=1",
            "pc-llama-swap/bad#frag",
            &format!("pc-llama-swap/{}", "a".repeat(120)),
        ] {
            assert!(!is_valid_local_critic_model(bad), "should reject {bad}");
        }

        let builder = json!({
            "providers": {
                "9router": {
                    "baseUrl": "http://127.0.0.1:18080/v1",
                    "api": "openai-completions",
                    "apiKey": "synthetic",
                    "models": [{
                        "id": "pc-llama-swap/builder-1",
                        "name": "Builder",
                        "input": ["text", "image"],
                        "contextWindow": 262_144,
                        "maxTokens": 32_768
                    }]
                }
            }
        });
        let raw = builder.to_string();

        // Text-only critic clamps contextWindow to <= 98304 even with a 1M override.
        let text_only = sandbox_pi_critic_models(
            raw.as_bytes(),
            "pc-llama-swap/critic-1",
            false,
            Some(1_048_576),
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&text_only).unwrap();
        let m = &v["providers"]["9router"]["models"][0];
        assert_eq!(m["id"], "pc-llama-swap/critic-1");
        assert_eq!(m["name"], "pc-llama-swap/critic-1");
        assert_eq!(m["input"], json!(["text"]));
        assert_eq!(m["contextWindow"], 98_304);
        assert_eq!(m["maxTokens"], 16_384);

        // Smaller explicit override is preserved, and critic_image adds "image".
        let with_img = sandbox_pi_critic_models(
            raw.as_bytes(),
            "pc-llama-swap/builder-1",
            true,
            Some(65_536),
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&with_img).unwrap();
        let m = &v["providers"]["9router"]["models"][0];
        assert_eq!(m["id"], "pc-llama-swap/builder-1");
        assert_eq!(m["input"], json!(["text", "image"]));
        assert_eq!(m["contextWindow"], 65_536);

        // Reject cloud alias / out-of-range context window.
        assert!(sandbox_pi_critic_models(raw.as_bytes(), "agent-local", false, None).is_err());
        assert!(
            sandbox_pi_critic_models(raw.as_bytes(), "pc-llama-swap/c1", false, Some(16_384))
                .is_err()
        );
    }

    #[test]
    fn sandbox_opencode_config_derives_builder_and_critic_safely() {
        let policy = include_bytes!("opencode_policy.json");

        // Builder with local pc-llama-swap model preserves explicit context window.
        let builder = sandbox_opencode_config(
            policy,
            "pc-llama-swap/Muse-Glimmer-1.5-30B-1M",
            false,
            false,
            Some(131_072),
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&builder).unwrap();
        assert_eq!(v["model"], "9router/pc-llama-swap/Muse-Glimmer-1.5-30B-1M");
        let models = v["providers"]["9router"]["models"].as_object().unwrap();
        assert_eq!(models.len(), 1);
        let m = &models["pc-llama-swap/Muse-Glimmer-1.5-30B-1M"];
        assert_eq!(m["limit"]["context"], 131_072);
        assert_eq!(m["limit"]["output"], 16_384);
        assert!(m.get("modalities").is_none());

        // Critic clamps context to <= 98304 and honors critic_image modalities.
        let critic = sandbox_opencode_config(
            policy,
            "pc-llama-swap/Qwen4-35B-A3B",
            true,
            true,
            Some(1_048_576),
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&critic).unwrap();
        assert_eq!(v["model"], "9router/pc-llama-swap/Qwen4-35B-A3B");
        let m = &v["providers"]["9router"]["models"]["pc-llama-swap/Qwen4-35B-A3B"];
        assert_eq!(m["limit"]["context"], 98_304);
        assert_eq!(m["limit"]["output"], 16_384);
        assert_eq!(m["modalities"]["input"], json!(["text", "image"]));

        // Critic rejects non-local model; tampered policy is rejected.
        assert!(sandbox_opencode_config(policy, "agent-local", true, false, None).is_err());
        let mut bad: Value = serde_json::from_slice(policy).unwrap();
        bad["snapshots"] = Value::Bool(true);
        assert!(
            sandbox_opencode_config(
                bad.to_string().as_bytes(),
                "agent-local",
                false,
                false,
                None
            )
            .is_err()
        );
    }
}
