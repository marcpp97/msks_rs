//! Host operation: `msksd doctor` (what the daemon will exec, and the
//! deployment's own state) and `msksd setup` (packages, accounts, kernel
//! settings, the systemd unit). Original: `server/doctor.py` and
//! `server/hostsetup/*`. Debian/Ubuntu and Fedora are the package targets;
//! NixOS installs through its module (`dist/nixos/module.nix`).

use std::path::{Path, PathBuf};

use msks_core::settings::{Env, NetSettings, VmmSettings};

pub const ACCESS_GROUP: &str = "msks";
pub const DAEMON_USER: &str = "msksd";
pub const DAEMON_HOME: &str = "/var/lib/msksd";
pub const SOCKET_PATH: &str = "/run/msks/msksd.sock";
pub const UNIT_PATH: &str = "/etc/systemd/system/msksd.service";
pub const SYSCTL_FILE: &str = "/etc/sysctl.d/msks-egress.conf";
pub const MODULES_FILE: &str = "/etc/modules-load.d/msks.conf";
/// Holds the daemon's data folder when it is not the default; the client reads it.
pub const DATA_DIR_FILE: &str = "/etc/msks/data-dir";
pub const CONFIG_FILE: &str = "/etc/msks/msksd.yaml";
pub const MODULES: &[&str] = &[
    "tun",
    "nf_tables",
    "nft_chain_nat",
    "nft_masq",
    "nft_ct",
    "nft_reject",
    "nf_reject_ipv4",
    "nf_nat",
    "nf_conntrack",
    "nfnetlink_queue",
];
const ADMIN_DIRS: &[&str] = &["/usr/local/sbin", "/usr/sbin", "/sbin"];
const CH_VERSION: &str = "v54.0";
const CH_SHA256: &str = "4f4f98a3d661a40f3e5272627cc895a1b2e525f2f6bedf5f895f9cd21ba5c65b";

// ---- the host seen by the doctor ----------------------------------------------

pub trait Host {
    /// A name resolved on PATH; `.1` is true when only an admin directory held it.
    fn which(&self, name: &str) -> Option<(String, bool)>;
    fn exists(&self, path: &str) -> bool;
    fn read(&self, path: &str) -> Option<String>;
    fn is_socket(&self, path: &str) -> bool;
    /// Whether looking at `path` fails with "permission denied" (its
    /// directory is closed to this account), as opposed to being absent.
    fn path_denied(&self, _path: &str) -> bool {
        false
    }
    /// Whether the running firewalld lists `zone` (None: could not ask).
    fn zone_listed(&self, _zone: &str) -> Option<bool> {
        None
    }
    /// Whether the invoking account holds `group` (root passes).
    fn in_group(&self, group: &str) -> Option<bool>;
    fn unit_active(&self) -> Option<bool>;
    /// Whether the invoking account can open `path` for reading and writing
    /// (`/dev/kvm` is often present but owned by group `kvm`).
    fn can_open_rw(&self, path: &str) -> bool {
        self.exists(path)
    }
}

pub struct RealHost;

fn executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.is_file()
        && std::fs::metadata(p)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
}

impl Host for RealHost {
    fn which(&self, name: &str) -> Option<(String, bool)> {
        if name.contains('/') {
            return executable(Path::new(name)).then(|| (name.to_string(), false));
        }
        let path = std::env::var("PATH").unwrap_or_default();
        for d in path.split(':').filter(|d| !d.is_empty()) {
            let p = Path::new(d).join(name);
            if executable(&p) {
                return Some((p.display().to_string(), false));
            }
        }
        ADMIN_DIRS.iter().find_map(|d| {
            let p = Path::new(d).join(name);
            executable(&p).then(|| (p.display().to_string(), true))
        })
    }
    fn exists(&self, path: &str) -> bool {
        Path::new(path).exists()
    }
    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }
    fn can_open_rw(&self, path: &str) -> bool {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .is_ok()
    }
    fn is_socket(&self, path: &str) -> bool {
        use std::os::unix::fs::FileTypeExt;
        std::fs::symlink_metadata(path)
            .map(|m| m.file_type().is_socket())
            .unwrap_or(false)
    }
    fn path_denied(&self, path: &str) -> bool {
        std::fs::symlink_metadata(path)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
    }
    fn zone_listed(&self, zone: &str) -> Option<bool> {
        let out = std::process::Command::new("firewall-cmd")
            .arg("--get-zones")
            .output()
            .ok()
            .filter(|o| o.status.success())?;
        let text = String::from_utf8_lossy(&out.stdout);
        Some(text.split_whitespace().any(|z| z == zone))
    }
    fn in_group(&self, group: &str) -> Option<bool> {
        // SAFETY: plain libc identity queries.
        if unsafe { libc::geteuid() } == 0 {
            return Some(true);
        }
        let groups = self.read("/etc/group")?;
        let gid = groups
            .lines()
            .find(|l| l.split(':').next() == Some(group))?
            .split(':')
            .nth(2)?
            .parse::<u32>()
            .ok()?;
        // Membership as the daemon sees it (account database), not this
        // session's groups: those only refresh at login and do not matter.
        // SAFETY: getpwuid result is read at once; the buffer holds `n` entries.
        unsafe {
            let pw = libc::getpwuid(libc::geteuid());
            if pw.is_null() {
                return None;
            }
            let mut n: libc::c_int = 256;
            let mut buf = vec![0 as libc::gid_t; n as usize];
            let rc = libc::getgrouplist(
                (*pw).pw_name,
                (*pw).pw_gid,
                buf.as_mut_ptr(),
                &mut n,
            );
            Some(rc >= 0 && buf[..n as usize].contains(&(gid as libc::gid_t)))
        }
    }
    fn unit_active(&self) -> Option<bool> {
        let out = std::process::Command::new("systemctl")
            .args(["is-active", "msksd.service"])
            .output()
            .ok()?;
        Some(String::from_utf8_lossy(&out.stdout).trim() == "active")
    }
}

// ---- package hints ---------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Pkg {
    Apt,
    Dnf,
    Nix,
}

pub fn detect_pkg(h: &dyn Host) -> Pkg {
    if h.exists("/etc/NIXOS") {
        Pkg::Nix
    } else if h.which("dnf").is_some() && h.which("apt-get").is_none() {
        Pkg::Dnf
    } else {
        Pkg::Apt
    }
}

/// `(apt, dnf, nix)` package carrying a tool.
fn package_of(tool: &str) -> Option<(&'static str, &'static str, &'static str)> {
    Some(match tool {
        "virtiofsd" => ("virtiofsd", "virtiofsd", "virtiofsd"),
        "mkfs.ext4" | "resize2fs" | "e2fsck" => ("e2fsprogs", "e2fsprogs", "e2fsprogs"),
        "nft" => ("nftables", "nftables", "nftables"),
        "conntrack" => ("conntrack", "conntrack-tools", "conntrack-tools"),
        _ => return None,
    })
}

pub fn hint(tool: &str, pkg: Pkg) -> String {
    let base = tool.rsplit('/').next().unwrap_or(tool);
    if base == "cloud-hypervisor" {
        return match pkg {
            Pkg::Nix => "nix profile install nixpkgs#cloud-hypervisor".into(),
            _ => format!(
                "msksd setup installs the pinned static release ({CH_VERSION}), or fetch it from \
                 https://github.com/cloud-hypervisor/cloud-hypervisor/releases"
            ),
        };
    }
    match (package_of(base), pkg) {
        (Some((a, _, _)), Pkg::Apt) => format!("sudo apt-get install -y {a}"),
        (Some((_, d, _)), Pkg::Dnf) => format!("sudo dnf install -y {d}"),
        (Some((_, _, n)), Pkg::Nix) => format!("nix profile install nixpkgs#{n}"),
        (None, _) => format!("install `{base}` with your package manager"),
    }
}

// ---- the doctor -----------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Level {
    Ok,
    Warn,
    Err,
}

#[derive(Debug, Clone)]
pub struct Row {
    pub name: String,
    pub level: Level,
    pub detail: String,
    pub hint: Vec<String>,
}

