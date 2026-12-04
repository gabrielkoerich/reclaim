# reclaim

[![CI](https://github.com/gabrielkoerich/reclaim/actions/workflows/ci.yml/badge.svg)](https://github.com/gabrielkoerich/reclaim/actions/workflows/ci.yml) [![Release](https://img.shields.io/github/v/release/gabrielkoerich/reclaim)](https://github.com/gabrielkoerich/reclaim/releases/latest) [![Homebrew](https://img.shields.io/badge/homebrew-gabrielkoerich%2Ftap-orange)](https://github.com/gabrielkoerich/homebrew-tap) [![crates.io](https://img.shields.io/crates/v/reclaim-cli)](https://crates.io/crates/reclaim-cli) [![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

Frees disk space on a developer Mac and shows how much each step really frees.

`du` and Finder count a copy-on-write clone at its full size. With git worktrees cloned from a template, a folder can show 950 GB on a 926 GB disk. reclaim asks APFS which blocks are shared, so the number it prints is the space you get back.

## Install

```sh
brew install gabrielkoerich/tap/reclaim
```

Or with cargo. The crate is `reclaim-cli` and the command is `reclaim`:

```sh
cargo install reclaim-cli
```

macOS only for now. Homebrew installs a prebuilt binary for Apple silicon or Intel, so it needs no Rust.

## Clean

```sh
reclaim              # ask before each step
reclaim -n           # print the plan, change nothing
reclaim --yes        # do every step without asking
reclaim --force      # also take what holds a key, a secret or uncommitted work
reclaim caches uv    # only these steps or groups
reclaim --min 1G     # skip what frees less
reclaim --days 3     # use 3 days for every step with an age
reclaim --list       # list the steps
```

Files go to the Trash. Add `--empty-trash` to empty it at the end. The largest steps come first.

The built-in steps cover:

- package manager caches: Homebrew, uv, npm, bun, go, pip
- cargo `target` folders of projects not built for two weeks
- git worktrees whose branch is merged or squashed
- a fixed list of developer tool folders in `~/Library/Caches`, and the caches of Brave, Chrome and Telegram while the app is closed
- Docker's build cache and unavailable simulators
- sessions older than 30 days of Claude Code, Codex, opencode and Grok

Apple's own caches, such as CloudKit, are never touched. More than 50 files from one step go to the Trash as one folder that keeps their layout.

A size such as `18.2G (frees 3.1G)` means clones elsewhere keep the other 15.1 GB.

## Measure

```sh
reclaim du ~/.worktrees     # what is in a folder, largest first
reclaim du -s a b           # one line per path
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

A step does one of three things:

| Key | What it does |
|---|---|
| `paths` | Moves what the globs match to the Trash |
| `run` | Runs a shell command |
| `worktrees` | Trashes git worktrees whose branch is merged or squashed |

The `worktrees` step keeps a worktree that has uncommitted or untracked files, is locked, or is detached. It keeps the branch too.

With `older_than_days`, a folder counts as old only when nothing inside it changed since then.

## How the sizes work

reclaim reads the clone id and the clone count of each file from APFS. Clones of one file share an id, so their blocks count once in `real`. They count in `frees` only when every clone is inside the folder you measure.

## Limits

- A Time Machine local snapshot holds freed space until it expires. `frees` does not subtract that.
- A clone that was edited after cloning counts only its own blocks, so `frees` can be lower than the truth.
- Large folders are slow: ten million files take minutes.

## Safety

Every path is checked twice, when the plan is made and again right before it goes to the Trash. A path stays when:

- it is outside your home folder, or a symlink leads it outside
- it is your home folder or a top-level folder of it, such as `~/Documents` or `~/.cache`
- it is inside Documents, Desktop, Downloads, Pictures, Movies, Music, `.ssh`, `.gnupg`, `.aws`, `.kube`, the keychains, Mail, Messages, iCloud or an iOS backup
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
- Agent session steps always ask, even with `--yes`.
- reclaim refuses to run as root, and without a terminal every question is answered no.

## Develop

```sh
cargo fmt -- --check
cargo clippy --all-targets -- -D warnings
cargo test
DYLINT_RUSTFLAGS="-D warnings" cargo dylint --all -- --all-targets
```
