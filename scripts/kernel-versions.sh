# Sourced by the kernel scripts. Reads kernel/VERSIONS (run from the repo root).
kernel_versions() { awk '!/^[[:space:]]*(#|$)/ {print $1}' kernel/VERSIONS; }
default_kernel() { kernel_versions | tail -1; }
