//! `agentq`: the job queue for coding agents, configured by `agentq.toml`.

mod remote;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|s| s == "remote") {
        match remote::run(&args[1..]) {
            Ok(code) => std::process::exit(code),
            Err(e) => {
                eprintln!("agentq remote: {e}");
                std::process::exit(2);
            }
        }
    }
    local(args);
}

#[cfg(not(unix))]
fn local(args: Vec<String>) {
    eprintln!("{}", remote::USAGE);
    if !args.is_empty() && !matches!(args[0].as_str(), "-h" | "--help" | "help") {
        std::process::exit(2);
    }
}

#[cfg(unix)]
fn local(mut args: Vec<String>) {
    // A desktop approver must never discover or run a worker's project.
    if args.first().is_some_and(|s| s == "owner-session") {
        if let Err(e) = agentq::owner::session::run(&args[1..]) {
            eprintln!("agentq: {e}");
            std::process::exit(2);
        }
        return;
    }
    match agentq::discovery::discover_cli(&mut args) {
        Ok(setup) if args.first().is_some_and(|s| s == "where") => {
            match agentq::discovery::location(&setup, args.iter().any(|a| a == "--json")) {
                Ok(output) => println!("{output}"),
                Err(e) => {
                    eprintln!("agentq where: {e}");
                    std::process::exit(2);
                }
            }
        }
        Ok(setup) => agentq::app::main_with_args(setup, args),
        Err(e) => {
            eprintln!("agentq: {e}");
            std::process::exit(2);
        }
    }
}