fn row(name: &str, level: Level, detail: impl Into<String>, hint: Vec<String>) -> Row {
    Row {
        name: name.into(),
        level,
        detail: detail.into(),
        hint,
    }
}

pub fn doctor(h: &dyn Host, vmm: &VmmSettings, net: &NetSettings) -> Vec<Row> {
    let pkg = detect_pkg(h);
    let mut rows = Vec::new();
    let mut tool = |name: &str, bin: &str, level_if_missing: Level| {
        let label = bin.rsplit('/').next().unwrap_or(bin);
        match h.which(bin) {
            Some((p, admin_only)) => {
                let (lvl, extra) = if admin_only {
                    (
                        Level::Warn,
                        " (found only in an admin directory: add /usr/sbin:/sbin to PATH)",
                    )
                } else {
                    (Level::Ok, "")
                };
                rows.push(row(name, lvl, format!("{p}{extra}"), vec![]));
            }
            None => rows.push(row(
                name,
                level_if_missing,
                format!("`{bin}` not found"),
                vec![hint(label, pkg)],
            )),
        }
    };
    tool("cloud-hypervisor", &vmm.cloud_hypervisor, Level::Err);
    tool("virtiofsd", &vmm.virtiofsd, Level::Warn);
    tool("mkfs.ext4", &vmm.mkfs_ext4, Level::Err);
    tool("resize2fs", &vmm.resize2fs, Level::Err);
    tool("e2fsck", &vmm.e2fsck, Level::Err);
    if net.enabled {
        if !net.ip_tool.is_empty() {
            tool("ip", &net.ip_tool, Level::Err);
        }
        tool("nft", &net.nft_tool, Level::Err);
        tool("conntrack", &net.conntrack_tool, Level::Warn);
    }

    rows.push(if h.exists("/dev/kvm") && !h.can_open_rw("/dev/kvm") {
        row(
            "kvm",
            Level::Warn,
            "/dev/kvm exists but this account cannot open it",
            vec!["fine for the client: the msksd service account has the kvm group (`sudo msksd setup`). Only `msksd serve` run by hand needs `sudo usermod -aG kvm $USER`".into()],
        )
    } else if h.exists("/dev/kvm") {
        row("kvm", Level::Ok, "/dev/kvm present and accessible", vec![])
    } else {
        row(
            "kvm",
            Level::Err,
            "/dev/kvm is missing",
            vec!["enable virtualization in firmware and load kvm_intel or kvm_amd".into()],
        )
    });
    if net.enabled {
        rows.push(if h.exists("/dev/net/tun") {
            row("tun", Level::Ok, "/dev/net/tun present", vec![])
        } else {
            row(
                "tun",
                Level::Err,
                "/dev/net/tun is missing",
                vec!["sudo modprobe tun".into()],
            )
        });
        rows.push(
            match h
                .read("/proc/sys/net/ipv4/ip_forward")
                .map(|s| s.trim().to_string())
            {
                Some(v) if v != "0" => row("ip_forward", Level::Ok, "net.ipv4.ip_forward=1", vec![]),
                _ => row(
                    "ip_forward",
                    Level::Err,
                    "net.ipv4.ip_forward is 0",
                    vec![format!(
                        "echo net.ipv4.ip_forward=1 | sudo tee {SYSCTL_FILE} && sudo sysctl --load {SYSCTL_FILE}"
                    )],
                ),
            },
        );
    }
    rows.push(match h.in_group(ACCESS_GROUP) {
        Some(true) => row(
            "msks-group",
            Level::Ok,
            format!("member of `{ACCESS_GROUP}`"),
            vec![],
        ),
        Some(false) => row(
            "msks-group",
            Level::Warn,
            format!("not in `{ACCESS_GROUP}`"),
            vec![format!(
                "sudo usermod -aG {ACCESS_GROUP} $USER  (applies at once)"
            )],
        ),
        None => row(
            "msks-group",
            Level::Warn,
            format!("no `{ACCESS_GROUP}` group on this host"),
            vec!["sudo msksd setup".into()],
        ),
    });
    // /etc/firewalld is closed to ordinary accounts: then ask firewalld itself.
    let zone_missing = if h.exists(FIREWALLD_ZONE) {
        false
    } else if h.path_denied(FIREWALLD_ZONE) {
        h.zone_listed("msks") == Some(false)
    } else {
        true
    };
    if h.which("firewall-cmd").is_some() && zone_missing {
        rows.push(row(
            "firewalld",
            Level::Err,
            "firewalld would drop DHCP from the workspaces (no `msks` zone): they never get an address",
            vec!["sudo msksd setup".into()],
        ));
    }
    if let Some(r) = ufw_row(h) {
        rows.push(r);
    }
    if let Some(r) = nft_row(h) {
        rows.push(r);
    }
    rows.push(match h.unit_active() {
        Some(true) => row("msksd-unit", Level::Ok, "msksd.service is active", vec![]),
        _ => row(
            "msksd-unit",
            Level::Warn,
            "msksd.service is not active",
            vec!["sudo msksd setup, or: sudo systemctl enable --now msksd".into()],
        ),
    });
    rows.push(if h.is_socket(SOCKET_PATH) {
        row("shared-socket", Level::Ok, SOCKET_PATH, vec![])
    } else if h.path_denied(SOCKET_PATH) {
        let dir = SOCKET_PATH.rsplit_once('/').map_or("/", |(d, _)| d);
        row(
            "shared-socket",
            Level::Warn,
            format!("permission denied in {dir} (old msksd; its socket directory is group-only)"),
            vec![
                "the daemon is older than this client: run `sudo msksd setup` (or restart msksd) to open the socket directory".to_string(),
            ],
        )
    } else {
        row(
            "shared-socket",
            Level::Warn,
            format!("{SOCKET_PATH} is not a socket"),
            vec!["start the system daemon".into()],
        )
    });
    rows
}

/// ufw (Ubuntu/Debian desktops) enabled with a default that drops incoming
/// traffic also drops the workspaces' DHCP, like firewalld's default zone.
/// Only the world-readable config is looked at: the rules themselves need
/// root, so this cannot tell whether an allow rule is already there.
fn ufw_row(h: &dyn Host) -> Option<Row> {
    let on = h
        .read("/etc/ufw/ufw.conf")?
        .lines()
        .any(|l| l.trim().eq_ignore_ascii_case("ENABLED=yes"));
    let drops = h.read("/etc/default/ufw").is_some_and(|t| {
        t.lines().any(|l| {
            let l = l.trim().replace('"', "");
            l == "DEFAULT_INPUT_POLICY=DROP" || l == "DEFAULT_INPUT_POLICY=REJECT"
        })
    });
    (on && drops).then(|| {
        row(
            "ufw",
            Level::Warn,
            "ufw is enabled and drops incoming traffic: workspaces may never get an address (DHCP, udp 67)",
            vec![
                "if `msks ssh` times out right after start: sudo ufw allow in on msks+  \
                 (ufw takes the `+` wildcard of iptables; not verified by msks yet), then restart the workspace"
                    .into(),
            ],
        )
    })
}

/// A hand-written nftables ruleset (`nftables.service`) whose input chain has
/// `policy drop` drops the DHCP from the workspaces too. Only the usual config
/// files are read (the live ruleset needs root); a rule accepting `msks-*`
/// in the same chain is taken as the answer.
fn nft_row(h: &dyn Host) -> Option<Row> {
    let text = ["/etc/nftables.conf", "/etc/sysconfig/nftables.conf"]
        .iter()
        .find_map(|p| h.read(p))?;
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let drops = lines.iter().enumerate().any(|(i, l)| {
        l.contains("hook input")
            && lines[i..(i + 3).min(lines.len())]
                .iter()
                .any(|n| n.contains("policy drop"))
    });
    (drops && !text.contains("msks")).then(|| {
        row(
            "nftables",
            Level::Warn,
            "your nftables ruleset drops incoming traffic by default: workspaces may never get an address (DHCP, udp 67)",
            vec![
                "if `msks ssh` times out right after start, add to the input chain of your ruleset: \
                 iifname \"msks-*\" accept   (not verified by msks), then reload nftables"
                    .into(),
            ],
        )
    })
}

