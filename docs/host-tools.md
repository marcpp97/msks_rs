# Host tools on demand

A guest can run a few programs of the host (`git`, `gh`, a compiler on a
licensed toolchain…) without the host's credentials or files entering the VM.
Default: **nothing is allowed**.

```
guest: git status ──► /usr/local/bin/git (link to msks-guestd)
                      └─ vsock, host port 1025 ─► msksd
                           rules (tool, arguments, working directory) ─► deny / run
                           audit line  ─► host-tools.log
```

## Use

```sh
msks host-tool allow git status                 # exactly `git status`
msks host-tool allow git log '**'               # `git log` and anything after
msks host-tool allow --cwd /work/app git --any-args   # any git, only below /work/app
msks host-tool allow -w box gh pr list          # only workspace box
msks host-tool deny git push '**'               # deny wins over allow
msks host-tool shim box git gh                  # link them in a running workspace
msks host-tool ls | rm <id> | log
```

Argument patterns: a literal, `*` (one argument), `prefix*`, and a final `**`
(any rest, also empty). No arguments listed means the tool takes none.
Rules and the audit are for the operator (root or the daemon's account).

## Threat model

What the design protects, and what it does not.

| Guest can | Why it is bounded |
|---|---|
| Ask for any program name | Only names matching `[A-Za-z0-9._+-]+` without a slash; resolved in `/usr/local/bin:/usr/bin:/bin`, never from the guest's path or environment. |
| Pass any arguments | They must match an allow rule and no deny rule. Default deny. |
| Choose the working directory | It must lie inside a directory the workspace shares with the host (the mount's host path replaces the guest path; `..` is refused). |
| Set environment variables, user, stdin | The call's environment is rebuilt (`PATH`, `HOME`, `USER`, `LANG`, `GIT_TERMINAL_PROMPT=0`); the user is the workspace's owner (the daemon drops privileges). Only stdin bytes pass. |
| Run for ever | A call is killed after 10 minutes, or when the guest hangs up. |

What an allow rule *does* give the guest: the real tool, with the owner's
permissions on the host, working on the shared directory. `git` with
`--any-args` can run hooks and aliases of the repository the guest itself can
write; an allowed `gh` uses the owner's `gh` login. Allow the narrowest
arguments you can (`status`, `diff`, `log **`), keep dangerous subcommands
under `deny`, and read the audit (`msks host-tool log`: time, workspace, tool,
arguments, working directory, verdict, exit code).

Not covered: tools that read files outside the working directory by argument
(`cat /etc/shadow`: do not allow such tools with `**`); a read-only share is
not enforced on the host side of a call; no per-call confirmation yet (a rule
is the consent).

## Wire

Port 1025 (guest → host). Cloud-hypervisor connects a guest's call to the unix
socket `<vm dir>/vsock.sock_1025`, which `msksd` opens when the workspace
starts. Frames are `msks-agent-proto`'s: the guest sends `Exec` (argv, cwd) and
`Stdin`/`Eof`; the host answers `Stdout`, `Stderr`, then `Exit` (126 when
refused, with an `Error` frame saying why).
