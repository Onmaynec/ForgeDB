# ForgeDB v1.12.0 #111: local regression follow-up (draft evidence)

Compared v1.11.0 (`c41b309`) with the patched working tree based on draft head `0968019` on a shared Linux host, Rust 1.100.1. The identical updated harness was copied into the baseline checkout. Nine trials per mode/variant, alternating order and pinned to one logical CPU. Raw per-trial metrics and harness/binary hashes: [1k](local-scan-1k.json), [20k](local-scan-20k.json), [20k point reads, 5k queries](local-scan-20k-point.json). This is local diagnostic evidence, not independent dedicated-host or Windows acceptance. The first scan is not OS-cold; NoSync writes are measured separately, without changing production durability.

## Selected median results

Lower is better. `warm_scan_ns` is end-to-end including setup (it was always measured this way); `warm_iteration_ns` is the new explicit traversal-only measurement, avoiding double-counting setup. Full scan iterator accounting is bounded per layer; peak bytes are governor estimates, not process RSS.

| Rows | Workload | Metric | v1.11.0 | Candidate | Change |
|---|---|---|---:|---:|---:|
| 1k | scan | `warm_scan_ns` | 179,931 | 161,839 | -10.1% |
| 1k | scan | `warm_iteration_ns` | 122,446 | 159,932 | +30.6% |
| 1k | scan | `iterator_peak_bytes` | 372,000 | 8,384 | -97.7% |
| 1k | reverse | `warm_scan_ns` | 184,014 | 179,053 | -2.7% |
| 1k | reverse | `warm_iteration_ns` | 123,589 | 177,693 | +43.8% |
| 1k | reverse | `iterator_peak_bytes` | 372,000 | 8,384 | -97.7% |
| 20k | scan | `warm_scan_ns` | 6,184,387 | 4,308,863 | -30.3% |
| 20k | scan | `warm_iteration_ns` | 3,008,323 | 4,291,721 | +42.7% |
| 20k | scan | `iterator_peak_bytes` | 7,440,000 | 8,384 | -99.9% |
| 20k | reverse | `warm_scan_ns` | 6,066,779 | 4,163,819 | -31.4% |
| 20k | reverse | `warm_iteration_ns` | 2,886,779 | 4,157,627 | +44.0% |
| 20k | reverse | `iterator_peak_bytes` | 7,440,000 | 8,384 | -99.9% |
| 20k-point | get | `p95_ns` | 917 | 957 | +4.4% |
| 20k-point | get | `p99_ns` | 1,313 | 1,350 | +2.8% |
| 20k-point | multi | `p95_ns` | 56,025 | 55,884 | -0.3% |
| 20k-point | multi | `p99_ns` | 130,509 | 134,056 | +2.7% |
| 20k-point | sst_get | `p95_ns` | 9,178 | 9,165 | -0.1% |
| 20k-point | sst_get | `p99_ns` | 14,925 | 12,452 | -16.6% |
| 20k-point | sst_multi | `p95_ns` | 229,024 | 226,486 | -1.1% |
| 20k-point | sst_multi | `p99_ns` | 385,402 | 393,547 | +2.1% |
| 1k | range | `p95_ns` | 16,467 | 12,825 | -22.1% |
| 1k | write | `p95_ns` | 3,178 | 3,251 | +2.3% |
| 1k | sst_scan | `warm_scan_ns` | 813,891 | 797,185 | -2.1% |
| 1k | sst_reverse | `warm_scan_ns` | 742,992 | 726,546 | -2.2% |
| 20k | range | `p95_ns` | 11,916 | 11,430 | -4.1% |
| 20k | write | `p95_ns` | 2,656 | 2,660 | +0.2% |
| 20k | sst_scan | `warm_scan_ns` | 11,509,444 | 12,328,753 | +7.1% |
| 20k | sst_reverse | `warm_scan_ns` | 12,696,035 | 12,118,467 | -4.5% |

## Interpretation and remaining gates

- The prior warm full-scan end-to-end regression is reversed at both tested sizes and in both directions. The iterator now holds at most 16 entries / 8 KiB of charged optional read-ahead per layer (larger single entries use the original required reservation); first entry and limited scans remain lazy. At 20k full memtable scan peak falls from 7,440,000 to 8,384 accounted bytes. The traversal-only phase is still slower than the eager baseline, which did range materialization during setup; do not claim that metric has no regression.
- Point and batch lookup paths avoid cloning layer lists and keys; batch reads amortize layer locks, and unique mutable layers avoid an additional read lock. The 500-query trials show some tail-latency increases, particularly SST MultiGet; 5k-query repeats reduce those differences substantially. No universal no-regression claim is justified from shared-host measurements. Keep raw trials, verify cross-platform CI, repeat dedicated-host performance/OS-cold tests, and address persistent tail regressions before closing #111.
- Linux `cargo test --locked --workspace --all-features`: 339 passed, zero failed, two ignored stress tests. `cargo clippy --locked --workspace --all-targets --all-features -- -D warnings` passed on Rust 1.100.1 and 1.89.0. New tests cover tiny-budget fallback, drop/exhaustion release, concurrent writes after a window is filled at a fixed snapshot, and empty-layer planning. No persisted-format or durability changes, no release publication.
