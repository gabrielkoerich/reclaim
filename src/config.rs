//! Cleanup steps, read from the built-in list and from the user's file.

use std::{
    collections::HashSet,
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// The steps that ship with the binary.
const BUILT_IN: &str = include_str!("../steps.toml");

/// One thing `reclaim` can clean.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Step {
    /// The name typed on the command line to pick this step.
    pub(crate) name: String,
    /// A name shared by related steps, also accepted on the command line.
    pub(crate) group: Option<String>,
    /// A program that must be on `PATH` for the step to apply.
    pub(crate) needs: Option<String>,
    /// A shell command that must succeed for the step to apply.
    pub(crate) check: Option<String>,
    /// What to say when the check fails. Without it a failed check drops the step silently.
    pub(crate) skipped: Option<String>,
    pub(crate) action: Action,
    pub(crate) consent: Consent,
    /// A line shown with the step, for what the size cannot say.
    pub(crate) note: Option<String>,
    /// The one system the step applies to, `None` for every system.
    pub(crate) os: Option<Os>,
}

impl Step {
    /// Whether the step applies on `os`.
    pub(crate) fn runs_on(&self, os: Os) -> bool {
        self.os.is_none_or(|only| only == os)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    /// Runs a shell command, for tools that clean up after themselves.
    Run(String),
    /// Moves what the glob patterns match to the Trash. A leading `~` is the home folder.
    Trash {
        patterns: Vec<String>,
        age: Option<Age>,
        /// A file each match must hold, such as the `CACHEDIR.TAG` of a build folder.
        marker: Option<String>,
    },
    /// Moves git worktrees whose branch has landed to the Trash, in repositories under the roots.
    Worktrees { roots: Vec<String> },
    /// Moves cargo build output that no build of the last `days` used to the Trash, in the
    /// target folders under the roots.
    Cargo { roots: Vec<String>, days: u64 },
    /// Moves the toolchains of rustup that nothing under the roots pins to the Trash.
    Toolchains { roots: Vec<String> },
}

/// Keeps a step to what was last modified more than `days` ago.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Age {
    pub(crate) days: u64,
    pub(crate) each: Each,
}

/// What an [`Age`] cutoff is tested on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Each {
    /// The entries the patterns match, taken whole.
    #[default]
    Entry,
    /// The regular files under the entries the patterns match.
    File,
}

/// When a step runs and whether it asks first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Consent {
    /// Runs by default and follows the mode of the run.
    #[default]
    Default,
    /// Runs by default and asks even with `--yes`.
    AlwaysAsk,
    /// Runs only when named on the command line.
    OptIn,
    /// Runs only when named with `--force`, and asks even with `--yes`.
    Forced,
}

/// A system a step can be kept to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Os {
    Macos,
    Linux,
}

impl Os {
    /// The system reclaim was built for. Every Unix other than macOS counts as Linux.
    pub(crate) fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Macos
        } else {
            Self::Linux
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Macos => "macOS",
            Self::Linux => "Linux",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(default)]
    disable: Vec<String>,
    #[serde(default)]
    protect: Vec<String>,
    #[serde(default)]
    step: Vec<RawStep>,
}

/// Everything read from the built-in list and the user's file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Config {
    pub(crate) steps: Vec<Step>,
    /// Folders the user wants left alone, as written. A leading `~` is the home folder.
    pub(crate) protect: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStep {
    name: String,
    group: Option<String>,
    needs: Option<String>,
    check: Option<String>,
    skipped: Option<String>,
    run: Option<String>,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    worktrees: Vec<String>,
    #[serde(default)]
    cargo_targets: Vec<String>,
    #[serde(default)]
    rust_toolchains: Vec<String>,
    older_than_days: Option<u64>,
    #[serde(default)]
    each: Each,
    has: Option<String>,
    #[serde(default)]
    consent: Consent,
    note: Option<String>,
    os: Option<Os>,
}

impl TryFrom<RawStep> for Step {
    type Error = anyhow::Error;

