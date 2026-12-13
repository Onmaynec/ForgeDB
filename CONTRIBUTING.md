# Contributing to ForgeDB

ForgeDB prioritizes correctness, recoverability and clear contracts over benchmark results. Contributions from newcomers and experienced developers are welcome.

## Getting started

Choose a [good first issue](https://github.com/Onmaynec/ForgeDB/labels/good%20first%20issue) or a [help wanted task](https://github.com/Onmaynec/ForgeDB/labels/help%20wanted), and describe your approach in the issue. Fork the repository, create a focused branch, and open a pull request.

## Before submitting changes

1. Describe the affected invariant or contract.
2. Add unit and integration tests, including malformed inputs and boundary cases.
3. Document crash-consistency and persisted-format impact.
4. Update English documentation and release notes.
5. Run formatting, Clippy, tests, doctests, documentation and release builds on supported platforms.
6. Do not introduce an existing storage backend (SQLite, RocksDB, LevelDB, sled, redb or equivalents).
7. Do not add unsafe, todo!, unimplemented!, or runtime unwrap/expect calls.
8. Do not hide platform-specific failures with ignore or by disabling Windows CI.

```bash
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
cargo test --locked --workspace --doc
cargo doc --locked --workspace --no-deps
cargo build --locked --workspace --release
```

Core changes must also pass on the minimum supported Rust version, 1.89.

## Persisted formats

A layout change requires an ADR, a new format version, an exact field/endianness table, compatibility fixtures, future-version rejection tests, migration and rollback guidance, and updated durability/recovery documentation. Never repurpose reserved fields so an older reader silently misinterprets a new file.

## Write path

Explain when a batch receives its sequence range and becomes visible, the durability boundary, behavior on partial writes or sync errors, whether recovery can see a partial batch, and resources checked before I/O and allocation.

## Pull requests

Keep PRs small and reviewable. Include the changes, affected invariants, commands run, new tests, persisted-format impact, crash-consistency impact, and known limitations.

English is the primary language for all new user-facing and normative documentation, issues and release notes. During migration, preserve historical contracts and measurements.

## Stable releases and portable archives

Since v1.0.0, public API changes require SemVer compatibility notes. LOGICAL_ARCHIVE V1 needs tests for CRC32C, malformed lengths, unknown future versions, binary keys, refusal to overwrite and absence of partial restored targets. New formats must not silently change WAL/SST/MANIFEST. scripts/check.sh and scripts/check.ps1 use the lockfile and fail on the first error.

The release workflow creates an immutable annotated tag from a verified main commit, builds and tests both CLI targets, verifies SHA-256, and only then publishes a stable GitHub Release. Do not release GA with failing Windows/MSRV CI or present unresolved issues #31/#35/#27 as implemented features.

## Documentation style

- Start the README with the project name, logo, current version and summary.
- Use one top-level heading per guide, task-oriented sections, short paragraphs, tables and runnable examples.
- Link new documents from the [documentation index](docs/README.md); verify examples and parameter names against the public API.
- Do not recast historical releases, ADRs, formats or measurements as evidence for new features. Explicitly state limitations.
