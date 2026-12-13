# ForgeDB v1.10.0 — Journal Rotation and Backup Retention

The PITR journal can now be split into segments, and history can be pruned without renumbering the remaining restore points. Pruning requires only the archive itself.

## What changed

- `pitr-init --segment-points N` enables PITR V2. After N complete batches, the next write automatically opens a new segment.
- `pitr-segments` verifies the archive and reports point numbers, time intervals and record sizes by segment.
- `pitr-prune --keep-segments K` previews a plan. `--before-ms` additionally protects recent data. `--expect-plan` checks that the archive and conditions match the preview.
- `--apply` creates a full snapshot at the new boundary, verifies the retained journal and publishes HEAD before deleting replaced files. The earliest available point is reported as `base_point`.
- The Rust API includes `create_segmented_pitr_archive`, `list_pitr_segments`, `plan_pitr_prune`, `apply_pitr_prune`, and policy and plan types.

## Upgrading

The live database format is unchanged. PITR V1 remains the default. To enable rotation, create a new archive with an explicit segment size. Preserve the old history separately. Before applying a prune plan, close the writer and allow space for a temporary database and a complete new snapshot. Minimum Rust version: 1.89.

[Step-by-step guide](docs/PITR_RETENTION.md) · [Compatibility](docs/COMPATIBILITY.md)
