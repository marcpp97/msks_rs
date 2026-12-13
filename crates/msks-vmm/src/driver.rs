//! The local cloud-hypervisor driver (original: `msks.microvm.local`).
//!
//! Lifecycle: prepare (artifacts), launch, info, shutdown (graceful,
//! deadline-bounded), kill, reset (drop the root overlay), cleanup.
//! The VMM runs in its own session so the daemon's death does not become
//! the workspace's; a restarted daemon re-finds it through the pid file.

use msks_core::settings::VmmSettings;
use msks_core::spec::{VmInfo, VmSpec, VmStatus, check_id};
use msks_core::{MicrovmError, Result};
use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use crate::artifacts::ensure_artifacts;
use crate::chapi::CloudHypervisorApi;
use crate::config::{FsDevice, NetAttachment, disk_entries, map_ch_state, vm_config};
use crate::paths::{self, MAX_SOCKET_PATH};
use crate::procs;

/// A failed bring-up; `restore` marks a failure of `vm.restore` itself (the
/// caller then cold boots instead of giving up).
struct BootFail {
    err: MicrovmError,
    restore: bool,
}

impl From<MicrovmError> for BootFail {
    fn from(err: MicrovmError) -> Self {
        BootFail {
            err,
            restore: false,
        }
    }
}

impl From<std::io::Error> for BootFail {
    fn from(e: std::io::Error) -> Self {
        MicrovmError::from(e).into()
    }
}

const POLL: Duration = Duration::from_millis(50);
/// An early-boot power-button press can land before the guest listens.
const POWER_REPRESS: Duration = Duration::from_secs(5);

pub struct LocalCloudHypervisor {
    settings: VmmSettings,
    locks: std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>,
    children: std::sync::Mutex<HashMap<String, Child>>,
    net: Option<Arc<msks_net::manager::NetManager>>,
    balloon: crate::balloon::Registry,
    pumps: std::sync::Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
}

impl LocalCloudHypervisor {
    pub fn new(settings: VmmSettings) -> Self {
        Self {
            settings,
            locks: Default::default(),
            children: Default::default(),
            net: None,
            balloon: Default::default(),
            pumps: Default::default(),
        }
    }

    /// Serve guest egress through `net` (workspaces with `egress` get a NIC).
    pub fn with_net(mut self, net: Arc<msks_net::manager::NetManager>) -> Self {
        self.net = Some(net);
        self
    }

    pub fn net(&self) -> Option<&Arc<msks_net::manager::NetManager>> {
        self.net.as_ref()
    }

    pub fn settings(&self) -> &VmmSettings {
        &self.settings
    }

    fn lock_for(&self, id: &str) -> Arc<Mutex<()>> {
        self.locks
            .lock()
            .unwrap()
            .entry(id.to_string())
            .or_default()
            .clone()
    }

    fn sock(&self, id: &str) -> PathBuf {
        paths::api_socket(&self.settings.state_dir, id)
    }

    fn take_child(&self, id: &str) -> Option<Child> {
        self.children.lock().unwrap().remove(id)
    }

    /// Materialize the workspace's persistent artifacts.
    pub async fn prepare(&self, spec: &VmSpec) -> Result<()> {
        check_id(&spec.workspace_id)?;
        let lock = self.lock_for(&spec.workspace_id);
        let _g = lock.lock().await;
        ensure_artifacts(spec, &self.settings).await
    }

    /// Create and start the VM described by `spec`.
    pub async fn launch(&self, spec: &VmSpec) -> Result<()> {
        self.launch_opts(spec, false).await.map(|_| ())
    }

    /// Like [`launch`], returning whether the VM was resumed from a valid
    /// snapshot (`cold`: ignore and drop any snapshot, boot from scratch).
    pub async fn launch_opts(&self, spec: &VmSpec, cold: bool) -> Result<bool> {
        check_id(&spec.workspace_id)?;
        let lock = self.lock_for(&spec.workspace_id);
        let _g = lock.lock().await;
        self.launch_locked(spec, cold).await
    }

