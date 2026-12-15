# FE-S01-F001 Validate requested storage

## Evidence

- Section: [FE-S01 · Select and rent a machine](README.md).
- `src/lib/storageAllocation.ts:1-13`: `MIN_STORAGE_GB`, `storageAllocationLimit`, `isValidStorageAllocation`.
- Caller: `src/features/servers/ServerPickerModal.tsx:306-310` derives selected offer, backend-specific minimum, maximum capacity, and validity.
- Existing direct assertions: `scripts/instance-controls.test.mjs:144-156`, test `storage allocation uses the selected card capacity without rounding above it`.
- Limits: inspected helper/caller only; accepted user-entered numeric spelling has no requirement in this evidence (GAP-004).

## Behavior

- **Observed R01:** global minimum is 30 GB; effective minimum is `max(30, supplied minimum)`.
- **Observed R02:** capacity is floored when finite and clamped to 0–10,000 GB; non-finite values produce 0.
- **Observed R03:** input is converted with JavaScript `Number`; after nonempty trim, it must be an integer between effective minimum and max inclusive.
- **Specified vs observed:** these are current-code observations, not an independent product spec. No change to accepted text syntax is proposed.
- **State/effects:** helper is pure; caller uses its boolean to gate offer confirmation. No provider request should be caused by an invalid input.

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | Equivalence partitions + boundary values | Below min, at min, interior neighbors, at max, above max, equal min/max, and infeasible interval | T001 |
| B02 | Boundary values + structural branches | Negative, zero, one, finite fractional, exact cap, above cap, NaN, and both infinities for capacity | T002 |
| B03 | Decision rules | Effective minimum exceeds offer max; validator must reject without rounding | T001 |

Nonapplicable in this helper: state transitions, concurrency, external errors, cleanup, and localization; it has no state, async dependency, or displayed text. Numeric syntax is unresolved, not silently treated as a desired-format rule (GAP-004).

## Tests

### FE-S01-F001-T001 Reject requested storage outside the selected bounds

- **Plan** P2 / unit / boundary-value analysis / extend
- **Basis** R01–R03 and B01/B03. Observed in `src/lib/storageAllocation.ts`, `isValidStorageAllocation`; existing assertion in `scripts/instance-controls.test.mjs`, “storage allocation uses the selected card capacity without rounding above it”.
- **Given** Minimum 32 GB and maximum 80 GB; run the same pure predicate with each literal row below. Include the degenerate feasible interval and impossible interval as separate family rows.
- **When** Call `isValidStorageAllocation(input, max, min)` once per row.
- **Then** Expected rows: `"31",80,32 → false`; `"32",80,32 → true`; `"33",80,32 → true`; `"79",80,32 → true`; `"80",80,32 → true`; `"81",80,32 → false`; `"32",32,32 → true`; `"31",31,32 → false`; `"30",29,30 → false`. Existing assertions already cover 31, 32, 80, and the 29 maximum case; the missing neighbors and equal interval must fail if inclusive bounds or effective minimum are changed.
- **Cleanup** None; pure function.
- **Implementation** Extend the named Node test in `scripts/instance-controls.test.mjs`, using existing TypeScript transpilation. Preserve current assertions and add the literal rows. Proposed focused invocation: `node --test scripts/instance-controls.test.mjs`.

| Variant ID | Input | Max GB | Min GB | Expected |
| --- | --- | ---: | ---: | --- |
| FE-S01-F001-T001-V01 | `"31"` | 80 | 32 | false |
| FE-S01-F001-T001-V02 | `"32"` | 80 | 32 | true |
| FE-S01-F001-T001-V03 | `"33"` | 80 | 32 | true |
| FE-S01-F001-T001-V04 | `"79"` | 80 | 32 | true |
| FE-S01-F001-T001-V05 | `"80"` | 80 | 32 | true |
| FE-S01-F001-T001-V06 | `"81"` | 80 | 32 | false |
| FE-S01-F001-T001-V07 | `"32"` | 32 | 32 | true |
| FE-S01-F001-T001-V08 | `"31"` | 31 | 32 | false |
| FE-S01-F001-T001-V09 | `"30"` | 29 | 30 | false |

### FE-S01-F001-T002 Clamp finite and non-finite offer capacity

- **Plan** P2 / unit / boundary-value analysis / extend
- **Basis** R02 and B02. Observed in `src/lib/storageAllocation.ts`, `storageAllocationLimit`; existing assertions in the same Node test cover 80.9, 20,000, NaN, positive infinity, and -1.
- **Given** Call `storageAllocationLimit` for each concrete input row below.
- **When** Evaluate each row independently.
- **Then** Return respectively `0, 0, 0, 1, 80, 9999, 10000, 10000, 10000, 0, 0`. This proves finite floor/clamp and non-finite fallback without copying a formula into the test.
- **Cleanup** None; pure function.
- **Implementation** Extend `scripts/instance-controls.test.mjs` using the existing table-driven assertions and exact expected outputs. Proposed focused invocation: `node --test scripts/instance-controls.test.mjs`.

| Variant ID | Input | Expected GB |
| --- | ---: | ---: |
| FE-S01-F001-T002-V01 | `-Infinity` | 0 |
| FE-S01-F001-T002-V02 | `-1` | 0 |
| FE-S01-F001-T002-V03 | `0` | 0 |
| FE-S01-F001-T002-V04 | `1` | 1 |
| FE-S01-F001-T002-V05 | `80.9` | 80 |
| FE-S01-F001-T002-V06 | `9999.9` | 9999 |
| FE-S01-F001-T002-V07 | `10000` | 10000 |
| FE-S01-F001-T002-V08 | `10000.1` | 10000 |
| FE-S01-F001-T002-V09 | `20000` | 10000 |
| FE-S01-F001-T002-V10 | `NaN` | 0 |
| FE-S01-F001-T002-V11 | `Infinity` | 0 |

## Open questions

- GAP-004 — product decision needed for accepted numeric text formats, including exponent/hex spellings and surrounding whitespace.
