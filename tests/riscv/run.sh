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
    cargo run --quiet --example riscv-test -- --both "$work/test.elf"
}

shopt -s nullglob
ok=0
failed=0
for suite in rv64ui rv64um; do
    sources=("$upstream/isa/$suite/"*.S)
    case "$suite" in
        rv64ui) expected_count=55 ;;
        rv64um) expected_count=13 ;;
    esac
    if (( ${#sources[@]} != expected_count )); then
        printf '%s: expected %d sources, found %d\n' "$suite" "$expected_count" "${#sources[@]}" >&2
        exit 2
    fi
    for source in "${sources[@]}"; do
        test=${source##*/}
        test=${test%.S}
        if build_and_run "$suite" "$test"; then
            printf 'PASS %s/%s\n' "$suite" "$test"
            (( ++ok ))
        else
            printf 'FAIL %s/%s\n' "$suite" "$test" >&2
            (( ++failed ))
        fi
    done
done
printf 'Passed: %d; failed: %d\n' "$ok" "$failed"
(( failed == 0 ))