/// The printable report and the exit code (1 when any row errors).
#[cfg(test)]
pub fn render(rows: &[Row]) -> (String, i32) {
    render_with(rows, false)
}

/// `pretty` (a terminal): coloured marks and no detail on passing rows.
pub fn render_with(rows: &[Row], pretty: bool) -> (String, i32) {
    let mut out = String::new();
    let (mut ok, mut warn, mut err) = (0, 0, 0);
    for r in rows {
        let (m, col) = match r.level {
            Level::Ok => {
                ok += 1;
                ("✓", "\x1b[32m")
            }
            Level::Warn => {
                warn += 1;
                ("⚠", "\x1b[33m")
            }
            Level::Err => {
                err += 1;
                ("✗", "\x1b[31m")
            }
        };
        if pretty {
            if r.level == Level::Ok {
                out.push_str(&format!("{col}{m}\x1b[0m {}\n", r.name));
            } else {
                out.push_str(&format!("{col}{m}\x1b[0m {}: {}\n", r.name, r.detail));
            }
        } else {
            out.push_str(&format!("{m} {}: {}\n", r.name, r.detail));
        }
        for h in &r.hint {
            out.push_str(&format!("    {h}\n"));
        }
    }
    let plural = |n: i32, w: &str| format!("{n} {w}{}", if n == 1 { "" } else { "s" });
    let mut tally = vec![format!("{ok} passed")];
    if err > 0 {
        tally.push(plural(err, "error"));
    }
    if warn > 0 {
        tally.push(plural(warn, "warning"));
    }
    out.push_str(&format!("\n{}\n", tally.join(", ")));
    (out, i32::from(err > 0))
}

pub fn run_doctor(env: &Env) -> anyhow::Result<i32> {
    let vmm = VmmSettings::from_env(env).map_err(anyhow::Error::msg)?;
    let net = NetSettings::from_env(env).map_err(anyhow::Error::msg)?;
    use std::io::IsTerminal;
    let pretty = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    let (text, code) = render_with(&doctor(&RealHost, &vmm, &net), pretty);
    print!("{text}");
    Ok(code)
}

// ---- setup ----------------------------------------------------------------------------------

/// The data folder of the unit already installed, so a re-run of `setup` keeps it.
pub fn installed_data_dir() -> Option<String> {
    let t = std::fs::read_to_string(DATA_DIR_FILE).ok()?;
    Some(t.trim().to_string()).filter(|d| d.starts_with('/'))
}

