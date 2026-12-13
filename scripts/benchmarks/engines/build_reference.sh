#!/usr/bin/env bash
# Build the same read protocol against the *tagged* engine, offline.
set -euo pipefail
root="$(git rev-parse --show-toplevel)"
cd "$root"
tag=v1.10.0
git rev-parse --verify "refs/tags/$tag^{commit}"
tmp="$(mktemp -d)"
trap 'git worktree remove --force "$tmp/source"; rm -rf -- "$tmp"' EXIT
git worktree add --detach "$tmp/source" "refs/tags/$tag"
mkdir "$tmp/bench"
cp -R scripts/benchmarks/engines/src "$tmp/bench/"
cat >"$tmp/bench/Cargo.toml" <<'TOML'
[package]
name = "forgedb-reference"
version = "0.0.0"
edition = "2024"
[workspace]
[features]
default = ["v140"]
v140 = []
v1110 = []
redb-fjall = []
rocks = []
[dependencies]
forgedb = {path="../source/crates/forgedb"}
TOML
cargo build --offline --release --manifest-path "$tmp/bench/Cargo.toml" --target-dir target/engine-reference