    fn try_from(raw: RawStep) -> Result<Self> {
        if raw.has.is_some() && raw.paths.is_empty() {
            bail!("step {}: has needs paths", raw.name);
        }
        if raw.skipped.is_some() && raw.check.is_none() {
            bail!("step {}: skipped needs check", raw.name);
        }
        let kinds = [
            raw.run.is_some(),
            !raw.paths.is_empty(),
            !raw.worktrees.is_empty(),
            !raw.cargo_targets.is_empty(),
            !raw.rust_toolchains.is_empty(),
        ];
        let action = match (kinds, raw.run, raw.older_than_days) {
            ([true, false, false, false, false], Some(command), None) => Action::Run(command),
            ([false, true, false, false, false], _, days) => Action::Trash {
                patterns: raw.paths,
                age: days.map(|days| Age {
                    days,
                    each: raw.each,
                }),
                marker: raw.has,
            },
            ([false, false, true, false, false], _, None) => Action::Worktrees {
                roots: raw.worktrees,
            },
            ([false, false, false, true, false], _, Some(days)) => Action::Cargo {
                roots: raw.cargo_targets,
                days,
            },
            ([false, false, false, true, false], _, None) => {
                bail!("step {}: cargo_targets needs older_than_days", raw.name)
            }
            ([false, false, false, false, true], _, None) => Action::Toolchains {
                roots: raw.rust_toolchains,
            },
            ([false, false, false, false, false], ..) => bail!(
                "step {}: set run, paths, worktrees, cargo_targets or rust_toolchains",
                raw.name
            ),
            (kinds, ..) if kinds.iter().filter(|set| **set).count() == 1 => bail!(
                "step {}: older_than_days needs paths or cargo_targets",
                raw.name
            ),
            _ => bail!(
                "step {}: set only one of run, paths, worktrees, cargo_targets and rust_toolchains",
                raw.name
            ),
        };
        Ok(Self {
            name: raw.name,
            group: raw.group,
            needs: raw.needs,
            check: raw.check,
            skipped: raw.skipped,
            action,
            consent: raw.consent,
            note: raw.note,
            os: raw.os,
        })
    }
}

/// Where the user's steps live: `$XDG_CONFIG_HOME/reclaim/steps.toml`, or under `~/.config`
/// when it is unset or not absolute, as the XDG spec says.
pub(crate) fn user_file(home: &Path, xdg_config_home: Option<&Path>) -> PathBuf {
    xdg_config_home
        .filter(|folder| folder.is_absolute())
        .map_or_else(|| home.join(".config"), Path::to_path_buf)
        .join("reclaim")
        .join("steps.toml")
}

/// The base folders a path may start with, the folder under home each one defaults to, and
/// whether a relative value falls back to it. Gradle resolves a relative `GRADLE_USER_HOME` from
/// the current folder, so a path under it is skipped.
const BASES: [(&str, &str, bool); 4] = [
    ("$XDG_CACHE_HOME", ".cache", true),
    ("$XDG_DATA_HOME", ".local/share", true),
    ("$XDG_STATE_HOME", ".local/state", true),
    ("$GRADLE_USER_HOME", ".gradle", false),
];

/// What a path or pattern starts with.
#[derive(Debug, PartialEq, Eq)]
enum Base<'a> {
    /// A folder, and the rest of the pattern as written.
    Folder(PathBuf, &'a str),
    /// Nothing to expand, the pattern is used as written.
    Literal,
    /// A variable with a value that cannot be used, so the pattern matches nothing.
    Skip,
}

/// A path or pattern as written in a steps file: a leading `~/` is the home folder, and a
/// leading `$XDG_CACHE_HOME/`, `$XDG_DATA_HOME/`, `$XDG_STATE_HOME/` or `$GRADLE_USER_HOME/` is
/// that folder. `None` when it names nothing, see [`BASES`].
pub(crate) fn expand(pattern: &str, home: &Path) -> Option<PathBuf> {
    expand_with(pattern, home, |name| env::var_os(name))
}

/// The pattern as a glob, with the folder it starts with escaped, so a `*` or `[` in `HOME` or
/// in an XDG value matches only itself. `None` when it names nothing or the folder is not UTF-8.
pub(crate) fn glob(pattern: &str, home: &Path) -> Option<String> {
    glob_with(pattern, home, |name| env::var_os(name))
}