pub fn unit_text(msksd: &str, uplink: Option<&str>, state_dir: &str) -> String {
    let mut s = format!(
        "[Unit]\n\
         Description=msks daemon (workspaces as cloud-hypervisor microvms)\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         StartLimitIntervalSec=0\n\n\
         [Service]\n\
         User={DAEMON_USER}\n\
         Group={DAEMON_USER}\n\
         SupplementaryGroups={ACCESS_GROUP} kvm\n\
         AmbientCapabilities=cap_net_admin cap_net_bind_service\n\
         CapabilityBoundingSet=cap_net_admin cap_net_bind_service cap_setgid cap_setpcap cap_setuid\n\
         ExecStart=\"{msksd}\"\n\
         ExecReload=/bin/kill -HUP $MAINPID\n\
         Environment=MSKSD_EGRESS_ENABLED=true\n"
    );
    if let Some(u) = uplink {
        s.push_str(&format!("Environment=MSKSD_EGRESS_UPLINK={u}\n"));
    }
    // systemd makes (and owns) /var/lib/msksd; a custom folder is made by setup.
    let state_directory = if state_dir == DAEMON_HOME { "StateDirectory=msksd\n" } else { "" };
    s.push_str(&format!(
        "Environment=MSKSD_SOCKET={SOCKET_PATH}\n\
         Environment=MSKSD_SOCKET_GROUP={ACCESS_GROUP}\n\
         Environment=MSKSD_STATE_DIR={state_dir}\n\
         {state_directory}\
         RuntimeDirectory=msks\n\
         KillMode=mixed\n\
         Restart=always\n\
         RestartSec=1\n\
         TimeoutStopSec=180s\n\
         StandardInput=null\n\
         StandardOutput=journal\n\
         StandardError=journal\n\n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    ));
    s
}

pub const CONFIG_TEMPLATE: &str = "# msksd settings (YAML). Keys are the MSKSD_* variables without the prefix,\n\
# lower case. Environment variables override this file. Restart or SIGHUP\n\
# msksd to apply LLM model changes.\n\
#\n\
# llm_models:\n\
#   - model_name: \"*\"\n\
#     params:\n\
#       api_base: https://api.anthropic.com/v1\n\
#       api_key: file:/etc/msks/anthropic.key\n";

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Write {
        path: String,
        content: String,
        mode: u32,
        keep_existing: bool,
    },
    Run(Vec<String>),
    Remove(String),
    Note(String),
}

#[derive(Debug, Clone, Default)]
pub struct SetupOpts {
    pub no_packages: bool,
    pub no_service: bool,
    pub uninstall: bool,
    /// With `uninstall`: keep workspaces, config and the service account.
    pub keep_data: bool,
    /// The account that gets the `msks` and `kvm` groups.
    pub user: Option<String>,
    pub uplink: Option<String>,
    /// Where the daemon keeps workspaces, images and its database (default `/var/lib/msksd`).
    pub data_dir: Option<String>,
    /// Where the daemon binary lands (`/usr/local/bin/msksd`).
    pub install_dir: String,
}

/// Fedora's login-shell PATH addition (original: `FEDORA_PROFILE_PATH_BLOCK`).
const FIREWALLD_ZONE: &str = "/etc/firewalld/zones/msks.xml";
const FIREWALLD_POLICY: &str = "/etc/firewalld/policies/msks-egress.xml";
/// firewalld puts a new interface in its default zone, which drops DHCP (67)
/// and the gateway services: a guest never gets an address. This zone covers
/// every `msks-*` tap (wildcard) and opens only what a guest needs from the host.
const FIREWALLD_ZONE_XML: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
<zone>\n\
  <short>msks</short>\n\
  <description>msks workspace taps: DHCP, DNS and the msksd proxies only.</description>\n\
  <interface name=\"msks-+\"/>\n\
  <port protocol=\"udp\" port=\"67\"/>\n\
  <port protocol=\"udp\" port=\"53\"/>\n\
  <port protocol=\"tcp\" port=\"53\"/>\n\
  <port protocol=\"tcp\" port=\"853\"/>\n\
  <port protocol=\"tcp\" port=\"8643\"/>\n\
  <port protocol=\"tcp\" port=\"8644\"/>\n\
  <port protocol=\"tcp\" port=\"8770\"/>\n\
</zone>\n";
const FIREWALLD_POLICY_XML: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
<policy target=\"ACCEPT\">\n\
  <short>msks-egress</short>\n\
  <description>Let msks workspaces reach out (the msks nft table filters and masquerades).</description>\n\
  <ingress-zone name=\"msks\"/>\n\
  <egress-zone name=\"ANY\"/>\n\
</policy>\n";
const FEDORA_PATH_FILE: &str = "/etc/profile.d/msks-sbin.sh";
const FEDORA_PATH_BLOCK: &str = "# msks: Fedora keeps conntrack in /usr/sbin\n\
case \":$PATH:\" in\n  *\":/usr/sbin:\"*) ;;\n  *) PATH=\"$PATH:/usr/sbin\" ;;\nesac\n\
case \":$PATH:\" in\n  *\":/sbin:\"*) ;;\n  *) PATH=\"$PATH:/sbin\" ;;\nesac\nexport PATH\n";

/// Where the setuid owner-exec helper lands.
pub const HELPER_PATH: &str = "/usr/local/libexec/msks/virtiofsd-as";

fn sh(cmd: &str) -> Step {
    Step::Run(vec!["sh".into(), "-c".into(), cmd.into()])
}

fn argv(a: &[&str]) -> Step {
    Step::Run(a.iter().map(|s| s.to_string()).collect())
}

pub fn plan(h: &dyn Host, o: &SetupOpts, current_exe: &str, have_ch: bool) -> Vec<Step> {
    let mut v = Vec::new();
    if o.uninstall {
        v.push(sh("command -v systemctl >/dev/null 2>&1 && systemctl disable --now msksd.service || true"));
        v.push(sh(
            "command -v nft >/dev/null 2>&1 && for t in $(nft list tables 2>/dev/null | awk '$2==\"inet\" && $3 ~ /^msks-/ {print $3}'); do nft delete table inet $t; done || true",
        ));
        v.push(sh("for l in $(ip -o link 2>/dev/null | awk -F': ' '$2 ~ /^msks-/ {print $2}'); do ip link delete $l 2>/dev/null || true; done; true"));
        v.push(Step::Remove(UNIT_PATH.into()));
        v.push(Step::Remove(SYSCTL_FILE.into()));
        v.push(Step::Remove(MODULES_FILE.into()));
        v.push(Step::Remove(HELPER_PATH.into()));
        v.push(Step::Remove(FEDORA_PATH_FILE.into()));
        v.push(sh("rmdir /usr/local/libexec/msks 2>/dev/null || true"));
        v.push(Step::Remove("/usr/share/bash-completion/completions/msks".into()));
        v.push(Step::Remove(FIREWALLD_ZONE.into()));
        v.push(Step::Remove(FIREWALLD_POLICY.into()));
        v.push(sh("command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --reload >/dev/null 2>&1 || true"));
        v.push(sh("command -v systemctl >/dev/null 2>&1 && systemctl daemon-reload || true"));
        if o.install_dir == "/usr/local/bin" {
            v.push(Step::Remove("/usr/local/bin/msksd".into()));
            v.push(Step::Remove("/usr/local/bin/msks".into()));
            // Only the exact build `setup` downloads (pinned sha256), never a copy of yours.
            v.push(sh(&format!(
                "f=/usr/local/bin/cloud-hypervisor; [ -f $f ] && echo \"{CH_SHA256}  $f\" | sha256sum -c - >/dev/null 2>&1 && rm -f $f || true"
            )));
        } else {
            v.push(Step::Note(format!(
                "binaries in {} left alone: remove them with the package manager that installed them",
                o.install_dir
            )));
        }
        if o.keep_data {
            let kept = o.data_dir.as_deref().unwrap_or(DAEMON_HOME);
            v.push(Step::Note(format!(
                "kept: {kept} (workspaces), {CONFIG_FILE}, the {DAEMON_USER} account and the `{ACCESS_GROUP}` group"
            )));
        } else {
            v.push(sh(&format!("rm -rf {DAEMON_HOME} /etc/msks /run/msks")));
            // A custom data folder: only a plain absolute path of depth 2 or more.
            if let Some(d) = o.data_dir.as_deref().filter(|d| {
                *d != DAEMON_HOME
                    && d.matches('/').count() >= 2
                    && !d.contains(|c: char| c.is_whitespace() || "'\"$`\\;&|*?".contains(c))
            }) {
                v.push(sh(&format!("rm -rf '{d}'")));
                // Take back the entry setup added on the parent folders.
                v.push(sh(&format!(
                    "p=$(dirname '{d}'); while [ \"$p\" != / ]; do setfacl -x u:{DAEMON_USER} \"$p\" 2>/dev/null || true; p=$(dirname \"$p\"); done"
                )));
            }
            v.push(sh(&format!("userdel {DAEMON_USER} 2>/dev/null || true; groupdel {DAEMON_USER} 2>/dev/null || true")));
            // Deleting the group drops every member at once.
            v.push(sh(&format!("groupdel {ACCESS_GROUP} 2>/dev/null || true")));
        }
        v.push(Step::Note(
            "not undone (it cannot know what was there before): packages dnf/apt installed, net.ipv4.ip_forward in the running kernel (back to its old value at reboot) and each user's ~/.config/msks (ssh key, sentinels)".into(),
        ));
        return v;
    }
    let pkg = detect_pkg(h);
    if pkg == Pkg::Nix {
        v.push(Step::Note(
            "NixOS: enable the module in dist/nixos/module.nix instead of running setup".into(),
        ));
        return v;
    }
    if !o.no_packages {
        let tools = [
            "virtiofsd",
            "mkfs.ext4",
            "nft",
            "conntrack",
        ];
        let mut names: Vec<&str> = tools
            .iter()
            .filter_map(|t| package_of(t))
            .map(|(a, d, _)| if pkg == Pkg::Apt { a } else { d })
            .collect();
        names.sort();
        names.dedup();
        let mut a = if pkg == Pkg::Apt {
            vec!["apt-get".to_string(), "install".into(), "-y".into()]
        } else {
            vec!["dnf".to_string(), "install".into(), "-y".into()]
        };
        a.extend(names.iter().map(|s| s.to_string()));
        v.push(Step::Run(a));
    }
    if !have_ch {
        v.push(sh(&format!(
            "t=$(mktemp) && curl -fL https://github.com/cloud-hypervisor/cloud-hypervisor/releases/download/{CH_VERSION}/cloud-hypervisor-static -o \"$t\" \
             && echo \"{CH_SHA256}  $t\" | sha256sum -c - && install -m 0755 \"$t\" /usr/local/bin/cloud-hypervisor; r=$?; rm -f \"$t\"; exit $r"
        )));
    }
    v.push(argv(&["groupadd", "-f", ACCESS_GROUP]));
    v.push(sh(&format!(
        "id {DAEMON_USER} >/dev/null 2>&1 || useradd --system --user-group --create-home --home-dir {DAEMON_HOME} --shell /usr/sbin/nologin {DAEMON_USER}"
    )));
    let users: Vec<&str> = o
        .user
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|u| !u.is_empty() && *u != "root")
        .collect();
    for u in &users {
        v.push(argv(&["usermod", "-aG", ACCESS_GROUP, u]));
    }
    let dest = format!("{}/msksd", o.install_dir);
    // Already installed there (a package, or install.sh): nothing to copy, and
    // `install` refuses to copy a file onto itself.
    if current_exe != dest {
        v.push(argv(&["install", "-m", "0755", current_exe, &dest]));
    }
    if let Some(client) = Path::new(current_exe)
        .parent()
        .map(|p| p.join("msks"))
        .filter(|p| p.is_file())
        .filter(|p| p.display().to_string() != format!("{}/msks", o.install_dir))
    {
        v.push(argv(&[
            "install",
            "-m",
            "0755",
            &client.display().to_string(),
            &format!("{}/msks", o.install_dir),
        ]));
    }
    // Tab completion (with workspace names) for bash, wherever bash-completion looks.
    v.push(sh(&format!(
        "d=/usr/share/bash-completion/completions; [ -d $d ] && [ -x {dir}/msks ] && {dir}/msks completion bash > $d/msks 2>/dev/null || true",
        dir = o.install_dir
    )));
    // The owner-exec helper for other owners' host shares: setuid root, only
    // the daemon's group may exec it. Only when built beside this binary.
    if let Some(helper) = Path::new(current_exe)
        .parent()
        .map(|p| p.join("virtiofsd-as"))
        .filter(|p| p.is_file())
    {
        v.push(argv(&[
            "install",
            "-D",
            "-o",
            "root",
            "-g",
            DAEMON_USER,
            "-m",
            "4750",
            &helper.display().to_string(),
            HELPER_PATH,
        ]));
        v.push(sh(&helper_selftest()));
    }
    if pkg == Pkg::Dnf {
        // Fedora keeps conntrack and friends in /usr/sbin, which a normal
        // user's PATH may lack: `msksd doctor` would report them missing.
        v.push(Step::Write {
            path: FEDORA_PATH_FILE.into(),
            content: FEDORA_PATH_BLOCK.into(),
            mode: 0o644,
            keep_existing: false,
        });
    }
    if h.which("firewall-cmd").is_some() {
        v.push(Step::Write {
            path: FIREWALLD_ZONE.into(),
            content: FIREWALLD_ZONE_XML.into(),
            mode: 0o644,
            keep_existing: false,
        });
        v.push(Step::Write {
            path: FIREWALLD_POLICY.into(),
            content: FIREWALLD_POLICY_XML.into(),
            mode: 0o644,
            keep_existing: false,
        });
        v.push(sh("firewall-cmd --state >/dev/null 2>&1 && firewall-cmd --reload || true"));
    }
    v.push(Step::Write {
        path: SYSCTL_FILE.into(),
        content: "net.ipv4.ip_forward=1\n".into(),
        mode: 0o644,
        keep_existing: false,
    });
    v.push(Step::Write {
        path: MODULES_FILE.into(),
        content: format!(
            "# msks: netfilter and tun modules\n{}\n",
            MODULES.join("\n")
        ),
        mode: 0o644,
        keep_existing: false,
    });
    v.push(Step::Write {
        path: CONFIG_FILE.into(),
        content: CONFIG_TEMPLATE.into(),
        mode: 0o644,
        keep_existing: true,
    });
    v.push(argv(&["sysctl", "--load", SYSCTL_FILE]));
    for m in MODULES {
        v.push(sh(&format!("modprobe {m} || true")));
    }
    if !o.no_service {
        // The daemon's small files (database, CA) stay in DAEMON_HOME; only the heavy folders
        // (images, vms, volumes) are symlinks into the data folder.
        let state_dir = DAEMON_HOME;
        if let Some(data) = o.data_dir.as_deref().filter(|d| *d != DAEMON_HOME) {
            v.push(argv(&["install", "-d", "-o", DAEMON_USER, "-g", DAEMON_USER, "-m", "0751", data]));
            // Every parent folder needs `x` for the service account (a 0700 mount point does not have it):
            // grant just that, by ACL, where it is missing.
            v.push(sh(&format!(
                "p=$(dirname '{data}'); while [ \"$p\" != / ]; do \
                 runuser -u {DAEMON_USER} -- test -x \"$p\" || setfacl -m u:{DAEMON_USER}:x \"$p\" || {{ echo \"cannot let {DAEMON_USER} enter $p (setfacl failed or is missing): run chmod o+x $p\" >&2; exit 1; }}; \
                 p=$(dirname \"$p\"); done"
            )));
            // One folder per user for their own heavy data (volumes, skills), found by the client
            // through DATA_DIR_FILE; the daemon's files stay unreadable (0751: others can only pass).
            v.push(argv(&["install", "-d", "-o", DAEMON_USER, "-g", DAEMON_USER, "-m", "0755", &format!("{data}/users")]));
            for u in &users {
                v.push(argv(&["install", "-d", "-o", *u, "-g", *u, "-m", "0700", &format!("{data}/users/{u}")]));
            }
            v.push(Step::Write {
                path: DATA_DIR_FILE.into(),
                content: format!("{data}\n"),
                mode: 0o644,
                keep_existing: false,
            });
            v.push(sh(&format!(
                "for n in images vms volumes; do t='{data}'/$n; l='{DAEMON_HOME}'/$n; \
                 install -d -o {DAEMON_USER} -g {DAEMON_USER} -m 0755 \"$t\"; \
                 if [ -L \"$l\" ]; then ln -sfn \"$t\" \"$l\"; \
                 elif [ -d \"$l\" ]; then rmdir \"$l\" 2>/dev/null || {{ echo \"$l has data: move it to $t first\" >&2; exit 1; }}; ln -s \"$t\" \"$l\"; \
                 else ln -s \"$t\" \"$l\"; fi; done"
            )));
            v.push(sh(&format!(
                "runuser -u {DAEMON_USER} -- test -w '{data}' || {{ echo \"{DAEMON_USER} cannot write {data}: it needs x on every parent folder, e.g. setfacl -m u:{DAEMON_USER}:x <parent>\" >&2; exit 1; }}"
            )));
        }
        v.push(Step::Write {
            path: UNIT_PATH.into(),
            content: unit_text(&dest, o.uplink.as_deref(), state_dir),
            mode: 0o644,
            keep_existing: false,
        });
        // No systemd (a container, a chroot): the unit is written but nothing starts.
        v.push(sh(
            "if command -v systemctl >/dev/null 2>&1; then \
             WAS=$(systemctl is-active msksd.service 2>/dev/null || true); \
             systemctl daemon-reload && systemctl enable --now msksd.service; \
             if [ \"$WAS\" = active ]; then \
               if pgrep -x cloud-hypervisor >/dev/null 2>&1; then \
                 echo 'msks: msksd was already running with microVMs up, so it was NOT restarted (a restart stops them hard). The new binaries load after you stop them (msks stop <workspace>) and run: sudo systemctl restart msksd' >&2; \
               else systemctl restart msksd.service; fi; \
             fi; \
             i=0; while [ ! -S /run/msks/msksd.sock ] && [ $i -lt 50 ]; do sleep 0.2; i=$((i+1)); done; \
             else echo 'no systemctl: msksd.service was written but not started; run `msksd serve` yourself' >&2; fi",
        ));
    }
    v.push(Step::Note(if users.is_empty() {
        format!(
            "no user to add to the `{ACCESS_GROUP}` group (no --user, SUDO_USER or logged-in session found): \
             run `sudo usermod -aG {ACCESS_GROUP} <your-user>`; no new login is needed"
        )
    } else {
        format!(
            "{} can use msks now (group `{ACCESS_GROUP}`, no relogin). Next: msks doctor · msks image pull · msks create w1",
            users.join(", ")
        )
    }));
    v
}

