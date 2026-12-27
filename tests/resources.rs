//! Resource admission exercises real lane planning and lease lifetime.
mod common;

use agentq::config::Rules;
use agentq::exec::Exit;
use agentq::job::Status;
use agentq::resources::{report, set_yield};
use common::*;
use std::sync::Arc;

const CONFIG: &str = r#"
[kinds.render]
mode = "script"
command = ["render"]
[kinds.render.resources]
gpu = "exclusive"
memory = "1 MiB"
disk = "heavy"
[kinds.lint]
mode = "script"
command = ["lint"]
"#;

#[test]
fn memory_units_and_invalid_budgets_are_checked_at_load() {
    let rules = Rules::parse(CONFIG, "test").unwrap();
    let r = rules.kinds["render"].resources.unwrap();
    assert_eq!((r.cpu, r.memory), (1, 1 << 20));
    for config in
        ["cpu = 2\nreserve_cpu = 2", "memory = '1 GB'", "memory = '2000000000000 TiB'", "coordinator = 'local'"]
    {
        assert!(Rules::parse(&format!("{CONFIG}\n[resources]\n{config}"), "test").is_err(), "{config}");
    }
}

#[test]
fn yield_defers_expensive_work_but_a_light_ticket_can_pass_it() {
    let s = scratch("yield_light");
    let (r, _) = runner(&s, Rules::parse(CONFIG, "test").unwrap(), Box::new(|_| Exit::Code(0)));
    let heavy = submit(&r, "A", &["render"], None);
    let light = submit(&r, "B", &["lint"], None);
    set_yield(&r.store, true).unwrap();
    drain(&r);
    assert_eq!(job(&r, &heavy).waiting.as_deref(), Some("resources: manual yield"));
    assert_eq!(job(&r, &light).status, Status::Passed);
    let (mut second, _) = runner(&s, r.rules.clone(), Box::new(|_| Exit::Code(0)));
    second.changed = Box::new(|| panic!("readiness checked while still yielding"));
    assert!(!second.tick("main"));
    set_yield(&r.store, false).unwrap();
    drain(&r);
    assert_eq!(job(&r, &heavy).status, Status::Passed);
}

#[test]
fn reservations_cross_projects_and_drop_on_failure() {
    let left = scratch("resources_left");
    let right = scratch("resources_right");
    let config = format!("{CONFIG}\n[resources]\ncpu = 1\ncoordinator = '{}'", left.root.join("pool").display());
    let rules = Rules::parse(&config, "test").unwrap();
    let peer = Arc::new(runner(&right, rules.clone(), Box::new(|_| Exit::Code(0))).0);
    let dir = left.root.join("pool");
    std::fs::create_dir_all(&dir).unwrap();
    let stale = dir.join("agentq-lease-0-1.json");
    let other = dir.join("agentq-lease-notes.json");
    std::fs::write(&stale, "incomplete").unwrap();
    std::fs::write(&other, "keep").unwrap();
    let pending = submit(&peer, "B", &["lint"], None);
    let peer2 = peer.clone();
    let (r, _) = runner(
        &left,
        rules,
        Box::new(move |_| {
            assert!(!peer2.tick("main"));
            let view: serde_json::Value =
                serde_json::from_str(&report(&peer2.store, &peer2.rules, true).unwrap()).unwrap();
            assert_eq!(view["reserved"]["cpu"], 1);
            assert_eq!(view["reserved"]["gpu"], "exclusive");
            Exit::Code(1)
        }),
    );
    submit(&r, "A", &["render"], None);
    assert!(r.tick("main"));
    assert!(!stale.exists());
    assert_eq!(std::fs::read_to_string(other).unwrap(), "keep");
    assert!(job(&peer, &pending).waiting.unwrap().contains("CPUs"));
    assert!(peer.tick("main"));
    assert_eq!(job(&peer, &pending).status, Status::Passed);
}
