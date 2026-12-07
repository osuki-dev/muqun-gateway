//! Review strength from the changed paths (stub; the `strength` track fills it in).
#![allow(dead_code)]

use super::{ChangedPath, ReviewStrength};

pub(crate) fn classify(_changes: &[ChangedPath]) -> ReviewStrength {
    ReviewStrength::default()
}

pub(crate) fn parse_numstat_z(_out: &str) -> Vec<ChangedPath> {
    Vec::new()
}

pub(crate) fn has_schema_statement<'a>(_added_lines: impl IntoIterator<Item = &'a str>) -> bool {
    false
}

pub(crate) fn strict_addendum(_strength: &ReviewStrength) -> String {
    String::new()
}
