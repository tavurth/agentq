//! The owner's priority: the granted agent's jobs start first in a lane,
//! the kind's order kept within each class; grants end by themselves or
//! when revoked; only the owner's approval grants; a hold and another
//! agent's unready files still hold a priority job.

mod common;

use std::collections::BTreeSet;

use agentq::claims::Claims;
use agentq::exec::Exit;
use agentq::owner::approver::Verdict;
use agentq::plan::{self, Action, Ctx, Plan};
use agentq::priority::{self, Grants};
use agentq::runner::Runner;
use agentq::store::now;
use common::*;

fn plan_with(r: &Runner, lane: &str, hold: Option<&str>, first: &[&str]) -> Plan {
    let jobs = r.store.jobs();
    let claims = Claims::load(&r.store);
    let g = r.graph();
    let decisions = r.decisions(&jobs, &g);
    let first: BTreeSet<String> = first.iter().map(|s| s.to_string()).collect();
    let ctx = Ctx {
        rules: &r.rules,
        jobs: &jobs,
        claims: &claims,
        graph: &g,
        hold: hold.map(String::from),
        now: now(),
        decisions: &decisions,
        auto: &[],
        first: &first,
        exts: &[],
    };
    plan::plan(lane, &ctx)
}

fn cargo_tickets(p: &Plan) -> Vec<String> {
    match &p.action {
        Some(Action::Cargo { tickets, .. }) => tickets.clone(),
        other => panic!("{other:?}"),
    }
}

fn words(s: &str) -> Vec<String> {
    s.split_whitespace().map(String::from).collect()
}

#[test]
fn a_priority_agents_jobs_go_first_and_the_kinds_order_holds_within_each_class() {
    let s = scratch("prio_order");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    let a_check = submit(&r, "A", &["check", "-p", "a"], None);
    let b_test = submit(&r, "B", &["test", "-p", "b", "--lib"], None);
    let b_check = submit(&r, "B", &["check", "-p", "c", "--lib"], None);
    assert_eq!(
        cargo_tickets(&plan_with(&r, "build", None, &[])),
        std::slice::from_ref(&a_check),
        "no grant: kind priority, then ticket"
    );
    assert_eq!(
        cargo_tickets(&plan_with(&r, "build", None, &["B"])),
        std::slice::from_ref(&b_check),
        "B's check before B's test"
    );
    r.store.update(&b_check, |j| j.status = agentq::job::Status::Passed).unwrap();
    assert_eq!(cargo_tickets(&plan_with(&r, "build", None, &["B"])), [b_test], "B's test before A's check");
    let order: Vec<String> = plan::order(&r.store.jobs(), &r.rules, &BTreeSet::from(["B".to_string()]))
        .iter()
        .map(|j| j.ticket.clone())
        .collect();
    assert_eq!(order.last(), Some(&a_check));
}

#[test]
fn a_grant_ends_by_itself_and_when_revoked() {
    let mut g = Grants::default();
    g.grant("A", 100.0, 60.0);
    g.grant("B", 100.0, 3600.0);
    assert_eq!(g.first(130.0), BTreeSet::from(["A".to_string(), "B".to_string()]));
    assert_eq!(g.first(200.0), BTreeSet::from(["B".to_string()]), "A's minute is over");
    g.grant("A", 200.0, 60.0);
    assert_eq!(g.grants.iter().filter(|x| x.agent == "A").count(), 1, "a renewal replaces");
    assert_eq!(g.revoke(Some("A"), 210.0), 1);
    assert_eq!(g.first(210.0), BTreeSet::from(["B".to_string()]));
    assert_eq!(g.revoke(Some("A"), 210.0), 0);
    assert_eq!(g.revoke(None, 210.0), 1);
    assert!(g.first(210.0).is_empty());
}

