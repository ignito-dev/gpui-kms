#!/usr/bin/env python3
"""Package a trusted gpui-kms source archive as a native bundle on Linux.

Requires Python 3.11+, a populated offline Cargo cache, native Rust with rust-docs,
the platform development libraries, readelf and ldd. Set CARGO_TARGET_DIR to
an absolute target directory to reuse cached release dependencies. Extraction
checks protect the staging directory. As with any Cargo build, only use source
you trust to run build scripts.
"""

import argparse
import gzip
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tomllib
import zlib

ROOT = Path(__file__).resolve().parents[1]
VERSION = "0.1.0-experimental.1"
TARGET = "x86_64-unknown-linux-gnu"
SOURCE = f"gpui-kms-{VERSION}"
BUNDLE = f"{SOURCE}-{TARGET}"
EXAMPLES = ("hello", "seat_smoke")
STANDALONE = "standalone"
PROBE = "gpui-kms-probe"
DOCS = ("README.md", "RUNNING.md", "NOTICE", "LICENSE", "LICENSE-APACHE", "assets/standalone.png")
LOCKED = ("--locked", "--offline")
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"
PINS = {"gpui": "0.3.0", "wgpu": "31.0.1"}
CONSUMER_MANIFEST = f"""[workspace]
resolver = "3"

[package]
name = "{STANDALONE}"
version = "0.0.0"
edition = "2024"
license = "MIT"
publish = false

[dependencies]
gpui-kms = {{ path = "../{SOURCE}", version = "={VERSION}" }}

[profile.release]
lto = "thin"
strip = "debuginfo"
"""
DESKTOP = re.compile(r"lib(wayland|X11|Xext|Xrender|Xrandr|Xi\.|Xcursor|xcb|xkbcommon-x11|"
                     r"EGL|GLX|GL\.|GLES|gtk|gdk|Qt[56]Gui|SDL)", re.I)


def sha256(path):
    with path.open("rb") as data:
        return hashlib.file_digest(data, "sha256").hexdigest()


def run(*args, cwd, env, timeout=None):
    return subprocess.run(args, cwd=cwd, env=env, check=True, text=True,
                          stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          timeout=timeout).stdout.strip()


def extract(archive, work):
    """Accept regular files in one release tree with an exhaustive manifest."""
    seen = set()
    size = 0
    with gzip.open(archive, "rb") as stream, tarfile.open(fileobj=stream, mode="r:") as tar:
        for member in tar:
            path = Path(member.name)
            if (not path.parts or path.parts[0] != SOURCE or ".." in path.parts
                    or path.as_posix() != member.name or not member.name.isprintable()
                    or path in seen or not (member.isdir() or member.isfile())):
                raise ValueError(f"invalid source member: {member.name!r}")
            seen.add(path)
            size += member.size
            if len(seen) > 20000 or size > 256 * 1024**2 or member.size < 0:
                raise ValueError("oversized source archive")
            dest = work / path
            if member.isdir():
                dest.mkdir(parents=True, exist_ok=True)
            else:
                dest.parent.mkdir(parents=True, exist_ok=True)
                with tar.extractfile(member) as data, dest.open("xb") as out:
                    shutil.copyfileobj(data, out)
        # tarfile stops at the end-of-archive marker, before the gzip CRC.
        if stream.read(1024 * 1024).strip(b"\0") or stream.read(1):
            raise ValueError("unexpected data after source archive")
    src = work / SOURCE
    required = (*DOCS, "Cargo.toml", "Cargo.lock", "SHA256SUMS",
                *(f"examples/{name}.rs" for name in (STANDALONE, *EXAMPLES)))
    for name in required:
        if not (src / name).is_file() or not (src / name).stat().st_size:
            raise ValueError(f"missing or empty source file: {name}")
    sums = src / "SHA256SUMS"
    expected = sorted(f"{sha256(p)}  {p.relative_to(src)}"
                      for p in src.rglob("*") if p.is_file() and p != sums)
    if sorted(sums.read_text().splitlines()) != expected:
        raise ValueError("source SHA256SUMS does not match archive contents")
    package = tomllib.loads((src / "Cargo.toml").read_text())["package"]
    if package["name"] != "gpui-kms" or package["version"] != VERSION:
        raise ValueError(f"expected gpui-kms {VERSION}")
    return src


