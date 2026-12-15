//! What a script or binary job is told in its environment, so a project's
//! own program can act as a kind's handler: the request, its results folder
//! and the state folder, the hold, the owner's switches, and how its
//! `--needs` stands against each binary the kind reads (`also_binaries`).
//! Lines it writes to `{results}/notes` become the job's notes.

use crate::config::Kind;
use crate::fingerprint::{self, Decision};
use crate::job::Job;
use crate::names::env_var;
use crate::needs::Needs;
use crate::runner::job::recorded_fingerprint;
use crate::runner::{binary_state, Runner};
use crate::store::now;

/// The job's own variables, `{PREFIX}_JOB_*` and `{PREFIX}_SWITCH_*`.
pub fn job_env(r: &Runner, job: &Job, kind: &Kind) -> Vec<(String, String)> {
    let var = |name: &str, value: String| (env_var(name), value);
    let mut out = vec![
        var("JOB_TICKET", job.ticket.clone()),
        var("JOB_AGENT", job.agent.clone()),
        var("JOB_KIND", job.kind.clone()),
        var("JOB_RESULTS", r.store.results(&job.ticket).to_string_lossy().into()),
        var("JOB_STATE", r.store.root.to_string_lossy().into()),
    ];
    out.extend(job.needs.clone().map(|n| var("JOB_NEEDS", n)));
    out.extend(r.store.hold(r.rules.hold.max_s, now()).map(|h| var("JOB_HOLD", h.reason)));
    out.extend(crate::switch::env(&r.store, &r.rules));
    let needs = job.needs.as_deref().map(|n| Needs::parse(n).unwrap_or(Needs::Built));
    for (i, bin) in kind.also_binaries.iter().enumerate() {
        let path = bin.path();
        out.push(var(&format!("JOB_ALSO_{i}"), path.clone()));
        out.push(var(&format!("JOB_ALSO_{i}_FINGERPRINT"), recorded_fingerprint(r, &path)));
        if let Some(needs) = &needs {
            out.push(var(&format!("JOB_ALSO_{i}_COVERS"), covers(r, bin, needs)));
        }
    }
    out
}

/// `yes` when the binary on disk holds what `needs` asks, else `no: why`.
fn covers(r: &Runner, bin: &crate::config::Binary, needs: &Needs) -> String {
    let path = bin.path();
    let records = fingerprint::records(&r.store);
    let record = records.get(&path);
    let (exists, valid) = binary_state(&r.root.join(&path), record.map(|x| x.built_at));
    let graph = r.graph();
    let current = fingerprint::snapshot(&r.store, &r.root, &fingerprint::inputs(&r.root, bin, &graph));
    match fingerprint::decide(needs, exists, record, valid, &current, &graph) {
        Decision::Run => "yes".into(),
        Decision::Build(why) | Decision::Fail(why) => format!("no: {why}"),
    }
}

/// The notes the job wrote for itself, one a line, taken from its results.
pub fn notes_written(r: &Runner, ticket: &str) -> Vec<String> {
    let text = crate::store::take_file(&r.store.results(ticket).join("notes"));
    text.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect()
}
