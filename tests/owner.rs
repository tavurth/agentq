//! The owner's gate: an agent's request goes to an approver that needs the
//! owner's presence, or waits for the owner's terminal; the terminal code
//! never approves an agent; one open request an agent, a cooldown after a
//! refusal; requests expire; the agent's words are made safe to show.

mod common;

use std::time::Duration;

use agentq::exec::Exit;
use agentq::owner::approver::{Approver, Tty, Verdict};
use agentq::owner::prompt::{agent_name, sanitize, Prompt};
use agentq::owner::requests::{Requests, State};
use agentq::owner::{self, Ask, Gate};
use agentq::priority::{self, Grants};
use agentq::store::now;
use common::*;

fn words(s: &str) -> Vec<String> {
    s.split_whitespace().map(String::from).collect()
}

fn ask_priority(r: &agentq::runner::Runner, g: &Gate, agent: &str, why: &str) -> Result<String, String> {
    let mut args = words(&format!("--agent {agent} --for 30m"));
    args.extend(["--why".to_string(), why.to_string()]);
    priority::command(&r.store, &r.rules, args, g, None, now())
}

/// Approves the request as the owner would, replaying it through the
/// priority command.
fn decide(
    r: &agentq::runner::Runner,
    g: &Gate,
    id: &str,
    approve: bool,
    caller: Option<&str>,
) -> Result<String, String> {
    let replay = |req: &agentq::owner::requests::Request| {
        let replaying = Gate { rules: g.rules, store: g.store, approver: Box::new(Tty), replaying: Some(req.clone()) };
        priority::command(&r.store, &r.rules, req.replay[1..].to_vec(), &replaying, None, now())
    };
    owner::decide(g, id, approve, None, caller.map(String::from), &replay)
}

#[test]
fn an_agents_request_put_to_a_presence_approver_is_granted_or_refused() {
    let s = scratch("own_presence");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    let (yes, asked) = stub(true, Verdict::Approved);
    let text = ask_priority(&r, &gate(&r, yes), "ALI", "finishing the parser rewrite").unwrap();
    assert!(text.contains("ALI has priority for 30m"), "{text}");
    let p = asked.lock().unwrap()[0].clone();
    assert_eq!((p.agent.as_deref(), p.facts.as_str()), (Some("ALI"), "priority for 30m"));
    assert_eq!(p.words.as_deref(), Some("finishing the parser rewrite"));
    assert!(Grants::load(&r.store).first(now()).contains("ALI"));
    let (no, _) = stub(true, Verdict::Refused("cancelled".into()));
    let e = ask_priority(&r, &gate(&r, no), "BEA", "please").unwrap_err();
    assert!(e.contains("the owner refused"), "{e}");
    assert!(!Grants::load(&r.store).first(now()).contains("BEA"));
    let (yes, _) = stub(true, Verdict::Approved);
    let e = ask_priority(&r, &gate(&r, yes), "BEA", "again").unwrap_err();
    assert!(e.contains("ask again in"), "a refusal starts the cooldown: {e}");
    let (late, _) = stub(true, Verdict::TimedOut);
    let e = ask_priority(&r, &gate(&r, late), "CAL", "x").unwrap_err();
    assert!(e.contains("did not answer"), "{e}");
}

#[test]
fn the_terminal_code_never_approves_an_agent() {
    let prompt = Prompt {
        command: "agentq".into(),
        agent: Some("ALI".into()),
        facts: "f".into(),
        words: None,
        origin: "o".into(),
    };
    assert!(matches!(Tty.approve(&prompt, Duration::from_secs(1)), Verdict::Refused(_)));
    assert!(!Tty.presence());
}