def locked_packages(root):
    # Pruning unused features/dev dependencies also rewrites lockfile edges.
    packages = tomllib.loads((root / "Cargo.lock").read_text())["package"]
    return {(p["name"], p["version"], p.get("source"), p.get("checksum")) for p in packages}


def prepare_consumer(src):
    root = src.parent / "consumer"
    (root / "src").mkdir(parents=True)
    (root / "Cargo.toml").write_text(CONSUMER_MANIFEST)
    shutil.copyfile(src / "examples/standalone.rs", root / "src/main.rs")
    shutil.copyfile(src / "Cargo.lock", root / "Cargo.lock")
    return root


def metadata(root, env, name):
    # Only the disposable consumer may update its seeded lock, offline.
    flags = ("--offline",) if name == STANDALONE else LOCKED
    data = json.loads(run("cargo", "metadata", *flags, "--format-version", "1",
                          "--filter-platform", TARGET, cwd=root, env=env))
    if Path(data["workspace_root"]) != root:
        raise ValueError("unexpected Cargo workspace")
    src = root.parent if name == PROBE else root
    if name == STANDALONE:
        src = root.parent / SOURCE
        if locked_packages(root) - locked_packages(src) != {(STANDALONE, "0.0.0", None, None)}:
            raise ValueError("consumer lock drift from source release")
    for pkg in data["packages"]:
        if pkg["source"] is None:
            if name == PROBE and not Path(pkg["manifest_path"]).resolve().is_relative_to(src):
                raise ValueError(f"external path dependency: {pkg['name']}")
        elif pkg["source"] != REGISTRY:
            raise ValueError(f"unexpected dependency source for {pkg['name']}")
    if name != PROBE:
        local = {(p["name"], p["version"], Path(p["manifest_path"]))
                 for p in data["packages"] if p["source"] is None}
        expected = {
            ("gpui-kms", VERSION, src / "Cargo.toml"),
            ("gpui-kms-mode", VERSION, src / "packages/gpui-kms-mode/Cargo.toml"),
            ("gpui-kms-renderer", VERSION, src / "packages/gpui-kms-renderer/Cargo.toml"),
        }
        if name == STANDALONE:
            expected.add((STANDALONE, "0.0.0", root / "Cargo.toml"))
        if local != expected:
            raise ValueError("unexpected local packages in source release")
    return {p["id"]: p for p in data["packages"]}


def check_graph(built):
    for name, version in PINS.items():
        matches = [(p["version"], p["source"]) for p, _ in built if p["name"] == name]
        if matches != [(version, REGISTRY)]:
            raise ValueError(f"expected exactly one crates.io {name} {version}")
    for pkg, features in built:
        name = pkg["name"]
        if name in ("gpui", "gpui-kms", "wgpu") and set(features) & {
                "test-support", "wayland", "x11", "winit", "gtk", "desktop"}:
            raise ValueError(f"unexpected non-release features for {name}")
        if name == "wayland-sys" and "dlopen" in features:
            continue
        if re.match(r"gpui[-_](platform|kit|base|pre|renderer_wgpu)|wayland|smithay|x11|xcb|winit|gtk", name):
            raise ValueError(f"unexpected desktop or upstream renderer package: {name}")


def build(root, dest, env, name):
    packages = metadata(root, env, name)
    targets = EXAMPLES if name == "gpui-kms" else (name,)
    kind = "example" if name == "gpui-kms" else "bin"
    options = [arg for target in targets for arg in (f"--{kind}", target)]
    messages = run("cargo", "build", "--release", *LOCKED, "-j2", "-p", name, *options,
                   "--message-format=json-render-diagnostics", cwd=root, env=env)
    # compiler-artifact covers fresh cache hits, build scripts and proc macros.
    # Neither Cargo.lock nor the metadata graph alone tells us what was built.
    used = {}
    executables = {}
    for line in messages.splitlines():
        msg = json.loads(line)
        if msg["reason"] != "compiler-artifact":
            continue
        key = msg["package_id"]
        if key not in packages:
            raise ValueError(f"unresolved Cargo artifact: {key}")
        pkg = packages[key]
        features = used.setdefault(key, set())
        features.update(msg["features"])
        if msg["executable"]:
            target = msg["target"]["name"]
            path = Path(msg["executable"])
            if (pkg["name"] != name or target not in targets or target in executables
                    or msg["target"]["kind"] != [kind]
                    or (name == STANDALONE and Path(msg["target"]["src_path"]) != root / "src/main.rs")
                    or path.name != target or path.is_symlink() or not path.is_file()
                    or not os.access(path, os.X_OK)):
                raise ValueError(f"unexpected Cargo executable: {target}")
            executables[target] = path
    if set(executables) != set(targets):
        raise ValueError(f"missing Cargo executables for {name}")
    built = [(packages[key], sorted(features)) for key, features in used.items()]
    if name != PROBE:
        if not {p["id"] for p in packages.values() if p["source"] is None} <= used.keys():
            raise ValueError("missing bundled package in Cargo build")
        check_graph(built)
    for target, path in executables.items():
        shutil.copyfile(path, dest / target)
        (dest / target).chmod(0o755)
    return built


