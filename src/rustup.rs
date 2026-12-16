//! Rust toolchains that rustup installed and nothing asks for.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

use toml::Table;

use crate::cargo;

/// How many folders below a root are searched for a file that pins a toolchain.
const SEARCH_DEPTH: usize = 6;

/// A project pins its toolchain in one of these.
const PIN_FILES: [&str; 2] = ["rust-toolchain.toml", "rust-toolchain"];

/**
 * The toolchains in `rustup_home` that are not the default, not set for a folder with
 * `rustup override`, and not the channel of a `rust-toolchain` file under the roots. A toolchain
 * goes with its file in `update-hashes`: rustup compares that hash with the server to decide
 * whether an install has anything to do. A linked toolchain is a symlink and always stays, rustup
 * cannot install it again
 **/
pub(crate) fn unused(rustup_home: &Path, roots: &[PathBuf]) -> Vec<PathBuf> {
    let Some(mut wanted) = configured(rustup_home) else {
        return Vec::new();
    };
    wanted.extend(pinned(roots));

    let mut unused: Vec<PathBuf> = Vec::new();
    for toolchain in cargo::folders(&rustup_home.join("toolchains")) {
        let Some(name) = toolchain.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        // A channel names a toolchain with or without the host, as in 1.94.1 or stable
        let is_wanted = wanted.iter().any(|channel| {
            name.strip_prefix(channel.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
        });
        if is_wanted {
            continue;
        }
        let hash = rustup_home.join("update-hashes").join(name);
        unused.push(toolchain);
        if hash.is_file() {
            unused.push(hash);
        }
    }
    unused.sort();
    unused
}

/// The default toolchain and the ones set for a folder. `None` when the settings cannot be
/// read, since then no toolchain is known to be unused.
fn configured(rustup_home: &Path) -> Option<HashSet<String>> {
    let settings = fs::read_to_string(rustup_home.join("settings.toml")).ok()?;
    let settings: Table = settings.parse().ok()?;
    let mut wanted: HashSet<String> = HashSet::new();
    wanted.insert(settings.get("default_toolchain")?.as_str()?.to_owned());
    if let Some(overrides) = settings.get("overrides").and_then(|value| value.as_table()) {
        wanted.extend(
            overrides
                .values()
                .filter_map(|toolchain| toolchain.as_str().map(str::to_owned)),
        );
    }
    Some(wanted)
}

/// The channels of the pin files under the roots. Build output and dependencies are not searched.
fn pinned(roots: &[PathBuf]) -> HashSet<String> {
    let mut channels: HashSet<String> = HashSet::new();
    let mut pending: Vec<(PathBuf, usize)> = roots.iter().map(|root| (root.clone(), 0)).collect();
    while let Some((folder, depth)) = pending.pop() {
        channels.extend(
            PIN_FILES
                .iter()
                .filter_map(|name| fs::read_to_string(folder.join(name)).ok())
                .filter_map(|pin| channel(&pin)),
        );
        if depth == SEARCH_DEPTH {
            continue;
        }
        pending.extend(
            cargo::folders(&folder)
                .into_iter()
                .filter(|inner| !inner.ends_with(".git") && !inner.ends_with("node_modules"))
                .filter(|inner| !cargo::is_target(inner))
                .map(|inner| (inner, depth + 1)),
        );
    }
    channels
}

/// The channel a pin file asks for. The file is TOML, or in its old form one line with the channel.
fn channel(pin: &str) -> Option<String> {
    if let Ok(table) = pin.parse::<Table>() {
        let channel = table.get("toolchain")?.get("channel")?.as_str()?;
        return Some(channel.to_owned());
    }
    let line = pin.lines().map(str::trim).find(|line| !line.is_empty())?;
    Some(line.to_owned())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn a_toolchain_stays_when_it_is_the_default_set_for_a_folder_pinned_or_linked() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let rustup = home.join(".rustup");
        let host = "aarch64-apple-darwin";
        let settings = format!(
            "default_toolchain = \"stable-{host}\"\n[overrides]\n\"/x\" = \"1.80.0-{host}\"\n"
        );
        write(&rustup.join("settings.toml"), &settings);
        for name in [
            "stable",
            "1.80.0",
            "1.94.1",
            "1.94",
            "1.70.0",
            "nightly-2026-01-02",
            "beta",
        ] {
            write(
                &rustup.join(format!("toolchains/{name}-{host}/bin/rustc")),
                "",
            );
            write(&rustup.join(format!("update-hashes/{name}-{host}")), "hash");
        }
        symlink(home.join("sdk"), rustup.join("toolchains/solana")).unwrap();

        let code = home.join("code");
        let pin = "[toolchain]\nchannel = \"1.94.1\"\ncomponents = [\"clippy\"]\n";
        write(&code.join("app/rust-toolchain.toml"), pin);
        write(&code.join("old/rust-toolchain"), "nightly-2026-01-02\n");
        write(&code.join("app/node_modules/x/rust-toolchain"), "beta\n");
        let tag = "Signature: 8a477f597d28d172789f06886806bc55\n# created by cargo\n";
        write(&code.join("app/target/CACHEDIR.TAG"), tag);
        write(
            &code.join("app/target/package/x/rust-toolchain"),
            "1.70.0\n",
        );

        let names: Vec<String> = unused(&rustup, &[code])
            .iter()
            .map(|path| path.strip_prefix(&rustup).unwrap().display().to_string())
            .collect();
        assert_eq!(
            names,
            [
                format!("toolchains/1.70.0-{host}"),
                format!("toolchains/1.94-{host}"),
                format!("toolchains/beta-{host}"),
                format!("update-hashes/1.70.0-{host}"),
                format!("update-hashes/1.94-{host}"),
                format!("update-hashes/beta-{host}"),
            ],
            "a pin in dependencies or build output does not count"
        );
    }

    #[test]
    fn nothing_is_unused_when_the_settings_cannot_be_read() {
        let home = tempfile::tempdir().unwrap();
        let rustup = home.path().join(".rustup");
        write(&rustup.join("toolchains/beta-x/bin/rustc"), "");
        assert_eq!(unused(&rustup, &[]), [] as [PathBuf; 0]);
    }
}
