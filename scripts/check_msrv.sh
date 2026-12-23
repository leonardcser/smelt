#!/usr/bin/env bash
# Check that each published crate builds from its package on its minimum Rust version.
set -euo pipefail

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cargo metadata --locked --no-deps --format-version 1 > "$work/metadata.json"

query() {
  jq -r --arg crate "${crate:-}" "
    .metadata.smelt.release[\"independent-crates\"] as \$public
    | (.packages[] | select(.name == \$crate)) as \$package
    | $1" "$work/metadata.json"
}

mapfile -t crates < <(jq -r '.metadata.smelt.release["independent-crates"][]' "$work/metadata.json")
test "${#crates[@]}" -gt 0
cargo package --locked "${crates[@]/#/-p}" --no-verify --target-dir "$work/target"

unpack() {
  mkdir -p "$2"
  tar -xzf "$work/target/package/$1-$(crate="$1" query '$package.version').crate" -C "$2" --strip-components=1
}

for crate in "${crates[@]}"; do
  rust="$(query '$package.rust_version')"
  # smelt-term's dev-dependencies need a newer Rust than the library.
  targets=--all-targets
  if test "$crate" = smelt-term; then targets=--lib; fi

  echo "Checking $crate on Rust $rust"
  dir="$work/$crate"
  unpack "$crate" "$dir/package"
  rm -f "$dir/package/Cargo.lock"
  printf '\n[patch.crates-io]\n' >> "$dir/package/Cargo.toml"
  while read -r dep; do
    unpack "$dep" "$dir/$dep"
    printf '%s = { path = "../%s" }\n' "$dep" "$dep" >> "$dir/package/Cargo.toml"
  done < <(query '[$package.dependencies[] | select(.path) | .name | select(IN($public[]))] | unique[]')

  rustup toolchain install "$rust" --profile minimal
  cargo "+$rust" check --manifest-path "$dir/package/Cargo.toml" "$targets"
done