def elf_info(path, env):
    info = run("readelf", "-W", "-h", "-l", "-d", "-V", path, cwd=path.parent, env=env)
    if (not re.search(r"Class:\s+ELF64\b", info)
            or not re.search(r"Machine:\s+Advanced Micro Devices X86-64\b", info)
            or "Requesting program interpreter: /lib64/ld-linux-x86-64.so.2]" not in info):
        raise ValueError(f"{path.name}: expected {TARGET} executable")
    needed = sorted(re.findall(r"\(NEEDED\).*?\[([^\]]+)\]", info))
    if ("libc.so.6" not in needed or any(not re.fullmatch(r"[\w.+-]+", lib) for lib in needed)
            or re.search(r"\((RUNPATH|RPATH)\)", info)):
        raise ValueError(f"{path.name}: invalid ELF dependencies or search path")
    for lib in needed:
        if DESKTOP.match(lib):
            raise ValueError(f"{path.name}: direct desktop dependency: {lib}")
    versions = re.findall(r"Name: GLIBC_([0-9.]+)\b", info)
    if not versions:
        raise ValueError(f"{path.name}: missing glibc version requirements")
    # ldd -r can report unresolved libraries or symbols even on exit status 0.
    deps = subprocess.run(["ldd", "-r", path], cwd=path.parent, env=env, text=True,
                          capture_output=True, check=True)
    if ("not found" in deps.stdout or "undefined symbol" in deps.stdout or deps.stderr
            or any(lib not in deps.stdout for lib in needed)):
        raise ValueError(f"{path.name}: unresolved runtime dependencies\n{deps.stdout}{deps.stderr}")
    return {"sha256": sha256(path), "needed": needed,
            "glibc_required": max(versions, key=lambda v: tuple(map(int, v.split("."))))}


def notice_files(pkg):
    root = Path(pkg["manifest_path"]).parent
    files = {f for f in root.iterdir() if f.is_file() and
             f.name.lower().startswith(("license", "licence", "copying", "copyright",
                                        "unlicense", "notice"))}
    if pkg["license_file"]:
        files.add(root / pkg["license_file"])
    for path in files:
        if (not path.is_file() or path.is_symlink() or not path.stat().st_size
                or not path.resolve().is_relative_to(root.resolve())):
            raise ValueError(f"invalid license file for {pkg['name']}")
    return sorted(files)


