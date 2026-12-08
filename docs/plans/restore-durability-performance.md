# Restore durability and publication performance plan

Status: second candidate passed local/Linux qualification and a clean full restore.
Creation-to-completion fell from 1,048 to 664 seconds (36.6%) in this comparison.
The 25% target is met for this run, not yet established across repeated pairs.

## Execution log — 2026-12-05

- Added separate syscall/identity, preparation/hash, queue-wait and
  capacity/drain/publication-pause counters, plus bounded sync-latency buckets.
  Existing aggregate diagnostics remain compatible.
- Linux automatic admission now reserves roughly one third of pool slots for
  decoders and two thirds for verification. An 11-slot budget admits 3 decoders,
  7 verifiers and one assembler. Explicit upper bounds, aggregate memory
  accounting and provider caps are retained; staged non-Linux defaults remain.
- Publication releases the new-sync pause immediately after directory durability,
  before accounting for published files. All post-publication identity checks
  and rollback ordering remain.
- Added an explicit fresh-directory, small-file benchmark comparing 5/7/8
  verification workers in alternating order across three rounds.
- Local restore suite: 101 passed, four opt-in workloads ignored.
- Remote source archive SHA-256:
  `b1904cb123a80a71c189d1f86fdba2ba2d2ebcf282d84f155466fcabd44a249a`.
  Linux tests, isolated benchmark and agent build are running under
  `/opt/noland/state-agent-build/durability-v1`.
- First Linux run passed 99 tests and exposed two fixture assumptions: a
  decoder-count assertion tied to the old pool split, and a same-size mutation
  that could receive the same filesystem timestamp. The budget assertion now
  checks total admitted slots; the identity-change fixture explicitly changes
  mtime. No production identity checks were weakened. Test-only overlay SHA-256:
  `45c9f00fccac8c5b4c84663d891a5b273b2afe371b901a66327f8bb17936378c`.
- User requested deletion of the restored Hookshot directory only after the
  tested agent is applied, followed by a new measured restore. Destruction and
  restore will use the native confirmation flow.

This candidate does not yet implement every optional later step below. Its
worker-budget and pause changes need measured qualification before any claim
of a speedup.

### Linux qualification and deployment

The revised Linux release run passed 101 restore tests (four opt-in workloads
excluded), the explicit durability benchmark, and all 16 Docker storage tests.
For 4,096 fresh 4 KiB files, three alternating-order rounds measured:

| Verification workers | Times (seconds) | Median |
| --- | --- | --- |
| 5 | 7.051, 6.160, 6.537 | 6.537 |
| 7 | 5.637, 5.457, 5.476 | 5.476 |
| 8 | 5.467, 5.578, 4.998 | 5.467 |

Seven workers improved median fixture time by 16.2%; eight provided little
additional median benefit. This fixture isolates local durability work, uses
the candidate's publication behavior for every allocation, and does not establish
full cloud-restore improvement or isolate the effect of narrowing the pause.

Installed agent SHA-256:
`ab7cf4e9660574ba5b60c181f29b61a6c3555a041a2cd155bd1e303fabdfe2e7`.
The installer verified an idle service, retained the prior binary, restarted the
agent, and passed API/identity/Docker-scope health checks. The development
provisioning artifact and compiled pin now reference this tested binary.
No Hookshot process was running at the deletion preflight.

The approved native delete initially failed because its helper used the configured
desktop account rather than Docker's managed UID. The exact approved directory,
`/opt/noland/runtime/session/Games/hookshot`, was then deleted as UID 996 using
an fd-relative, symlink-safe removal. Absence was verified and `Games` preserved.
New restore job: `911887fe-edf1-4d47-84ee-d31f83284c34`.
The sampler is collecting under
`/opt/noland/state-agent-build/hookshot-measurement-durability-v1`.
Agent operation: `3496691c-98ea-49e0-a4b2-f83a5bd1f619`.
Initial admission confirms three decoders/downloads and seven verifiers within
the same 11-slot budget. This run fetched manifest metadata (14.303 seconds)
instead of reusing immutable metadata as the previous successful baseline did;
report that difference separately from streaming-pipeline performance.

### Full clean restore result

Operation `3496691c-98ea-49e0-a4b2-f83a5bd1f619` completed durably; the client job
also completed successfully at 19:21:50 UTC. All 186,655 files and
36,450,528,965 logical bytes were verified and published, with zero local file
reuse. The restored directory is present again.

