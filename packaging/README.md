# Build the distribution archives

Use a clean Git checkout on x86-64 Linux. Install the [build dependencies](../README.md#source-archive-or-git-checkout),
Python 3.11 or newer, Rust documentation for the active toolchain,
`readelf`, `ldd`, Git and GNU tar. Run the following from the project root.

```sh
cargo fetch --locked
cargo fetch --locked --manifest-path probe/Cargo.toml
scripts/package-source.py
scripts/package-linux.py dist/gpui-kms-0.1.0-experimental.1.tar.gz
(cd dist && sha256sum -c SHA256SUMS)
```

The source packager archives the current commit with normalized timestamps,
permissions and an internal file manifest. The native packager builds all
four programs from that archive offline. It compiles the counter as an
independent application with gpui-kms as its sole direct dependency.
Set `CARGO_TARGET_DIR` to an absolute path to reuse cached builds.

Use `scripts/check-standalone-consumer.sh dist/gpui-kms-0.1.0-experimental.1.tar.gz`
to compile a separate Git consumer locally. It exercises the command line
without opening the seat or taking over a display.

## Dependency notices

The native bundle records the Cargo packages used by each build, including
build tools. The packager copies license files from the crates. For packages
that omit those files, [sources.json](licenses/sources.json) identifies
version-specific notices and their SHA-256 hashes. The notices come from
the corresponding upstream revision or the upstream file attribution and
license in the matching Debian source package. When updating a dependency,
review the license and update any supplemental notice before rebuilding.