def inventory(bundle, builds, rust_docs, src):
    supplements = src / "packaging/licenses"
    sources = json.loads((supplements / "sources.json").read_text())

    notices = [
        "Cargo packages compiled for standalone, the examples and probe, including build tools.",
        "See DEPENDENCIES.json for versions, features and notice paths.",
        "See NOTICE for the modified renderer and GPUI attribution.",
        "System shared libraries are not bundled. See BUILD.json for direct dependencies.",
        "",
    ]
    result = {}
    for group, built in builds.items():
        rows = []
        for pkg, features in sorted(built, key=lambda item: (item[0]["name"], item[0]["version"])):
            label = f"{pkg['name']}-{pkg['version']}"
            license_id = pkg["license"]
            if not license_id and not pkg["license_file"]:
                raise ValueError(f"missing license declaration for {label}")
            files = notice_files(pkg)
            if not files and not pkg["source"] and license_id == "MIT":
                files = [bundle / "LICENSE"]
            row = {"name": pkg["name"], "version": pkg["version"], "features": features,
                   "source": "crates.io" if pkg["source"] else group,
                   "license": license_id or "see license file", "notices": []}
            if not files:
                # Require a version-specific notice for crates that omit license files.
                record = sources.get(label)
                path = supplements / f"{label}.txt"
                if (not record or record["license"] != license_id or not record["source"]
                        or not path.is_file() or sha256(path) != record["sha256"]):
                    raise ValueError(f"missing or mismatched license text for {label}")
                files = [path]
                row["notice_source"] = record["source"]
            for path in files:
                rel = Path("licenses") / label / path.name
                dest = bundle / rel
                dest.parent.mkdir(parents=True, exist_ok=True)
                if dest.exists() and dest.read_bytes() != path.read_bytes():
                    raise ValueError(f"conflicting license text for {label}")
                shutil.copyfile(path, dest)
                row["notices"].append(rel.as_posix())
            rows.append(row)
            notices.append(f"{group}: {label} ({row['license']})  " + ", ".join(row["notices"]))
            if "notice_source" in row:
                notices.append(f"  Notice source: {row['notice_source']}")
        result[group] = rows
    copyright_file = rust_docs / "COPYRIGHT-library.html"
    shutil.copyfile(copyright_file, bundle / "licenses" / copyright_file.name)
    notices.append("\nRust standard library: licenses/COPYRIGHT-library.html")
    (bundle / "THIRD-PARTY-NOTICES.txt").write_text("\n".join(notices) + "\n")
    write_json(bundle / "DEPENDENCIES.json", result)


def write_json(path, data):
    text = json.dumps(data, indent=2, sort_keys=True) + "\n"
    if re.search(r"file://|/(home|tmp|root|Users|private|var/tmp)/", text):
        raise ValueError(f"private path in {path.name}")
    path.write_text(text)


def write_archive(bundle, archive):
    with archive.open("wb") as raw, gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as gz:
        with tarfile.open(fileobj=gz, mode="w") as tar:
            for path in sorted(bundle.rglob("*")):
                if path.is_dir():
                    continue
                if not path.is_file() or path.is_symlink():
                    raise ValueError(f"invalid package file: {path.name}")
                info = tarfile.TarInfo(str(path.relative_to(bundle.parent)))
                info.mode = 0o755 if path.parent == bundle / "bin" else 0o644
                info.size = path.stat().st_size
                with path.open("rb") as f:
                    tar.addfile(info, f)


def remap_paths(env, work):
    # Rust panic locations and file!() strings survive stripping debug symbols.
    # More specific prefixes take precedence when they appear last.
    home = Path.home()
    cargo = Path(env.get("CARGO_HOME", home / ".cargo")).resolve()
    paths = {home: "/build/user", cargo: "/build/cargo", ROOT: "/build/gpui-kms"}
    if not work.is_relative_to(ROOT):
        paths[work] = "/build/source"
    target = Path(env["CARGO_TARGET_DIR"])
    if not target.is_relative_to(ROOT) and not target.is_relative_to(work):
        paths[target] = "/build/target"
    if "CARGO_ENCODED_RUSTFLAGS" in env:
        flags = list(filter(None, env["CARGO_ENCODED_RUSTFLAGS"].split("\x1f")))
    else:
        flags = env.get("RUSTFLAGS", "").split()
    flags.extend(f"--remap-path-prefix={key}={value}" for key, value in paths.items())
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(flags)
    return paths