#[test]
fn the_owner_grants_through_the_approver_and_an_agent_may_end_only_its_own() {
    let s = scratch("prio_gate");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    let t = now();
    let cmd = |args: &str, g: &agentq::owner::Gate, env: Option<&str>| {
        priority::command(&r.store, &r.rules, words(args), g, env.map(String::from), t)
    };
    let (yes, asked) = stub(false, Verdict::Approved);
    let me = gate(&r, yes);
    let (no, _) = stub(false, Verdict::Refused("not approved".into()));
    let refusing = gate(&r, no);
    let e = cmd("QUIN --agent ALI", &me, None).unwrap_err();
    assert!(e.contains("only for itself"), "{e}");
    assert!(
        cmd("QUIN", &me, Some("ALI")).unwrap_err().contains("only for itself"),
        "the environment names an agent too"
    );
    assert!(asked.lock().unwrap().is_empty(), "nothing is put to the owner for another agent");
    assert!(cmd("QUIN", &refusing, None).unwrap_err().contains("not approved"));
    assert!(Grants::load(&r.store).first(t).is_empty(), "nothing granted by a refusal");
    assert!(cmd("QUIN --for 5h", &me, None).unwrap_err().contains("max_s"), "past the longest grant");
    cmd("QUIN --for 30m", &me, None).unwrap();
    cmd("ALI", &me, None).unwrap();
    let shown = asked.lock().unwrap().clone();
    assert_eq!(shown[0].facts, "give QUIN priority for 30m");
    assert_eq!(shown[0].agent, None);
    let g = Grants::load(&r.store);
    assert_eq!(g.first(t), BTreeSet::from(["QUIN".to_string(), "ALI".to_string()]));
    let qp = g.grants.iter().find(|x| x.agent == "QUIN").unwrap();
    assert_eq!(qp.until - qp.since, 1800.0);
    let ta = g.grants.iter().find(|x| x.agent == "ALI").unwrap();
    assert_eq!(ta.until - ta.since, r.rules.priority.default_s as f64);
    assert!(cmd("off ALI --agent QUIN", &me, None).unwrap_err().contains("only its own"));
    cmd("off --agent QUIN", &refusing, None).unwrap();
    assert_eq!(
        Grants::load(&r.store).first(t),
        BTreeSet::from(["ALI".to_string()]),
        "giving up one's own needs nobody"
    );
    assert!(cmd("off", &refusing, None).is_err(), "ending every grant is the owner's");
    cmd("off ALI", &me, None).unwrap();
    assert!(Grants::load(&r.store).first(t).is_empty());
}

#[test]
fn a_hold_still_holds_a_priority_job() {
    let s = scratch("prio_hold");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    let t = submit(&r, "B", &["check", "-p", "a"], None);
    let p = plan_with(&r, "build", Some("perf testing"), &["B"]);
    assert_eq!(p.action, None);
    assert!(p.waiting.iter().any(|(tk, why)| *tk == t && why.contains("held")), "{:?}", p.waiting);
}

#[test]
fn a_priority_job_still_waits_on_another_agents_unready_files_and_others_go_meanwhile() {
    let s = scratch("prio_claims");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    let mut c = Claims::default();
    c.claim("C", &["crates/c/src/lib.rs".into()], now());
    c.set_ready("C", &[], false);
    c.save(&r.store).unwrap();
    let a = submit(&r, "A", &["check", "-p", "a"], None);
    let b = submit(&r, "B", &["check", "-p", "c", "--lib"], None);
    let p = plan_with(&r, "build", None, &["B"]);
    assert_eq!(cargo_tickets(&p), [a]);
    assert!(p.waiting.iter().any(|(tk, why)| *tk == b && why.contains("crates/c/src/lib.rs")), "{:?}", p.waiting);
}

#[test]
fn the_runner_reads_the_grant_and_the_board_shows_it() {
    let s = scratch("prio_runner");
    let (r, calls) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    submit(&r, "A", &["check", "-p", "a"], None);
    let b = submit(&r, "B", &["check", "-p", "b", "--lib"], None);
    let mut g = Grants::default();
    g.grant("B", now(), 600.0);
    g.save(&r.store).unwrap();
    assert!(r.tick("build"));
    assert_eq!(job(&r, &b).status, agentq::job::Status::Passed);
    assert!(calls.lock().unwrap()[0].args.iter().any(|a| a == "b"), "B's check ran first");
    let board = agentq::board::render(&r.store, &r.rules, &[], now());
    assert!(board.contains("priority: B (ends in"), "{board}");
}