/// Shell that runs the freshly installed helper once (`--realpath 0 -- /`)
/// and warns when it does not answer: an old build lacks `--realpath`.
fn helper_selftest() -> String {
    format!(
        "out=$({HELPER_PATH} --realpath 0 -- / 2>&1); \
         case \"$out\" in \
         OK*) ;; \
         *) echo \"msks: WARNING: the installed helper {HELPER_PATH} is old or broken ($out). \
         Rebuild all three binaries: cargo build --release -p msks -p msksd -p virtiofsd-as, then run msksd setup again\" >&2 ;; \
         esac"
    )
}

/// Who gets the groups: `--user`, else `SUDO_USER`, else the logind session
/// owners, else the only regular login account. Packages run setup as root
/// with no SUDO_USER, so the fallbacks are what reach the person who
/// installed. Comma-separated; `None` when nobody can be told.
pub fn pick_setup_users(
    explicit: Option<String>,
    sudo_user: Option<String>,
    sessions: &[String],
    regular: &[String],
) -> Option<String> {
    let clean = |s: &str| !s.is_empty() && s != "root";
    if let Some(u) = explicit.filter(|u| !u.is_empty()) {
        return Some(u);
    }
    if let Some(u) = sudo_user.filter(|u| clean(u)) {
        return Some(u);
    }
    let mut s: Vec<String> = sessions.iter().filter(|u| clean(u)).cloned().collect();
    s.sort();
    s.dedup();
    if !s.is_empty() {
        return Some(s.join(","));
    }
    (regular.len() == 1).then(|| regular[0].clone())
}

/// Owners of logind sessions (uid >= 1000), from `loginctl list-sessions`.
pub fn logind_users() -> Vec<String> {
    let Ok(o) = std::process::Command::new("loginctl")
        .args(["list-sessions", "--no-legend"])
        .output()
    else {
        return vec![];
    };
    parse_sessions(&String::from_utf8_lossy(&o.stdout))
}

pub fn parse_sessions(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.len() >= 3 && f[1].parse::<u32>().is_ok_and(|u| u >= 1000)).then(|| f[2].to_string())
        })
        .collect()
}

/// Accounts with a uid in 1000..60000 and a real login shell.
pub fn regular_users() -> Vec<String> {
    parse_regular(&std::fs::read_to_string("/etc/passwd").unwrap_or_default())
}

pub fn parse_regular(passwd: &str) -> Vec<String> {
    passwd
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            let uid: u32 = f.get(2)?.parse().ok()?;
            let shell = f.get(6)?;
            ((1000..60000).contains(&uid)
                && !shell.ends_with("nologin")
                && !shell.ends_with("false"))
            .then(|| f[0].to_string())
        })
        .collect()
}

