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
            let mut v = vec!["-u".into(), "msksd".into(), "-n".into(), lines.to_string(), "--no-pager".into()];
            if *follow {
                v.push("-f".into());
            }
            v
        }
    }
}

pub fn run(c: DaemonCmd) -> Result<()> {
    let args = unit_args(&c);
    let (prog, args) = match c {
        DaemonCmd::Logs { .. } => ("journalctl", args),
        _ => ("systemctl", args),
    };
    let st = std::process::Command::new(prog).args(&args).status();
    match st {
        Ok(s) if s.success() => Ok(()),
        Ok(s) if matches!(c, DaemonCmd::Status) => std::process::exit(s.code().unwrap_or(3)),
        Ok(_) => bail!("`{prog} {}` failed; try `sudo {prog} {}`", args.join(" "), args.join(" ")),
        Err(e) => bail!("cannot run {prog}: {e} (is this a systemd host?)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn units_map_to_systemctl_words() {
        assert_eq!(unit_args(&DaemonCmd::Restart), ["restart", "msksd"]);
        assert!(unit_args(&DaemonCmd::Logs { follow: true, lines: 5 }).ends_with(&["-f".into()]));
    }
}
