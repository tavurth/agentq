//! `agentq`: the job queue for coding agents, configured by `agentq.toml`.

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    match agentq::app::Setup::discover(&mut args) {
        Ok(setup) => agentq::app::main_with(setup),
        Err(e) => {
            eprintln!("agentq: {e}");
            std::process::exit(2);
        }
    }
}
