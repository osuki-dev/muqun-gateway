//! Issues that survive review rounds, and when that means another model should try.
#![allow(dead_code)]

use std::collections::BTreeSet;

use super::{
    IssueRef, ModelChange, ReviewRound, ISSUE_SAME_JACCARD, ISSUE_STOPWORDS, MODEL_CHANGES_PER_RUN,
};

/// Two issues are the same when their files agree (only checked when both name one)
/// and their notes share enough words. Line numbers are never compared. Notes with no
/// words left after filtering are never the same issue as anything.
pub(crate) fn same_issue(a: &IssueRef, b: &IssueRef) -> bool {
    Key::of(a).matches(&Key::of(b))
}

/// An issue reduced to what is compared, so each note is tokenised once.
struct Key<'a> {
    file: Option<&'a str>,
    words: BTreeSet<String>,
}

impl<'a> Key<'a> {
    fn of(issue: &'a IssueRef) -> Self {
        Key {
            file: issue.file.as_deref().map(normalize_file),
            words: note_words(&issue.note),
        }
    }

    fn matches(&self, other: &Key<'_>) -> bool {
        if let (Some(a), Some(b)) = (self.file, other.file) {
            if a != b {
                return false;
            }
        }
        let union = self.words.union(&other.words).count();
        if union == 0 {
            return false;
        }
        let shared = self.words.intersection(&other.words).count();
        shared as f64 / union as f64 >= ISSUE_SAME_JACCARD
    }
}

/// Trims, strips leading `./` and a trailing `:line` or `:line:column`, so a file
/// reference that names a moved line is still the same file.
fn normalize_file(file: &str) -> &str {
    let mut file = file.trim();
    while let Some(rest) = file.strip_prefix("./") {
        file = rest;
    }
    for _ in 0..2 {
        match file.rsplit_once(':') {
            Some((head, line))
                if !head.is_empty()
                    && !line.is_empty()
                    && line.bytes().all(|b| b.is_ascii_digit()) =>
            {
                file = head;
            }
            _ => break,
        }
    }
    file
}

/// Lowercase words split on non-alphanumeric characters (Unicode-aware), without
/// stopwords, words under 3 characters and numbers (line numbers are never compared).
fn note_words(note: &str) -> BTreeSet<String> {
    note.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.chars().all(char::is_numeric))
        .map(str::to_lowercase)
        .filter(|w| w.chars().count() >= 3 && !ISSUE_STOPWORDS.contains(&w.as_str()))
        .collect()
}

/// How many issues of this round match some issue of the previous one (saturating).
pub(crate) fn surviving(prev: &[IssueRef], now: &[IssueRef]) -> u8 {
    let prev: Vec<Key> = prev.iter().map(Key::of).collect();
    let n = now
        .iter()
        .map(Key::of)
        .filter(|issue| prev.iter().any(|p| p.matches(issue)))
        .count();
    u8::try_from(n).unwrap_or(u8::MAX)
}

