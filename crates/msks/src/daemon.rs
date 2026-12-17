//! `msks daemon status|start|stop|restart|logs` (sbx daemon): thin wrappers
//! over the `msksd` systemd unit. Start/stop/restart need root; without it
//! the command says which `sudo` line to run.

use anyhow::{Result, bail};
use clap::Subcommand;

#[derive(Subcommand)]
pub enum DaemonCmd {
    /// Is the daemon up (unit state and an API answer).
    Status,
    Start,
    Stop,
    Restart,
    /// The daemon's journal (`-f` follows).
    Logs {
        #[arg(short, long)]
        follow: bool,
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: u32,
    },
}

fn unit_args(c: &DaemonCmd) -> Vec<String> {
    match c {
        DaemonCmd::Status => vec!["is-active".into(), "msksd".into()],
        DaemonCmd::Start => vec!["start".into(), "msksd".into()],
        DaemonCmd::Stop => vec!["stop".into(), "msksd".into()],
        DaemonCmd::Restart => vec!["restart".into(), "msksd".into()],
        DaemonCmd::Logs { follow, lines } => {
            let mut v = vec![
                "-u".into(),
                "msksd".into(),
                "-n".into(),
                lines.to_string(),
                "--no-pager".into(),
            ];
            if *follow {
                v.push("-f".into());
            }
            v
        }
    }
}

/// `systemctl show` as a one-line report; the exit code stays 0 when active, 3 when not.
fn status() -> Result<()> {
    let out = std::process::Command::new("systemctl")
        .args([
            "show",
            "msksd",
            "-p",
            "ActiveState,SubState,MainPID,ActiveEnterTimestamp,MemoryCurrent",
        ])
        .output()
        .map_err(|e| anyhow::anyhow!("cannot run systemctl: {e} (is this a systemd host?)"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let get = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(k).and_then(|r| r.strip_prefix('=')))
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let (active, sub) = (get("ActiveState"), get("SubState"));
    let up = active == "active";
    let (dot, color) = if up { ("●", "32") } else { ("○", "31") };
    let paint = crate::tabular::color_on();
    let mark = if paint {
        format!("\x1b[{color}m{dot}\x1b[0m")
    } else {
        dot.to_string()
    };
    let mut line = format!("{mark} msksd {sub}");
    if up {
        let since = get("ActiveEnterTimestamp");
        if !since.is_empty() {
            line.push_str(&format!(" · since {since}"));
        }
        let pid = get("MainPID");
        if pid != "0" && !pid.is_empty() {
            line.push_str(&format!(" · pid {pid}"));
        }
        // The unit's cgroup also counts the VMs (cloud-hypervisor, virtiofsd)
        // and their page cache, so show the daemon's own memory apart.
        let own = std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()
            .and_then(|t| {
                t.lines()
                    .find_map(|l| l.strip_prefix("VmRSS:"))
                    .and_then(|r| r.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
            })
            .map(|k| k * 1024);
        let unit = get("MemoryCurrent").parse::<u64>().ok();
        match (own, unit) {
            (Some(o), Some(u)) => line.push_str(&format!(
                " · {} daemon, {} with its VMs",
                crate::tabular::human_bytes(o),
                crate::tabular::human_bytes(u)
            )),
            (Some(o), None) => line.push_str(&format!(" · {}", crate::tabular::human_bytes(o))),
            (None, Some(u)) => line.push_str(&format!(" · {} with its VMs", crate::tabular::human_bytes(u))),
            _ => {}
        }
    } else if active.is_empty() {
        line = format!("{mark} msksd is not installed (run: sudo msksd setup)");
    } else {
        line.push_str(&format!(
            " ({active}); start it with: sudo msks daemon start"
        ));
    }
    println!("{line}");
    if !up {
        std::process::exit(3);
    }
    Ok(())
}

pub fn run(c: DaemonCmd) -> Result<()> {
    if matches!(c, DaemonCmd::Status) {
        return status();
    }
    let args = unit_args(&c);
    let (prog, args) = match c {
        DaemonCmd::Logs { .. } => ("journalctl", args),
        _ => ("systemctl", args),
    };
    let st = std::process::Command::new(prog).args(&args).status();
    match st {
        Ok(s) if s.success() => Ok(()),
        Ok(s) if matches!(c, DaemonCmd::Status) => std::process::exit(s.code().unwrap_or(3)),
        Ok(_) => bail!(
            "`{prog} {}` failed; try `sudo {prog} {}`",
            args.join(" "),
            args.join(" ")
        ),
        Err(e) => bail!("cannot run {prog}: {e} (is this a systemd host?)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn units_map_to_systemctl_words() {
        assert_eq!(unit_args(&DaemonCmd::Restart), ["restart", "msksd"]);
        assert!(
            unit_args(&DaemonCmd::Logs {
                follow: true,
                lines: 5
            })
            .ends_with(&["-f".into()])
        );
    }
}
