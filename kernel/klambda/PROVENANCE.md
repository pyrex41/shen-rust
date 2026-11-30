# Kernel provenance

`kernel/klambda/<version>/` and `kernel/tests/<version>/` hold the releases
listed in `kernel/VERSIONS`, byte-identical to their archives
(`scripts/sync-kernel.sh --check`). `compiler.kl` in each directory is a
pre-existing local Shen-CL backend retained as an explicit port extra; it is
part of no archive and is not in the Rust boot list.

## ShenOSKernel 43.7 (community `shen-sources`) — default

- Release `shen-43.7` of upstream `Shen-Language/shen-sources`, commit
  `7b1d1305a4acab575cffda344c6048b14b0e37c7`, tag object
  `4112f674b3d22a962324564b512bfcc2f9ee90ae`.
- Archive: `ShenOSKernel-43.7.tar.gz`, from
  https://github.com/Shen-Language/shen-sources/releases/download/shen-43.7/ShenOSKernel-43.7.tar.gz
- Archive SHA-256: `55911dd95b719aa0eaeff8fbd926fcbbb9cfafab04dc01f6e283750b9461e487`
- Against 43.4, ignoring variable renaming: 34 defuns added, 1 removed
  (`shen.x.namespaces.import-name`), 17 changed (dictionary bucket rule via
  the new `shen.dict-index`, namespace export/import/shadow, one-pass
  `let` / `do` macros, list patterns in custom patterns, stlib exports,
  `read-data` / `eval-data`, `*version*`).

## ShenOSKernel 43.4 (community `shen-sources`)

The release `.kl` files in `43.4/` are ShenOSKernel 43.4, the
`shen-43.4` release of upstream `Shen-Language/shen-sources` (commit
`f34b307b490880eedcfe1f5e5d3cc24ca3d2602e`, tag object
`40fd335893cf7caf4c3a285e122ea0de06696430`).

- Archive: `ShenOSKernel-43.4.tar.gz`, from
  https://github.com/Shen-Language/shen-sources/releases/download/shen-43.4/ShenOSKernel-43.4.tar.gz
- Archive SHA-256: `15e7972e6bf0cd65d37c2eba85750b8839d2dbadda41027eae0c88e5017a2756`
- Previous import: `ShenOSKernel-43.2.tar.gz`, SHA-256
  `23c71508f0de24785e1f127ea4fab440081904d81c463090bc642ee840417f32`
- Changes: 17 files (defuns 1117 -> 1126); `stlib.kl` is regenerated with the
  kernel. `(version)` is `"43.4"`, set by `shen.initialise` in `init.kl`.

## Previous import: ShenOSKernel 43.2 (community `shen-sources`)

The 22 release `.kl` files in this directory are ShenOSKernel 43.2, the
`shen-43.2` release of upstream `Shen-Language/shen-sources` (commit
`e6947f507ebc`, tag object `7b7563e5`). `compiler.kl` is a pre-existing local
Shen-CL backend retained as an explicit port extra; it is not part of the 43.2
archive and is not in the Rust boot list.

- Archive: `ShenOSKernel-43.2.tar.gz`, from
  https://github.com/Shen-Language/shen-sources/releases/download/shen-43.2/ShenOSKernel-43.2.tar.gz
- Archive SHA-256: `23c71508f0de24785e1f127ea4fab440081904d81c463090bc642ee840417f32`
- Previous import: `ShenOSKernel-43.1-ec16a9f.tar.gz`, SHA-256
  `060066a8f84d9a2f7d41cb3b37b986a8d4653279752b739b5063cd648d9baacd`
- Changes against that import: `init.kl` (`*version*` is `"43.2"`) and
  `extension-type-annotations.kl` (renumbered generated variable names).
- `(version)` is `"43.2"`, set by `shen.initialise` in `init.kl`.

## Previous import: ShenOSKernel 43.1 at `ec16a9f` (community `shen-sources`)

The 23 release files in this directory are ShenOSKernel 43.1 as built at
upstream `Shen-Language/shen-sources` master `ec16a9f`: the 43.1 release plus
the type checker's deref-once change (shen-sources#117), which adds the
`shen.by-hypothesis-h` and `shen.search-user-datatypes-h` predicates.
`compiler.kl` is a pre-existing local Shen-CL backend retained as an explicit
port extra; it is not part of the 43.1 archive and is not in the Rust boot
list.

- Upstream commit: `ec16a9f` (merge of shen-sources#117), on top of tag
  `shen-43.1` (`715824a52b55e9c81a9501df8548ff3edd8411f5`)
- Archive: `ShenOSKernel-43.1-ec16a9f.tar.gz`, unmodified upstream sources
  built with the repo's `make klambda`/`make release`, from
  https://github.com/pyrex41/shen-sources/releases/tag/upstream-ec16a9f
- Archive SHA-256: `060066a8f84d9a2f7d41cb3b37b986a8d4653279752b739b5063cd648d9baacd`
- Previous import: the `shen-43.1` release archive, SHA-256
  `900eedef44f440af78f9395ed06e689ce1604546fc309f5bc7c8bc84cc651920`
- `(version)` is `"43.1"`, set by `shen.initialise` in `init.kl`.

The 43.1 port contract exposes the public character stream functions
`char-stream?`, `read-unit-string`, and `write-string`. The Rust host keeps
its byte stream behavior and supplies the callable metadata required by the
kernel; character-stream operations report unsupported behavior where the
host has no character stream.

The kernel's normal initialization remains explicit: the official 23 KL files
are loaded, then `shen.initialise`, primitive metadata, AOT functions, native
overrides, extension initializers, and `stlib.initialise` are run by the Rust
boot path.