    async fn launch_locked(&self, spec: &VmSpec, cold: bool) -> Result<bool> {
        let id = &spec.workspace_id;
        let dir = paths::vm_dir(&self.settings.state_dir, id);
        let sock = self.sock(id);
        let console = paths::console_socket(&self.settings.state_dir, id);
        let front = paths::console_front(&self.settings.state_dir, id);
        let vsock = paths::vsock_socket(&self.settings.state_dir, id);
        for p in [&sock, &console, &front, &vsock] {
            if p.as_os_str().len() > MAX_SOCKET_PATH {
                return Err(MicrovmError::failed(format!(
                    "socket path too long ({} > {MAX_SOCKET_PATH}): {} — shorten MSKSD_STATE_DIR",
                    p.as_os_str().len(),
                    p.display()
                )));
            }
        }
        if self.vmm_alive(id) {
            return Err(MicrovmError::failed(format!(
                "workspace {id} is already running"
            )));
        }
        tokio::fs::create_dir_all(&dir).await?;
        for p in [&sock, &console, &vsock] {
            let _ = std::fs::remove_file(p);
        }
        ensure_artifacts(spec, &self.settings).await?;
        let nic = match (&self.net, spec.egress) {
            (Some(n), true) => {
                let a = n.attach(id).await?;
                Some(NetAttachment {
                    tap: a.tap,
                    mac: a.mac,
                })
            }
            _ => None,
        };
        let fs = match self.start_shares(spec, &dir).await {
            Ok(f) => f,
            Err(e) => {
                crate::fsproc::stop_shares(&dir).await;
                self.net_detach(id).await;
                return Err(e);
            }
        };
        let allow_resume = !cold && spec.mounts.is_empty();
        if !allow_resume {
            crate::snapshot::discard(&crate::snapshot::dir(&self.settings.state_dir, id));
        }
        let mut res = self
            .spawn_and_boot(spec, &sock, &console, nic.as_ref(), &fs, allow_resume)
            .await;
        if let Err(f) = &res
            && f.restore
        {
            tracing::warn!("workspace {id}: resume failed ({}); cold booting", f.err);
            crate::snapshot::discard(&crate::snapshot::dir(&self.settings.state_dir, id));
            for p in [&sock, &console, &vsock] {
                let _ = std::fs::remove_file(p);
            }
            res = self
                .spawn_and_boot(spec, &sock, &console, nic.as_ref(), &fs, false)
                .await;
        }
        match res {
            Ok((child, resumed)) => {
                self.children.lock().unwrap().insert(id.clone(), child);
                Ok(resumed)
            }
            Err(f) => {
                crate::fsproc::stop_shares(&dir).await;
                self.net_detach(id).await;
                Err(f.err)
            }
        }
    }

    /// Spawn the VMM and bring the VM up: restore a valid snapshot when
    /// `allow_resume`, else create+boot. A failed VMM is killed here.
    async fn spawn_and_boot(
        &self,
        spec: &VmSpec,
        sock: &Path,
        console: &Path,
        nic: Option<&NetAttachment>,
        fs: &[FsDevice],
        allow_resume: bool,
    ) -> std::result::Result<(Child, bool), BootFail> {
        let id = &spec.workspace_id;
        let mut child = self.spawn(sock, &paths::log_file(&self.settings.state_dir, id))?;
        if let Some(pid) = child.id() {
            std::fs::write(
                paths::pid_file(&self.settings.state_dir, id),
                pid.to_string(),
            )
            .map_err(MicrovmError::from)?;
        }
        let r = self
            .configure_and_boot(spec, &mut child, sock, console, nic, fs, allow_resume)
            .await;
        match r {
            Ok(resumed) => Ok((child, resumed)),
            Err(mut f) => {
                let _ = child.kill().await;
                let _ = std::fs::remove_file(paths::pid_file(&self.settings.state_dir, id));
                let tail = log_tail(&paths::log_file(&self.settings.state_dir, id), 400);
                if let Some(t) = tail {
                    f.err = MicrovmError::failed(format!("{} (vmm log: {t})", f.err));
                }
                Err(f)
            }
        }
    }

