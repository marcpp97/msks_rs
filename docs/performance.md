# Performance: targets, measurement, design

## Targets (F6)

| What | Target | Measured by (`scripts/perf-targets.sh`) |
|---|---|---|
| cold boot (start call) | <= 0.75 s | `PERF start-call-s` |
| agent ready, `dev` image | <= 1.3 s | `PERF image-agent-ready-s` |
| resume from a snapshot | <= 0.2 s | `PERF resume-call-s` |
| msksd, idle | ~30 MiB | `rss-msksd-MiB` on the `PERF rss-cloud-hypervisor-MiB` line (shown, not judged) |
| cloud-hypervisor, idle guest | 80-120 MiB | `PERF rss-cloud-hypervisor-MiB` |

Last real measurement (KVM, `acfe941`, run by the coordinator): boot 0.70 s,
msksd 29 MiB, cloud-hypervisor 80 MiB, suspend 0.91 s. Resume and the `dev`
agent-ready time have **not** been measured yet. `scripts/perf-targets.sh`
runs `real-image-test.sh` and `real-vm-test.sh`, prints one verdict per target
and reports `MISSING` for anything it could not read (never `ok`).

## What exists

- The root disk is already a qcow2 overlay on the image's base file, so a new
  workspace costs no disk copy.
- Suspend/resume through a cloud-hypervisor snapshot (`docs/snapshot-design.md`).
  With mounts a workspace is not suspended.
- Free-page-reporting balloon and `drop_caches` when idle keep the VMM RSS low.

## Design for instant clones (NOT implemented)

Goal: `msks run` on a known image starts in about the resume time instead of the
boot time.

1. After the first boot of an image (agent answering, nothing user-specific
   inside), snapshot it once: `<state>/warm/<image-hash>/` with the memory file
   and CH state. The snapshot is tied to the CH version, kernel, CPU count and
   memory size; any change drops it.
2. A new workspace restores from that snapshot with its own qcow2 overlay (the
   overlay's backing is the image, as today). Memory is mapped from the shared
   file with `MAP_PRIVATE`, so pages are shared until the guest writes.
3. Per-clone identity must be fixed after restore, over the agent: hostname,
   machine-id, SSH host keys (not used), MAC/IP are already per workspace, the
   clock (already done after resume). Entropy: reseed `/dev/urandom` from the
   host. This is the risky part: two clones must never share secrets.
4. Open questions that only a KVM run answers: does the network device accept a
   different MAC/tap on restore; restore time with a `dev` image memory size;
   the memory cost of N clones sharing one file.

Do not claim any gain before `perf-targets.sh` shows it.
