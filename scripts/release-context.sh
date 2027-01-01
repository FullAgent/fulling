#!/bin/sh
# Run from the repository root. Only reviewed Git blobs enter the fresh context.
set -eu
umask 077
rev=$(git rev-parse --verify HEAD^{commit})
test "${#rev}" = 40
git diff --quiet HEAD --
out=$(mktemp -d)
for file in Cargo.toml Cargo.lock docs/openapi.json \
    crates/renewals/Cargo.toml crates/renewals/src/lib.rs \
    crates/fulling-*/Cargo.toml crates/fulling-*/src/*.rs \
    crates/fulling-api/src/bin/compare-release.rs \
    crates/fulling-search/src/rank.sql crates/fulling-*/migrations/*.sql
do
    test "$(git ls-tree "$rev" -- "$file" | cut -d' ' -f1)" = 100644
    mkdir -p "$out/$(dirname "$file")"
    git cat-file blob "$rev:$file" > "$out/$file"
done
printf '%s\n' "$rev" > "$out/REVISION"
printf '%s\n' "$out"
