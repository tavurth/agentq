mod common;
use agentq::app::Env;
use agentq::config::Rules;
use agentq::diagnostics;
use agentq::job::{Job, Status};
use agentq::simulation::{compare, Policy, Scenario};
use agentq::store::Store;

fn rules() -> Rules {
    Rules::parse(
        r#"
[resources]
cpu = 5
reserve_cpu = 1
memory = "10 MiB"
reserve_memory = "2 MiB"

[lanes.A]
[lanes.B]
[kinds.encode]
mode = "script"
command = ["encode"]
lane = "A"
resources = { cpu = 2, memory = "4 MiB" }

[kinds.save]
mode = "script"
command = ["save"]
lane = "A"
resources = { disk = "heavy" }

[kinds.preview]
mode = "script"
command = ["preview"]
priority = 50
lane = "B"
resources = { gpu = "shared" }

[kinds.draw]
mode = "script"
command = ["draw"]
lane = "B"
resources = { gpu = "exclusive" }
"#,
        "simulation",
    )
    .unwrap()
}

fn timed(ticket: &str, kind: &str, start: u32, end: u32) -> Job {
    let mut j = Job::new(ticket, "one", kind, Vec::new(), None, 0.);
    j.started = Some(start.into());
    j.finished = Some(end.into());
    j.status = Status::Passed;
    j
}

#[test]
fn slots_can_cut_wait_but_neither_cpu_nor_memory_can_be_overbooked() {
    let rules = rules();
    let mut cap = Scenario::configured(&rules);
    assert_eq!((cap.cpu, cap.memory), (Some(4), Some(8 << 20)));
    let jobs = [timed("t1", "encode", 2, 12), timed("t2", "encode", 12, 16)];
    cap.slots = Some(2);
    let r = compare(&jobs, &rules, cap).unwrap();
    assert_eq!(r.observed.elapsed_s, 16.);
    assert_eq!(r.modeled.unwrap().elapsed_s, 14.);
    assert_eq!(r.projected.elapsed_s, 10.);
    assert_eq!(r.projected.p95_wait_s, 0.);
    assert_eq!(r.projected.peak_actions, 2);
    for budget in [Scenario { cpu: Some(3), ..cap }, Scenario { memory: Some(7 << 20), ..cap }] {
        let p = compare(&jobs, &rules, budget).unwrap().projected;
        assert_eq!((p.elapsed_s, p.p95_wait_s, p.mean_wait_s), (14., 10., 5.));
    }
    cap.cpu = Some(1);
    assert!(compare(&jobs, &rules, cap).unwrap_err().contains("t1 exceeds"));
}

#[test]
fn respects_disk_gpu_lane_and_arrival_with_equal_completion_times() {
    let rules = rules();
    let mut cap = Scenario::configured(&rules);
    cap.slots = Some(4);
    let mut jobs = [
        timed("t1", "preview", 0, 5),
        timed("t2", "preview", 0, 5),
        timed("t3", "draw", 5, 9),
        timed("t4", "save", 0, 5),
        timed("t5", "save", 5, 10),
    ];
    let p = compare(&jobs, &rules, cap).unwrap().projected;
    assert_eq!((p.elapsed_s, p.peak_actions, p.mean_wait_s), (10., 3, 2.));
    jobs[4].submitted = 4.;
    assert_eq!(compare(&jobs, &rules, cap).unwrap().projected.mean_wait_s, 1.2);
    cap.slots = Some(1);
    assert_eq!(compare(&jobs, &rules, cap).unwrap().projected.elapsed_s, 14.);
}

#[test]
fn shared_results_and_batches_do_not_duplicate_work_or_lose_dependencies() {
    let rules = rules();
    let mut cap = Scenario::configured(&rules);
    cap.slots = Some(3);
    let mut jobs = [
        timed("t1", "encode", 1, 4),
        timed("t2", "encode", 1, 6),
        timed("t3", "encode", 1, 6),
        timed("t4", "draw", 6, 9),
        timed("t5", "preview", 9, 9),
    ];
    jobs[0].batch = Some("b1".into());
    jobs[1].batch = Some("b1".into());
    jobs[1].submitted = 1.;
    jobs[2].workflow.shared = Some("t1".into());
    jobs[2].started = None;
    jobs[3].workflow.after_success.push("t3".into());
    jobs[4].workflow.after.push("t4".into());
    let r = compare(&jobs, &rules, cap).unwrap();
    assert_eq!((r.tickets, r.actions, r.skipped), (4, 3, 1));
    assert_eq!((r.projected.elapsed_s, r.projected.peak_actions), (9., 1));
    jobs.reverse();
    assert_eq!(
        serde_json::to_string(&compare(&jobs, &rules, cap).unwrap()).unwrap(),
        serde_json::to_string(&r).unwrap()
    );
}