| Metric | Baseline (5 downloads / 5 verifiers) | Candidate (3 / 7) |
| --- | --- | --- |
| Creation-to-completion | 1,048 s (17m28s) | 1,058 s (17m38s) |
| Streaming pipeline elapsed | 986.803 s | 991.263 s |
| Assembler publication wait | 561.965 s | 116.440 s |
| File sync + identity, cumulative workers | 3,700.617 s | 1,883.892 s |
| Directory sync | 48.040 s / 15,670 barriers | 20.469 s / 8,923 barriers |
| Publication batches | 9,214 | 6,573 |
| Producer queue wait, cumulative workers | 2,360.271 s | 270.345 s |
| Final commit | 29.564 s | 27.598 s |
| Extra read-back | 10,590,744,035 bytes | 10,590,744,035 bytes |
| Estimated working set | 220.19 MB | 152.55 MB |

The targeted publication wait fell 79.3%, combined sync/identity worker time
fell 49.1%, and directory-sync time fell 57.4%. Nevertheless pipeline elapsed
increased 0.45%; end-to-end elapsed increased 0.95%. Metadata conditions explain
some overhead difference (16.473 s versus 9.178 s), not a hidden pipeline win.
One pair of full runs cannot establish causality or a stable regression size.

The new split timer attributes 1,878.761 worker-seconds to the actual `sync_all`
calls and only 4.994 seconds to post-sync identity checks: ~99.7% of that combined
cost is genuinely file synchronization on this run. Mean syscall time is
~10.07 ms/file. Worker times still overlap and are not additive wall time.

Next experiment should retain enough download concurrency while admitting
blocking durability work independently of CPU-active decoding/hashing. Simply
reducing download slots to add verifiers has not improved full-restore time.
Add/measure assembler input-starvation and provider wait before attributing the
remaining elapsed time to bandwidth, per-pack startup, or download parallelism.
The installed candidate remains a measured development build; another destructive
Hookshot rerun has not been submitted.

### Retained provider timings

The per-pack journal already retained upstream-read and consumer timing. All 385
pack records are complete in both runs:

| Cumulative transfer time | Baseline | Candidate 1 |
| --- | --- | --- |
| Upstream-read waiting | 2,181.143 s | 2,464.248 s |
| Consumer/decode/assembly backpressure | 2,453.577 s | 347.536 s |
| Process-exit waiting | 0.024 s | 0.024 s |
| Transfer-limiter waiting | 0.017 s | 0.016 s |
| Retry-wait accounting | 0.355 s | 0.404 s |
| Idle / slow / exit restarts | 0 / 0 / 0 | 0 / 0 / 0 |

These are overlapping per-transfer durations, not isolated end-to-end network
time or raw socket timings. Lower consumer backpressure and higher upstream
waiting support restoring download concurrency, but do not isolate causality
from variable provider/host conditions.

### Candidate 2 — separate bounded durability stage

- Restore the original CPU allocation: on the measured 11-slot host, five
  downloads/decoders, five verification/hash workers, and one assembler.
- Admit seven blocking durability workers separately. They retain an open file
  descriptor and verified identity, perform the mandatory file barrier and
  post-barrier identity check, then return a publishable result.
- Charge durability thread stacks and bounded handoff storage to the same
  aggregate memory budget. Queued/running/ready files share the existing
  256-unpublished-file ceiling. No extra plaintext buffers cross the handoff.
- Join both stages before rollback, including cancellation and worker failure.
  Non-overlap hosts retain the combined verification/sync stage.
- Add assembler input-wait wall time, decoder upstream-wait worker time,
  commit-ack waiting, durability queue waiting, and separate pool/peak counts.
  The sampler now retains per-pack stream timing totals alongside final metrics.
- Local suite: 103 passed, four opt-in workloads excluded. New tests cover one
  hash worker feeding several blocked sync workers, no early publication,
  cancellation with queued/open files, handoff tampering, sync errors and panics.
- Linux source is isolated at `/opt/noland/state-agent-build/durability-v2`.
  Overlay SHA-256:
  `51520bae11dc652962482688e6f840232c6b7a5864e7893fe4a46fa00902645d`.
  Qualification runs the full restore suite, alternating combined/staged sync
  benchmark, Docker storage tests, and release agent build.

#### Candidate 2 qualification and installation

Linux release qualification passed 103 restore tests (four opt-in workloads
excluded), the explicit benchmark, and 15 `docker_upload` tests.

| Isolated 4,096-file fixture | Three runs (s) | Median (s) |
| --- | --- | --- |
| 5 combined verification/sync workers | 6.700, 6.378, 6.618 | 6.618 |
| 7 combined workers | 6.241, 5.524, 5.446 | 5.524 |
| 5 verification + 7 dedicated sync workers | 6.495, 5.385, 5.303 | 5.385 |