/// The folder a pattern starts with and the rest as written. As the XDG spec says, a value that is
/// not an absolute path is ignored, and the folder under home is used.
fn base_with<'a>(
    pattern: &'a str,
    home: &Path,
    var: impl Fn(&str) -> Option<OsString>,
) -> Base<'a> {
    if let Some(rest) = pattern.strip_prefix("~/") {
        return Base::Folder(home.to_path_buf(), rest);
    }

    for (name, default, falls_back) in BASES {
        let Some(rest) = pattern.strip_prefix(name) else {
            continue;
        };
        let rest = match rest.strip_prefix('/') {
            Some(rest) => rest,
            None if rest.is_empty() => rest,
            None => continue,
        };
        let value = var(name.trim_start_matches('$')).filter(|value| !value.is_empty());
        return match value.map(PathBuf::from) {
            Some(base) if base.is_absolute() => Base::Folder(base, rest),
            Some(_) if !falls_back => Base::Skip,
            _ => Base::Folder(home.join(default), rest),
        };
    }
    Base::Literal
}

fn expand_with(
    pattern: &str,
    home: &Path,
    var: impl Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    match base_with(pattern, home, var) {
        Base::Folder(base, "") => Some(base),
        Base::Folder(base, rest) => Some(base.join(rest)),
        Base::Literal => Some(PathBuf::from(pattern)),
        Base::Skip => None,
    }
}

fn glob_with(pattern: &str, home: &Path, var: impl Fn(&str) -> Option<OsString>) -> Option<String> {
    let (base, rest) = match base_with(pattern, home, var) {
        Base::Folder(base, rest) => (base, rest),
        Base::Literal => return Some(pattern.to_owned()),
        Base::Skip => return None,
    };
    let base = glob::Pattern::escape(base.to_str()?);
    if rest.is_empty() {
        return Some(base);
    }

    Some(format!("{}/{rest}", base.trim_end_matches('/')))
}

/// Loads the built-in steps, then the user's file on top when it exists.
pub(crate) fn load(user_file: &Path) -> Result<Config> {
    let user = match fs::read_to_string(user_file) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", user_file.display()));
        }
    };
    merge(BUILT_IN, user.as_deref())
        .with_context(|| format!("in the built-in steps or {}", user_file.display()))
}

/// A user step replaces the built-in ones of the same name, one per system, a new name goes
/// last, and every name in `disable` is dropped. Protected folders add up.
fn merge(built_in: &str, user: Option<&str>) -> Result<Config> {
    let (mut config, _) = parse(built_in)?;
    let Some(user) = user else {
        return Ok(config);
    };

    let (theirs, disable) = parse(user)?;
    let names: HashSet<String> = theirs.steps.iter().map(|step| step.name.clone()).collect();
    let mut mine: Vec<Option<Step>> = theirs.steps.into_iter().map(Some).collect();
    let mut steps: Vec<Step> = Vec::new();
    for known in config.steps {
        if !names.contains(&known.name) {
            steps.push(known);
            continue;
        }

        // The user's steps of that name take the place of the first built-in one
        for slot in &mut mine {
            if slot.as_ref().is_some_and(|step| step.name == known.name) {
                steps.extend(slot.take());
            }
        }
    }
    steps.extend(mine.into_iter().flatten());
    config.steps = steps;
    config.steps.retain(|step| !disable.contains(&step.name));
    config.protect.extend(theirs.protect);
    Ok(config)
}

