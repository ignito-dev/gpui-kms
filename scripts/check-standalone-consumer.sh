#!/usr/bin/env bash
# Check that the gpui-kms source archive can be consumed as an independent
# Cargo dependency, without path overrides, vendor scripts or repository patches.
#
# Usage: scripts/check-standalone-consumer.sh gpui-kms-0.1.0-experimental.1.tar.gz
#
# The archive is unpacked into a fresh temporary directory outside the
# repository. Its files are imported into a throwaway local Git repository at a
# pinned revision, and a separate consumer package depends on gpui-kms only
# through that git URL and version. The consumer compiles examples/standalone.rs
# as its main binary, then runs only `--help` and `--check` (never the
# fullscreen application). No existing Git repository, seat, display or network
# is used.
#
# CARGO_TARGET_DIR is honored so dependency builds can reuse a warm cache.
# CARGO_BUILD_JOBS (default 2) keeps memory use low.
set -euo pipefail
export LC_ALL=C CARGO_NET_OFFLINE=true GIT_ALLOW_PROTOCOL=file
unset GPUI_KMS_DEVICE GPUI_KMS_CONNECTOR
# A caller's Git environment must not redirect the temporary import.
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES

readonly VERSION=0.1.0-experimental.1
readonly NAME=gpui-kms-$VERSION
readonly GPUI_VERSION=0.3.0
readonly WGPU_VERSION=31.0.1
readonly CONSUMER=gpui-kms-standalone-consumer

usage() {
    sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//'
}

fail() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

