#!/bin/sh
# Cleans fake caches in a throwaway home on Linux and checks they land in the freedesktop Trash
# usage: tests/e2e-linux.sh path/to/reclaim, a debug build as only that reads RECLAIM_TTY
# With sudo it also mounts a tmpfs inside a cache and inside the Trash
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

echo "== a relative XDG_CONFIG_HOME still reads ~/.config"
XDG_CONFIG_HOME=relative "$bin" --list >"$out/relative-config"
has relative-config go-mod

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

echo "== the Linux steps follow XDG_CACHE_HOME"
xc="$HOME/.xc"
fake "$xc/thumbnails/normal/a.png" 65536
fake "$HOME/.cache/thumbnails/normal/b.png" 65536
fake "$xc/ms-playwright/chromium-1/chrome" 1048576
fake "$xc/yarn/v6/pkg/index.js" 4096
fake "$xc/mozilla/firefox/abc.default/cache2/entries/1" 65536
fake "$HOME/.mozilla/firefox/abc.default/places.sqlite" 4096
XDG_CACHE_HOME="$xc" "$bin" --list >"$out/linux-list"
for name in dev-caches firefox-cache chrome-cache thumbnails; do
    has linux-list "$name"
done
XDG_CACHE_HOME="$xc" "$bin" --yes thumbnails >"$out/thumbnails" 2>&1
[ -e "$trash/files/thumbnails" ] || fail "thumbnails under XDG_CACHE_HOME did not go"
[ -e "$HOME/.cache/thumbnails/normal/b.png" ] || fail "~/.cache/thumbnails went with XDG_CACHE_HOME set"
XDG_CACHE_HOME=relative "$bin" -n thumbnails >"$out/relative-xdg" 2>&1
has relative-xdg ".cache/thumbnails"

echo "== a wrong answer, then the end of the pipe, takes nothing"
printf 'nine\n' | XDG_CACHE_HOME="$xc" RECLAIM_TTY=/dev/stdin timeout 30 "$bin" dev-caches >"$out/wrong" 2>&1 ||
    fail "a wrong answer then EOF did not end, status $?"
has wrong "not a number"
[ -e "$xc/ms-playwright" ] || fail "a wrong answer took dev-caches"

echo "== the browser and tool caches go, the profiles stay"
printf 'all\n' | XDG_CACHE_HOME="$xc" RECLAIM_TTY=/dev/stdin "$bin" dev-caches firefox-cache >"$out/browsers" 2>&1
cat "$out/browsers"
[ -e "$trash/files/ms-playwright" ] || fail "ms-playwright did not go"
[ -e "$trash/files/yarn" ] || fail "yarn did not go"
[ -e "$trash/files/firefox" ] || fail "the Firefox cache did not go"
[ -f "$HOME/.mozilla/firefox/abc.default/places.sqlite" ] || fail "the Firefox profile went"

echo "== a translated user dir and the Trash stay"
mkdir -p "$HOME/Documentos/rascunho" "$HOME/.config"
echo 'XDG_DOCUMENTS_DIR="$HOME/Documentos"' >"$HOME/.config/user-dirs.dirs"
"$bin" --list >"$out/user-dirs"
has user-dirs "~/Documentos  from user-dirs.dirs"
has user-dirs "~/.local/share/Trash  only --empty-trash empties it"
"$bin" why "$HOME/Documentos/rascunho" >"$out/why-docs"
has why-docs "stays: it is in a folder of personal data"
"$bin" why "$trash/files" >"$out/why-trash"
has why-trash "stays: it is the Trash, is in it or holds it"
mkdir -p "$HOME/.local/share/keyrings"
"$bin" why "$HOME/.local/share/keyrings" >"$out/why-keyrings"
has why-keyrings "stays: it is in a folder of personal data"

echo "== du lists the home folder"
"$bin" du "$HOME" >"$out/du"
has du ".local/"
has du "free space:"

echo "== --empty-trash empties it after a yes"
printf 'y\n' | RECLAIM_TTY=/dev/stdin "$bin" --empty-trash puppeteer >"$out/empty" 2>&1
cat "$out/empty"
has empty "empty the Trash for good, all 9 items in it"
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

echo "== an XDG_DATA_HOME that is relative or outside home is refused"
mkdir -p "$root/cwd/rel/Trash/files/victim"
fake "$HOME/.cache/opencode/again" 4096
(cd "$root/cwd" && XDG_DATA_HOME=rel "$bin" --yes opencode-cache >"$out/relative" 2>&1) || true
has relative "XDG_DATA_HOME is rel, not an absolute path"
has relative "reclaim refuses the Trash: XDG_DATA_HOME is rel"
if grep -qF -- "--empty-trash" "$out/relative"; then
    fail "a refused Trash suggests --empty-trash"
fi
[ -e "$HOME/.cache/opencode/again" ] || fail "a relative XDG_DATA_HOME still trashed"
printf 'y\n' | XDG_DATA_HOME=/ RECLAIM_TTY=/dev/stdin "$bin" --empty-trash puppeteer >"$out/root" 2>&1 || true
has root "the Trash /Trash is not in the home folder"
[ -d "$root/cwd/rel/Trash/files/victim" ] || fail "the victim went"

if sudo -n true 2>/dev/null; then
    echo "== a cache that holds a mount stays"
    old="$HOME/.cache/agecache/old"
    mkdir -p "$old/data"
    sudo mount -t tmpfs -o size=8m tmpfs "$old/data"
    sudo chown "$(id -u)" "$old/data"
    echo precious >"$old/data/fresh.txt"
    touch -d '90 days ago' "$old/data/fresh.txt" "$old/data" "$old"
    cat >>"$HOME/.config/reclaim/steps.toml" <<'TOML'

[[step]]
name = "agecache"
paths = ["~/.cache/agecache/*"]
older_than_days = 30
TOML
    "$bin" --yes agecache >"$out/agecache" 2>&1
    has agecache "it holds another filesystem at $old/data"
    [ -f "$old/data/fresh.txt" ] || fail "the file on the mount went"

    echo "== emptying the Trash never deletes in a mount"
    carried="$trash/files/carried"
    mkdir -p "$carried/data"
    printf '[Trash Info]\nPath=/somewhere/carried\n' >"$trash/info/carried.trashinfo"
    sudo mount -t tmpfs -o size=8m tmpfs "$carried/data"
    sudo chown "$(id -u)" "$carried/data"
    echo precious >"$carried/data/fresh.txt"
    printf 'y\n' | RECLAIM_TTY=/dev/stdin "$bin" --empty-trash puppeteer >"$out/mounted" 2>&1
    cat "$out/mounted"
    has mounted "left what is on another filesystem: $carried/data"
    [ -f "$carried/data/fresh.txt" ] || fail "emptying deleted a file on a mount"
    [ -f "$trash/info/carried.trashinfo" ] || fail "the info file of an item that stays went"
    [ ! -e "$trash/files/puppeteer" ] || fail "the rest of the Trash stayed"
    sudo umount "$old/data" "$carried/data"
fi

echo "PASS"
