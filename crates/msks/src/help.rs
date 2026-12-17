//! The top-level `--help`: commands in groups (like `sbx --help`), with
//! internal plumbing hidden. A test keeps this table and the real
//! subcommands in step.

use crate::Cli;
use clap::{CommandFactory, FromArgMatches};

/// (group, [(command, one-line description)])
pub const GROUPS: &[(&str, &[(&str, &str)])] = &[
    (
        "Sandbox",
        &[
            (
                "run",
                "Run an agent in a workspace with a directory mounted",
            ),
            (
                "agent",
                "Open the workspace's agent in a persistent session",
            ),
            ("attach", "Reattach to a running agent session"),
            ("create", "Create a workspace"),
            ("ls", "List workspaces"),
            ("inspect", "Show one workspace as JSON"),
            ("exec", "Run a command in a workspace"),
            (
                "shell",
                "Shell in a workspace (through its agent; alias: ssh)",
            ),
            ("cp", "Copy files between the host and a workspace"),
            ("port", "Publish and list workspace ports"),
            ("start", "Start (or resume) a workspace"),
            ("stop", "Stop a workspace (--suspend keeps its memory)"),
            ("suspend", "Pause a workspace into a snapshot"),
            ("rm", "Delete a workspace"),
            ("prune", "Remove stopped workspaces (--all: every one)"),
            ("rename", "Rename a workspace"),
            ("clone", "Copy a stopped workspace"),
            ("resize", "Resize a stopped workspace's disks or topology"),
            ("mount", "Share a host path into a workspace"),
            ("umount", "Stop sharing a host path"),
            ("logs", "What the guest printed on its console"),
            ("console", "Attach to the serial console"),
        ],
    ),
    (
        "Management",
        &[
            ("daemon", "Control the msksd service"),
            ("df", "Disk usage and pressure"),
            ("volume", "Named volumes shared into workspaces"),
            (
                "login",
                "Log in once for all workspaces; the token stays on the host",
            ),
            ("logout", "Forget the stored login"),
            (
                "kit",
                "Reusable workspace recipes (packages, env, network, volumes)",
            ),
            ("ttl", "Stop or remove a workspace after a time"),
            ("schedule", "Commands run inside a workspace on a timer"),
            ("diagnose", "Check this host for what msksd needs"),
            ("policy", "HTTP allow/deny rules and decision log"),
            ("egress", "Network egress: modes, allow lists, decisions"),
            (
                "secret",
                "Secret placeholders (credentials the guest never sees)",
            ),
            ("host-tool", "Host programs a workspace may run (git, gh…)"),
            ("settings", "Client preferences"),
            ("template", "The image catalog (ls, pull, import, save…)"),
            ("reset", "Return one workspace to its image"),
            ("home", "Export or import a workspace's home volume"),
            ("root", "Export or import a workspace's root overlay"),
            ("workspace", "Move a whole workspace between installs"),
        ],
    ),
    (
        "Experimental",
        &[
            ("mcp", "MCP servers for the agents"),
            ("skills", "Agent skills (SKILL.md) in a workspace"),
            ("env", "A sandbox described in msksenv.yaml"),
            ("tui", "Terminal UI (also: run msks with no arguments)"),
        ],
    ),
    (
        "Other",
        &[
            ("setup", "Install msks on this host (needs root)"),
            ("uninstall", "Remove msks from this host"),
            ("completion", "Shell completion script"),
            ("version", "Print the version"),
            ("help", "Help about any command"),
        ],
    ),
];

fn template() -> String {
    let mut t = String::from(
        "{about}\n\nUsage: {usage}\n\nRun `msks` with no arguments for the terminal UI.\n",
    );
    for (group, cmds) in GROUPS {
        t.push_str(&format!("\n{group}:\n"));
        for (name, desc) in *cmds {
            t.push_str(&format!("  {name:<12}{desc}\n"));
        }
    }
    t.push_str(
        "\nOptions:\n{options}\n\nUse \"msks <command> --help\" for more about a command.\n",
    );
    t
}

/// The CLI definition with the grouped top-level help.
pub fn command() -> clap::Command {
    Cli::command().help_template(template())
}

pub fn parse() -> Cli {
    // `msks` alone: the interface on a terminal, the help otherwise.
    let mut m = if std::env::args_os().len() == 1 {
        use std::io::IsTerminal;
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            command().get_matches_from(["msks", "tui"])
        } else {
            let _ = command().print_help();
            std::process::exit(0);
        }
    } else {
        command().get_matches()
    };
    Cli::from_arg_matches_mut(&mut m).unwrap_or_else(|e| e.exit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_match_the_visible_commands() {
        let cmd = Cli::command();
        let mut visible: Vec<String> = cmd
            .get_subcommands()
            .filter(|c| !c.is_hide_set())
            .map(|c| c.get_name().to_string())
            .collect();
        visible.sort();
        let mut listed: Vec<String> = GROUPS
            .iter()
            .flat_map(|(_, c)| c.iter().map(|(n, _)| n.to_string()))
            .collect();
        listed.retain(|n| n != "help");
        listed.sort();
        assert_eq!(visible, listed);
    }

    #[test]
    fn help_is_grouped_and_hides_plumbing() {
        let mut c = command();
        let h = c.render_help().to_string();
        for g in ["Sandbox:", "Management:", "Experimental:", "Other:"] {
            assert!(h.contains(g), "{g}");
        }
        for hidden in ["forward", "events", "tokens", "health"] {
            assert!(!h.contains(&format!("  {hidden} ")), "{hidden}");
        }
        for stale in ["claude", "rsync", "gui-shortcut", "iced"] {
            assert!(!h.contains(stale), "{stale}");
        }
    }

    #[test]
    fn sbx_names_are_primary() {
        let c = Cli::command();
        for n in [
            "inspect", "port", "template", "diagnose", "df", "version", "setup",
        ] {
            assert!(c.find_subcommand(n).is_some(), "{n}");
        }
        for old in ["info", "proxy", "image", "doctor", "storage"] {
            assert!(c.find_subcommand(old).is_some(), "alias {old}");
        }
    }
}
