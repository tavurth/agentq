//! `agentq`: the job queue for coding agents, configured by `agentq.toml`.

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // A desktop approver must never discover or run a worker's project.
    if args.first().is_some_and(|s| s == "owner-session") {
        if let Err(e) = agentq::owner::session::run(&args[1..]) {
            eprintln!("agentq: {e}");
            std::process::exit(2);
        }
        return;
    }
    match agentq::app::Setup::discover(&mut args) {
        Ok(setup) if args.first().is_some_and(|s| s == "where") => {
            match agentq::discovery::location(&setup, args.iter().any(|a| a == "--json")) {
                Ok(output) => println!("{output}"),
                Err(e) => {
                    eprintln!("agentq where: {e}");
                    std::process::exit(2);
                }
            }
        }
        Ok(setup) => agentq::app::main_with(setup),
        Err(e) => {
            eprintln!("agentq: {e}");
            std::process::exit(2);
        }
    }
}
