# Backed-up apps, bundle browsing and deletion latency

Review: 2026-12-19. Scope: No Land desktop, VM/Docker agent and shared storage.
Implement shared storage changes here first, then port them to QuickSave's active
fork with provenance. See QuickSave `docs/BROWSE-AND-DELETION-PLAN.md` for native
integration. This is a plan; the timings below are not live deletion telemetry.

## Implementation and measurements (2026-12-19)

The picker now requests current heads and pending plans in a distinct cache
scope. Local reads filter before JSON conversion; updated agents filter before
RPC serialization. The desktop also filters older agent responses. Compatibility
callers retain full history. The picker and review render 100 rows per page;
local ownership checks use 900-path batches.

Remote listing overlaps catalog reads. Receipt and marker checks use up to eight
read slots; small pack sets use exact stats or Drive shard listings. Execution
and preview overlap support checks with fresh inventory. Authenticated claim cleanup uses
the exact deletion transport and checks absence. The matching QuickSave fork
fixture measured 700 ms preview and 1,210 ms execution for 32 backups, down
from 921 and 1,462 ms. This is synthetic, not a No Land live provider result.
Inventory and sizing emit diagnostic phase timings. The preview dialog shows
indeterminate progress; streamed counts and route-specific live benchmarks
remain open.

### Recovery and throughput follow-up

Inventory indexes catalog identities, reuses the sorted bundle list for selections
and ancestor walks, and checks plan membership by exact bundle directory. Up to
four receipts can publish together (8 MiB manifest limit each); larger manifests
run alone. Each new receipt rechecks the frozen manifest hash and exact marker,
then verifies the plan ID on readback. Failure drains admitted requests and leaves
the original plan pending before any marker removal. The six-target fixture
injects a receipt failure and verifies that retry finishes the same plan.

The local owner UUID is published fully synced without replacing a concurrent
winner. Read-only admission inventories overlap under the instance lock. On VMs,
deployment checks the account, effective UID, configured group, socket and real
home. Bootstrap takes the repository lock and checks managed work before stopping
an existing agent; state belonging to a different non-root UID blocks migration.

## Original review: what is slow, and what already exists

| User action | Current path | Cost to address |
| --- | --- | --- |
| Open backed-up apps | `SharedStorageSyncModal.tsx` → `useStorageBrowse.ts` → `src/lib/storageBrowse.ts` → Tauri `shared_storage/browse.rs` | Already cache-first, 30 s fresh, coalesced. Cold loads wait for catalog **and** pending plans. Measure local rclone, VM RPC and Docker separately. |
| Select an app | `agent_handoff.rs::catalog_to_entries` → `SharedStorageSyncModal` | The checkbox is local. Before it is usable the adapter clones the apps JSON and expands retained history; React filters, sorts and renders the list. Measure wire size and render time before blaming network on clicks. |
| Review cloud deletion | `StorageDeleteAction.tsx` → `PrepareDeletion` → `rpc_handler/deletion.rs::prepare` → `deletion.rs::prepare_cloud` | Session setup, transfer admission, repository claim, inventory, plan construction and release precede the response. Execution progress does not cover this wait. |
| Review local PC deletion | `deletion.rs::prepare_local` | Discovery, reconciliation and root checks, followed by `associations_for_path` per candidate. This is separate from cloud pack inventory. |
| Confirm cloud deletion | `reclamation/execution.rs` | Fresh inventory and preflight, durable plan, receipts, exact unlinks and two absence checks. Measure separately from preview. |

The shared `noland-storage/src/reclamation.rs` inventory already overlaps up to
four small manifest/index pairs and validates markers afterwards. The exact
bundle dependency expansion is already a linear worklist. The remaining high
cost is request count: for B live indexed bundles, roughly 4B exact reads plus
catalog, pending-state and listing work. Nonempty plans list the entire `packs`
namespace. A 32-bundle QuickSave **local** preview with 15 ms injected latency
still made 130 reads and 3 listings in 921 ms. It excludes desktop and claim
setup. Do not extrapolate that time to Drive.

## Delivery sequence

### 1. Measure the actual wait and show progress

- Correlate a browse or preview request from click through first usable row,
  first file/target page and confirmation-ready state. Record route, cache
  source, queue/setup/claim/release time, catalog vs pending time, bytes,
  metadata attempts, retries, process starts, bundle and pack counts, projection
  and render time. Reuse `cloud_catalog.rs::load_from_provider` and storage
  counter deltas. Do not log names, paths, credentials or raw commands.
