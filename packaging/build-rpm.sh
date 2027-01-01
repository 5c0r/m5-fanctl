#!/usr/bin/env bash
set -euo pipefail

usage() {
    echo "Usage: $0 [--source-only] [output-directory]" >&2
    exit 2
}

source_only=false
if [[ ${1:-} == --source-only ]]; then
    source_only=true
    shift
fi
if [[ $# -gt 1 || ${1:-} == -* ]]; then
    usage
fi
if (( EUID == 0 )); then
    echo 'Build the RPM as an unprivileged user.' >&2
    exit 1
fi

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
top=${1:-"$root/target/rpm"}
mkdir -p -- "$top/SOURCES"
top=$(cd -- "$top" && pwd -P)
spec="$root/packaging/m5-fanctl.spec"
name_version=$(rpmspec -q --srpm --qf '%{name}-%{version}' "$spec")

work=$(mktemp -d -- "$top/.bundle.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
src="$work/$name_version"
mkdir -p -- "$src/.cargo" "$src/packaging"
# Copy the workspace sources, not the checkout's build products or local config.
cp -a -- "$root/Cargo.toml" "$root/Cargo.lock" "$root/README.md" "$root/src" "$root/desktop" "$src/"
cp -a -- "$root/packaging/"*.{conf,desktop,policy,service,sh,spec,svg} "$src/packaging/"
(
    cd -- "$src"
    cargo vendor --locked --versioned-dirs vendor > .cargo/config.toml
)
archive="$name_version.tar.gz"
tar -C "$work" --sort=name --owner=0 --group=0 --numeric-owner -czf "$work/$archive" "$name_version"
mv -f -- "$work/$archive" "$top/SOURCES/$archive"
rm -rf -- "$work"
trap - EXIT
printf 'Source archive: %s\n' "$top/SOURCES/$archive"

if ! "$source_only"; then
    rpmbuild -ba --define "_topdir $top" "$spec"
fi