/// The default-route interface (from `/proc/net/route`).
pub fn detect_uplink() -> Option<String> {
    msks_net::link::default_uplink()
}

/// Apply steps. With `root` set, files land under it and commands are only
/// printed (a staging tree); with `dry_run` nothing is touched.
/// One-line description of a step, as `execute` prints it.
pub fn describe(s: &Step) -> String {
    match s {
        Step::Note(n) => format!("note: {n}"),
        Step::Run(a) => format!("run: {}", a.join(" ")),
        Step::Remove(p) => format!("remove: {p}"),
        Step::Write { path, .. } => format!("write: {path}"),
    }
}

/// The heading a step is shown under in the compact (terminal) view.
fn phase(s: &Step) -> &'static str {
    let d = describe(s);
    let has = |ks: &[&str]| ks.iter().any(|k| d.contains(k));
    if has(&["dnf ", "apt-get ", "pacman ", "zypper ", "apk "]) {
        "Installing packages"
    } else if has(&["groupadd", "useradd", "usermod", "userdel", "groupdel"]) {
        "Account and group"
    } else if has(&["firewall", "ufw"]) {
        "Firewall"
    } else if has(&["sysctl", "modules-load", "modprobe"]) {
        "Network and kernel modules"
    } else if has(&["systemctl", "systemd"]) {
        "Service"
    } else if has(&["install ", "completion", "virtiofsd-as", "libexec", "profile.d", "/usr/local/bin"]) {
        "Binaries"
    } else if d.starts_with("remove:") {
        "Removing files"
    } else {
        "Configuration"
    }
}

struct Spinner {
    show: bool,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    label: &'static str,
}

impl Spinner {
    fn start(label: &'static str, show: bool) -> Self {
        use std::io::Write;
        use std::sync::atomic::{AtomicBool, Ordering};
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let handle = std::thread::spawn(move || {
            let frames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let mut i = 0;
            while !flag.load(Ordering::Relaxed) {
                print!("\r\x1b[2K{} {label}…", frames[i % frames.len()]);
                let _ = std::io::stdout().flush();
                i += 1;
                std::thread::sleep(std::time::Duration::from_millis(80));
            }
        });
        Spinner { show, stop, handle: Some(handle), label }
    }

    fn finish(mut self, ok: bool) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        if !self.show && ok {
            print!("\r\x1b[2K");
            return;
        }
        println!("\r\x1b[2K{} {}", if ok { "\x1b[32m✓\x1b[0m" } else { "\x1b[31m✗\x1b[0m" }, self.label);
    }
}