The staged median is 18.6% below five combined workers and 2.5% below seven.
This fixture contains no cloud downloads; these are not full-restore gains.

Installed SHA-256:
`718e08787c0874b13bb232271de8cb5873e0d8aaa39ca47454ba2b851cb8325c`.
Installation completed at 19:48:33 UTC with idle-operation, API 22, Docker scope
and agent identity checks. The installer first rejected Cargo's group-writable
build output; a hash-verified, root-owned 0755 copy passed its trust check.
The installed agent PID was `3415365`. Previous binaries remain available.
The local development artifact and compiled provisioning pin now match this hash.
All three provisioning artifact tests pass with the documented test-only
`TAURI_CONFIG='{"bundle":{"resources":[]}}'` packaging override.
The fresh-run sampler is waiting under
`/opt/noland/state-agent-build/hookshot-measurement-durability-v2`.
Native deletion was approved at 19:52 UTC. The helper again selected the wrong
desktop user and failed with permission denied; the exact approved deletion was
submitted as the managed UID with identity, process and parent-directory guards.
Deletion completed at 19:53:33 UTC: Hookshot is absent and its `Games` parent is
preserved. The approved fresh restore was submitted at 19:54 UTC as client job
`f291e69c-eb16-4ee1-8a43-f9d22e4e7599`.
Agent operation `d940cde3-6ae8-4bed-a376-f492d50659e1` started at 19:54:21 UTC.
Initial planning confirms five downloads and five verifiers within the 11-slot
CPU budget; metadata was fetched again (13.843 s fetch, 1.924 s cache write).

#### Candidate 2 full restore result

Operation `d940cde3-6ae8-4bed-a376-f492d50659e1` completed at 20:05:25 UTC;
the client job completed at 20:05:28.847 UTC. Final diagnostics report durable
`FINALIZED` completion. All 186,655 files / 36,450,528,965 logical bytes were
verified and published, with zero local reuse. Hookshot's directory is present.
All 385 pack transfers completed with zero idle/slow/exit restarts.

| Metric | Baseline 5/5 combined | Candidate 1 3/7 combined | Candidate 2 5/5 + 7 sync |
| --- | --- | --- | --- |
| Creation-to-completion | 1,048 s (17m28s) | 1,058 s (17m38s) | **664 s (11m04s)** |
| Pipeline elapsed | 986.803 s | 991.263 s | **596.952 s** |
| Manifest preparation | 9.178 s | 16.473 s | 15.768 s |
| Recorded apply work | 684.781 s | 208.677 s | 204.317 s |
| Assembler publication waiting | 561.965 s | 116.440 s | 114.206 s |
| Assembler input waiting | Not instrumented | Not instrumented | 342.917 s |
| File sync + identity, worker sum | 3,700.617 s | 1,883.892 s | 1,613.780 s |
| File sync syscall, worker sum | Not split | 1,878.761 s | 1,608.605 s |
| Pack decoding, worker sum | 60.732 s | 57.210 s | 57.931 s |
| File writes | 41.840 s | 39.818 s | 40.636 s |
| Verification/preparation, worker sum | 20.552 s | 20.588 s | 22.426 s |
| Inline hashing | 6.168 s | 6.298 s | 6.024 s |
| Rename/publication checks | 21.785 s | 21.041 s | 21.169 s |
| Directory sync | 48.040 s | 20.469 s | 17.452 s |
| Final commit | 29.564 s | 27.598 s | 25.624 s |
| Database/path guards, included in commit | 28.087 s | 26.243 s | 24.217 s |
| Upstream-read waiting, transfer sum | 2,181.143 s | 2,464.248 s | 2,184.519 s |
| Consumer backpressure, transfer sum | 2,453.577 s | 347.536 s | 552.234 s |
| Producer queue waiting, worker sum | 2,360.271 s | 270.345 s | 472.654 s |
| Estimated admitted working set | 220.19 MB | 152.55 MB | 235.92 MB |

Rows overlap and must not be summed. Total elapsed improved 36.6% versus baseline
and 37.2% versus candidate 1; pipeline elapsed improved 39.5% versus baseline.
Publication waiting stayed near candidate 1 while overall elapsed fell sharply,
consistent with preserving the durability improvement and recovering download
concurrency. The upstream-wait worker sum is close to baseline, but more of it can
overlap than with three downloads. This supports the concurrency explanation;
variable provider/host conditions still preclude attributing every second to it.

