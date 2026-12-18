#!/usr/bin/env python3
"""Create a deterministic source archive from the current Git commit."""

import argparse
import gzip
import hashlib
import io
from pathlib import Path
import subprocess
import tarfile
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]


def git(*args):
    return subprocess.check_output(["git", *args], cwd=ROOT)


def package(out):
    revision = git("rev-parse", "HEAD").decode().strip()
    if git("status", "--porcelain", "--untracked-files=normal"):
        raise SystemExit("Commit changes before packaging the source tree.")
    files = {}
    with tarfile.open(fileobj=io.BytesIO(git("archive", "--format=tar", revision))) as tree:
        for member in tree:
            if member.isdir():
                continue
            if not member.isfile() or not member.name.isprintable():
                raise SystemExit(f"Unsupported source entry {member.name!r}")
            files[member.name] = (tree.extractfile(member).read(), member.mode & 0o111)
    version = tomllib.loads(files["Cargo.toml"][0].decode())["package"]["version"]
    prefix = f"gpui-kms-{version}"
    if "SHA256SUMS" in files:
        raise SystemExit("SHA256SUMS is reserved for the archive manifest.")
    sums = "".join(f"{hashlib.sha256(data).hexdigest()}  {name}\n"
                   for name, (data, _) in sorted(files.items()))
    files["SHA256SUMS"] = (sums.encode(), False)
    out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=out) as tmp:
        archive = Path(tmp) / f"{prefix}.tar.gz"
        with (archive.open("wb") as raw,
              gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as gz,
              tarfile.open(fileobj=gz, mode="w", format=tarfile.USTAR_FORMAT) as tar):
            for name, (data, executable) in sorted(files.items()):
                entry = tarfile.TarInfo(f"{prefix}/{name}")
                entry.mode = 0o755 if executable else 0o644
                entry.size = len(data)
                tar.addfile(entry, io.BytesIO(data))
        checksum = archive.with_suffix(".gz.sha256")
        checksum.write_text(f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {archive.name}\n")
        for file in (archive, checksum):
            print(file.replace(out / file.name))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out-dir", type=Path, default=ROOT / "dist")
    package(parser.parse_args().out_dir.resolve())