#[test]
fn policies_compare_on_identical_arrivals_and_only_when_work_is_ready() {
    let rules = rules();
    let mut cap = Scenario::configured(&rules);
    cap.cpu = Some(2);
    let jobs = [timed("t1", "encode", 0, 7), timed("t2", "save", 7, 8), timed("t3", "preview", 8, 11)];
    // The two one-CPU actions can run concurrently under either non-FIFO policy.
    cap.policy = Policy::Fifo;
    assert_eq!(compare(&jobs, &rules, cap).unwrap().projected.elapsed_s, 10.);
    cap.policy = Policy::Shortest;
    assert_eq!(compare(&jobs, &rules, cap).unwrap().projected.mean_wait_s, 1.);
    cap.cpu = Some(1);
    let jobs = &jobs[1..];
    let r = compare(jobs, &rules, cap).unwrap();
    assert_eq!(r.modeled.unwrap().p95_wait_s, 0.);
    cap.policy = Policy::Priority;
    assert_eq!(compare(jobs, &rules, cap).unwrap().projected.p95_wait_s, 3.);
    assert_eq!(r.projected.p95_wait_s, 1.);
}

#[test]
fn external_finishes_are_fixed_and_cycles_are_reported() {
    let rules = rules();
    let cap = Scenario::configured(&rules);
    let mut jobs = [timed("t1", "save", 0, 4), timed("t2", "preview", 4, 5)];
    jobs[1].workflow.after.push("t1".into());
    jobs[0].status = Status::Cancelled;
    jobs[0].started = None;
    let r = compare(&jobs, &rules, cap).unwrap();
    assert_eq!(r.fixed_dependencies, 1);
    assert_eq!(r.projected.elapsed_s, 5.);
    jobs[0].started = Some(0.);
    jobs[0].workflow.after.push("t2".into());
    assert!(compare(&jobs, &rules, cap).unwrap_err().contains("cycle"));
}

#[test]
fn command_is_read_only_and_validates_options_on_both_stores() {
    let s = common::scratch("simulation");
    let rules = rules();
    for store in [Store::open(&s.root.join("files")).unwrap(), Store::open_redb(&s.root.join("db")).unwrap()] {
        let env = Env { root: &s.root, rules: &rules, store: &store, exts: &[] };
        let run =
            |args: &str| diagnostics::command(&env, "replay", args.split_whitespace().map(String::from).collect());
        assert!(run("--simulate").is_err());
        {
            let _lock = store.lock().unwrap();
            store.write_jobs(&[timed("t1", "encode", 0, 7), timed("t2", "encode", 7, 8)]).unwrap();
        }
        let before = store.events(0).unwrap();
        let (text, code) = run("--simulate --slots 2 --cpu 4 --memory-mib 8 --policy fifo --json").unwrap();
        assert_eq!(code, 0);
        let result: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(result["projected"]["elapsed_s"], 7.);
        assert_eq!(result["scenario"]["policy"], "fifo");
        assert!(run("--simulate --slots 2").unwrap().0.contains("elapsed -1.000s"));
        for flags in [
            "--slots 0",
            "--cpu -1",
            "--memory-mib 18446744073709551615",
            "--until 3",
            "--policy junk",
            "--cpu 4 --cpu 2",
        ] {
            assert!(run(&format!("--simulate {flags}")).is_err());
        }
        assert_eq!(store.events(0).unwrap(), before);
        assert!(run("--until 0").unwrap().0.contains("0 recorded tickets"));
    }
}

#[test]
fn mixed_batches_take_one_slot_on_each_member_lane() {
    let rules = rules();
    let cap = Scenario::configured(&rules);
    let mut jobs = [
        timed("t1", "encode", 0, 4),
        timed("t2", "preview", 0, 4),
        timed("t3", "save", 4, 5),
        timed("t4", "draw", 4, 5),
    ];
    jobs[0].batch = Some("b1".into());
    jobs[1].batch = Some("b1".into());
    let result = compare(&jobs, &rules, cap).unwrap();
    assert_eq!(result.actions, 3);
    assert_eq!((result.projected.elapsed_s, result.projected.mean_wait_s), (5., 2.));
}

#[test]
fn baseline_respects_configured_lane_width() {
    let mut rules = rules();
    rules.lanes.get_mut("A").unwrap().slots = 2;
    let jobs = [timed("t1", "encode", 0, 5), timed("t2", "encode", 0, 5)];
    let mut scenario = Scenario::configured(&rules);
    scenario.slots = Some(1);
    let report = compare(&jobs, &rules, scenario).unwrap();
    assert_eq!(report.modeled.unwrap().elapsed_s, 5.0);
    assert_eq!(report.projected.elapsed_s, 10.0);
}
