#!/usr/bin/env bash
set -euo pipefail

if (( $# != 1 )); then
    echo "usage: tests/riscv/run.sh /path/to/riscv-tests" >&2
    exit 2
fi

upstream=$(cd -- "$1" && pwd)
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$root"
expected=$(< tests/riscv/upstream-revision)
actual=$(git -C "$upstream" rev-parse --verify HEAD)
if [[ "$actual" != "$expected" ]]; then
    printf 'riscv-tests revision mismatch: expected %s, got %s\n' "$expected" "$actual" >&2
    exit 2
fi
prefix=${RISCV_PREFIX:-riscv64-linux-gnu-}
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

build_and_run() {
    local suite=$1 test=$2
    "${HOST_CC:-cc}" -E -P -x assembler-with-cpp -D__riscv_xlen=64 \
        -Itests/riscv -I"$upstream/isa/macros/scalar" "$upstream/isa/$suite/$test.S" \
        -o "$work/test.s" &&
    "${prefix}as" -march=rv64im_zifencei -mabi=lp64 -mno-relax \
        -o "$work/test.o" "$work/test.s" &&
    "${prefix}ld" --no-relax -T tests/riscv/link.ld -o "$work/test.elf" "$work/test.o" &&
    cargo run --quiet --example riscv-test -- "$work/test.elf"
}

build_and_run rv64ui add
echo "PASS rv64ui/add"