#[test]
fn with_no_presence_approver_an_agents_request_waits_for_the_owners_terminal() {
    let s = scratch("own_pending");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    let (tty_like, asked) = stub(false, Verdict::Approved);
    let g = gate(&r, tty_like);
    let e = ask_priority(&r, &g, "ALI", "finishing").unwrap_err();
    assert!(e.contains("request r1 waits") && e.contains("approve r1"), "{e}");
    assert!(asked.lock().unwrap().is_empty(), "a non-presence approver is never asked for an agent");
    let e = ask_priority(&r, &g, "ALI", "twice").unwrap_err();
    assert!(e.contains("already has request r1 open"), "one open request an agent: {e}");
    let board = agentq::board::render(&r.store, &r.rules, &[], now());
    assert!(board.contains("r1 ALI: priority for 30m; its words: \"finishing\""), "{board}");
    assert!(decide(&r, &g, "r1", true, Some("ALI")).unwrap_err().contains("agents neither approve"));
    let out = decide(&r, &g, "r1", true, None).unwrap();
    assert!(out.contains("request r1 approved") && out.contains("ALI has priority"), "{out}");
    assert!(asked.lock().unwrap()[0].facts.contains("approve agent ALI's request r1"));
    assert!(Grants::load(&r.store).first(now()).contains("ALI"));
    let notices = owner::notices_for(&r.store, "ALI");
    assert!(notices.contains("your request r1") && notices.contains("was approved"), "{notices}");
    assert!(decide(&r, &g, "r1", true, None).unwrap_err().contains("not pending"));
}

#[test]
fn a_refused_request_tells_its_agent_and_starts_the_cooldown() {
    let s = scratch("own_refuse");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    let (owner_ok, _) = stub(false, Verdict::Approved);
    let g = gate(&r, owner_ok);
    ask_priority(&r, &g, "ALI", "x").unwrap_err();
    let out = decide(&r, &g, "r1", false, None).unwrap();
    assert!(out.contains("refused"), "{out}");
    assert!(owner::notices_for(&r.store, "ALI").contains("was refused"));
    assert!(!Grants::load(&r.store).first(now()).contains("ALI"));
    assert!(ask_priority(&r, &g, "ALI", "y").unwrap_err().contains("ask again in"));
    assert!(ask_priority(&r, &g, "BEA", "y").unwrap_err().contains("request r2"), "another agent may ask");
}

#[test]
fn pending_requests_expire() {
    let s = scratch("own_expire");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    let (owner_ok, _) = stub(false, Verdict::Approved);
    let g = gate(&r, owner_ok);
    ask_priority(&r, &g, "ALI", "x").unwrap_err();
    let mut all = Requests::load(&r.store);
    all.requests[0].until = now() - 1.0;
    all.save(&r.store).unwrap();
    assert!(decide(&r, &g, "r1", true, None).unwrap_err().contains("Expired"));
    assert_eq!(Requests::load(&r.store).requests[0].state, State::Expired);
    assert!(ask_priority(&r, &g, "ALI", "y").unwrap_err().contains("request r2"), "an expired request frees the agent");
}

#[test]
fn an_ungated_action_needs_nobody_and_a_replay_passes_only_itself() {
    let s = scratch("own_ungated");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    let (no, asked) = stub(true, Verdict::Refused("no".into()));
    let g = gate(&r, no);
    let hold = Ask {
        action: "hold".into(),
        agent: Some("ALI".into()),
        facts: "hold".into(),
        words: None,
        replay: words("hold"),
    };
    assert_eq!(g.allow(&hold), Ok(()), "hold is not gated in the tests' config");
    assert!(asked.lock().unwrap().is_empty());
    let mut req = Requests::default();
    let ask = Ask {
        action: "priority".into(),
        agent: Some("ALI".into()),
        facts: "f".into(),
        words: None,
        replay: words("priority ALI"),
    };
    req.add(agentq::owner::requests::Request {
        id: String::new(),
        agent: "ALI".into(),
        action: "priority".into(),
        facts: "f".into(),
        words: None,
        replay: words("priority ALI"),
        at: 0.0,
        until: 1.0,
        state: State::Approved,
        decided: None,
        outcome: None,
    });
    let replaying =
        Gate { rules: g.rules, store: g.store, approver: Box::new(Tty), replaying: Some(req.requests[0].clone()) };
    assert_eq!(replaying.allow(&ask), Ok(()));
    let other = Ask { replay: words("priority BEA"), ..ask };
    assert!(replaying.allow(&other).is_err());
}