- Add an optional read-only preview observer to the shared preparation calls.
  Report `admission`, `listing_bundles`, `checking_references`, `sizing_packs`,
  `building_review`, `releasing` with counts when known. Coalesce updates;
  correlate by request and scope, not the eventual plan ID. A canceled or
  superseded review cannot populate a newer dialog. Drain work and release
  admission on failure. Keep confirmation disabled until the frozen plan is ready.

### 2. Make the picker independent of history size

- In `browse.rs` and `agent_handoff.rs`, borrow catalog rows and emit compact
  app summaries (original ID, name, mode-specific heads, retained count,
  ambiguity and pending status). Page retained history by app on demand.
  Preserve the existing full-entry contract for callers that need it. Apply
  projection before agent-to-desktop serialization as well as on local browse.
- Reuse the existing scope-bound snapshot and in-flight refresh. Keep the
  last good same-scope rows during refresh, label stale/error explicitly and
  never silently select a different head. Use indexed selection and bounded
  rendering for large lists. Pending plans can load independently for display;
  unknown or failed pending state must never mean “no pending deletion”.
- Key all pages by repository/profile, account/root, key binding, instance,
  target, revision and filters. Invalidate on mutation, recovery, credential
  or provider changes. Preserve explicit refresh and reject late responses.

### 3. Reduce review work without weakening the plan

- For a small nonempty candidate set, compare bounded exact pack stats against
  recursive listing. Start with ≤4 as a fixture experiment, then choose by
  backend and measured request cost. Require canonical key, size and unambiguous
  identity; retain listing for providers where exact stats cannot detect
  ambiguity. Keep the existing empty-set fast path. Preserve independent
  execution preflight, including Drive's positive listing evidence.
- Batch local ownership lookups in `noland-state-db` by candidate path IDs,
  under SQLite parameter limits. Use a consistent read snapshot after
  reconciliation. Retain stopped-app, shared ownership, root, symlink and
  source-identity rechecks at execution.
- Separate the immediate **requested selection** from the verified **affected
  set**. Show names and counts first, page exact targets from the frozen plan.
  Never present a manifest file list as the physical deletion set: shared packs,
  uncatalogued branches and hosted parents change the outcome.
- For large histories, prototype authenticated inventory summaries keyed by
  repository, app, bundle, commit and trusted manifest/index content identity.
  Cache only verified pack references, ancestry, ownership, sizes and hashes.
  A UUID, timestamp, size, listing or catalog revision alone cannot prove
  unchanged contents. Where strong object versions are unavailable, retain
  fresh reads; evaluate a versioned authenticated reference index separately.
  Always discover uncatalogued commits, validate tombstones and markers, and
  reject incomplete or conflicting evidence. Never reuse a preview as fresh
  execution authority.

### 4. Optimize confirmed execution using the measured breakdown

- Compare process startup against provider latency before introducing a
  persistent control transport. Require exact-key semantics, permanent-delete
  options, bounded output, scoped credentials, retry pacing and deadlines.
  Compare 4 vs 8 workers only for providers with headroom. Avoid multiplying
  per-request concurrency. Keep receipt publication bounded by decoded memory.
- Preserve exclusive admission, unchanged selection/hash, survivor checks,
  durable plan → pending → retirement → all tombstones → markers → metadata
  → packs → independent verification → completion → release. Never widen a
  plan on retry. Stop admission and drain in-flight work on failure.

## Acceptance gates

Use tiny isolated fixtures with 1/8/32 bundles, then generated metadata for
larger lists. Compare identical cold/warm runs, single vs whole-app selection,
shared chains, divergent branches, missing/corrupt metadata, duplicate objects,
changed ownership, throttling, cancellation, stale cursors and interrupted resume.
Compare exact target identities, plan hashes and restored survivors against the
serial reference. Report request counts and wall time separately; use p50/p95
only with enough repeated samples.

Targets: zero provider calls for same-revision selection and warm page changes;
warm first rows under 200 ms; visible review progress within 250 ms; no recursive
pack listing for eligible small selections; halve 32-bundle preview time versus
the **current** matched baseline before claiming a 2× improvement. Track cold
time, peak memory and retries. A faster placeholder does not count as a faster
verified review.
