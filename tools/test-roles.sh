#!/bin/sh
# Run in an isolated Unix CI account with passwordless sudo to nobody.
# All commands executed as nobody use a private test project, never a live queue.
set -eu
unset AGENTQ_DIR AGENTQ_PROJECT AGENTQ_CONFIG AGENTQ_AGENT AGENTQ_NO_AUTOSTART
root=$(mktemp -d /tmp/agentq-roles.XXXXXXXX)
trap 'if [ -n "${worker:-}" ]; then kill "$worker" 2>/dev/null || true; wait "$worker" || true; fi; rm -rf "$root"' EXIT
cp "$1" "$root/agentq"
cd "$root"
chmod 755 . agentq
uid=$(id -u nobody)
test "$uid" != "$(id -u)"
peer() { sudo -n -u nobody -- "$root/agentq" --config "$root/agentq.toml" "$@"; }
for role in owner reader; do
    cat > agentq.toml <<EOF
[control]
database = "redb"
${role}_uids = [$uid]
[owner]
approver = "tty"
[kinds.echo]
mode = "script"
command = ["/bin/echo", "ok"]
EOF
    chmod 644 agentq.toml
    ./agentq run &
    worker=$!
    n=0
    while [ ! -S .agentq/control.sock ]; do
        n=$((n+1))
        test "$n" -lt 100
        sleep .1
    done
    chmod 755 .agentq
    peer board
    if peer submit --agent disallowed echo; then exit 1; fi
    if peer stop; then exit 1; fi
    if [ "$role" = owner ]; then
        peer pause
        ./agentq submit --agent test echo
        peer result t1 | grep queued
        peer go
        ./agentq wait t1 --timeout 10
    else
        peer result t1 | grep passed
        if peer hold; then exit 1; fi
    fi
    ./agentq stop
    wait "$worker"
    worker=
done
