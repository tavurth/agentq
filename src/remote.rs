//! Portable client. No local config, socket, or project discovery.
//! OpenSSH sends a single string for the remote login shell to parse.
use std::process::Command;

pub const USAGE: &str = "agentq remote [user@]HOST (--project NAME | --config /absolute/path) COMMAND [ARGS]";

fn invocation(args: &[String]) -> Result<(&str, String), String> {
    let [host, selector, project, command, rest @ ..] = args else {
        return Err(USAGE.into());
    };
    if host.is_empty()
        || host.starts_with('-')
        || !host.bytes().all(|b| b.is_ascii_alphanumeric() || b"@._-:[]".contains(&b))
        || project.is_empty()
        || !(selector == "--project" || (selector == "--config" && project.starts_with('/')))
        || command.starts_with('-')
        || command.is_empty()
        || matches!(command.as_str(), "run" | "owner-session" | "remote")
    {
        return Err(USAGE.into());
    }
    let mut line = String::from("agentq");
    for arg in [selector, project, command].into_iter().chain(rest) {
        line.push_str(" '");
        line.push_str(&arg.replace('\'', "'\\''"));
        line.push('\'');
    }
    Ok((host, line))
}

pub fn run(args: &[String]) -> Result<i32, String> {
    if matches!(args, [s] if s == "--help" || s == "-h") {
        println!("{USAGE}");
        return Ok(0);
    }
    let (host, line) = invocation(args)?;
    let status = Command::new("ssh")
        .args(["-T", "-o", "ClearAllForwardings=yes", "-o", "ForwardAgent=no", "--", host, &line])
        .status()
        .map_err(|e| format!("start OpenSSH: {e}"))?;
    Ok(status.code().unwrap_or(255))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_arguments_for_a_posix_login_shell() {
        let args = ["build@host", "--config", "/dir with space/q", "submit", "job", "", "a'b", "$HOME; *", "--config"]
            .map(String::from);
        let (host, line) = invocation(&args).unwrap();
        assert_eq!(host, "build@host");
        assert_eq!(line, r#"agentq '--config' '/dir with space/q' 'submit' 'job' '' 'a'\''b' '$HOME; *' '--config'"#);
    }

    #[test]
    fn explicit_host_and_project_are_required() {
        for (host, selector, value) in [
            ("-oProxyCommand=x", "--project", "one"),
            ("x y", "--project", "one"),
            ("host", "--config", "relative"),
            ("host", "--project", ""),
            ("host", "submit", "kind"),
        ] {
            assert!(invocation(&[host, selector, value, "board"].map(String::from)).is_err());
        }
    }
}