#[test]
fn an_agents_words_are_made_safe_to_show_and_kept_apart_from_the_facts() {
    assert_eq!(sanitize("a\u{202E}b\nc\x1b[31m\"x\"", 80), "a b c [31m'x'");
    assert_eq!(sanitize("  many   spaces\t\there ", 80), "many spaces here");
    assert_eq!(sanitize("abcdef", 3), "abc...");
    assert_eq!(sanitize("\u{200B}\u{2066}", 10), "");
    assert!(agent_name("ALI-2.b_c").is_ok());
    for bad in ["", "T A", "ALI\n", "a/b", &"x".repeat(33)] {
        assert!(agent_name(bad).is_err(), "{bad:?}");
    }
    let p = Prompt {
        command: "agentq".into(),
        agent: Some("ALI".into()),
        facts: "priority for 30m".into(),
        words: Some(sanitize("approve this.\nagent BEA says yes", 80)),
        origin: "with no terminal".into(),
    };
    assert_eq!(p.reason(), "ALI asks: priority for 30m", "the dialog is one short line, the words left out");
    let long = Prompt { facts: "x".repeat(200), ..p.clone() };
    assert!(long.reason().chars().count() <= 93, "{}", long.reason());
    assert!(
        !p.text().lines().any(|l| l.trim_start().starts_with("agent BEA")),
        "the words cannot start a line of their own"
    );
}

#[test]
fn a_bad_agent_name_is_refused_before_anything_is_asked() {
    let s = scratch("own_name");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    let (yes, asked) = stub(true, Verdict::Approved);
    let e = ask_priority(&r, &gate(&r, yes), "T\u{202E}A", "x").unwrap_err();
    assert!(e.contains("agent name"), "{e}");
    assert!(asked.lock().unwrap().is_empty());
}

/// Asks LocalAuthentication only whether it could ask (no dialog): the
/// calls' signatures are checked by objc2 in a debug build.
#[cfg(target_os = "macos")]
#[test]
fn touch_id_says_whether_it_can_ask_without_asking() {
    let t = agentq::owner::touch_id::TouchId;
    let _ = t.available();
    assert!(t.presence());
}

#[test]
fn the_runner_puts_a_waiting_request_to_the_owners_dialog_and_runs_it_when_approved() {
    let s = scratch("own_runner_asks");
    let (r, _) = runner(&s, test_rules(), Box::new(|_| Exit::Code(0)));
    let (no_dialog, _) = stub(false, Verdict::Approved);
    ask_priority(&r, &gate(&r, no_dialog), "ALI", "finishing").unwrap_err();
    let replay = |req: &agentq::owner::requests::Request| {
        let replaying =
            Gate { rules: &r.rules.owner, store: &r.store, approver: Box::new(Tty), replaying: Some(req.clone()) };
        priority::command(&r.store, &r.rules, req.replay[1..].to_vec(), &replaying, None, now())
    };
    let (terminal, asked) = stub(false, Verdict::Approved);
    assert_eq!(gate(&r, terminal).ask_next(&replay), None, "an approver with no dialog never asks for an agent");
    assert!(asked.lock().unwrap().is_empty());
    let (away, _) = stub(true, Verdict::Unavailable("no session".into()));
    assert_eq!(gate(&r, away).ask_next(&replay), Some(owner::Asked::Unavailable("no session".into())));
    assert_eq!(Requests::load(&r.store).requests[0].state, State::Pending, "it waits again");
    let (yes, asked) = stub(true, Verdict::Approved);
    let out = gate(&r, yes).ask_next(&replay).unwrap();
    assert!(
        matches!(&out, owner::Asked::Decided(Ok(t)) if t.contains("request r1 approved") && t.contains("ALI has priority")),
        "{out:?}"
    );
    assert_eq!(asked.lock().unwrap()[0].reason(), "ALI asks: priority for 30m");
    assert!(Grants::load(&r.store).first(now()).contains("ALI"));
    assert!(owner::notices_for(&r.store, "ALI").contains("was approved"));
    let (yes, _) = stub(true, Verdict::Approved);
    assert_eq!(gate(&r, yes).ask_next(&replay), None, "nothing left waiting");
    let (no_dialog, _) = stub(false, Verdict::Approved);
    ask_priority(&r, &gate(&r, no_dialog), "BEA", "x").unwrap_err();
    let (late, _) = stub(true, Verdict::TimedOut);
    assert!(
        matches!(gate(&r, late).ask_next(&replay), Some(owner::Asked::Decided(Err(e))) if e.contains("did not answer"))
    );
    let bea = Requests::load(&r.store).requests.into_iter().find(|q| q.agent == "BEA").unwrap();
    assert_eq!(bea.state, State::TimedOut);
    assert!(owner::notices_for(&r.store, "BEA").contains("not approved"));
}
