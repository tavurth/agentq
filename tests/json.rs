//! The `--json` outputs: the board, the claims and a result as JSON an
//! agent can read instead of parsing the text.

mod common;

use agentq::board;
use agentq::cli::claims as cli_claims;
use agentq::job::Job;
use agentq::store::Store;
use common::*;

#[test]
fn the_board_the_claims_and_a_result_are_json() {
    let s = scratch("json");
    let store = Store::open(&s.root.join("q")).unwrap();
    let rules = rules();
    let job = Job::new("t1", "ada", "run", vec!["echo".into(), "hi".into()], None, 0.0);
    store.write_job(&job).unwrap();

    let b: serde_json::Value = serde_json::from_str(&board::render_json(&store, &rules, 0.0)).unwrap();
    assert_eq!(b["jobs"][0]["ticket"], "t1");
    assert_eq!(b["jobs"][0]["agent"], "ada");
    assert!(b["claims"].is_object());
    assert!(b["hold"].is_null());

    let c: serde_json::Value = serde_json::from_str(&cli_claims::list_json(&store)).unwrap();
    assert!(c["claims"].is_array());
    assert!(c["plans"].is_object());

    let j: serde_json::Value = serde_json::from_str(&serde_json::to_string_pretty(&job).unwrap()).unwrap();
    assert_eq!(j["ticket"], "t1");
    assert_eq!(j["status"], "queued");
}
