#!/bin/sh
# Build the Linux binary against glibc 2.17 with zig, then run it on an old
# and two current distros.
#
# Built against the runner's own glibc (2.39 on ubuntu-24.04), the binary
# needed glibc 2.34 to start at all, and below 2.39 (Debian 12, Ubuntu 22.04)
# every run printed "weak version `GLIBC_2.39' not found" first.
#
# Usage: sh scripts/linux-glibc.sh [--release]
set -eu

target=x86_64-unknown-linux-gnu
profile=debug
if [ "${1:-}" = --release ]; then
    profile=release
fi

python3 -m pip install --quiet cargo-zigbuild==0.24.1 ziglang==0.16.0
# shellcheck disable=SC2086 # an empty $1 must expand to nothing
cargo zigbuild ${1:-} --target "$target.2.17" --bin sessionwiki
bin="$PWD/target/$target/$profile/sessionwiki"

# centos:7 has glibc 2.17; ubuntu:22.04 and debian:bookworm printed the warning.
for image in centos:7 ubuntu:22.04 debian:bookworm; do
    out=$(docker run --rm -v "$bin:/usr/local/bin/sessionwiki:ro" \
        -e FIXTURE='{"type":"user","message":{"content":"glibc floor check"}}' \
        "$image" sh -c '
            set -e
            sessionwiki --version
            mkdir -p /h/.claude/projects/p
            printf "%s\n" "$FIXTURE" > /h/.claude/projects/p/s.jsonl
            export HOME=/h SESSIONWIKI_DATA=/d
            sessionwiki sync
            sessionwiki search "floor check"
        ' 2>&1) || {
        echo "$out"
        echo "::error::sessionwiki failed on $image"
        exit 1
    }
    if echo "$out" | grep -q GLIBC; then
        echo "$out"
        echo "::error::the loader complained on $image"
        exit 1
    fi
    if ! echo "$out" | grep -q "glibc floor check"; then
        echo "$out"
        echo "::error::search found nothing on $image"
        exit 1
    fi
    echo "ok: $image"
done