if (( $# == 1 )) && [[ $1 == --help || $1 == -h ]]; then
    usage
    exit 0
fi
if (( $# != 1 )); then
    usage >&2
    exit 2
fi
archive=$1
[[ -f $archive ]] || fail "not a file: $archive"

tmp=$(mktemp -d "${TMPDIR:-/tmp}/gpui-kms-consumer.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

# --- unpack -----------------------------------------------------------------
# Refuse absolute paths, parent traversal and entries outside the one expected
# top-level directory before extracting anything.
while IFS= read -r entry; do
    case $entry in
        "$NAME" | "$NAME"/*) ;;
        *) fail "archive entry outside $NAME/: $entry" ;;
    esac
    case "/$entry/" in
        */../*) fail "archive entry contains '..': $entry" ;;
    esac
done < <(tar -tzf "$archive")

mkdir "$tmp/unpack"
tar -xzf "$archive" -C "$tmp/unpack" --no-same-owner --no-same-permissions
src=$tmp/unpack/$NAME
[[ -d $src ]] || fail "archive did not contain $NAME/"

for required in Cargo.toml Cargo.lock packages/gpui-kms-mode/Cargo.toml \
    packages/gpui-kms-renderer/Cargo.toml examples/standalone.rs; do
    [[ -f $src/$required ]] || fail "archive is missing $required"
done

# --- version and internal graph --------------------------------------------
python3 - "$src" "$VERSION" <<'PY'
from pathlib import Path
import sys
import tomllib

root = Path(sys.argv[1]).resolve()
version = sys.argv[2]

def manifest(path):
    with (root / path / "Cargo.toml").open("rb") as file:
        return tomllib.load(file)

package = manifest("")
assert package["package"]["name"] == "gpui-kms", package["package"]["name"]
assert package["package"]["version"] == version, package["package"]["version"]
assert "patch" not in package and "replace" not in package

dependencies = package["dependencies"]
path_dependencies = {}
for name, dep in dependencies.items():
    if isinstance(dep, dict) and "path" in dep:
        target = (root / dep["path"]).resolve()
        assert target.is_relative_to(root), f"{name} path escapes the archive: {target}"
        assert (target / "Cargo.toml").is_file(), target
        path_dependencies[target.relative_to(root).as_posix()] = (name, dep)

for expected in ("packages/gpui-kms-mode", "packages/gpui-kms-renderer"):
    assert expected in path_dependencies, f"missing internal path dependency {expected}"

for relative in ("packages/gpui-kms-mode", "packages/gpui-kms-renderer"):
    entry = manifest(relative)
    assert entry["package"]["name"], f"{relative} has no package name"
    assert entry["package"]["version"], f"{relative} has no package version"

print(f"archive manifests: gpui-kms {version} with internal mode and renderer packages")
PY

# Cargo must accept the extracted workspace and its lock without fetching.
(
    cd "$src"
    cargo metadata --locked --offline --no-deps --format-version 1 >/dev/null
)

# --- temporary local Git import --------------------------------------------
repo=$tmp/repo
mkdir "$repo"
cp -a "$src/." "$repo/"
git -C "$repo" init -q
git -C "$repo" config user.name "gpui-kms consumer check"
git -C "$repo" config user.email "consumer-check@invalid"
git -C "$repo" add -f -A
git -C "$repo" -c commit.gpgsign=false commit -q --no-verify -m "source archive $VERSION"
rev=$(git -C "$repo" rev-parse HEAD)
[[ $rev =~ ^[0-9a-f]{40}$ ]] || fail "could not pin the temporary Git revision"

# --- independent consumer ---------------------------------------------------
consumer=$tmp/consumer
mkdir -p "$consumer/src"
cat >"$consumer/Cargo.toml" <<EOF
[package]
name = "$CONSUMER"
version = "0.0.0"
edition = "2024"
publish = false

[dependencies]
gpui-kms = { git = "file://$repo", version = "=$VERSION", rev = "$rev" }
EOF
cp "$src/examples/standalone.rs" "$consumer/src/main.rs"
cmp -s "$src/examples/standalone.rs" "$consumer/src/main.rs" ||
    fail "consumer main is not the archived standalone example"

python3 - "$consumer/Cargo.toml" <<'PY'
import sys
import tomllib

with open(sys.argv[1], "rb") as file:
    manifest = tomllib.load(file)
deps = manifest["dependencies"]
assert list(deps) == ["gpui-kms"], deps
dep = deps["gpui-kms"]
assert dep.get("path") is None, "consumer must not use a path override"
assert "git" in dep and "rev" in dep, dep
assert dep.get("version", "").startswith("="), dep
assert "patch" not in manifest and "replace" not in manifest
PY

export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$tmp/target}
[[ $CARGO_TARGET_DIR == /* ]] || CARGO_TARGET_DIR=$PWD/$CARGO_TARGET_DIR
jobs=${CARGO_BUILD_JOBS:-2}

# Cargo cannot clone even file:// in offline mode. Fetch a dependency-free
# child commit so Git also transfers its parent (the unmodified archive).
# Only this throwaway probe runs with offline mode disabled. No registry or
# archive dependency is reachable from the probe, even on a cold cache.
git -C "$repo" rm -qr -- .
mkdir "$repo/src"
touch "$repo/src/lib.rs"
cat >"$repo/Cargo.toml" <<'EOF'
[package]
name = "local-probe"
version = "0.0.0"
edition = "2024"
EOF
git -C "$repo" add -f Cargo.toml src/lib.rs
git -C "$repo" -c commit.gpgsign=false commit -q --no-verify -m "local fetch probe"
mkdir -p "$tmp/probe/src"
touch "$tmp/probe/src/lib.rs"
cat >"$tmp/probe/Cargo.toml" <<EOF
[package]
name = "fetch-probe"
version = "0.0.0"
edition = "2024"

[dependencies]
local-probe = { git = "file://$repo" }
EOF
(
    cd "$tmp/probe"
    CARGO_NET_OFFLINE=false CARGO_NET_GIT_FETCH_WITH_CLI=true cargo fetch
)
(
    cd "$consumer"
    cargo generate-lockfile --offline
)

# Verify the full source IDs independently of cargo tree's abbreviated display.
python3 - "$consumer/Cargo.lock" "$repo" "$rev" <<'PY'
import sys
import tomllib

lock, repo, rev = sys.argv[1:]
with open(lock, "rb") as file:
    packages = tomllib.load(file)["package"]
expected = f"git+file://{repo}?rev={rev}#{rev}"
git_packages = {
    p["name"]: p.get("source")
    for p in packages
    if (p.get("source") or "").startswith("git+file://")
}
for name, source in git_packages.items():
    if source != expected:
        sys.exit(f"unexpected {name} source: {source}")
for required in ("gpui-kms", "gpui-kms-mode"):
    if required not in git_packages:
        sys.exit(f"missing git package {required}: {sorted(git_packages)}")
if len(git_packages) != 3:
    sys.exit(f"expected three internal git packages, found {sorted(git_packages)}")
PY

# --- dependency policy -----------------------------------------------------
tree=$(
    cd "$consumer"
    cargo tree --locked --offline --edges normal,build --prefix none --format '{p}|{f}' |
        sed 's/ (\*)$//' | sort -u
)
printf '%s\n' "$tree" | grep -E '^(gpui|wgpu|gpui-kms) '

one_package() { # package expected-version
    local name=$1 expected=$2 lines line package
    mapfile -t lines < <(printf '%s\n' "$tree" | grep -E "^$name v" || true)
    if (( ${#lines[@]} != 1 )); then
        fail "expected exactly one $name package, found ${#lines[@]}"
    fi
    line=${lines[0]}
    package=${line%%|*}
    if [[ ${package%% (*} != "$name v$expected" ]]; then
        fail "expected $name v$expected, found ${line%%|*}"
    fi
    printf '%s\n' "${line#*|}"
}

gpui_features=$(one_package gpui "$GPUI_VERSION")
one_package wgpu "$WGPU_VERSION" >/dev/null
kms_features=$(one_package gpui-kms "$VERSION")

for features in "$gpui_features" "$kms_features"; do
    if [[ ,$features, == *,test-support,* ]]; then
        fail "test-support feature is enabled: $features"
    fi
done
if printf '%s\n' "$tree" | grep -E '\|([^,]*,)?test-support(,|$)'; then
    fail "test-support feature is enabled somewhere in the consumer graph"
fi
for feature in wayland x11 winit gtk desktop; do
    if [[ ,$gpui_features, == *,$feature,* ]]; then
        fail "desktop feature '$feature' is enabled for gpui: $gpui_features"
    fi
done

# wayland-sys is allowed only as wgpu-hal's dlopen shim; no desktop stack.
if printf '%s\n' "$tree" |
    grep -E '^(gpui[-_](platform|kit|base|pre)|wayland|smithay|x11|xcb|winit|gtk)' |
    grep -Ev '^wayland-sys [^|]+\|([^,]+,)*dlopen(,|$)'; then
    fail "unexpected desktop dependency in the consumer graph"
fi

(
    cd "$consumer"
    cargo build --locked --offline --jobs "$jobs"
)

binary=$CARGO_TARGET_DIR/debug/$CONSUMER
[[ -x $binary ]] || fail "consumer binary was not built: $binary"
libs=$(readelf -d "$binary" | grep NEEDED)
if grep -Ei 'lib(wayland|X11|xcb|EGL|GLX|gtk)' <<<"$libs"; then
    fail "consumer binary links a desktop library"
fi

# --- harmless runtime check -------------------------------------------------
# --check validates arguments and the paired output pin; it never opens a seat.
"$binary" --help >/dev/null
"$binary" --check
GPUI_KMS_DEVICE=/dev/dri/card1 GPUI_KMS_CONNECTOR=DP-1 "$binary" --check

reject_pin() {
    local output status
    if output=$(env "$@" "$binary" --check 2>&1); then
        fail "accepted invalid output pin: $*"
    else
        status=$?
    fi
    [[ $status == 1 && $output == "standalone: GPUI_KMS_"* ]] ||
        fail "unexpected failure for $* ($status): $output"
    printf 'refused %s: %s\n' "$*" "$output"
}
reject_pin GPUI_KMS_DEVICE=/dev/dri/card1
reject_pin GPUI_KMS_CONNECTOR=DP-1
reject_pin GPUI_KMS_DEVICE=/dev/dri/card01 GPUI_KMS_CONNECTOR=DP-1
reject_pin GPUI_KMS_DEVICE=/dev/dri/card1 GPUI_KMS_CONNECTOR=DP-01

echo "standalone consumer check passed: $NAME"
