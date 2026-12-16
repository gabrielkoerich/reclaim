#!/bin/sh
# Cleans fake caches in a throwaway home on Linux and checks they land in the freedesktop Trash
# usage: tests/e2e-linux.sh path/to/reclaim
set -eu

bin=$(realpath "$1")
root=$(mktemp -d)
export HOME="$root/home"
unset XDG_DATA_HOME XDG_CONFIG_HOME DISPLAY WAYLAND_DISPLAY XDG_CURRENT_DESKTOP
export NO_COLOR=1
trash="$HOME/.local/share/Trash"
out="$root/out"
mkdir -p "$HOME" "$out"
cd "$HOME"

fail() {
    echo "FAIL: $*"
    exit 1
}

has() {
    grep -qF -- "$2" "$out/$1" || {
        cat "$out/$1"
        fail "$1 does not say: $2"
    }
}

fake() {
    mkdir -p "$(dirname "$1")"
    head -c "$2" /dev/zero >"$1"
}

fake "$HOME/.cache/puppeteer/chrome/linux-1/chrome" 2097152
fake "$HOME/.cache/opencode/models/blob" 1048576
fake "$HOME/.cache/node-gyp/22.0.0/include/node.h" 65536
fake "$HOME/go/pkg/mod/example.com/lib@v1.0.0/go.mod" 4096
fake "$HOME/Documents/notes.txt" 4096
for n in $(seq 1 60); do
    fake "$HOME/.claude/projects/app/old-$n.jsonl" 4096
    touch -d '40 days ago' "$HOME/.claude/projects/app/old-$n.jsonl"
done
fake "$HOME/.claude/projects/app/new.jsonl" 4096
# Go makes its module folders read-only, emptying the Trash must still delete them
chmod 0444 "$HOME/go/pkg/mod/example.com/lib@v1.0.0/go.mod"
chmod 0555 "$HOME/go/pkg/mod/example.com/lib@v1.0.0" "$HOME/go/pkg/mod/example.com"

mkdir -p "$HOME/.config/reclaim"
cat >"$HOME/.config/reclaim/steps.toml" <<'TOML'
[[step]]
name = "go-mod"
os = "linux"
paths = ["~/go/pkg/mod"]

[[step]]
name = "mac-thing"
os = "macos"
paths = ["~/.cache/node-gyp"]
TOML

echo "== --list hides the steps of macOS"
"$bin" --list >"$out/list"
has list puppeteer
has list go-mod
if grep -qE 'xcode-derived-data|library-caches|mac-thing' "$out/list"; then
    fail "--list shows a macOS step"
fi

echo "== naming a macOS step is an error"
if "$bin" -n xcode 2>"$out/xcode"; then
    fail "xcode ran on Linux"
fi
has xcode "xcode runs only on macOS"

echo "== a dry run changes nothing"
"$bin" -n puppeteer opencode-cache node-gyp go-mod claude-sessions >"$out/dry"
has dry "would"
[ -d "$HOME/.cache/puppeteer" ] || fail "the dry run moved puppeteer"
[ ! -e "$trash" ] || fail "the dry run made the Trash"

echo "== --yes moves the default steps to the Trash"
"$bin" --yes puppeteer opencode-cache node-gyp go-mod >"$out/yes" 2>&1
cat "$out/yes"
for name in puppeteer opencode node-gyp mod; do
    [ -e "$trash/files/$name" ] || fail "$name is not in $trash/files"
    [ -f "$trash/info/$name.trashinfo" ] || fail "$name has no info file"
done
[ ! -e "$HOME/.cache/puppeteer" ] || fail "puppeteer is still in place"
grep -q '^Path=.*/.cache/puppeteer$' "$trash/info/puppeteer.trashinfo" || fail "the info file has no path"
grep -q '^DeletionDate=' "$trash/info/puppeteer.trashinfo" || fail "the info file has no date"
has yes "Cleaned"
has yes "In the Trash"
has yes "The Trash in ~/.local/share/Trash holds"
has yes "No desktop runs here, so nothing empties the Trash on its own"
has yes "Not cleaned"

echo "== an always-ask step takes a typed answer from a pipe"
printf '1\n' | RECLAIM_TTY=/dev/stdin "$bin" claude-sessions >"$out/typed" 2>&1
cat "$out/typed"
ls "$trash/files" | grep -q '^reclaim claude-sessions ' || fail "the 60 sessions are not one folder in the Trash"
[ -e "$HOME/.claude/projects/app/new.jsonl" ] || fail "a new session went"
[ ! -e "$HOME/.claude/projects/app/old-1.jsonl" ] || fail "an old session stayed"
[ "$(wc -l <"$HOME/.local/state/reclaim/trashed.log")" -eq 64 ] || fail "the log does not list 64 paths"

echo "== du lists the home folder"
"$bin" du "$HOME" >"$out/du"
has du ".local/"
has du "free space:"

echo "== --empty-trash empties it after a yes"
printf 'y\n' | RECLAIM_TTY=/dev/stdin "$bin" --empty-trash puppeteer >"$out/empty" 2>&1
cat "$out/empty"
has empty "empty the Trash for good, all 5 items in it"
has empty "Emptied from the Trash"
has empty "holds 0B now. It was emptied, so the space is back."
[ -z "$(ls -A "$trash/files")" ] || fail "$trash/files is not empty"
[ -z "$(ls -A "$trash/info")" ] || fail "$trash/info is not empty"
[ -f "$HOME/Documents/notes.txt" ] || fail "Documents lost a file"

echo "== a no keeps the Trash"
fake "$HOME/.cache/puppeteer/again" 4096
"$bin" --yes puppeteer >/dev/null 2>&1
printf 'n\n' | RECLAIM_TTY=/dev/stdin "$bin" --empty-trash puppeteer >"$out/keep" 2>&1
has keep "In the Trash"
[ -e "$trash/files/puppeteer" ] || fail "a no emptied the Trash"

echo "PASS"
