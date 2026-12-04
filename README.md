# reclaim

Frees disk space on a developer Mac and shows how much each step really frees.

`du` and Finder count a copy-on-write clone at its full size. With git worktrees cloned from a template, a folder can show 950 GB on a 926 GB disk. reclaim asks APFS which blocks are shared, so the number it prints is the space you get back.

## Install

```sh
cargo install --path .
```

macOS only for now.

## Clean

```sh
reclaim              # ask before each step
reclaim -n           # print the plan, change nothing
reclaim --yes        # do every step without asking
reclaim caches uv    # only these steps or groups
reclaim --min 1G     # skip what frees less
reclaim --list       # list the steps
```

Files go to the Trash. Add `--empty-trash` to empty it at the end. The largest steps come first.

A size such as `18.2G (frees 3.1G)` means clones elsewhere keep the other 15.1 GB.

## Measure

```sh
reclaim du ~/.worktrees     # what is in a folder, largest first
reclaim du -s a b           # one line per path
```

```
     du    real   frees
 957.1G  215.3G   83.8G  .worktrees/
 199.8G   61.9G    6.6G  templates/
```

| Column | Meaning |
|---|---|
| `du` | What `du` reports. Every clone counts in full |
| `real` | Blocks shared inside the entry count once |
| `frees` | What you get back if you remove the entry |

## Steps

The built-in steps are in [`steps.toml`](steps.toml), with every key explained at the top. Put your own in `~/.config/reclaim/steps.toml`. A step with the name of a built-in one replaces it.

```toml
disable = ["grok-sessions"]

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

## How the sizes work

reclaim reads the clone id and the clone count of each file from APFS. Clones of one file share an id, so their blocks count once in `real`. They count in `frees` only when every clone is inside the folder you measure.

## Limits

- A Time Machine local snapshot holds freed space until it expires. `frees` does not subtract that.
- A clone that was edited after cloning counts only its own blocks, so `frees` can be lower than the truth.
- Large folders are slow: ten million files take minutes.
- A dry run of the `worktrees` step writes one loose git object per branch it tests.

## Safety

- A `paths` step only reaches inside your home folder.
- reclaim refuses to run as root.
- Without a terminal, every question is answered no.
- Only a `run` command can delete for good. Everything else goes to the Trash.

## Develop

```sh
cargo fmt -- --check
cargo clippy --all-targets -- -D warnings
cargo test
DYLINT_RUSTFLAGS="-D warnings" cargo dylint --all -- --all-targets
```
