//! Final-check checkpoints are notes, never authority to tick the plan or commit.
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Batch<'a> {
    pub open: Vec<&'a str>,
    observed: BTreeMap<&'a str, &'a str>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Progress {
    // Normal plan validation still applies, including for legacy free-form notes.
    Normal,
    Pending,
    Advanced,
    Finished,
    Invalid,
}

impl Progress {
    pub fn advanced(&self) -> bool {
        matches!(self, Self::Advanced | Self::Finished)
    }
}

impl<'a> Batch<'a> {
    pub fn parse(text: &'a str, header: &str) -> Option<Self> {
        let mut lines = text.lines();
        if lines.next()? != header {
            return None;
        }
        let mut batch = Self::default();
        let mut seen = std::collections::BTreeSet::new();
        for line in lines.map(str::trim).filter(|s| !s.is_empty()) {
            let label = if let Some(row) = line.strip_prefix("- [ ] ") {
                let label = normalize_label(row.trim().trim_end_matches(" — todo"));
                batch.open.push(label);
                label
            } else {
                let row = line.strip_prefix("- [x] ")?;
                let (label, value) = row.split_once(" => ").or_else(|| row.split_once(": "))?;
                let value = value.trim();
                if value.is_empty()
                    || value.eq_ignore_ascii_case("pass")
                    || value.eq_ignore_ascii_case("todo")
                {
                    return None;
                }
                let label = normalize_label(label);
                batch.observed.insert(label, value);
                label
            };
            if label.is_empty() || !seen.insert(label) {
                return None;
            }
        }
        (!seen.is_empty()).then_some(batch)
    }
    pub(super) fn is_finished(&self) -> bool {
        self.open.is_empty() && !self.observed.is_empty()
    }
}

fn normalize_label(label: &str) -> &str {
    label.trim().trim_end_matches('.').trim_end()
}

// Compare identities, not row positions or counts. Extra observations are fine;
// losing a requirement must never replace the durable checkpoint on a retry.
pub(super) fn progress(before: Option<&Batch<'_>>, text: Option<&str>, header: &str) -> Progress {
    use Progress::*;
    let prior = before.filter(|batch| !batch.open.is_empty());
    let Some(text) = text else {
        return if prior.is_some() { Pending } else { Normal };
    };
    let Some(after) = Batch::parse(text, header) else {
        return if prior.is_some() || text.starts_with("# Check v") {
            Invalid
        } else {
            Normal
        };
    };
    if let Some(old) = prior {
        if !old
            .observed
            .iter()
            .all(|(k, v)| after.observed.get(k) == Some(v))
            || !old
                .open
                .iter()
                .all(|k| after.open.contains(k) || after.observed.contains_key(k))
        {
            return Invalid;
        }
        if after.open.len() >= old.open.len() {
            return Pending;
        }
    } else if after.observed.is_empty() {
        return Pending;
    }
    if after.open.is_empty() {
        Finished
    } else {
        Advanced
    }
}

#[cfg(test)]
mod tests {
    use super::{Batch, Progress::*, progress};
    const H: &str = "# Check v9 abc";

    #[test]
    fn final_check_accepts_extra_evidence_but_not_substitution() {
        let old = Batch::parse(
            "# Check v9 abc\n- [x] A: clicked\n- [ ] B — todo\n- [ ] C",
            H,
        )
        .unwrap();
        let check = |rows: &str| {
            progress(
                Some(&old),
                Some(&format!("{H}\n- [x] A => clicked\n{rows}")),
                H,
            )
        };
        assert_eq!(
            check("- [x] extra: observed\n- [ ] C\n- [x] B: focused"),
            Advanced
        );
        assert_eq!(
            check("- [x] extra: observed\n- [x] C: closed\n- [x] B: focused"),
            Finished
        );
        assert_eq!(check("- [x] extra: observed\n- [ ] C"), Invalid);
        assert_eq!(check("- [ ] B\n- [ ] C\n- [x] extra: observed"), Pending);
        assert_eq!(progress(Some(&old), None, H), Pending);
        for bad in [
            "- [x] B: pass\n- [ ] C",
            "- [x] B: focused\n- [ ] B\n- [ ] C",
            "- [x] C: closed",
        ] {
            assert_eq!(check(bad), Invalid);
        }
        for bad in [
            "# Check v8 abc\n- [x] B: focused",
            "# Check v9 def\n- [x] B: focused",
            "# Check v9 abc\n- [x] B: focused\n- [ ] C",
            "plain notes",
        ] {
            assert_eq!(progress(Some(&old), Some(bad), H), Invalid);
        }
    }

    #[test]
    fn final_check_tolerates_trailing_period_when_closing_open_item() {
        let old = Batch::parse(
            "# Check v11 abc\n- [x] SELECT: done => observed\n- [ ] VISUAL: distinct look.\n- [ ] OFFLINE: caches shell.",
            "# Check v11 abc",
        )
        .unwrap();
        let next = "# Check v11 abc\n- [x] SELECT: done => observed\n- [x] VISUAL: distinct look => pixel counts\n- [x] OFFLINE: caches shell => sw v23";
        assert_eq!(
            progress(Some(&old), Some(next), "# Check v11 abc"),
            Finished
        );
    }
}
