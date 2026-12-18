# Create a source archive

To build the examples, follow the [Linux build instructions](../README.md#build-from-source).

To package a release, run these commands from a clean Git checkout with
Python 3.11 or newer.

```sh
scripts/package-source.py
(cd dist && sha256sum -c gpui-kms-0.1.0-experimental.tar.gz.sha256)
```

Distribute the source archive and its matching `.sha256` file together.
The archive contains the tracked files from the current commit and a
`SHA256SUMS` manifest. Timestamps and permissions are normalized so the
same commit produces the same archive.