pub fn execute(steps: &[Step], root: Option<&Path>, dry_run: bool) -> anyhow::Result<()> {
    use std::io::IsTerminal;
    use std::os::unix::fs::PermissionsExt;
    let under = |p: &str| -> PathBuf {
        match root {
            Some(r) => r.join(p.trim_start_matches('/')),
            None => PathBuf::from(p),
        }
    };
    // On a terminal: one line per phase with a spinner, and the commands'
    // own output hidden unless they fail. MSKSD_SETUP_VERBOSE=1 keeps the old log.
    let quiet = std::io::stdout().is_terminal()
        && !dry_run
        && root.is_none()
        && std::env::var_os("MSKSD_SETUP_VERBOSE").is_none_or(|v| v.is_empty());
    let mut current: Option<(&'static str, Spinner)> = None;
    let mut shown: Vec<&'static str> = Vec::new();
    let close = |cur: &mut Option<(&'static str, Spinner)>, ok: bool| {
        if let Some((_, sp)) = cur.take() {
            sp.finish(ok);
        }
    };
    for s in steps {
        if quiet {
            let ph = phase(s);
            if matches!(s, Step::Note(_)) {
                close(&mut current, true);
            } else if current.as_ref().is_none_or(|(p, _)| *p != ph) {
                close(&mut current, true);
                let first = !shown.contains(&ph);
                shown.push(ph);
                current = Some((ph, Spinner::start(ph, first)));
            }
        }
        match s {
            Step::Note(n) => {
                if quiet {
                    println!("{n}");
                } else {
                    println!("note: {n}");
                }
            }
            Step::Run(a) => {
                if !quiet {
                    println!("run: {}", a.join(" "));
                }
                if dry_run || root.is_some() {
                    continue;
                }
                if quiet {
                    let out = std::process::Command::new(&a[0]).args(&a[1..]).output()?;
                    if !out.status.success() {
                        close(&mut current, false);
                        print!("{}", String::from_utf8_lossy(&out.stdout));
                        eprint!("{}", String::from_utf8_lossy(&out.stderr));
                        anyhow::bail!("`{}` failed ({})", a.join(" "), out.status);
                    }
                    // Warnings the steps print on purpose (`msks: …`) still show.
                    let err = String::from_utf8_lossy(&out.stderr);
                    let warn: Vec<&str> = err.lines().filter(|l| l.starts_with("msks:")).collect();
                    if !warn.is_empty() {
                        close(&mut current, true);
                        for l in warn {
                            eprintln!("{l}");
                        }
                    }
                } else {
                    let st = std::process::Command::new(&a[0]).args(&a[1..]).status()?;
                    if !st.success() {
                        anyhow::bail!("`{}` failed ({st})", a.join(" "));
                    }
                }
            }
            Step::Remove(p) => {
                if !quiet {
                    println!("remove: {p}");
                }
                if !dry_run {
                    let _ = std::fs::remove_file(under(p));
                }
            }
            Step::Write {
                path,
                content,
                mode,
                keep_existing,
            } => {
                let t = under(path);
                if *keep_existing && t.exists() {
                    if !quiet {
                        println!("keep: {path}");
                    }
                    continue;
                }
                if !quiet {
                    println!("write: {path}");
                }
                if dry_run {
                    continue;
                }
                let r = (|| -> anyhow::Result<()> {
                    if let Some(d) = t.parent() {
                        std::fs::create_dir_all(d)?;
                    }
                    std::fs::write(&t, content)?;
                    std::fs::set_permissions(&t, std::fs::Permissions::from_mode(*mode))?;
                    Ok(())
                })();
                if r.is_err() {
                    close(&mut current, false);
                }
                r?;
            }
        }
    }
    close(&mut current, true);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct Fake {
        tools: HashMap<String, (String, bool)>,
        files: HashMap<String, String>,
        group: Option<bool>,
        unit: Option<bool>,
        kvm_denied: bool,
        fw_dir_closed: bool,
        fw_zones: Option<bool>,
    }
    impl Host for Fake {
        fn path_denied(&self, p: &str) -> bool {
            self.fw_dir_closed && p == FIREWALLD_ZONE
        }
        fn zone_listed(&self, _: &str) -> Option<bool> {
            self.fw_zones
        }
        fn can_open_rw(&self, p: &str) -> bool {
            self.exists(p) && !(p == "/dev/kvm" && self.kvm_denied)
        }
        fn which(&self, n: &str) -> Option<(String, bool)> {
            self.tools.get(n).cloned()
        }
        fn exists(&self, p: &str) -> bool {
            self.files.contains_key(p)
        }
        fn read(&self, p: &str) -> Option<String> {
            self.files.get(p).cloned()
        }
        fn is_socket(&self, _: &str) -> bool {
            false
        }
        fn in_group(&self, _: &str) -> Option<bool> {
            self.group
        }
        fn unit_active(&self) -> Option<bool> {
            self.unit
        }
    }

    fn net_on() -> NetSettings {
        NetSettings {
            enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn missing_tools_error_with_a_matched_hint() {
        let mut h = Fake::default();
        h.tools
            .insert("apt-get".into(), ("/usr/bin/apt-get".into(), false));
        h.tools
            .insert("nft".into(), ("/usr/sbin/nft".into(), false));
        let rows = doctor(&h, &VmmSettings::default(), &net_on());
        let mk = rows.iter().find(|r| r.name == "mkfs.ext4").unwrap();
        assert_eq!(mk.level, Level::Err);
        assert_eq!(mk.hint, vec!["sudo apt-get install -y e2fsprogs"]);
        let ch = rows.iter().find(|r| r.name == "cloud-hypervisor").unwrap();
        assert!(ch.hint[0].contains("static release"));
        assert_eq!(
            rows.iter().find(|r| r.name == "nft").unwrap().level,
            Level::Ok
        );
        let (text, code) = render(&rows);
        assert_eq!(code, 1);
        assert!(text.contains("✗ mkfs.ext4") && text.contains("error"));
    }

    #[test]
    fn doctor_warns_about_an_nftables_input_policy_drop() {
        let mut h = Fake::default();
        let rows = doctor(&h, &VmmSettings::default(), &net_on());
        assert!(rows.iter().all(|r| r.name != "nftables"));
        let conf = "table inet filter {\n  chain input {\n    type filter hook input priority 0; policy drop;\n  }\n}\n";
        h.files.insert("/etc/nftables.conf".into(), conf.into());
        let rows = doctor(&h, &VmmSettings::default(), &net_on());
        assert_eq!(rows.iter().find(|r| r.name == "nftables").unwrap().level, Level::Warn);
        h.files.insert("/etc/nftables.conf".into(), conf.replace("policy drop", "policy accept"));
        let rows = doctor(&h, &VmmSettings::default(), &net_on());
        assert!(rows.iter().all(|r| r.name != "nftables"));
    }

    #[test]
    fn doctor_warns_about_an_enabled_ufw_that_drops_incoming() {
        let mut h = Fake::default();
        let rows = doctor(&h, &VmmSettings::default(), &net_on());
        assert!(rows.iter().all(|r| r.name != "ufw"));
        h.files.insert("/etc/ufw/ufw.conf".into(), "# x\nENABLED=yes\n".into());
        h.files.insert("/etc/default/ufw".into(), "DEFAULT_INPUT_POLICY=\"DROP\"\n".into());
        let rows = doctor(&h, &VmmSettings::default(), &net_on());
        assert_eq!(rows.iter().find(|r| r.name == "ufw").unwrap().level, Level::Warn);
        h.files.insert("/etc/ufw/ufw.conf".into(), "ENABLED=no\n".into());
        let rows = doctor(&h, &VmmSettings::default(), &net_on());
        assert!(rows.iter().all(|r| r.name != "ufw"));
    }

    #[test]
    fn firewalld_hosts_get_a_zone_for_the_taps_and_doctor_flags_its_absence() {
        let mut h = Fake::default();
        h.tools.insert("firewall-cmd".into(), ("/usr/bin/firewall-cmd".into(), true));
        let o = SetupOpts { install_dir: "/usr/local/bin".into(), ..Default::default() };
        let steps = plan(&h, &o, "/x/msksd", true);
        let all: String = steps.iter().map(describe).collect::<Vec<_>>().join("\n");
        assert!(all.contains("write: /etc/firewalld/zones/msks.xml"));
        assert!(FIREWALLD_ZONE_XML.contains("msks-+") && FIREWALLD_ZONE_XML.contains("\"67\""));
        let rows = doctor(&h, &VmmSettings::default(), &net_on());
        assert_eq!(rows.iter().find(|r| r.name == "firewalld").unwrap().level, Level::Err);
        h.files.insert(FIREWALLD_ZONE.into(), String::new());
        let rows = doctor(&h, &VmmSettings::default(), &net_on());
        assert!(rows.iter().all(|r| r.name != "firewalld"));
        let un = plan(&h, &SetupOpts { uninstall: true, ..o }, "x", true);
        assert!(un.iter().any(|s| describe(s) == format!("remove: {FIREWALLD_ZONE}")));
    }

    #[test]
    fn every_setup_step_has_a_heading_for_the_compact_view() {
        let h = Fake::default();
        let o = SetupOpts { install_dir: "/usr/local/bin".into(), ..Default::default() };
        let steps = plan(&h, &o, "/x/msksd", true);
        let heads: std::collections::BTreeSet<_> = steps.iter().filter(|s| !matches!(s, Step::Note(_))).map(phase).collect();
        assert!(heads.contains("Service") && heads.contains("Network and kernel modules"));
        assert!(heads.len() <= 7, "{heads:?}");
        assert_eq!(phase(&Step::Run(vec!["dnf".into(), "install".into(), "-y".into()])), "Installing packages");
    }

    #[test]
    fn doctor_asks_firewalld_when_its_config_dir_is_closed_to_the_user() {
        let mut h = Fake { fw_dir_closed: true, ..Default::default() };
        h.tools.insert("firewall-cmd".into(), ("/usr/bin/firewall-cmd".into(), true));
        let has = |h: &Fake| doctor(h, &VmmSettings::default(), &net_on()).iter().any(|r| r.name == "firewalld");
        h.fw_zones = Some(true);
        assert!(!has(&h), "zone is loaded: no error");
        h.fw_zones = None;
        assert!(!has(&h), "cannot tell: stay quiet");
        h.fw_zones = Some(false);
        assert!(has(&h), "zone really missing: error");
    }

    #[test]
    fn kvm_present_but_unreadable_is_an_error_with_the_group_hint() {
        let mut h = Fake::default();
        h.files.insert("/dev/kvm".into(), String::new());
        h.kvm_denied = true;
        let rows = doctor(&h, &VmmSettings::default(), &net_on());
        let k = rows.iter().find(|r| r.name == "kvm").unwrap();
        assert_eq!(k.level, Level::Warn);
        assert!(k.hint[0].contains("usermod -aG kvm"));
        h.kvm_denied = false;
        let rows = doctor(&h, &VmmSettings::default(), &net_on());
        assert_eq!(rows.iter().find(|r| r.name == "kvm").unwrap().level, Level::Ok);
    }

    #[test]
    fn admin_only_tool_warns_and_dnf_hints_use_dnf() {
        let mut h = Fake::default();
        h.tools.insert("dnf".into(), ("/usr/bin/dnf".into(), false));
        h.tools.insert("nft".into(), ("/usr/sbin/nft".into(), true));
        let rows = doctor(&h, &VmmSettings::default(), &net_on());
        assert_eq!(
            rows.iter().find(|r| r.name == "nft").unwrap().level,
            Level::Warn
        );
        assert_eq!(
            rows.iter().find(|r| r.name == "mkfs.ext4").unwrap().hint,
            vec!["sudo dnf install -y e2fsprogs"]
        );
    }

    #[test]
    fn deployment_rows_and_all_green_exit_zero() {
        let mut h = Fake::default();
        for t in [
            "cloud-hypervisor",
            "virtiofsd",
            "mkfs.ext4",
            "resize2fs",
            "e2fsck",
            "nft",
            "conntrack",
        ] {
            h.tools.insert(t.into(), (format!("/usr/bin/{t}"), false));
        }
        h.files.insert("/dev/kvm".into(), String::new());
        h.files.insert("/dev/net/tun".into(), String::new());
        h.files
            .insert("/proc/sys/net/ipv4/ip_forward".into(), "1\n".into());
        h.group = Some(true);
        h.unit = Some(true);
        let rows = doctor(&h, &VmmSettings::default(), &net_on());
        // only the socket row warns
        assert_eq!(rows.iter().filter(|r| r.level != Level::Ok).count(), 1);
        assert_eq!(render(&rows).1, 0);
        h.files
            .insert("/proc/sys/net/ipv4/ip_forward".into(), "0\n".into());
        let rows = doctor(&h, &VmmSettings::default(), &net_on());
        assert_eq!(
            rows.iter().find(|r| r.name == "ip_forward").unwrap().level,
            Level::Err
        );
    }

    #[test]
    fn fedora_setup_adds_the_sbin_path_block_and_debian_does_not() {
        let o = SetupOpts {
            install_dir: "/usr/local/bin".into(),
            ..Default::default()
        };
        let mut h = Fake::default();
        h.tools.insert("dnf".into(), ("/usr/bin/dnf".into(), true));
        let wrote = |steps: &[Step]| {
            steps
                .iter()
                .any(|s| matches!(s, Step::Write { path, .. } if path == FEDORA_PATH_FILE))
        };
        assert!(wrote(&plan(&h, &o, "x", true)));
        assert!(!wrote(&plan(&Fake::default(), &o, "x", true)));
    }

    #[test]
    fn setup_does_not_copy_a_binary_onto_itself() {
        let h = Fake::default();
        let o = SetupOpts {
            install_dir: "/usr/bin".into(),
            ..Default::default()
        };
        let copies = |exe: &str| {
            plan(&h, &o, exe, true)
                .iter()
                .filter(|s| matches!(s, Step::Run(a) if a.first().map(String::as_str) == Some("install")
                    && a.last().map(String::as_str) == Some("/usr/bin/msksd")))
                .count()
        };
        assert_eq!(copies("/usr/bin/msksd"), 0);
        assert_eq!(copies("/tmp/build/msksd"), 1);
    }

    #[test]
    fn setup_users_fall_back_when_sudo_user_is_missing() {
        let sess = vec!["marc".to_string(), "marc".to_string()];
        let reg = vec!["marc".to_string(), "ana".to_string()];
        let pick = |e: Option<&str>, s: Option<&str>, se: &[String], r: &[String]| {
            pick_setup_users(e.map(Into::into), s.map(Into::into), se, r)
        };
        assert_eq!(pick(Some("x"), Some("y"), &sess, &reg).as_deref(), Some("x"));
        assert_eq!(pick(None, Some("y"), &sess, &reg).as_deref(), Some("y"));
        // a package scriptlet: root, no SUDO_USER -> the logged-in user
        assert_eq!(pick(None, Some("root"), &sess, &reg).as_deref(), Some("marc"));
        assert_eq!(pick(None, None, &[], &reg), None);
        assert_eq!(pick(None, None, &[], &["solo".to_string()]).as_deref(), Some("solo"));
        assert_eq!(
            parse_sessions("  3 1000 marc seat0 tty2\n c1 0 root - -\n 5 1001 ana - pts/0\n"),
            vec!["marc", "ana"]
        );
        assert_eq!(
            parse_regular("root:x:0:0::/root:/bin/bash\nmarc:x:1000:1000::/home/marc:/bin/bash\nnobody:x:65534:65534::/:/sbin/nologin\nsvc:x:1001:1001::/:/usr/sbin/nologin\n"),
            vec!["marc"]
        );
        // two users -> two usermod steps
        let h = Fake::default();
        let o = SetupOpts {
            user: Some("marc,ana".into()),
            install_dir: "/usr/local/bin".into(),
            ..Default::default()
        };
        let n = plan(&h, &o, "/usr/local/bin/msksd", true)
            .iter()
            .filter(|s| matches!(s, Step::Run(a) if a.first().map(String::as_str) == Some("usermod")))
            .count();
        assert_eq!(n, 2);
    }

    #[test]
    fn setup_installs_the_helper_setuid_when_built_beside_the_daemon() {
        let d = tempfile::tempdir().unwrap();
        let exe = d.path().join("msksd");
        std::fs::write(&exe, "x").unwrap();
        let h = Fake::default();
        let o = SetupOpts {
            install_dir: "/usr/local/bin".into(),
            ..Default::default()
        };
        let has = |steps: &[Step]| {
            steps.iter().any(|s| matches!(s, Step::Run(a)
                if a.iter().any(|x| x == "4750") && a.last().map(String::as_str) == Some(HELPER_PATH)))
        };
        assert!(!has(&plan(&h, &o, &exe.to_string_lossy(), true)));
        std::fs::write(d.path().join("virtiofsd-as"), "x").unwrap();
        assert!(has(&plan(&h, &o, &exe.to_string_lossy(), true)));
        // ...and then runs it once to catch an old build without --realpath.
        assert!(plan(&h, &o, &exe.to_string_lossy(), true).iter().any(
            |s| matches!(s, Step::Run(a) if a.iter().any(|x| x.contains("--realpath 0 -- /") && x.contains("old or broken")))
        ));
    }

    #[test]
    fn a_custom_data_dir_goes_into_the_unit_and_is_created_for_the_daemon() {
        let u = unit_text("/usr/local/bin/msksd", None, "/mnt/big/msks");
        assert!(u.contains("MSKSD_STATE_DIR=/mnt/big/msks") && !u.contains("StateDirectory="));
        assert!(unit_text("/usr/local/bin/msksd", None, DAEMON_HOME).contains("StateDirectory=msksd"));
        let o = SetupOpts {
            data_dir: Some("/mnt/big/msks".into()),
            install_dir: "/usr/local/bin".into(),
            ..Default::default()
        };
        let steps = plan(&Fake::default(), &o, "/x/msksd", true);
        assert!(steps.iter().any(|s| matches!(s, Step::Run(a) if a[0] == "install" && a.contains(&"/mnt/big/msks".to_string()))));
        assert!(steps.iter().any(|s| matches!(s, Step::Run(a) if a.iter().any(|x| x.contains("setfacl -m u:msksd:x")))));
    }

    #[test]
    fn plan_and_staged_execution_write_the_deployment_files() {
        let h = Fake::default();
        let o = SetupOpts {
            user: Some("ana".into()),
            uplink: Some("eth9".into()),
            install_dir: "/usr/local/bin".into(),
            ..Default::default()
        };
        let steps = plan(&h, &o, "/home/ana/msksd", false);
        assert!(steps.iter().any(|s| matches!(s, Step::Run(a) if a[0] == "apt-get" && a.contains(&"nftables".to_string()))));
        assert!(
            steps
                .iter()
                .any(|s| matches!(s, Step::Run(a) if a.contains(&ACCESS_GROUP.to_string())))
        );
        let d = std::env::temp_dir().join(format!("msks-setup-{}", std::process::id()));
        execute(&steps, Some(&d), false).unwrap();
        let unit = std::fs::read_to_string(d.join("etc/systemd/system/msksd.service")).unwrap();
        assert!(unit.contains("ExecStart=\"/usr/local/bin/msksd\""));
        assert!(unit.contains("MSKSD_EGRESS_UPLINK=eth9") && unit.contains("cap_net_admin"));
        assert!(
            std::fs::read_to_string(d.join("etc/sysctl.d/msks-egress.conf"))
                .unwrap()
                .contains("ip_forward=1")
        );
        assert!(
            std::fs::read_to_string(d.join("etc/modules-load.d/msks.conf"))
                .unwrap()
                .contains("nfnetlink_queue")
        );
        // an existing config is kept
        std::fs::write(d.join("etc/msks/msksd.yaml"), "mine: 1\n").unwrap();
        execute(&steps, Some(&d), false).unwrap();
        assert_eq!(
            std::fs::read_to_string(d.join("etc/msks/msksd.yaml")).unwrap(),
            "mine: 1\n"
        );
        // uninstall removes the unit, binaries, data and accounts
        let un = plan(
            &h,
            &SetupOpts {
                uninstall: true,
                ..o
            },
            "x",
            true,
        );
        execute(&un, Some(&d), false).unwrap();
        assert!(!d.join("etc/systemd/system/msksd.service").exists());
        let text: Vec<String> = un.iter().map(describe).collect();
        let all = text.join("\n");
        assert!(all.contains("rm -rf /var/lib/msksd /etc/msks /run/msks"));
        assert!(all.contains("groupdel msks"));
        assert!(all.contains("remove: /usr/local/bin/msksd"));
        let keep = plan(&h, &SetupOpts { uninstall: true, keep_data: true, install_dir: "/usr/bin".into(), ..Default::default() }, "x", true);
        let kt: String = keep.iter().map(describe).collect::<Vec<_>>().join("\n");
        assert!(!kt.contains("rm -rf") && !kt.contains("groupdel") && !kt.contains("remove: /usr/bin"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn nixos_hosts_are_pointed_at_the_module() {
        let mut h = Fake::default();
        h.files.insert("/etc/NIXOS".into(), String::new());
        let s = plan(&h, &SetupOpts::default(), "x", true);
        assert_eq!(s.len(), 1);
        assert!(matches!(&s[0], Step::Note(n) if n.contains("NixOS")));
    }
}
