#!/usr/bin/env sh
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
destination="$root/libexec/attention-rs"
temporary="$root/libexec/.attention-rs.$$"

cleanup() {
  rm -f -- "$temporary" "$temporary.version"
}
trap cleanup EXIT
# A signal ends the install. A trap that only cleaned up would let it go on.
trap 'exit 1' HUP INT TERM

mkdir -p -- "$root/libexec"
cd "$root"
# The build script records the commit; touching it makes cargo run it again
# even when no source file changed since the last build.
touch -- "$root/build.rs"
# CARGO_TARGET_DIR or build.target-dir would move the build elsewhere, so the
# target directory is pinned. The copy takes the path cargo reports for the
# binary it just built rather than a fixed one, which could be stale.
built=$(sh "$root/scripts/build-attention.sh" "$root" "$root/target") || {
  printf 'install-cli.sh: nothing was installed\n' >&2
  exit 1
}
cp -- "$built" "$temporary"
chmod 755 "$temporary"
version=$("$temporary" --version) || {
  printf 'install-cli.sh: the built command cannot say its version; nothing was installed\n' >&2
  exit 1
}
# The plugin reads the command's version from the file beside it when it loads.
# The old file goes before the old command does, and the new one comes after
# the new command, so an install that stops in between leaves a command with no
# version file, never a file that names a version that is not there.
printf '%s\n' "$version" > "$temporary.version"
rm -f -- "$destination.version"
mv -f -- "$temporary" "$destination"
mv -f -- "$temporary.version" "$destination.version"
trap - EXIT HUP INT TERM
printf 'installed %s\n' "$version"