    /// One virtiofsd per mount; stale ones from an earlier run go first.
    async fn start_shares(&self, spec: &VmSpec, dir: &Path) -> Result<Vec<FsDevice>> {
        crate::fsproc::stop_shares(dir).await;
        if spec.mounts.is_empty() {
            return Ok(vec![]);
        }
        crate::fsproc::check_version(&self.settings).await?;
        let uid = crate::fsproc::guest_uid(spec.login_user.as_deref());
        // SAFETY: plain id query; an unset owner is the daemon's own.
        let owner = spec.owner_uid.unwrap_or_else(|| unsafe { libc::geteuid() });
        let mut devices = vec![];
        for m in &spec.mounts {
            let sock = crate::fsproc::start_share(&self.settings, dir, m, uid, owner).await?;
            devices.push(FsDevice {
                tag: msks_core::mounts::mount_tag(m),
                socket: sock.to_string_lossy().into_owned(),
            });
        }
        Ok(devices)
    }

    fn spawn(&self, sock: &Path, log: &Path) -> Result<Child> {
        let log_file = std::fs::File::create(log)?;
        let log_err = log_file.try_clone()?;
        let mut cmd = Command::new(&self.settings.cloud_hypervisor);
        cmd.arg("--api-socket")
            .arg(sock)
            .stdin(Stdio::null())
            .stdout(log_file)
            .stderr(log_err);
        // SAFETY: setsid is async-signal-safe; runs between fork and exec.
        // Own session: msksd's death must not become the workspace's.
        unsafe {
            cmd.as_std_mut().pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                MicrovmError::failed(format!(
                    "cloud-hypervisor binary not found: {}",
                    self.settings.cloud_hypervisor
                ))
            } else {
                MicrovmError::failed(format!("cannot start cloud-hypervisor: {e}"))
            }
        })
    }

    async fn configure_and_boot(
        &self,
        spec: &VmSpec,
        child: &mut Child,
        sock: &Path,
        console: &Path,
        nic: Option<&NetAttachment>,
        fs: &[FsDevice],
        allow_resume: bool,
    ) -> std::result::Result<bool, BootFail> {
        let deadline =
            Instant::now() + Duration::from_secs_f64(self.settings.socket_wait_timeout_s);
        loop {
            if let Some(status) = child.try_wait()? {
                return Err(MicrovmError::failed(format!(
                    "cloud-hypervisor exited with {status} before serving its API"
                ))
                .into());
            }
            if UnixStream::connect(sock).await.is_ok() {
                break;
            }
            if Instant::now() >= deadline {
                return Err(MicrovmError::failed(format!(
                    "cloud-hypervisor API socket never appeared: {}",
                    sock.display()
                ))
                .into());
            }
            tokio::time::sleep(POLL).await;
        }
        let api = CloudHypervisorApi::new(sock, self.settings.request_timeout_s);
        let disks = disk_entries(&self.settings.state_dir, &spec.workspace_id);
        let cfg = vm_config(
            spec,
            disks,
            Some(console),
            nic,
            fs,
            self.settings.nested,
            self.settings.balloon,
            Some(&paths::vsock_socket(&self.settings.state_dir, &spec.workspace_id)),
        );
        let state = &self.settings.state_dir;
        let snap = crate::snapshot::dir(state, &spec.workspace_id);
        // Attach the console pump before the guest runs: the VMM's serial
        // socket drops output nobody reads.
        self.start_console_pump(&spec.workspace_id, console);
        let mut resumed = false;
        if allow_resume {
            match crate::snapshot::check(&snap, &cfg) {
                Ok(()) => {
                    api.restore(&snap).await.map_err(|e| BootFail {
                        err: e,
                        restore: true,
                    })?;
                    resumed = true;
                }
                Err(why) => {
                    if snap.exists() {
                        tracing::info!("workspace {}: snapshot dropped: {why}", spec.workspace_id);
                    }
                    crate::snapshot::discard(&snap);
                }
            }
        }
        if !resumed {
            api.create(&cfg).await?;
            api.boot().await?;
        } else {
            api.resume().await?;
            // The disks move on from here: the snapshot is spent.
            crate::snapshot::discard(&snap);
            // The guest's wall clock lags by the time it was suspended and
            // only the guest can fix that: flag it for the client (ssh).
            let _ = std::fs::write(crate::snapshot::clock_flag(state, &spec.workspace_id), "");
        }
        let _ = std::fs::write(
            paths::vm_dir(state, &spec.workspace_id).join("boot-config.json"),
            cfg.to_string(),
        );
        if self.settings.balloon {
            self.balloon.watch(
                &spec.workspace_id,
                sock.to_path_buf(),
                self.settings.request_timeout_s,
                Duration::from_secs_f64(self.settings.balloon_grace_s.max(0.0)),
            );
        }
        Ok(resumed)
    }

    fn start_console_pump(&self, id: &str, serial: &Path) {
        let st = &self.settings.state_dir;
        let h = tokio::spawn(crate::console::pump(
            serial.to_path_buf(),
            paths::console_front(st, id),
            paths::console_log(st, id),
        ));
        if let Some(old) = self.pumps.lock().unwrap().insert(id.to_string(), h) {
            old.abort();
        }
    }

    /// Whether the guest of a running workspace uses its balloon
    /// (`None`: balloon off, not watched, or the VM is not running).
    pub fn balloon_status(&self, id: &str) -> Option<crate::balloon::BalloonStatus> {
        self.balloon.get(id)
    }

    /// Whether a VMM for this workspace looks alive.
    fn vmm_alive(&self, id: &str) -> bool {
        if let Some(c) = self.children.lock().unwrap().get_mut(id) {
            return matches!(c.try_wait(), Ok(None));
        }
        self.pid(id).is_some()
    }

    /// Pid of the live VMM for this workspace, if any.
    pub fn vmm_pid(&self, id: &str) -> Option<u32> {
        self.pid(id)
    }

    /// The pid from the pid file, only when it is a live VMM for this socket.
    fn pid(&self, id: &str) -> Option<u32> {
        let pid: u32 = std::fs::read_to_string(paths::pid_file(&self.settings.state_dir, id))
            .ok()?
            .trim()
            .parse()
            .ok()?;
        if !procs::pid_exists(pid) || procs::is_zombie(pid) {
            return None;
        }
        let cmd = procs::read_cmdline(pid)?;
        procs::cmdline_is_vmm(&cmd, &self.settings.cloud_hypervisor, &self.sock(id)).then_some(pid)
    }

    /// Current lifecycle state of one workspace.
    pub async fn info(&self, id: &str) -> Result<VmInfo> {
        check_id(id)?;
        let pid = self
            .pid(id)
            .or_else(|| self.children.lock().unwrap().get(id).and_then(|c| c.id()));
        let sock = self.sock(id);
        let status = if !self.vmm_alive(id) {
            if paths::overlay_path(&self.settings.state_dir, id).is_file() {
                VmStatus::Stopped
            } else {
                VmStatus::Absent
            }
        } else {
            let api = CloudHypervisorApi::new(&sock, self.settings.request_timeout_s);
            match api.info().await {
                Ok(v) => map_ch_state(v["state"].as_str()),
                Err(_) => VmStatus::Unknown,
            }
        };
        Ok(VmInfo {
            workspace_id: id.to_string(),
            status,
            pid,
        })
    }

    /// Pause a running VM, write its snapshot (memory + device state) and
    /// stop the VMM. The next [`launch`] resumes it if nothing changed.
    /// Returns the bytes the snapshot occupies on disk.
    pub async fn suspend(&self, spec: &VmSpec) -> Result<u64> {
        let id = &spec.workspace_id;
        check_id(id)?;
        let lock = self.lock_for(id);
        let _g = lock.lock().await;
        if !self.vmm_alive(id) {
            return Err(MicrovmError::failed(format!(
                "workspace {id} is not running"
            )));
        }
        if !spec.mounts.is_empty() {
            return Err(MicrovmError::failed(
                "a workspace with host mounts cannot be suspended (virtiofs state is not \
                 restored); detach the mounts or stop it instead",
            ));
        }
        let state = &self.settings.state_dir;
        let cfg: serde_json::Value =
            std::fs::read(paths::vm_dir(state, id).join("boot-config.json"))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .ok_or_else(|| {
                    MicrovmError::failed(
                        "this VM was started by an older msksd; stop and start it once",
                    )
                })?;
        let api = CloudHypervisorApi::new(&self.sock(id), self.settings.request_timeout_s);
        let snap = crate::snapshot::dir(state, id);
        crate::snapshot::discard(&snap);
        std::fs::create_dir_all(&snap)?;
        api.pause()
            .await
            .inspect_err(|_| crate::snapshot::discard(&snap))?;
        let written = async {
            api.snapshot(&snap).await?;
            crate::snapshot::save_meta(&snap, &cfg)?;
            Ok::<(), MicrovmError>(())
        }
        .await;
        if let Err(e) = written {
            crate::snapshot::discard(&snap);
            let _ = api.resume().await;
            return Err(e);
        }
        let mem = snap.join("memory-ranges");
        let _ = tokio::task::spawn_blocking(move || crate::snapshot::sparsify(&mem)).await;
        self.kill_locked(id).await;
        Ok(crate::snapshot::disk_usage(&snap))
    }

    /// Stop one VM gracefully; an already-stopped VM is success.
    pub async fn shutdown(&self, id: &str, timeout_s: Option<f64>) -> Result<()> {
        check_id(id)?;
        let lock = self.lock_for(id);
        let _g = lock.lock().await;
        if !self.vmm_alive(id) {
            self.take_child(id);
            self.clear_runtime(id).await;
            return Ok(());
        }
        let timeout = timeout_s.unwrap_or(self.settings.shutdown_timeout_s);
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        self.graceful_guest_down(id, deadline).await?;
        self.terminate(id, deadline).await?;
        self.clear_runtime(id).await;
        Ok(())
    }

    async fn graceful_guest_down(&self, id: &str, deadline: Instant) -> Result<()> {
        let api = CloudHypervisorApi::new(&self.sock(id), self.settings.request_timeout_s);
        let mut next_press = Instant::now();
        loop {
            if Instant::now() >= next_press {
                match api.power_button().await {
                    Ok(()) => next_press = Instant::now() + POWER_REPRESS,
                    // The VMM died or hung: SIGTERM is the right next step.
                    Err(MicrovmError::Timeout(m)) => return Err(MicrovmError::Timeout(m)),
                    Err(_) => return Ok(()),
                }
            }
            match api.info().await {
                Ok(v) if matches!(v["state"].as_str(), Some("Created") | Some("Shutdown")) => {
                    return Ok(());
                }
                Ok(_) => {}
                Err(_) => return Ok(()),
            }
            if Instant::now() >= deadline {
                return Err(MicrovmError::Timeout(
                    "guest did not power off within the shutdown deadline".into(),
                ));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// SIGTERM the VMM and wait for exit (guest already down).
    async fn terminate(&self, id: &str, deadline: Instant) -> Result<()> {
        let remaining = deadline.saturating_duration_since(Instant::now()).max(POLL);
        if let Some(mut child) = self.take_child(id) {
            if let Some(pid) = child.id() {
                procs::signal(pid, libc::SIGTERM);
            }
            return match tokio::time::timeout(remaining, child.wait()).await {
                Ok(_) => Ok(()),
                Err(_) => {
                    self.children.lock().unwrap().insert(id.to_string(), child);
                    Err(MicrovmError::Timeout(format!(
                        "cloud-hypervisor for {id} did not exit after SIGTERM (shutdown deadline exhausted)"
                    )))
                }
            };
        }
        if let Some(pid) = self.pid(id) {
            procs::signal(pid, libc::SIGTERM);
            let end = Instant::now() + remaining;
            while Instant::now() < end {
                if self.pid(id).is_none() {
                    return Ok(());
                }
                tokio::time::sleep(POLL).await;
            }
        }
        Ok(())
    }

    /// Immediate stop; killing an absent VM is success.
    pub async fn kill(&self, id: &str) -> Result<()> {
        check_id(id)?;
        let lock = self.lock_for(id);
        let _g = lock.lock().await;
        self.kill_locked(id).await;
        Ok(())
    }

    async fn kill_locked(&self, id: &str) {
        if let Some(mut child) = self.take_child(id) {
            let _ = child.kill().await;
        } else if let Some(pid) = self.pid(id) {
            procs::signal(pid, libc::SIGKILL);
            let end = Instant::now() + Duration::from_secs(5);
            while self.pid(id).is_some() && Instant::now() < end {
                tokio::time::sleep(POLL).await;
            }
        }
        self.clear_runtime(id).await;
    }

    async fn net_detach(&self, id: &str) {
        if let Some(n) = &self.net
            && let Err(e) = n.detach(id).await
        {
            tracing::warn!("network teardown for {id}: {e}");
        }
    }

    async fn clear_runtime(&self, id: &str) {
        self.balloon.clear(id);
        self.net_detach(id).await;
        crate::fsproc::stop_shares(&paths::vm_dir(&self.settings.state_dir, id)).await;
        if let Some(h) = self.pumps.lock().unwrap().remove(id) {
            h.abort();
        }
        for p in [
            self.sock(id),
            paths::console_socket(&self.settings.state_dir, id),
            paths::console_front(&self.settings.state_dir, id),
            paths::pid_file(&self.settings.state_dir, id),
        ] {
            let _ = std::fs::remove_file(p);
        }
    }

    /// Factory reset: drop the root overlay, keep the home volume.
    /// The VM must be stopped; the next launch heals the overlay.
    pub async fn reset(&self, id: &str) -> Result<()> {
        check_id(id)?;
        let lock = self.lock_for(id);
        let _g = lock.lock().await;
        if self.vmm_alive(id) {
            return Err(MicrovmError::failed(format!(
                "workspace {id} is running; stop it before a reset"
            )));
        }
        let _ = std::fs::remove_file(paths::overlay_path(&self.settings.state_dir, id));
        let _ = std::fs::remove_file(paths::seed_path(&self.settings.state_dir, id));
        crate::snapshot::discard(&crate::snapshot::dir(&self.settings.state_dir, id));
        Ok(())
    }

    /// Remove every artifact (kills a running VMM first).
    pub async fn cleanup(&self, id: &str) -> Result<()> {
        check_id(id)?;
        let lock = self.lock_for(id);
        let _g = lock.lock().await;
        self.kill_locked(id).await;
        let _ = std::fs::remove_dir_all(paths::vm_dir(&self.settings.state_dir, id));
        let _ = std::fs::remove_file(paths::home_volume_path(&self.settings.state_dir, id));
        Ok(())
    }

    /// Connect to the guest's serial console socket (retrying until the
    /// console wait deadline: the VMM opens it a moment after boot).
    /// A stream to the guest agent (vsock port `AGENT_PORT`) of a running VM.
    pub async fn agent(&self, id: &str) -> Result<UnixStream> {
        let sock = paths::vsock_socket(&self.settings.state_dir, id);
        crate::agent::connect(&sock, msks_agent_proto::AGENT_PORT)
            .await
            .map_err(|e| MicrovmError::failed(format!("{id}: {e}")))
    }

    pub async fn console(&self, id: &str) -> Result<UnixStream> {
        check_id(id)?;
        let front = paths::console_front(&self.settings.state_dir, id);
        let serial = paths::console_socket(&self.settings.state_dir, id);
        let deadline =
            Instant::now() + Duration::from_secs_f64(self.settings.console_wait_timeout_s);
        loop {
            match UnixStream::connect(&front).await {
                Ok(s) => return Ok(s),
                Err(_) if Instant::now() >= deadline => {
                    // No pump (a VM started by another process): the VMM's own socket.
                    return UnixStream::connect(&serial).await.map_err(|e| {
                        MicrovmError::failed(format!(
                            "console unavailable for {id} (is the VM running?): {e}"
                        ))
                    });
                }
                Err(_) => tokio::time::sleep(POLL).await,
            }
        }
    }
}

fn log_tail(path: &Path, limit: usize) -> Option<String> {
    let data = std::fs::read(path).ok()?;
    let start = data.len().saturating_sub(limit);
    let s = String::from_utf8_lossy(&data[start..]).trim().to_string();
    (!s.is_empty()).then_some(s)
}
