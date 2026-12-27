//! A POSIX login shell receives the complete remote command as one string.
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn ssh_round_trip_keeps_job_arguments_and_status_without_discovering_local_rules() {
    let root = std::env::temp_dir().join(format!("agentq_remote_{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("agentq.toml"), "invalid = [").unwrap();
    for (name, script) in [
        ("ssh", "#!/bin/sh\nwhile [ \"$1\" != -- ]; do shift; done\nshift\n[ \"$1\" = dev@host ] || exit 9\nexec /bin/sh -c \"$2\"\n"),
        ("agentq", "#!/bin/sh\nprintf '%s\\000' \"$@\"\nexit 23\n"),
    ] {
        let path = root.join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let args = ["--project", "dev", "submit", "--agent", "a", "run", "a'b", "", "two words", "$(echo hello)", "a\nb"];
    let out = Command::new(env!("CARGO_BIN_EXE_agentq"))
        .current_dir(&root)
        .env("PATH", &root)
        .args(["remote", "dev@host"])
        .args(args)
        .output()
        .unwrap();
    std::fs::remove_dir_all(root).unwrap();
    assert_eq!(out.status.code(), Some(23), "{out:?}");
    assert_eq!(out.stdout, format!("{}\0", args.join("\0")).as_bytes());
}