/// The steps and protected folders of one file, and the names it disables.
fn parse(text: &str) -> Result<(Config, Vec<String>)> {
    let file: RawFile = toml::from_str(text)?;
    let steps: Vec<Step> = file
        .step
        .into_iter()
        .map(Step::try_from)
        .collect::<Result<_>>()?;
    let config = Config {
        steps,
        protect: file.protect,
    };
    Ok((config, file.disable))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
        [[step]]
        name = "uv"
        group = "caches"
        needs = "uv"
        run = "uv cache clean"

        [[step]]
        name = "puppeteer"
        paths = ["~/.cache/puppeteer"]
    "#;

    #[test]
    fn built_in_steps_are_valid_and_named_once_per_system() {
        let steps = merge(BUILT_IN, None).unwrap().steps;
        assert!(steps.len() > 5, "the built-in list lost its steps");
        for os in [Os::Macos, Os::Linux] {
            let mut names: Vec<&str> = steps
                .iter()
                .filter(|step| step.runs_on(os))
                .map(|step| step.name.as_str())
                .collect();
            names.sort_unstable();
            let total = names.len();
            names.dedup();
            assert_eq!(
                names.len(),
                total,
                "a step name is used twice on {}",
                os.name()
            );
        }
    }

    #[test]
    fn a_user_step_replaces_the_steps_of_every_system() {
        let built_in = r#"
            [[step]]
            name = "cache"
            os = "macos"
            paths = ["~/Library/Caches/x"]

            [[step]]
            name = "other"
            run = "true"

            [[step]]
            name = "cache"
            os = "linux"
            paths = ["~/.cache/x"]
        "#;
        let user = "[[step]]\nname = \"cache\"\nrun = \"x clean\"\n";
        let steps = merge(built_in, Some(user)).unwrap().steps;
        let names: Vec<&str> = steps.iter().map(|step| step.name.as_str()).collect();
        assert_eq!(names, ["cache", "other"]);
        assert_eq!(steps[0].action, Action::Run("x clean".to_owned()));
        assert_eq!(steps[0].os, None);

        let disabled = merge(built_in, Some("disable = [\"cache\"]"))
            .unwrap()
            .steps;
        assert_eq!(disabled.len(), 1);

        let per_system = r#"
            [[step]]
            name = "cache"
            os = "macos"
            run = "mac clean"

            [[step]]
            name = "new"
            run = "true"

            [[step]]
            name = "cache"
            os = "linux"
            run = "linux clean"
        "#;
        let steps = merge(built_in, Some(per_system)).unwrap().steps;
        let kept: Vec<(&str, Option<Os>)> = steps
            .iter()
            .map(|step| (step.name.as_str(), step.os))
            .collect();
        assert_eq!(
            kept,
            [
                ("cache", Some(Os::Macos)),
                ("cache", Some(Os::Linux)),
                ("other", None),
                ("new", None)
            ],
            "both of the user's steps stay"
        );
    }

    #[test]
    fn hugging_face_models_go_only_when_forced() {
        let steps = merge(BUILT_IN, None).unwrap().steps;
        let reaching: Vec<&Step> = steps
            .iter()
            .filter(|step| {
                matches!(&step.action, Action::Trash { patterns, .. }
                    if patterns.iter().any(|pattern| pattern.contains("huggingface")))
            })
            .collect();
        assert!(
            !reaching.is_empty(),
            "no step reaches the hub, so this test checks nothing"
        );
        for step in reaching {
            assert_eq!(
                step.consent,
                Consent::Forced,
                "{} must need --force",
                step.name
            );
        }
    }

    #[test]
    fn user_file_replaces_adds_and_disables() {
        let user = r#"
            disable = ["puppeteer"]
            protect = ["~/Vault", "~/work/client"]

            [[step]]
            name = "uv"
            run = "uv cache prune"

            [[step]]
            name = "sessions"
            paths = ["~/.agent/sessions"]
            older_than_days = 30
            each = "file"
            consent = "always-ask"
        "#;
        let config = merge(BASE, Some(user)).unwrap();
        assert_eq!(config.protect, ["~/Vault", "~/work/client"]);
        assert_eq!(merge(BASE, None).unwrap().protect, [] as [&str; 0]);
        let steps = config.steps;
        let names: Vec<&str> = steps.iter().map(|step| step.name.as_str()).collect();
        assert_eq!(names, ["uv", "sessions"]);
        assert_eq!(steps[0].action, Action::Run("uv cache prune".to_owned()));
        assert_eq!(
            steps[0].group, None,
            "a replaced step keeps nothing of the old one"
        );
        assert_eq!(steps[1].consent, Consent::AlwaysAsk);
        assert_eq!(
            steps[1].action,
            Action::Trash {
                patterns: vec!["~/.agent/sessions".to_owned()],
                age: Some(Age {
                    days: 30,
                    each: Each::File
                }),
                marker: None,
            }
        );
    }

    #[test]
    fn has_names_a_file_each_match_must_hold() {
        let marked =
            "[[step]]\nname = \"x\"\npaths = [\"~/code/*/target\"]\nhas = \"CACHEDIR.TAG\"\n";
        let Action::Trash { marker, .. } = &merge(marked, None).unwrap().steps[0].action else {
            panic!("expected a trash step");
        };
        assert_eq!(marker.as_deref(), Some("CACHEDIR.TAG"));

        let command = "[[step]]\nname = \"x\"\nrun = \"true\"\nhas = \"CACHEDIR.TAG\"\n";
        assert!(merge(command, None).is_err(), "has applies to paths only");
    }

    #[test]
    fn a_step_needs_exactly_one_of_run_and_paths() {
        let both = "[[step]]\nname = \"x\"\nrun = \"true\"\npaths = [\"~/x\"]\n";
        let neither = "[[step]]\nname = \"x\"\n";
        let typo = "[[step]]\nname = \"x\"\nrun = \"true\"\nolder_than = 3\n";
        assert!(merge(both, None).is_err());
        assert!(merge(neither, None).is_err());
        assert!(merge(typo, None).is_err(), "an unknown key is an error");

        let aged = "[[step]]\nname = \"x\"\nworktrees = [\"~/code\"]\nolder_than_days = 3\n";
        let roots = "[[step]]\nname = \"x\"\nworktrees = [\"~/code\"]\n";
        assert!(merge(aged, None).is_err(), "an age applies to paths only");
        assert_eq!(
            merge(roots, None).unwrap().steps[0].action,
            Action::Worktrees {
                roots: vec!["~/code".to_owned()]
            }
        );
    }

    #[test]
    fn cargo_targets_need_an_age_and_nothing_else() {
        let step = "[[step]]\nname = \"x\"\ncargo_targets = [\"~/code\"]\n";
        assert!(merge(step, None).is_err(), "an age is required");
        let both = format!("{step}older_than_days = 7\npaths = [\"~/x\"]\n");
        assert!(merge(&both, None).is_err(), "one kind of step only");
        let aged = format!("{step}older_than_days = 7\n");
        assert_eq!(
            merge(&aged, None).unwrap().steps[0].action,
            Action::Cargo {
                roots: vec!["~/code".to_owned()],
                days: 7
            }
        );
    }

    /// The steps whose paths or processes exist only on Linux.
    const LINUX_ONLY: [&str; 7] = [
        "dev-caches",
        "brave-cache",
        "chrome-cache",
        "chromium-cache",
        "firefox-cache",
        "thumbnails",
        "flatpak",
    ];

    #[test]
    fn every_built_in_step_under_library_or_xcode_is_kept_to_macos() {
        let steps = merge(BUILT_IN, None).unwrap().steps;
        let mut mac_only: Vec<&str> = Vec::new();
        let mut linux_only: Vec<&str> = Vec::new();
        for step in &steps {
            let is_apple = match &step.action {
                Action::Trash { patterns, .. } => patterns
                    .iter()
                    .all(|pattern| pattern.starts_with("~/Library/")),
                Action::Run(command) => command.contains("xcrun"),
                Action::Worktrees { .. } | Action::Cargo { .. } | Action::Toolchains { .. } => {
                    false
                }
            };
            if is_apple {
                assert_eq!(step.os, Some(Os::Macos), "{} must be macOS only", step.name);
                mac_only.push(&step.name);
            } else if step.os == Some(Os::Linux) {
                assert!(
                    LINUX_ONLY.contains(&step.name.as_str()),
                    "{} is Linux only",
                    step.name
                );
                linux_only.push(&step.name);
            } else {
                assert_eq!(step.os, None, "{} applies everywhere", step.name);
            }
        }
        for name in &LINUX_ONLY {
            assert!(linux_only.contains(name), "{name} is missing on Linux");
        }
        for name in [
            "library-caches",
            "brave-cache",
            "simulators",
            "xcode-derived-data",
            "simulator-data",
        ] {
            assert!(mac_only.contains(&name), "{name} is missing");
        }
    }

    #[test]
    fn a_step_can_be_kept_to_one_system() {
        let user = "[[step]]\nname = \"x\"\nrun = \"true\"\nos = \"linux\"\n";
        let step = &merge(BASE, Some(user)).unwrap().steps[2];
        assert_eq!(step.os, Some(Os::Linux));
        assert!(step.runs_on(Os::Linux));
        assert!(!step.runs_on(Os::Macos));
        assert!(merge(BASE, None).unwrap().steps[0].runs_on(Os::Macos));

        let unknown = "[[step]]\nname = \"x\"\nrun = \"true\"\nos = \"windows\"\n";
        assert!(
            merge(unknown, None).is_err(),
            "an unknown system is an error"
        );
    }

    #[test]
    fn a_path_follows_the_xdg_base_folders() {
        let home = Path::new("/home/someone");
        let unset = |_: &str| None;
        let set = |name: &str| match name {
            "XDG_CACHE_HOME" => Some(OsString::from("/fast/cache")),
            "XDG_DATA_HOME" => Some(OsString::from("relative/data")),
            "XDG_STATE_HOME" => Some(OsString::new()),
            _ => None,
        };
        let cases = [
            ("~/.cache/x", unset, "/home/someone/.cache/x"),
            ("$XDG_CACHE_HOME/yarn", unset, "/home/someone/.cache/yarn"),
            ("$XDG_CACHE_HOME", unset, "/home/someone/.cache"),
            (
                "$XDG_DATA_HOME/opencode",
                unset,
                "/home/someone/.local/share/opencode",
            ),
            ("$XDG_STATE_HOME/x", unset, "/home/someone/.local/state/x"),
            (
                "$GRADLE_USER_HOME/caches",
                unset,
                "/home/someone/.gradle/caches",
            ),
            ("/abs/path", unset, "/abs/path"),
            ("$XDG_CACHE_HOMEX/y", unset, "$XDG_CACHE_HOMEX/y"),
        ];
        for (pattern, var, expected) in cases {
            assert_eq!(
                expand_with(pattern, home, var).as_deref(),
                Some(Path::new(expected)),
                "{pattern}"
            );
        }
        let cases = [
            ("$XDG_CACHE_HOME/yarn", "/fast/cache/yarn"),
            ("$XDG_CACHE_HOME/*/x", "/fast/cache/*/x"),
            ("$XDG_DATA_HOME/x", "/home/someone/.local/share/x"),
            ("$XDG_STATE_HOME/x", "/home/someone/.local/state/x"),
            ("~/.cache/x", "/home/someone/.cache/x"),
        ];
        for (pattern, expected) in cases {
            assert_eq!(
                expand_with(pattern, home, set).as_deref(),
                Some(Path::new(expected)),
                "{pattern}"
            );
        }

        let gradle = |value: &'static str| {
            move |name: &str| (name == "GRADLE_USER_HOME").then(|| OsString::from(value))
        };
        assert_eq!(
            expand_with("$GRADLE_USER_HOME/caches", home, gradle("/g")).as_deref(),
            Some(Path::new("/g/caches"))
        );
        assert_eq!(
            expand_with("$GRADLE_USER_HOME/caches", home, gradle("rel")),
            None,
            "Gradle reads a relative value from the current folder"
        );
        assert_eq!(
            glob_with("$GRADLE_USER_HOME/caches", home, gradle("rel")),
            None
        );
    }

    #[test]
    fn a_glob_escapes_the_folder_it_starts_with() {
        let home = Path::new("/home/a[1]");
        let var = |name: &str| (name == "XDG_CACHE_HOME").then(|| OsString::from("/home/a[1]/*/*"));
        assert_eq!(
            glob_with("$XDG_CACHE_HOME/node-gyp", home, var).unwrap(),
            "/home/a[[]1[]]/[*]/[*]/node-gyp"
        );
        assert_eq!(
            glob_with("~/.cache/*/x", home, var).unwrap(),
            "/home/a[[]1[]]/.cache/*/x"
        );
        assert_eq!(glob_with("/abs/*", home, var).unwrap(), "/abs/*");

        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap();
        fs::create_dir_all(home.join("code/app/node-gyp")).unwrap();
        let star = home.join("*/*");
        let var = |name: &str| (name == "XDG_CACHE_HOME").then(|| star.clone().into_os_string());
        let pattern = glob_with("$XDG_CACHE_HOME/node-gyp", &home, var).unwrap();
        assert_eq!(glob::glob(&pattern).unwrap().count(), 0, "{pattern}");
    }

    #[test]
    fn user_file_follows_xdg() {
        let home = Path::new("/Users/someone");
        assert_eq!(
            user_file(home, None),
            Path::new("/Users/someone/.config/reclaim/steps.toml")
        );
        assert_eq!(
            user_file(home, Some(Path::new("/xdg"))),
            Path::new("/xdg/reclaim/steps.toml")
        );
        for ignored in ["", "relative", "./x"] {
            assert_eq!(
                user_file(home, Some(Path::new(ignored))),
                Path::new("/Users/someone/.config/reclaim/steps.toml"),
                "{ignored:?}"
            );
        }
    }
}