The new assembler input-wait counter accounts for 342.917 seconds (57.4% of
pipeline elapsed). It includes provider/network/decoder/scheduling gaps, not
isolated Google Drive service time. At the user's request, one extra one-byte
`rclone cat` read used an active pack and the same rental connection during this
restore: 2.921 seconds, exit 0. This demonstrates request-path startup latency,
not server-only latency; the extra request is a small measurement disturbance.

The development candidate and provisioning pin are retained. Repeated full-run
qualification and playback/resource-impact measurements remain future work;
no further destructive run is submitted automatically.

### Pre-optimization checkpoint validation

Before starting the incoming-data optimization, the current Docker/runtime,
launch-library, MCP and restore changes were checked together:

- Frontend production build passed.
- Script regressions: 542 passed, one platform-specific skip.
- Targeted Python installer/artifact/audio/recovery suites: 50 passed.
- Local Docker restore tests: eight passed; Linux qualification above covers
  the platform-specific Docker tests.
- Desktop native suite: 523 passed, two previously observed failures remain:
  `docker_market_pages_share_one_filtered_provider_snapshot_and_quote_at_custom_storage`
  (US/CA versus US fixture expectation) and
  `explicit_helper_preparation_needs_connection_inputs_but_not_repository_secrets`
  (SSH-identity error-message expectation).
- MCP unit and localhost integration tests: 12 passed.
- Rust formatting and diff whitespace checks passed.
- `npm run i18n:check` remains failing with 15 untranslated-UI-text findings in
  stream preferences, launch library, Docker provisioning and settings.

## Objective and measured baseline

Reduce restore elapsed time spent waiting for durable files and publication,
while preserving verified contents, permissions, rollback, and truthful completion.

Baseline: Hookshot on Docker rental `64267494`, operation
`318d03b5-2719-416e-ad03-933f6598861e`, completed 2026-12-05.

- 186,655 files, 36.45 GB logical data, 29.22 GB downloaded, 385 packs.
- 1,048 seconds creation-to-completion; 986.803 seconds streaming pipeline.
- Assembler publication wait: 561.965 seconds, 56.95% of pipeline elapsed time.
  In the middle intervals, this wait occupied 81.7–83.9% of elapsed time.
- File sync plus post-sync identity checks: 3,700.617 cumulative worker-seconds,
  averaging 19.83 ms/file, with five verification workers.
- Decoding: 60.732 cumulative worker-seconds; writes: 41.840 seconds.
- 9,214 publication batches, averaging ~20 files/batch; 15,670 directory syncs
  took 48.040 seconds. Renames and their checks took 21.785 seconds.
- Final commit: 29.564 seconds, including 28.087 seconds database publication
  and its filesystem identity guards.
- Destination filesystem is Docker overlay. Guest disks report QEMU and
  `ROTA=0`; the physical backing device is unknown.

Worker timings overlap. Sync timing currently includes metadata checks, and
`download_duration_ms` covers the streaming pipeline rather than isolated network
time. Detailed evidence and raw-sample locations are in
[the implementation record](docker-shared-storage-implementation.md).

## 1. Separate the measurements before tuning

Instrument the existing path with bounded, aggregate counters:

- File open/parent validation, hash/read-back, permission changes, `sync_all`,
  post-sync identity checks.
- Verification queue residence, active hashing versus active sync workers,
  ready-file queue depth, and time blocked by the publication pause.
- Publication wait reasons: file/byte capacity, age deadline, final drain.
- Rename/identity validation separately from parent-directory sync.
- Database transaction work separately from per-path guard validation.
- Fixed-bucket sync-latency distributions, batch sizes, and queue high-water marks;
  no per-file log stream.

Keep existing cumulative fields compatible and add explicit units/semantics.
Retain the new fields in final operation diagnostics and the restore sampler.

Primary files: `state-agent/crates/noland-restore/src/pipeline.rs`,
`pipeline/verification.rs`, `lib.rs`,
`state-agent/crates/noland-state-agent/src/operation_diagnostics.rs`, and
`scripts/runtime/measure-container-restore.py`.

**Exit:** one baseline trace distinguishes actual sync time from metadata work,
and identifies whether worker saturation, publication pauses, or path checks
dominate the waiting interval.

## 2. Rebalance existing workers first

Current admission reserves one assembler and roughly splits the remaining CPU
budget between decoders and verifiers. On this run that produced five of each,
although verifiers spent substantial time blocked on I/O.

