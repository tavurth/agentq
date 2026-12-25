//! Agents' notices: each kind of news in its own file, kept like email —
//! reading marks it seen, nothing is deleted, and the archive stays whole.

mod common;

use agentq::notices::{self, Channel};
use agentq::store::Store;
use common::*;

#[test]
fn each_channel_is_told_once_and_apart_from_the_others() {
    let s = scratch("notices_channels");
    let store = Store::open(&s.root.join("q")).unwrap();
    notices::tell(&store, "ada", Channel::Owner, "your request r1 was approved");
    notices::tell(&store, "ada", Channel::Limits, "t3: overdue 6m of ~37s");
    notices::tell(&store, "bo", Channel::Owner, "not for ada");
    assert_eq!(notices::take_lines(&store, "ada", Channel::Owner), "\nnotice: your request r1 was approved");
    assert_eq!(notices::take_lines(&store, "ada", Channel::Owner), "", "seen, not told again");
    assert_eq!(notices::take(&store, "ada", Channel::Limits), "t3: overdue 6m of ~37s\n");
    assert!(notices::take(&store, "bo", Channel::Owner).contains("not for ada"));
    // Reading is not deleting: the archive keeps what was seen.
    assert_eq!(notices::archive(&store, "ada", Channel::Owner), "your request r1 was approved\n");
}

#[test]
fn notices_tells_every_channel_the_files_not_ready_first() {
    let s = scratch("notices_all");
    let store = Store::open(&s.root.join("q")).unwrap();
    notices::tell(&store, "ada", Channel::Limits, "t3 stopped");
    notices::tell(&store, "ada", Channel::Released, "crates/a released");
    notices::tell(&store, "ada", Channel::Readiness, "crates/a/src/lib.rs: does not parse");
    assert_eq!(
        notices::all_for(&store, "ada"),
        "crates/a/src/lib.rs: does not parse\nnotice: crates/a released\nnotice: t3 stopped"
    );
    assert_eq!(notices::all_for(&store, "ada"), "");
    // --all shows the whole archive, seen or not, and marks nothing.
    assert_eq!(
        notices::archive_for(&store, "ada"),
        "crates/a/src/lib.rs: does not parse\nnotice: crates/a released\nnotice: t3 stopped"
    );
    assert_eq!(notices::all_for(&store, "ada"), "", "reading the archive marks nothing new");
}

#[test]
fn new_lines_come_after_the_seen_ones() {
    let s = scratch("notices_seen");
    let store = Store::open(&s.root.join("q")).unwrap();
    notices::tell(&store, "ada", Channel::Limits, "first");
    assert_eq!(notices::take(&store, "ada", Channel::Limits), "first\n");
    notices::tell(&store, "ada", Channel::Limits, "second");
    assert_eq!(notices::take(&store, "ada", Channel::Limits), "second\n");
    assert_eq!(notices::archive(&store, "ada", Channel::Limits), "first\nsecond\n");
}

#[test]
fn a_name_that_could_point_outside_the_folder_is_refused() {
    let s = scratch("notices_name");
    let store = Store::open(&s.root.join("q")).unwrap();
    notices::tell(&store, "../evil", Channel::Owner, "should not land outside");
    assert!(!s.root.join("q/evil").exists(), "nothing is written outside notices/");
    assert_eq!(notices::take(&store, "../evil", Channel::Owner), "");
    assert_eq!(notices::archive(&store, "../evil", Channel::Owner), "");
}
