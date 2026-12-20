//! Which held items may start, and how each is isolated. Stubs until the
//! `parallel-core` track.
#![allow(dead_code)]

use super::kernel::types::{Isolation, Item};

/// The task ids of the items that may start now.
pub(crate) fn ready(_items: &[Item]) -> Vec<String> {
    Vec::new()
}

pub(crate) fn isolation_for(_item: &Item, _running: &[Item]) -> Isolation {
    Isolation::Shared
}