Start with explicit experimental allocations within the same total budget:
5 decoders / 5 verifiers (baseline), 3 / 7, and 2 / 8 on an equivalent 11-slot
budget. Record effective counts after admission; do not silently exceed caller
limits or provider connection limits.

Measure whether additional verifiers improve durable files/second or merely
increase sync latency. Fewer decoders also reduce simultaneous streaming pack
downloads, so a local replay win must survive a full cloud restore comparison.

If CPU-bound verification and blocked sync genuinely require separate admission,
prototype a bounded durability stage after hashing. Account for queued/open file
handles, thread stacks, buffers, cancellation, and unchanged identity across the
handoff. Publish only after the durability worker returns success. Introduce this
extra stage only if simple rebalancing is insufficient.

**Exit:** choose the smallest allocation that delivers a repeatable throughput
gain without increasing memory/FD use beyond admitted limits or causing sustained
I/O pressure. More workers alone is not the success criterion.

## 3. Tune publication batching and pause scope

The code already batches publication: 128-file/32 MiB triggers, a 100 ms age
trigger, and bounded unpublished work. Improve this existing mechanism.

- Use the new wait-reason and batch-size data to determine why batches average
  ~20 files rather than assuming the configured batch size is the actual size.
- Benchmark bounded age/size combinations, changing one setting at a time.
  Preserve large-file handling, final-drain behavior, and progress visibility.
- Coalesce parent-directory barriers within each durable publication batch.
- Measure the current global pause on admitting new file syncs. Narrow its
  duration only where ordering permits; compare with the current policy because
  concurrent syncs can also delay rename/directory work on some filesystems.
- Avoid head-of-line blocking: a slow file must not hold all already-durable
  files indefinitely, and capacity pressure must still drain queues.

Keep Linux overlay and non-overlap/APFS behavior separately qualified.

**Exit:** lower assembler waiting and directory barriers per published file,
without an unbounded ready queue or worse durable-completion latency.

## 4. Address remaining overhead according to the new trace

If path/identity checks dominate, investigate narrowly scoped directory handles
and fd-relative operations. Retain protections against symlink replacement,
renames, concurrent edits, and ownership changes; a stale path cache is not a
substitute for validation.

If final database publication becomes material after the main improvement,
optimize its measured SQL/guard costs separately.

Evaluate `fdatasync` only as a separate experiment after establishing which file
metadata must be durable and how permission changes are persisted. Directory
sync does not replace file-data durability. Global `sync`/`syncfs` is not the
initial design: it has broader filesystem scope and different failure semantics.

## 5. Correctness and performance qualification

Extend the existing verification, rolling-publication, and restore recovery tests:

- Delayed/out-of-order sync completion; one slow file; bounded queue saturation.
- Sync failure, ENOSPC/EIO, worker panic, and cancellation while publication pauses
  workers. Join all workers before rollback removes or restores paths.
- Interruption before file durability, after rename, before directory durability,
  and around journal/database commit. Reopening the operation must recover an
  acknowledged consistent state.
- Concurrent path replacement/editing, exact executable modes, content hashes,
  tombstones, and missing-core-parent refusal.

Process termination tests validate process-crash recovery, not power-loss
durability; filesystem ordering changes also need an appropriate crash harness.

Benchmark a representative small-file fixture first, then Hookshot:

1. Fixed fixture, fresh isolated destination, identical agent build except the
   tested change; retain the existing restored game.
2. Local pack replay isolates filesystem work. Label cache state explicitly.
3. Full cloud restore validates the end-to-end result. Match metadata/pack cache
   conditions; keep runtime builds and other heavy work out of the measurement.
4. Repeat baseline/candidate pairs, report median and range, and retain native
   diagnostics. Do not drop host-wide caches on the shared rental.
5. Measure sync p50/p95, files/second, assembler wait, decoder starvation, memory,
   FDs, cancellation/recovery, and streaming audio errors under comparable load.

Provisional target: at least 25% lower matched restore wall time (roughly
13m06s versus this 17m28s baseline), with identical restored contents and durability
semantics. This is an acceptance target, not a predicted gain; rebaseline if the
new run's conditions differ materially.

## Delivery sequence

1. Measurement-only change and baseline capture.
2. Worker-budget experiment and bounded policy change, if supported by results.
3. Publication batching/pause optimization, evaluated independently.
4. Remaining metadata/database work only if the new trace warrants it.
5. Rebuild the Linux storage-agent artifact, update its verified provisioning pin,
   install it while storage is idle, and validate provisioning health and restore.

Retain the prior verified artifact and policy for rollback between operations.
Do not swap the agent binary during an active restore.
