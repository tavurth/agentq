//! Agents' notices: each kind of news in its own file, told once, and
//! `notices` telling them all with the files not ready first.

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
    assert_eq!(notices::take_lines(&store, "ada", Channel::Owner), "", "told once");
    assert_eq!(notices::take(&store, "ada", Channel::Limits), "t3: overdue 6m of ~37s\n");
    assert!(notices::take(&store, "bo", Channel::Owner).contains("not for ada"));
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
}
