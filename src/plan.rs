//! Worker plan artifacts (lm-1x4.8.7): a bounded Markdown checklist the worker maintains.
//! Pure data: nothing here is ever parsed into scopes, tools, gates, budgets or policy.

use serde::Deserialize;
use std::ffi::CString;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

pub const MAX_PLAN_BYTES: usize = 8192;

/// Strict checklist: every non-blank line is `- [ ] label` or `- [x] label`, at least one item,
/// no controls except newline/tab. Command-looking labels are inert text. Models like to group
/// items under Markdown headings, so those lines are dropped rather than refused.
pub fn parse(bytes: &[u8]) -> Result<String, &'static str> {
    if bytes.len() > MAX_PLAN_BYTES {
        return Err("oversize");
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "not_utf8")?;
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    {
        return Err("control_characters");
    }
    let text: String = text
        .split_inclusive('\n')
        .filter(|l| !(l.starts_with('#') && l.trim_start_matches('#').starts_with(' ')))
        .collect();
    let mut items = 0;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let label = line
            .strip_prefix("- [ ] ")
            .or_else(|| line.strip_prefix("- [x] "))
            .ok_or("not_a_checklist")?;
        if label.trim().is_empty() {
            return Err("not_a_checklist");
        }
        items += 1;
    }
    if items == 0 {
        return Err("not_a_checklist");
    }
    Ok(text)
}

/// Read `dir/name` (at most MAX+1 bytes) through a pinned directory: no symlink, FIFO, directory
/// or hardlink is accepted, and opening never blocks. `Ok(None)` means the file is absent.
/// `private` additionally demands mode 0600 (engine-owned files).
pub fn read_in(dir: &Path, name: &str, private: bool) -> Result<Option<Vec<u8>>, &'static str> {
    read_in_cap(dir, name, private, MAX_PLAN_BYTES)
}

pub const MAX_FINDINGS_BYTES: usize = 4096;

/// Retained loop findings: UTF-8, non-empty after trimming, at most 4 KiB raw, no controls but
/// tab/newline. Returns the trimmed text; the whole file is rejected otherwise.
pub fn parse_findings(bytes: &[u8]) -> Result<&str, &'static str> {
    if bytes.len() > MAX_FINDINGS_BYTES {
        return Err("oversize");
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "not_utf8")?;
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    {
        return Err("control_characters");
    }
    match text.trim() {
        "" => Err("empty"),
        t => Ok(t),
    }
}

/// `read_in` with an explicit byte cap (reads at most `cap + 1` bytes).
pub fn read_in_cap(
    dir: &Path,
    name: &str,
    private: bool,
    cap: usize,
) -> Result<Option<Vec<u8>>, &'static str> {
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    let pinned = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)
        .map_err(|_| "unsafe_directory")?;
    let m = pinned.metadata().map_err(|_| "unsafe_directory")?;
    let now = std::fs::symlink_metadata(dir).map_err(|_| "unsafe_directory")?;
    if m.uid() != euid
        || m.mode() & 0o077 != 0
        || (m.dev(), m.ino()) != (now.dev(), now.ino())
        || std::fs::canonicalize(dir).ok().as_deref() != Some(dir)
    {
        return Err("unsafe_directory");
    }
    let cname = CString::new(name).map_err(|_| "unsafe_file")?;
    // SAFETY: pinned directory and NUL-free name outlive the call.
    let fd = unsafe {
        libc::openat(
            pinned.as_raw_fd(),
            cname.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::ENOENT) => Ok(None),
            _ => Err("unsafe_file"),
        };
    }
    // SAFETY: openat returned a new owned descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    let m = file.metadata().map_err(|_| "unsafe_file")?;
    if !m.is_file() || m.nlink() != 1 || m.uid() != euid || (private && m.mode() & 0o077 != 0) {
        return Err("unsafe_file");
    }
    let mut buf = Vec::new();
    file.take(cap as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|_| "unsafe_file")?;
    Ok(Some(buf))
}

pub const MAX_REVIEW_BYTES: usize = 2048;

/// The worker's upfront review summary (`review.json`); display-only, never policy.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub decisions: Vec<String>,
    pub approach: String,
    pub exclusions: String,
}

/// 3-5 decisions (non-empty, <=160 bytes, no controls), approach and exclusions (non-empty,
/// <=240 bytes, controls only newline/tab).
pub fn validate_review(
    decisions: &[String],
    approach: &str,
    exclusions: &str,
) -> Result<(), &'static str> {
    let ctl = |s: &str, multi: bool| {
        s.chars()
            .any(|c| c.is_control() && !(multi && matches!(c, '\n' | '\t')))
    };
    if !(3..=5).contains(&decisions.len()) {
        return Err("decision_count");
    }
    if decisions
        .iter()
        .any(|d| d.trim().is_empty() || d.len() > 160 || ctl(d, false))
    {
        return Err("bad_decision");
    }
    if [approach, exclusions]
        .iter()
        .any(|t| t.trim().is_empty() || t.len() > 240 || ctl(t, true))
    {
        return Err("bad_text");
    }
    Ok(())
}

pub fn parse_review(bytes: &[u8]) -> Result<Review, &'static str> {
    if bytes.len() > MAX_REVIEW_BYTES {
        return Err("oversize");
    }
    let r: Review = serde_json::from_slice(bytes).map_err(|_| "malformed")?;
    validate_review(&r.decisions, &r.approach, &r.exclusions)?;
    Ok(r)
}
