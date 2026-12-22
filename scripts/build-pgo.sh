#!/usr/bin/env bash
set -euo pipefail

target=x86_64-unknown-linux-musl
args=(--locked --profile dist --bin smelt --target "$target")
profdata="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin/llvm-profdata"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# Profile target dependencies too, but not host build scripts or proc macros.
RUSTFLAGS="-Cprofile-generate=$work/raw -Cllvm-args=-pgo-temporal-instrumentation" \
    cargo build "${args[@]}"
# Give every process its own profile: temporal profiles cannot merge when a
# process exits, so a shared file would keep only the first one.
LLVM_PROFILE_FILE="$work/raw/%p.profraw" \
    /usr/bin/python3 scripts/train_pgo.py "target/$target/dist/smelt"
"$profdata" merge -o "$work/startup.profdata" "$work/raw"

# Use execution counts for PGO and first-use order for code layout.
RUSTFLAGS="-Cprofile-use=$work/startup.profdata" \
    cargo rustc "${args[@]}" -- -Clinker=rust-lld \
    -Clink-arg=--bp-startup-sort=function -Clink-arg="--irpgo-profile=$work/startup.profdata"
