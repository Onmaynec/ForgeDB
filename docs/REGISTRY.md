# Publishing ForgeDB Rust packages

[Documentation](README.md) · [ForgeDB](../README.md)

## Historical name check

On 2026-11-29, exact paths in the official sparse index https://index.crates.io/ (fo/rg and on/ma prefixes) were checked. HTTP 200 means an existing entry; HTTP 404 means no entry at the time, not a reservation. Recheck before publishing.

| Source package | Index | Proposed registry name | Index |
|---|---|---|---|
| forgedb-core | 404 | onmaynec-forgedb-core | 404 |
| forgedb-fs | 404 | onmaynec-forgedb-fs | 404 |
| forgedb-wal | 200 | onmaynec-forgedb-wal | 404 |
| forgedb-sstable | 404 | onmaynec-forgedb-sstable | 404 |
| forgedb-manifest | 404 | onmaynec-forgedb-manifest | 404 |
| forgedb | 200 | onmaynec-forgedb | 404 |
| forgedb-cli | 404 | onmaynec-forgedb-cli | 404 |

Renaming the original package names would break Git dependencies, so source names and the repository name remain unchanged. Source manifests use publish = false to prevent accidental publication under unrelated names.

## Prepare a separate workspace

Use a verified Git tag and a new directory outside the checkout:

```bash
python scripts/prepare_registry.py --check-names
python scripts/prepare_registry.py --out ../forgedb-registry
cd ../forgedb-registry
cargo metadata --locked --offline --no-deps --format-version 1
cargo test --locked --workspace --all-features
```

The script generates separate manifests using onmaynec-* package names, exact internal dependency versions, aliases for old crate names and explicit library names. The CLI remains forgedb. Data, APIs and the original checkout are unchanged.

## Publication order (after verifying ownership and name availability)

1. onmaynec-forgedb-core
2. onmaynec-forgedb-fs
3. onmaynec-forgedb-wal
4. onmaynec-forgedb-sstable
5. onmaynec-forgedb-manifest
6. onmaynec-forgedb
7. onmaynec-forgedb-cli

For each package, run cargo package -p NAME --list, cargo publish -p NAME --dry-run, inspect contents and licenses, then publish deliberately as an authorized owner. Wait for registry indexing before publishing dependents. Stop on name conflicts, dry-run failures or missing permissions. Never use another project's name or place API tokens in project files.

Authenticate locally using cargo login according to the [Cargo publishing guide](https://doc.rust-lang.org/cargo/reference/publishing.html). Do not share the token. Publishing is permanent for a package/version.

The packages have not been published by this migration. Future dependency example, only after actual publication and verification:

```toml
[dependencies]
forgedb = { package = "onmaynec-forgedb", version = "1.12.0" }
```

Existing dependency (once the corresponding GitHub release is published):

```toml
[dependencies]
forgedb = { git = "https://github.com/Onmaynec/ForgeDB.git", tag = "v1.12.0" }
```

[Issue #27](https://github.com/Onmaynec/ForgeDB/issues/27) was closed as deferred. Registry-readiness acceptance is recorded in [issue #83](https://github.com/Onmaynec/ForgeDB/issues/83); actual upload to crates.io remains a separate operation.


## Automated pre-publication API and documentation gate

CI generates a disposable renamed registry workspace and tests it offline
with all features. It also runs `python scripts/check_registry_api.py --baseline v1.11.0`,
which checks out the previous release, compiles its integration tests and
examples against the **current** registry package aliases, and builds
all-feature documentation offline. Generated manifests specify
`package.metadata.docs.rs.all-features = true`. Source names and Git
dependencies remain unchanged. This gate exercises released API consumers,
not every conceivable SemVer change, and does not prove docs.rs hosting or
publication. The maintainer confirmed registry readiness and acceptance for v1.12.0; actual package publication and independently verifiable live registry ownership remain separate from the GitHub release. Source manifests retain `publish = false`.

## Offline verification of real registry archives

Run this preflight from the repository root:

```bash
python scripts/check_registry_packages.py
```

This stage packages all seven renamed packages in dependency order with
`cargo package --offline --all-features`, including Cargo's build verification.
Each exact archive is checked for its license and normalized publication
metadata, hashed, then added to a temporary **local registry**. Dependent
packages must resolve the preceding archives, not source path dependencies.
The final step installs the CLI from those archives with its lockfile and
executes the installed binary to verify the version. The disposable workspace,
local registry and install root are deleted automatically. The source
replacement is scoped to these Cargo invocations; no package is uploaded,
no credentials are needed, and no global Cargo configuration is altered.

A plain offline `cargo package --workspace` is insufficient while the
internal names have not been published: Cargo cannot resolve those dependency
versions from the real index. The isolated preflight does not replace checking
name availability, actual account ownership, docs.rs hosting or authorized
publication. CI runs the preflight on Linux before compiling prior release
API consumers.