/// Looks at the last two rounds. Once the model has changed in this run, the person
/// decides; otherwise a surviving issue, then an unchanged tree, asks for another model.
pub(crate) fn should_change_model(rounds: &[ReviewRound]) -> Option<ModelChange> {
    let changes = rounds.iter().filter(|r| r.model_changed).count();
    if changes >= usize::from(MODEL_CHANGES_PER_RUN) {
        return None;
    }
    let [.., prev, last] = rounds else {
        return None;
    };
    if !prev.changes_requested || !last.changes_requested {
        return None;
    }
    if surviving(&prev.issues, &last.issues) > 0 {
        return Some(ModelChange::SameIssue);
    }
    match (&prev.fingerprint, &last.fingerprint) {
        (Some(a), Some(b)) if a == b => Some(ModelChange::NoNewChanges),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn i(f: Option<&str>, n: &str) -> IssueRef {
        IssueRef {
            file: f.map(Into::into),
            note: n.into(),
        }
    }

    fn rd(n: u8, issues: Vec<IssueRef>, fp: Option<&str>) -> ReviewRound {
        ReviewRound {
            n,
            changes_requested: true,
            issues,
            fingerprint: fp.map(Into::into),
            surviving: 0,
            model_changed: false,
        }
    }

    #[test]
    fn the_same_issue_is_found_across_reworded_notes_and_moved_lines() {
        assert!(same_issue(
            &i(Some("src/a.rs"), "Missing permission check on delete route"),
            &i(
                Some("./src/a.rs"),
                "The delete route is missing a permission check"
            )
        ));
        assert!(!same_issue(
            &i(Some("src/a.rs"), "Missing permission check on delete route"),
            &i(Some("src/b.rs"), "Missing permission check on delete route")
        ));
        assert!(!same_issue(
            &i(None, "Rounding error in the refund total"),
            &i(None, "Missing test for empty input")
        ));
    }

    #[test]
    fn similarity_holds_at_its_boundary_and_empty_notes_never_match() {
        // 3 shared of 5 words is 0.6: the same issue; 4 shared of 7 is below it.
        assert!(same_issue(
            &i(None, "alpha beta gamma delta"),
            &i(None, "alpha beta gamma omega")
        ));
        assert!(!same_issue(
            &i(None, "alpha beta gamma delta kappa"),
            &i(None, "alpha beta gamma delta sigma lambda")
        ));
        // Line numbers are never compared, in the note or after the file; a missing file
        // on one side is not compared either.
        assert!(same_issue(
            &i(Some("src/a.rs:120"), "Typo at line 120"),
            &i(Some("./src/a.rs:245:7"), "Typo at line 245")
        ));
        assert!(same_issue(
            &i(Some("src/a.rs"), "line 12: unchecked owner"),
            &i(None, "line 40: unchecked owner")
        ));
        // Notes with no words left after stopwords and short words are not the same issue.
        assert!(!same_issue(&i(None, "it is not"), &i(None, "on a ok")));
        assert!(!same_issue(&i(None, ""), &i(None, "")));
        // Non-ASCII letters and separators are handled by character, not by byte.
        assert!(same_issue(
            &i(None, "Résumé validation missing"),
            &i(None, "missing RÉSUMÉ\u{2014}validation, again")
        ));
        assert!(!same_issue(
            &i(None, "Café total wrong"),
            &i(None, "Café label wrong")
        ));
        let many: Vec<IssueRef> = (0..300).map(|_| i(None, "unchecked owner")).collect();
        assert_eq!(surviving(&many[..1], &many), u8::MAX);
    }

    #[test]
    fn a_surviving_issue_or_an_unchanged_tree_changes_the_model_once() {
        let x = i(Some("src/a.rs"), "Missing permission check on delete route");
        let y = i(Some("src/c.rs"), "Unused import");
        assert_eq!(
            should_change_model(&[
                rd(1, vec![x.clone()], Some("f1")),
                rd(2, vec![x.clone()], Some("f2"))
            ]),
            Some(ModelChange::SameIssue)
        );
        assert_eq!(
            should_change_model(&[
                rd(1, vec![x.clone()], Some("f1")),
                rd(2, vec![y.clone()], Some("f2"))
            ]),
            None
        );
        assert_eq!(
            should_change_model(&[
                rd(1, vec![x.clone()], Some("f1")),
                rd(2, vec![y.clone()], Some("f1"))
            ]),
            Some(ModelChange::NoNewChanges)
        );
        assert_eq!(
            should_change_model(&[rd(1, vec![x.clone()], None), rd(2, vec![y.clone()], None)]),
            None
        );
        let mut changed = rd(2, vec![x.clone()], Some("f2"));
        changed.model_changed = true;
        assert_eq!(
            should_change_model(&[
                rd(1, vec![x.clone()], Some("f1")),
                changed,
                rd(3, vec![x.clone()], Some("f3"))
            ]),
            None
        );
        // A change of model earlier in the run still counts, outside the last two rounds.
        let mut first = rd(1, vec![x.clone()], Some("f1"));
        first.model_changed = true;
        assert_eq!(
            should_change_model(&[
                first,
                rd(2, vec![x.clone()], Some("f2")),
                rd(3, vec![x.clone()], Some("f3"))
            ]),
            None
        );
        // An approved round or a single round never changes the model.
        let mut approved = rd(2, vec![x.clone()], Some("f1"));
        approved.changes_requested = false;
        assert_eq!(
            should_change_model(&[rd(1, vec![x.clone()], Some("f1")), approved]),
            None
        );
        assert_eq!(should_change_model(&[rd(1, vec![x], Some("f1"))]), None);
    }
}