def package(archive, out, work):
    if archive.name != f"{SOURCE}.tar.gz" or not archive.is_file():
        raise ValueError(f"expected {SOURCE}.tar.gz")
    digest = sha256(archive)
    sidecar = archive.with_suffix(".gz.sha256")
    checksum = f"{digest}  {archive.name}\n"
    if sidecar.exists() and sidecar.read_text() != checksum:
        raise ValueError("source archive checksum mismatch")
    src = extract(archive, work)
    env = dict(os.environ, LC_ALL="C", CARGO_NET_OFFLINE="true")
    env["CARGO_TARGET_DIR"] = str(Path(env.get("CARGO_TARGET_DIR", work / "target")).resolve())
    prefixes = remap_paths(env, work)
    rustc = run("rustc", "-vV", cwd=src, env=env)
    if (platform.system() != "Linux" or platform.machine() != "x86_64"
            or f"host: {TARGET}" not in rustc.splitlines()
            or env.get("CARGO_BUILD_TARGET", TARGET) != TARGET):
        raise ValueError(f"only native {TARGET} is supported")
    sysroot = run("rustc", "--print", "sysroot", cwd=src, env=env)
    rust_docs = Path(sysroot) / "share/doc/rust"
    if not (rust_docs / "COPYRIGHT-library.html").is_file():
        raise ValueError("missing Rust toolchain notices (rust-docs)")
    bundle = work / BUNDLE
    dest = bundle / "bin"
    dest.mkdir(parents=True)
    for name in DOCS:
        (bundle / name).parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(src / name, bundle / name)
    if (src / "packaging/systemd").is_dir():
        shutil.copytree(src / "packaging/systemd", bundle / "packaging/systemd")
    consumer = prepare_consumer(src)
    builds = {
        STANDALONE: build(consumer, dest, env, STANDALONE),
        "examples": build(src, dest, env, "gpui-kms"),
        "probe": build(src / "probe", dest, env, PROBE),
    }
    main_hash = sha256(consumer / "src/main.rs")
    if main_hash != sha256(src / "examples/standalone.rs"):
        raise ValueError("consumer main differs from archived standalone example")
    inventory(bundle, builds, rust_docs, src)
    # Inspect the copies outside Cargo's environment. Never start a panel or
    # invoke any hardware path, including the probe's default inventory mode.
    for key in ("LD_LIBRARY_PATH", "LD_PRELOAD", "LD_AUDIT", "GPUI_KMS_DEVICE", "GPUI_KMS_CONNECTOR"):
        env.pop(key, None)
    for executable in dest.iterdir():
        data = executable.read_bytes()
        if any(os.fsencode(prefix) + b"/" in data for prefix in prefixes):
            raise ValueError(f"local build path in {executable.name}")
    executables = {name: elf_info(dest / name, env) for name in (STANDALONE, *EXAMPLES, PROBE)}
    for name, flag, expected in (("standalone", "--help", "--check"),
                                 ("standalone", "--check", "ok"),
                                 (PROBE, "--help", "Usage: gpui-kms-probe")):
        if expected not in run(dest / name, flag, cwd=bundle, env=env, timeout=30):
            raise ValueError(f"unexpected {name} {flag} output")
    write_json(bundle / "BUILD.json", {
        "version": VERSION, "target": TARGET, "profile": "release",
        "source": {"archive": archive.name, "sha256": digest, "lock_sha256": sha256(src / "Cargo.lock")},
        "standalone_consumer": {
            "main": "examples/standalone.rs", "main_sha256": main_hash,
            "manifest": (consumer / "Cargo.toml").read_text(),
            "lock_sha256": sha256(consumer / "Cargo.lock"),
        },
        "probe_lock_sha256": sha256(src / "probe/Cargo.lock"),
        "rustc": rustc, "cargo": run("cargo", "-V", cwd=src, env=env),
        "build_glibc": os.confstr("CS_GNU_LIBC_VERSION"), "executables": executables,
    })
    binary = work / f"{BUNDLE}.tar.gz"
    write_archive(bundle, binary)
    sums = work / "SHA256SUMS"
    sums.write_text(checksum + f"{sha256(binary)}  {binary.name}\n")
    if sha256(archive) != digest:
        raise ValueError("source archive changed during build")
    if archive.parent != out:
        copy = work / archive.name
        shutil.copyfile(archive, copy)
        copy.replace(out / copy.name)
    for path in (binary, sums):
        path.replace(out / path.name)
        print(out / path.name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("--out-dir", type=Path, default=ROOT / "dist")
    args = parser.parse_args()
    try:
        out = args.out_dir.resolve()
        out.mkdir(parents=True, exist_ok=True)
        # A stable, exclusively created staging path avoids random extraction
        # names in Rust compilation. Never clean a pre-existing build directory.
        work = out / f".{BUNDLE}.build"
        work.mkdir(mode=0o700)
        try:
            package(args.source.resolve(), out, work)
        finally:
            shutil.rmtree(work)
    except (OSError, ValueError, KeyError, EOFError, zlib.error, tarfile.TarError, subprocess.SubprocessError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
