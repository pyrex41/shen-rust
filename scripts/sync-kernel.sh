#!/bin/bash
# Vendor (or verify) the kernels listed in kernel/VERSIONS.
#
#   scripts/sync-kernel.sh [--check] [version ...]
#
# Downloads each release archive, refuses it unless its SHA-256 matches the
# list, then replaces kernel/klambda/<version>/ and kernel/tests/<version>/.
# With --check nothing is written: the vendored files are compared with the
# verified archive. compiler.kl is a port extra, not part of any archive; it
# is kept (and copied from the default kernel into a new version directory).
set -euo pipefail

cd "$(dirname "$0")/.."
. scripts/kernel-versions.sh

check=0
if [ "${1:-}" = "--check" ]; then check=1; shift; fi
versions=("$@")
[ ${#versions[@]} -gt 0 ] || versions=($(kernel_versions))

work=$(mktemp -d -t shen-kernel-XXXXXX)
trap 'rm -rf "$work"' EXIT
status=0

for v in "${versions[@]}"; do
    sha=$(awk -v v="$v" '$1 == v {print $3}' kernel/VERSIONS)
    if [ -z "$sha" ]; then
        echo "sync-kernel: $v is not listed in kernel/VERSIONS ($(kernel_versions | tr '\n' ' '))" >&2
        exit 1
    fi
    name="ShenOSKernel-$v"
    curl -fsSL -o "$work/$name.tar.gz" \
        "https://github.com/Shen-Language/shen-sources/releases/download/shen-$v/$name.tar.gz"
    echo "$sha  $work/$name.tar.gz" | shasum -a 256 -c - >/dev/null || {
        echo "sync-kernel: $name.tar.gz does not match the SHA-256 in kernel/VERSIONS" >&2
        exit 1
    }
    mkdir "$work/$v"
    tar -xzf "$work/$name.tar.gz" -C "$work/$v"
    src="$work/$v/$name"
    if [ -e "$src/klambda/compiler.kl" ]; then
        echo "sync-kernel: upstream compiler.kl conflicts with the port fixture for $v" >&2
        exit 1
    fi
    if [ $check -eq 1 ]; then
        diff -r -x compiler.kl "$src/klambda" "kernel/klambda/$v" || status=1
        diff -r "$src/tests" "kernel/tests/$v" || status=1
    else
        mkdir -p "kernel/klambda/$v"
        find "kernel/klambda/$v" -name '*.kl' ! -name compiler.kl -delete
        cp "$src"/klambda/*.kl "kernel/klambda/$v/"
        if [ ! -f "kernel/klambda/$v/compiler.kl" ]; then
            cp "kernel/klambda/$(default_kernel)/compiler.kl" "kernel/klambda/$v/" 2>/dev/null \
                || cp "$(ls kernel/klambda/*/compiler.kl | tail -1)" "kernel/klambda/$v/"
        fi
        rm -rf "kernel/tests/$v"
        cp -R "$src/tests" "kernel/tests/$v"
    fi
    echo "sync-kernel: $v $([ $check -eq 1 ] && echo checked || echo vendored)"
done
exit $status
