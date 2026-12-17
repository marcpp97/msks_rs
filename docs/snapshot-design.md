# Snapshot and restore (implemented; real-VM phase not yet run)

Goal: `msks suspend <ws>` / `msks resume <ws>` that returns a workspace to the
exact state it had (processes, memory) in well under the cold boot time
(Alpine ~1.4 s to ssh, Debian ~8 s). Also the base of fast "warm" sandboxes.

## What cloud-hypervisor offers (v54, read in its docs, not run here)

- `PUT vm.pause`, then `PUT vm.snapshot {"destination_url":"file:///dir"}`
  writes `config.json`, `state.json` and `memory-ranges` (the whole guest RAM).
- Restore: a fresh process with `--restore source_url=file:///dir`
  (or `PUT vm.restore`), then `PUT vm.resume`.
- The API client side is in `msks-vmm::chapi` (`pause`, `resume`, `snapshot`,
  `restore`); nothing in the daemon calls it yet.

## Constraints that shape the design

1. **The disks must not change between snapshot and restore.** The root qcow2
   overlay and the home image are part of the guest's state. Resume is only
   valid if both are byte-identical; so a snapshot records their size+mtime and
   a sha256 of the qcow2 header, and `resume` refuses if they differ. Editing a
   stopped workspace's disk (`home import`, `root import`) deletes its snapshot.
2. **Network state:** the tap name, MACs and the /30 are fixed per workspace in
   msksd, so a restored guest sees the same NIC. The tap must exist before
   restore (same code path as `start`). Connections open at suspend time are
   dead; the guest's TCP stacks recover or reset.
3. **Clock:** the guest clock lags by the suspended time. After resume run
   `date -s @<host epoch>` through the seed channel or rely on kvm-clock; to be
   measured.
4. **Balloon / memory:** a snapshot writes all guest RAM, not just RSS. With
   `drop_caches` and the balloon the file is smaller; measure `snapshot-dir-mib`.
   Memory file is a plain file: compress (zstd) only if disk-bound; page-in on
   demand is cloud-hypervisor's behaviour with a `memory-ranges` file mapping.
5. **virtiofs shares** need virtiofsd running again with the same socket; the
   restore must start virtiofsd before cloud-hypervisor, as `start` does.
6. **Secrets:** unchanged. The guest only ever holds sentinels; the keys live in
   the daemon. A snapshot therefore contains no real secret value.

## Proposed API (not implemented)

- `POST /api/v1/workspaces/{id}/suspend`: pause, snapshot into
  `<state_dir>/workspaces/<id>/snapshot/`, stop the process, status
  `suspended`. Owner-checked like `stop`.
- `POST /api/v1/workspaces/{id}/start`: if a valid snapshot exists, restore
  instead of cold boot (flag `?cold=1` forces a cold boot and drops it).
- `DELETE` of the workspace removes the snapshot. `msks df` counts it.
- Client: `msks suspend`, `msks resume` (alias of `start`).

## The spike

`scripts/snapshot-spike.sh` boots a net-less guest that prints `tick <uptime>`,
snapshots it, restores it in a new process and checks the uptime continued. It
prints `PERF cold-boot-s`, `snapshot-s`, `snapshot-dir-mib`,
`restore-to-running-s`, `restore-to-tick-s`. Decision rule: implement the API
if `restore-to-tick-s` is below a third of `cold-boot-s` and the dir is below
the guest RAM; otherwise drop it and keep fast cold boots.

Unknowns the spike answers: whether v54 accepts `--restore` together with the
original disk paths unchanged, whether the serial file path in the snapshot
config is reused (the script assumes it), and the real sizes and times.

## Implemented (msksd)

Spike measured on KVM by coordination (CH v54, Alpine 256 MiB, 1 vCPU):
cold boot 0.60 s, snapshot 0.07 s, restore-to-running 0.09 s, restore-to-first-tick
2.03 s (bounded by the guest's `sleep 1`), snapshot dir 257 MiB, uptime continued.

- `POST /api/v1/workspaces/{id}/suspend` (client: `msks suspend <ws>`): pause,
  `vm.snapshot` into `<state>/vms/<id>/snapshot/`, write `msks-meta.json`, punch holes
  over the zero 64 KiB chunks of `memory-ranges` (sparse file), kill the VMM, detach the
  tap. The row reads `stopped`. 409 if not running; 503 with mounts (virtiofs state is
  not restored: not attempted, documented limitation).
- `POST .../start` resumes when the snapshot is valid (`msks start`, alias `msks resume`;
  the reply carries `"resumed": true|false`). `?cold=1` / `msks start --cold` drops it.
  A failed `vm.restore` falls back to a cold boot with a warning.
- Validity (`msks-vmm::snapshot`): sha256 of the cloud-hypervisor config recorded at
  boot (`boot-config.json`: kernel, cmdline, cpus, memory, NIC, devices) plus size+mtime
  of every disk. Any change (resize, `home import`, reseed, new image, new mounts) drops
  the snapshot and cold boots. The snapshot is deleted after a successful resume.
- Tests: fake-ch implements pause/resume/snapshot/restore; e2e
  `suspend_and_resume_through_snapshot`; unit tests for validity and sparsify.
  `scripts/real-vm-test.sh` has a phase `real6` (needs `SSH_GUEST=1`) that prints
  `suspend-s`, `resume-ssh-ready-s` vs `cold-ssh-ready-s`, snapshot sizes, and checks a
  tmpfs file, a live process and the uptime survive.

Not decided / not measured: guest clock after resume (the phase prints
`guest-clock-skew-s`; a fix-up by ssh is the candidate), `vm.restore` over the API
(the spike used the CLI path), qcow2 root overlay consistency across kill (spike used a
raw disk), snapshot size with a busy guest (sparsify only helps when RAM is mostly zero),
zstd compression (not available here).

## Measured on KVM and follow-ups

First real run (5957546): suspend 0.85 s, snapshot 53 MiB after sparse (RAM 256), resume call
0.16 s, ssh ready 0.46 s after resume vs 1.05 s cold. The guest wall clock lagged by the
suspended time (6 s after 5 s).

- Clock: after a resume `GET /api/v1/workspaces/{id}/clock-synced` says `{"stale": true}`;
  the first `msks shell` (and so `exec`, `run`, `cp`) sets the guest clock over ssh
  (`date -s @epoch` as root or via `sudo -n`) and calls `POST .../clock-synced`. It never
  delays the resume itself. Guests without root/passwordless sudo keep the lag.
- `msks stop --suspend` snapshots instead of shutting down; `MSKSD_SUSPEND_ON_STOP=true`
  does it for every `stop` (default off; falls back to a clean stop on failure or with mounts).
- `--trim` (on `suspend` / `stop --suspend`): drop the guest page cache over ssh and wait 3 s
  so free-page reporting returns the pages. **Measured in KVM: no effect** (snapshot 53 MiB either way, suspend 4.03 s vs 0.90 s). Off by default; kept only as an experiment, do not use it.
