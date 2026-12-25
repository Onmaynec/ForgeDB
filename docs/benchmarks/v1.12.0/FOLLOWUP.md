# ForgeDB v1.12.0: #111 and Windows reproducibility follow-up

This is draft evidence, not release acceptance. The previous PR head `7671359` had faster full scans but Linux 20k MultiGet P95/P99 +38%/+37% and Windows 20k 32-row range P99 +60% in the hosted CI pair. This follow-up avoids a redundant merge heap/key copy for a sole owned memtable source, validates strict source order and snapshot/tombstone semantics, reuses the MultiGet probe, avoids the sort-index heap allocation for <=64 keys and avoids pinning a disk version for all-memory hits. The shared iterator budget and durability/format semantics are unchanged.

## Local matched benchmark evidence

Compared v1.11.0 (`c41b309`) to the patched working tree based on `7671359`, same Linux host and Rust 1.100.1, identical harness hash, six alternating-order trials per variant/mode, 5,000 queries per trial, NoSync writes. Raw per-trial samples including stdout and RSS: [1,000 rows](followup-paired-1000.json), [20,000 rows](followup-paired-20000.json). The worktree was dirty because this was the exact local patch before commit; the report records binary hashes and the code diff hash. Lower is better, times in nanoseconds.

| Rows | Workload | Metric | v1.11.0 | Candidate | Change |
|---|---|---|---:|---:|---:|
| 1000 | multi | p95_ns | 16,673.0 | 15,619.0 | -6.3% |
| 1000 | multi | p99_ns | 88,623.0 | 86,012.0 | -2.9% |
| 1000 | range | p95_ns | 8,789.0 | 5,888.0 | -33.0% |
| 1000 | range | p99_ns | 48,127.0 | 28,298.0 | -41.2% |
| 1000 | get | p95_ns | 304.5 | 320.5 | +5.3% |
| 1000 | get | p99_ns | 374.5 | 443.5 | +18.4% |
| 1000 | mutable | p95_ns | 1,212.5 | 1,250.0 | +3.1% |
| 1000 | mutable | p99_ns | 1,867.0 | 2,041.0 | +9.3% |
| 1000 | sst_range | p95_ns | 49,525.5 | 42,518.5 | -14.1% |
| 1000 | sst_range | p99_ns | 130,319.0 | 113,112.0 | -13.2% |
| 1000 | sst_get | p95_ns | 1,178.5 | 1,501.5 | +27.4% |
| 1000 | sst_get | p99_ns | 6,986.5 | 6,992.5 | +0.1% |
| 1000 | sst_multi | p95_ns | 98,683.5 | 116,475.0 | +18.0% |
| 1000 | sst_multi | p99_ns | 194,277.0 | 203,417.0 | +4.7% |
| 1000 | write | p95_ns | 2,823.0 | 2,830.5 | +0.3% |
| 1000 | write | p99_ns | 4,185.5 | 4,393.0 | +5.0% |
| 1000 | scan | warm_scan_ns | 202,552.0 | 144,753.0 | -28.5% |
| 1000 | scan | warm_iteration_ns | 129,213.5 | 140,764.5 | +8.9% |
| 1000 | reverse | warm_scan_ns | 184,694.0 | 113,902.0 | -38.3% |
| 1000 | reverse | warm_iteration_ns | 123,213.0 | 112,192.5 | -8.9% |
| 20000 | multi | p95_ns | 55,405.0 | 55,094.0 | -0.6% |
| 20000 | multi | p99_ns | 137,233.0 | 129,117.5 | -5.9% |
| 20000 | range | p95_ns | 11,033.0 | 8,515.5 | -22.8% |
| 20000 | range | p99_ns | 37,944.0 | 35,513.5 | -6.4% |
| 20000 | get | p95_ns | 1,296.5 | 1,279.5 | -1.3% |
| 20000 | get | p99_ns | 2,098.0 | 2,016.0 | -3.9% |
| 20000 | mutable | p95_ns | 2,327.0 | 2,263.0 | -2.8% |
| 20000 | mutable | p99_ns | 3,689.5 | 3,905.0 | +5.8% |
| 20000 | sst_range | p95_ns | 45,256.5 | 60,907.0 | +34.6% |
| 20000 | sst_range | p99_ns | 95,839.5 | 350,756.0 | +266.0% |
| 20000 | sst_get | p95_ns | 10,085.0 | 11,197.5 | +11.0% |
| 20000 | sst_get | p99_ns | 28,599.0 | 33,961.5 | +18.8% |
| 20000 | sst_multi | p95_ns | 387,307.5 | 367,579.0 | -5.1% |
| 20000 | sst_multi | p99_ns | 1,290,638.0 | 900,160.5 | -30.3% |
| 20000 | write | p95_ns | 3,002.5 | 2,980.5 | -0.7% |
| 20000 | write | p99_ns | 4,581.5 | 4,830.5 | +5.4% |
| 20000 | scan | warm_scan_ns | 7,387,587.0 | 3,823,637.0 | -48.2% |
| 20000 | scan | warm_iteration_ns | 2,985,568.0 | 3,815,906.0 | +27.8% |
| 20000 | reverse | warm_scan_ns | 6,379,950.0 | 5,017,350.5 | -21.4% |
| 20000 | reverse | warm_iteration_ns | 2,791,659.0 | 5,009,238.5 | +79.4% |

