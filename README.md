# reclaim

[![CI](https://github.com/gabrielkoerich/reclaim/actions/workflows/ci.yml/badge.svg)](https://github.com/gabrielkoerich/reclaim/actions/workflows/ci.yml) [![Release](https://img.shields.io/github/v/release/gabrielkoerich/reclaim)](https://github.com/gabrielkoerich/reclaim/releases/latest) [![Homebrew](https://img.shields.io/badge/homebrew-gabrielkoerich%2Ftap-orange)](https://github.com/gabrielkoerich/homebrew-tap) [![crates.io](https://img.shields.io/crates/v/reclaim-cli)](https://crates.io/crates/reclaim-cli) [![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

Frees disk space on a developer Mac or Linux machine and shows how much each step really frees.

`du` and Finder count a copy-on-write clone at its full size. With git worktrees cloned from a template, a folder can show 950 GB on a 926 GB disk. reclaim asks APFS, or btrfs and XFS on Linux, which blocks are shared, so the number it prints is the space you get back.

## Install

With Homebrew on macOS or Linux, which installs a prebuilt binary and needs no Rust:

```sh
brew install gabrielkoerich/tap/reclaim
```

With cargo. The crate is `reclaim-cli` and the command is `reclaim`:

```sh
cargo install reclaim-cli --locked
```

Or download an archive from the [releases page](https://github.com/gabrielkoerich/reclaim/releases/latest): `reclaim-<target>.tar.gz` for Apple silicon and Intel Macs, and static musl builds for x86_64 and aarch64 Linux.

The Mac binaries are ad-hoc signed, so a Mac archive downloaded in a browser needs `xattr -d com.apple.quarantine reclaim` before the first run.

## Clean

```sh
reclaim              # measure every step, tick the ones to take, then run them
reclaim -n           # print the plan, change nothing
reclaim --yes        # take every step with no checklist
reclaim --force      # also take what holds a key, a secret or uncommitted work
reclaim caches uv    # only these steps or groups
reclaim --min 1G     # skip what frees less
reclaim --days 3     # use 3 days for every step with an age
reclaim --list       # list the steps
```

A clean has three stages:

1. Measure. reclaim plans every step at once, up to 8 at a time, and changes nothing.
2. Pick. A checklist shows each step that has work, largest first: its size, its name and what it takes, with what it keeps under it. Nothing is ticked at first. Arrow keys or `j` and `k` move, space ticks, `a` ticks all, enter takes, and `q` or Esc quits with nothing changed. Only a key pressed on its own ticks or takes: a paste is dropped, and a burst of keys can only move or quit. Steps with nothing to do or skipped are listed under it. After enter, reclaim prints the total it takes and asks nothing more. Where two ticked steps nest, the files they share count once in that total and in the report.
3. Run. The ticked steps that move files run up to 4 at a time. Steps whose paths nest, such as `claude-jobs` and the `tmp` folders of `claude-job-tmp`, run one after the other, the inner one first. The worktrees step and the command steps run after them, one at a time, since a command such as `git cow cleanup` can touch the same repositories. Each step prints its lines together when it finishes, so the output of two steps never mixes. A step reports what it keeps at run time, such as a target folder where a build started after the plan, or an app opened since.

Without a terminal, the checklist is a typed prompt that takes numbers such as `1 3 5-7`, `all` or `none`. With no `/dev/tty` at all, nothing is taken.

With `--yes`, every step runs without the checklist, except the always-ask steps and the forced ones, which still need a tick. `-n` and `--yes` together are an error.

Files go to the Trash: `~/.Trash` on macOS, and the freedesktop Trash on Linux, `$XDG_DATA_HOME/Trash` or `~/.local/share/Trash` by default. Add `--empty-trash` to empty it at the end. On macOS Finder empties it, on Linux reclaim deletes what is in the home Trash, never anything on another filesystem. reclaim refuses a Trash outside the home folder, a relative `XDG_DATA_HOME`, and a Trash, `files` or `info` folder that is a symlink or belongs to another user. A command step, such as `brew cleanup`, runs with its output held until it ends.

At the end, a report shows what was cleaned, what is in the Trash and what was not cleaned:

```
Cleaned
  rust-target          3.0G  of 18.0G, clones elsewhere keep the rest
  npm                  1.0G
  brew         about 200.0M  ran brew cleanup, exit status: 0
  uv               about 0B  ran uv cache prune, exit status: 2
  total                4.0G  and about 200.0M from 2 commands
In the Trash
  rust-target  27 items  18.0G (frees 3.0G)
  npm            1 item  1.0G
  The Trash in ~/.Trash holds 5.0G now. The space comes back only when it is emptied, or pass --empty-trash.
Not cleaned
  claude-sessions  not ticked  2.0G
  kept rust-target ~/code/y/target: a build is running in it
  kept npm ~/.npm/.env: holds a key or secret
  failed uv: uv cache prune (exit status: 2)
  nothing to do: bun, pnpm  skipped: brave (Brave is open)
free space: 100.0G before, 103.0G now
```

A step that moves files shows what it frees. A command step shows the change of free space while it ran, as "about", since other processes write to the disk too. The Trash size counts what `du` counts, and is unknown when macOS refuses to list `~/.Trash` without Full Disk Access. On Linux with no desktop, that is with none of `DISPLAY`, `WAYLAND_DISPLAY` and `XDG_CURRENT_DESKTOP` set, the report adds that nothing empties the Trash on its own there. After `--empty-trash` empties it, the middle section is headed "Emptied from the Trash". A step that you did not tick, but whose files a ticked step moved, is not listed under Not cleaned. A `-n` dry run prints the plan, not the report.

The built-in steps cover:

- package manager caches: Homebrew, uv, npm, bun, go, pip, pnpm
- cargo build output that no build of the last two weeks used, see [Cargo build output](#cargo-build-output)
- rustup toolchains that no `rust-toolchain` file pins
- git worktrees whose branch is merged or squashed
- a fixed list of developer tool folders in `~/Library/Caches`, and the caches of Brave, Chrome and Telegram while the app is closed
- on Linux, a fixed list of developer tool folders in `~/.cache` (`dev-caches`), the caches of Brave, Chrome, Chromium and Firefox while the browser is closed, thumbnails, and Flatpak runtimes no app uses
- Docker's and Podman's dangling images, Docker's build cache, unavailable simulators, and Xcode's DerivedData and device support files
- sessions older than 30 days of Claude Code, Codex, opencode and Grok, and the scratch folders of Claude Code background jobs after three days

`simulator-data` runs only when you name it and erases every simulator. `gradle` runs only when you name it and takes all of `$GRADLE_USER_HOME/caches`, as Gradle prunes what it has not used in a month by itself. An artifact whose repository is gone does not come back. `hf-cache` runs only when you name it with `--force`, it is marked as forced in the checklist, and it needs a tick even with `--yes`. It takes Hugging Face models downloaded over a month ago, and the cache cannot tell a model in daily use from an unused one.

Apple's own caches, such as CloudKit, are never touched. JetBrains caches are left out on both systems, as they also hold the local history of each project. Nothing needs root, so apt, dnf, snap and the journal are left to their own tools. More than 50 files from one step go to the Trash as one folder that keeps their layout.

A size such as `18.2G (frees 3.1G)` means clones elsewhere keep the other 15.1 GB.

On macOS, after the report, reclaim prints how much more macOS can purge by itself, and how many Time Machine local snapshots still hold deleted files.

## Cargo build output

Cargo never deletes from a `target` folder. Every change of features, flags, toolchain or dependency version adds a new copy of each crate it touches, and the old copy stays. A folder shared by many worktrees grows fastest.

The `rust-target` step reads the fingerprints cargo keeps for each compiled unit. A unit stays when a build of the last two weeks compiled it, or when such a unit was compiled with it. The rest goes, with the incremental cache of every crate that was not compiled in that time. A folder where no build ran in two weeks goes whole.

```
36.7G (frees 26.0G)  ~/.worktrees/orch/.git-cow/orch/target (27131 items no recent build used)
```

- It reads both layouts: `.fingerprint` with `deps`, and the newer `build/<crate>/<hash>`.
- It skips a folder while cargo holds its lock, and checks again right before the move.
- It finds target folders by cargo's `CACHEDIR.TAG`, up to six levels under your code folders and `~/.worktrees`.
- The final binaries in `target/debug` and `target/release` stay unless the whole folder goes.

Cargo touches nothing when it reuses a unit, so reclaim cannot see a build that compiled nothing. A project you only run and never change loses its output after two weeks and builds once from scratch. The alternative, an age per file, would take the dependencies every build still links.

## Measure

```sh
reclaim du ~/.worktrees     # what is in a folder, largest first
reclaim du -s a b           # one line per path
reclaim du -a ~             # every entry, also the ones under 1M
reclaim why ~/some/path     # may it go, and which steps would take it
```

```
     du    real   frees  modified
 957.1G  215.3G   83.8G  2026-12-04  .worktrees/
 199.8G   61.9G    6.6G  2026-12-02  templates/
```

| Column | Meaning |
|---|---|
| `du` | What `du` reports. Every clone counts in full |
| `real` | Blocks shared inside the entry count once |
| `frees` | What you get back if you remove the entry |
| `modified` | The last day anything inside changed |

## Steps

The built-in steps are in [`steps.toml`](steps.toml), with every key explained at the top. Put your own in `~/.config/reclaim/steps.toml`. A step with the name of a built-in one replaces it.

```toml
disable = ["grok-sessions"]
protect = ["~/Vault", "~/work/client"]

[[step]]
name = "derived-data"
paths = ["~/Library/Developer/Xcode/DerivedData"]

[[step]]
name = "pnpm"
needs = "pnpm"
run = "pnpm store prune"
```

A step with `os = "macos"` or `os = "linux"` applies only on that system. On any other it is not listed in `--list`, the checklist or `-n`, a group leaves it out, and naming it is an error. The built-in steps for Xcode, the simulators and `~/Library` are macOS only. A macOS step and a Linux step may share a name, such as `chrome-cache`, and a step of yours with that name replaces both.

A path in `paths` or `protect` can start with `$XDG_CACHE_HOME`, `$XDG_DATA_HOME`, `$XDG_STATE_HOME` or `$GRADLE_USER_HOME`. Each is `~/.cache`, `~/.local/share`, `~/.local/state` or `~/.gradle` when it is unset or not an absolute path, as the XDG spec says. A relative `GRADLE_USER_HOME` is relative to the current folder for Gradle, so a path under it matches nothing. A `*` or `[` in the value or in the home folder matches only itself.

A step does one of three things:

| Key | What it does |
|---|---|
| `paths` | Moves what the globs match to the Trash |
| `run` | Runs a shell command |
| `worktrees` | Trashes git worktrees whose branch is merged or squashed |
| `cargo_targets` | Trashes cargo build output no build since `older_than_days` used |
| `rust_toolchains` | Trashes rustup toolchains that no `rust-toolchain` file under the folders pins |

The `worktrees` step keeps a worktree that has uncommitted or untracked files, is locked, or is detached. It keeps the branch too.

With `older_than_days`, a folder counts as old only when nothing inside it changed since then.

The `rust_toolchains` step keeps the default toolchain, the ones set with `rustup override`, and linked toolchains.

An entry of `protect` can be a glob, such as `~/work/*/data`. It protects the folders it matches when reclaim starts.

## How the sizes work

On macOS, reclaim reads the clone id and the clone count of each file from APFS. Clones of one file share an id, so their blocks count once in `real`. They count in `frees` only when every clone is inside the folder you measure.

On Linux, reclaim asks for the extents of each file of 64K or more with FIEMAP, on btrfs, XFS, bcachefs and OCFS2 only. Extents flagged shared, by a btrfs or XFS reflink or a btrfs snapshot, count as shared. Clones of one file start with the same shared extent, so their blocks count once in `real`. The filesystem does not say how many files share an extent, so a shared extent never counts in `frees`, even when every clone is inside the folder. ext4 shares nothing, so there all three sizes agree.

A walk never leaves the filesystem it starts on. A network or FUSE mount in the home folder, such as sshfs, rclone, onedriver or gvfs, would download every file it lists. `reclaim du` lists such a folder as "another filesystem, not walked". Name the mount itself to measure it. A step never takes a path on another filesystem or a folder that holds one, since its dates and size are unknown and the move would carry the mount into the Trash.

## Limits

- A Time Machine local snapshot holds freed space until it expires. `frees` does not subtract that.
- A clone that was edited after cloning counts only its own blocks, so `frees` can be lower than the truth.
- Large folders are slow: ten million files take minutes.
- An iCloud folder that is not downloaded counts as empty. Listing one would make macOS download it.
- A toolchain you only use as `cargo +name` has no pin file, so `rustup-toolchains` offers it.

## Safety

Every path is checked twice, when the plan is made and again right before it goes to the Trash. On macOS the checks ignore case, as the volume does, so `~/Library/mobile documents` is iCloud Drive. A path stays when:

- it is outside your home folder, or a symlink leads it outside
- it is your home folder or a top-level folder of it, such as `~/Documents` or `~/.cache`
- it is inside Documents, Desktop, Downloads, Pictures, Movies, Music, `.ssh`, `.gnupg`, `.aws`, `.kube`, the keychains, Mail, Messages, iCloud or an iOS backup, or it holds one of them
- it is inside or holds `~/.local/share/keyrings`, `~/.local/share/kwalletd`, `~/.local/share/evolution`, the browser profiles in `~/.config` and `~/.mozilla`, `~/.thunderbird`, Flatpak app data in `~/.var/app`, or a user dir from `~/.config/user-dirs.dirs`, such as a translated `~/Documentos`
- it is inside Dropbox, Nextcloud, pCloudDrive, OneDrive or Insync
- it is the Trash, is in it or holds it, since only `--empty-trash` empties the Trash
- it is a git checkout
- your current folder is inside it
- it is inside a folder you list under `protect` in your steps file, or it holds one

`reclaim --list` prints every protected folder.

No flag lifts those rules. Three more can be lifted with `--force`, and the plan names each thing it keeps and why:

- a file that is a key or a secret, or a folder that holds one: SSH keys, `.age` and `.agekey` files, key stores, wallet key files, `.env` files, and `.pem`, `.key` or `.asc` files that hold a private key
- a merged worktree with uncommitted or untracked files
- a merged worktree with an ignored key, or an ignored settings file with a token or password in it. Git reports such a worktree as clean, so reclaim scans those files with [secret-redact](https://github.com/gabrielkoerich/secret-redact)

Other rules:

- Only a `run` command can delete for good. Everything else goes to the Trash.
- Every trashed path is written to `~/.local/state/reclaim/trashed.log`.
- `--empty-trash` always asks first, because the Trash also holds what you put there.
- Agent session steps always need a tick in the checklist, even with `--yes`.
- reclaim refuses to run as root, and without a terminal every question is answered no.

## Develop

```sh
cargo fmt -- --check
cargo clippy --all-targets -- -D warnings
cargo test
DYLINT_RUSTFLAGS="-D warnings" cargo dylint --all -- --all-targets
```
