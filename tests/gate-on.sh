#!/usr/bin/env sh
# Runs tests/gate.sh for the checked-out commit on another machine over SSH, for
# when this one is too busy for the gate's time limits:
#
#   sh tests/gate-on.sh <ssh host>
#
# The host needs what the gate needs (rustup, bun, node, npm, rg, luajit, python3,
# WezTerm). The gate runs there in a new temporary directory, with the Rust
# version used here, which rustup adds to the host's toolchains. The log is kept
# in target/ here and the directory is deleted. Settings such as
# ATTENTION_CODEX_SOURCE are not passed on. Exits as the gate did.
set -eu

if [ "$#" -ne 1 ]; then
  printf 'usage: sh tests/gate-on.sh <ssh host>\n' >&2
  exit 2
fi
host=$1
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"

if [ -n "$(git status --porcelain)" ]; then
  printf 'gate-on: commit or remove the changes in this checkout first; the gate runs on a commit\n' >&2
  exit 2
fi
commit=$(git rev-parse HEAD)
rust=$(rustc --version | cut -d ' ' -f 2)
mkdir -p target
log="target/gate-$commit.log"

dir=$(ssh "$host" 'd=$(mktemp -d "${TMPDIR:-/tmp}/attention-gate.XXXXXX") && git init -q "$d" && printf "%s\n" "$d"')
case $dir in
  /*/attention-gate.??????) ;;
  *) printf 'gate-on: %s gave no temporary directory: %s\n' "$host" "$dir" >&2; exit 1 ;;
esac
# shellcheck disable=SC2029 # $dir is meant to expand here
trap 'ssh "$host" "rm -rf \"$dir\""' EXIT
trap 'exit 130' HUP INT TERM

git push -q "$host:$dir" "$commit:refs/heads/gate"
# The gate compares speed with this commit, which no branch need contain.
baseline=$(sed -n 's/^baseline_commit=//p' tests/gate.sh)
if git cat-file -e "$baseline^{commit}" 2>/dev/null; then
  git push -q "$host:$dir" "$baseline:refs/gate/baseline"
fi

# Runs in the host's sh, inside single quotes, so it must not contain one.
remote='
set -eu
cd "$1"
export PATH="$HOME/.cargo/bin:$HOME/.bun/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
load=$(uptime | sed "s/.*load average[s]*: *//; s/[ ,].*//")
printf "gate-on: load %s\n" "$load"
if [ "${load%%.*}" -ge 12 ]; then
  printf "gate-on: this host is too busy; the gate needs a load under about 12\n"
  exit 1
fi
rustup toolchain install "$3" --profile minimal -c clippy -c rustfmt \
  -t aarch64-unknown-linux-gnu --no-self-update
export RUSTUP_TOOLCHAIN="$3"
git checkout -q "$2"
awake=
if command -v caffeinate >/dev/null; then awake="caffeinate -i"; fi
status=0
$awake sh tests/gate.sh </dev/null || status=$?
[ "$(git rev-parse HEAD)" = "$2" ] || { printf "gate-on: the commit changed during the run\n"; exit 1; }
printf "gate-on: gate exited %s; %s\n" "$status" "$(uptime)"
exit "$status"
'
printf 'gate-on: %s on %s, log in %s\n' "$commit" "$host" "$log"
status=0
# No terminal is allocated, so nothing in the gate can wait on /dev/tty.
ssh -T -o ServerAliveInterval=30 "$host" "sh -c '$remote' gate-on '$dir' '$commit' '$rust'" \
  </dev/null >"$log" 2>&1 || status=$?
grep -E '^gate(-on)?:|^test result|FAILED|panicked|^error' "$log" || true
if [ "$status" -ne 0 ]; then tail -n 30 "$log"; fi
exit "$status"