In this repeat the target mutable MultiGet P95/P99 and bounded-range P95/P99 are below baseline at both sizes. Full end-to-end warm scans are faster and iterator accounting stays at 8,384 bytes for the full scan. Isolated iteration time can still exceed the eager baseline, and other SST/point tail measurements vary on this shared host; especially the 20k SST-range tail needs repeat dedicated-host evidence, not a claim of universal no-regression. The paired CI runner now alternates trial order, verifies identical harness hashes and emits the original 500-query reports plus separate 5,000-query tail reports. No acceptance criterion is relaxed, and the first pass is not a controlled OS-cold scan.

## Windows reproducibility (#81)

Exact-head Windows draft-artifact jobs previously failed strict `cmp` at byte 257 before archives or attestations. The PE COFF timestamp is a plausible hypothesis, not a verified field without the original binary pair. Pin both draft and release build toolchain to Rust 1.89.0 explicitly, use MSVC `/Brepro` and `/INCREMENTAL:NO`, and keep unmodified raw binary equality and archive equality as mandatory. On failure upload both untouched binaries and the diagnostic first differing offset/PE timestamp. No tag or release is created. Two local Linux clean builds with the pinned toolchain and remapping compared byte-for-byte, as did their tar.gz archives (binary SHA-256 `7fbe128893b200ea081f5b9d33d2bb8bea038676f9c2c3f92247a2f079b211d2`). Actual Windows runner, ZIP and attestation results remain to be verified.

Local validation: 343 workspace all-features tests passed, zero failed, two intentionally ignored. Stable and Rust 1.89 Clippy all-target/all-feature passed, six Python release-tools tests passed, immutable workflow pins verified. New tests include direct-path/heap equivalence across versions, bounds and limits; required-entry budget failure and release; reusable batch probe; inline and heap batch ordering, duplicates, tombstones and byte budget. #111/#81 stay open until their full criteria are met.

## Hosted follow-up on head 45339a1 (2026-12-24)

The [paired CI run](https://github.com/Onmaynec/ForgeDB/actions/runs/51668351835)
completed all four Linux/Windows, 1k/20k jobs. The following are the reported
5,000-query, six-trial paired tail summaries for 20k rows (nanoseconds;
candidate versus v1.11.0, lower is better):

| Workload | Metric | Linux baseline / candidate | Windows baseline / candidate |
|---|---|---:|---:|
| Range | P99 | 16,102 / 9,454 | 27,150 / 17,450 |
| SST range | P99 | 32,181 / 32,837 | 76,550 / 76,400 |
| Get | P99 | 1,288 / 1,307 | 1,300 / 1,400 |
| MultiGet | P99 | 38,606 / 37,368 | 53,900 / 47,450 |
| SST Get | P99 | 9,736 / 9,676 | 41,550 / 46,750 |
| SST MultiGet | P99 | 212,238 / 211,702 | 804,450 / 838,500 |
| SST MultiGet | P95 (Windows) | — | 532,100 / 593,100 |

Job logs: [Linux 20k](https://github.com/Onmaynec/ForgeDB/actions/runs/51668351835/job/159714265955),
[Windows 20k](https://github.com/Onmaynec/ForgeDB/actions/runs/51668351835/job/159714265587),
[Linux 1k](https://github.com/Onmaynec/ForgeDB/actions/runs/51668351835/job/159714265992),
[Windows 1k](https://github.com/Onmaynec/ForgeDB/actions/runs/51668351835/job/159714265996).

The local 20k SST-range P99 outlier above (+266%) was not reproduced in
these hosted jobs (+2.0% Linux, -0.2% Windows). Windows SST Get P99 (+12.5%)
and SST MultiGet P95 (+11.5%) still warrant investigation and dedicated-host
reproduction. At 1k rows, Get P99 increased 5.8% on Linux and 10% on
Windows. Hosted runner measurements are not a performance acceptance
gate, controlled OS-cold measurements, or independent dedicated-host evidence.

The exact same prior head also passed the hosted Windows/Linux draft artifact
reproducibility, SBOM/provenance attestation, SemVer, and storage compatibility
workflows. These results apply to that head and must be repeated for subsequent
code changes. No registry publication, release tag, or issue closure is
implied.

## 1 GiB Sync churn smoke (#80, 2026-12-25)

[Raw local report](soak-smoke-1gib-sync.json), collected on engine head
`83e1f26` using Rust 1.89.0 and the metadata-only runner patch. Initial
value payload was exactly 1 GiB (8,192 × 128 KiB). The benchmark requested
30 seconds of Sync churn, executed 4,032 operations, then flushed, performed
deep verification and reopened read-only. End-to-end runtime including
setup and verification was 65.553 seconds; peak sampled process RSS was
115.7 MiB. P95/P99 batch latencies were 1,156/1,515 ms, SST write
amplification 2.5031, merge-read amplification 3.6155, live-SST space
amplification 1.0402. These latencies include the benchmark's read/check/write
work in each batch, not a pure individual write latency.

The runner now reports the data filesystem, CPU model, physical memory,
source-tree status, initial value bytes and cache state. The filesystem label
is the OS-reported filesystem family, not a claim about storage hardware.
The run used a shared Linux environment; no approved regression thresholds
were supplied (all gates disabled) and the first read after reopen is **not**
a controlled OS-cold read. This is a scale-specific smoke result only.
The required 12–24 hour runs, 10/100 GiB, approved gates and independent
OS-cold tests remain outstanding.
