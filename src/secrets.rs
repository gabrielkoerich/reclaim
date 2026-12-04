//! Tells a key or a secret from the files around it, by name and by a look at how it starts.

use std::{
    fs::{self, File},
    io::Read,
    path::Path,
};

/// File names that are a private key whatever they hold.
const NAMES: [&str; 5] = ["id_rsa", "id_ed25519", "id_ecdsa", "id_dsa", "wallet.dat"];

/// Endings of key stores, encrypted files and wallet keys.
const ENDINGS: [&str; 8] = [
    ".age",
    ".agekey",
    ".kdbx",
    ".p12",
    ".pfx",
    ".keystore",
    ".jks",
    "-keypair.json",
];

/// Endings that are a key only when the file says so: a `.pem` is often a public certificate.
const SNIFFED: [&str; 3] = [".pem", ".key", ".asc"];

/// What a private key starts with, in PEM, OpenSSH, PGP and age files.
const MARKERS: [&str; 2] = ["PRIVATE KEY", "AGE-SECRET-KEY-"];

/// Environment files that hold no secret, by convention.
const EXAMPLES: [&str; 3] = [".env.example", ".env.sample", ".env.template"];

/// How much of a file is read to look for a marker.
const SNIFF_BYTES: usize = 4096;

/// A file larger than this is not a settings file, and is not read for secrets.
const SCANNED_BYTES: u64 = 256 * 1024;

/// Whether the file at `path` is a private key, a key store, an encrypted file or a `.env`.
pub(crate) fn is_secret(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let is_env = (name == ".env" || name.starts_with(".env.")) && !EXAMPLES.contains(&name);
    if is_env || NAMES.contains(&name) || ENDINGS.iter().any(|ending| name.ends_with(ending)) {
        return true;
    }
    SNIFFED.iter().any(|ending| name.ends_with(ending)) && starts_like_a_key(path)
}

/// Whether a small text file holds a token, a password or a private key, by the gitleaks rules.
pub(crate) fn holds_secret(path: &Path) -> bool {
    let is_small = path
        .metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() <= SCANNED_BYTES);
    if !is_small {
        return false;
    }
    fs::read_to_string(path).is_ok_and(|text| secret_redact::standard().contains_secret(&text))
}

fn starts_like_a_key(path: &Path) -> bool {
    let mut start = [0_u8; SNIFF_BYTES];
    let Ok(read) = File::open(path).and_then(|mut file| file.read(&mut start)) else {
        // Not readable, so it cannot be ruled out
        return true;
    };
    let text = String::from_utf8_lossy(&start[..read]);
    MARKERS.iter().any(|marker| text.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret(name: &str, content: &str) -> bool {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join(name);
        fs::write(&path, content).unwrap();
        is_secret(&path)
    }

    #[test]
    fn keys_and_key_stores_are_secrets_by_name() {
        for name in [
            "id_ed25519",
            "id_rsa",
            "backup.age",
            "dotfiles.agekey",
            "vault.kdbx",
            "cert.p12",
            "release.keystore",
            "deployer-keypair.json",
            "wallet.dat",
            ".env",
            ".env.production",
        ] {
            assert!(secret(name, "anything"), "{name} was not seen as a secret");
        }
    }

    #[test]
    fn a_settings_file_with_a_token_holds_a_secret() {
        let folder = tempfile::tempdir().unwrap();
        let settings = folder.path().join("local.settings.json");
        let token = format!("ghp_{}", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8");
        fs::write(&settings, format!("{{\"github\": \"{token}\"}}")).unwrap();
        assert!(holds_secret(&settings), "a GitHub token was not found");

        let plain = folder.path().join("settings.json");
        fs::write(&plain, "{\"theme\": \"dark\", \"token\": \"$TOKEN\"}").unwrap();
        assert!(!holds_secret(&plain), "a placeholder is not a secret");
        assert!(!holds_secret(&folder.path().join("missing.json")));
    }

    #[test]
    fn ordinary_files_are_not_secrets() {
        for name in [
            "id_ed25519.pub",
            ".env.example",
            "main.rs",
            "keypair.json.md",
            "age.txt",
        ] {
            assert!(!secret(name, "anything"), "{name} was seen as a secret");
        }
    }

    #[test]
    fn a_pem_or_key_file_is_a_secret_only_when_it_holds_a_private_key() {
        // Built from parts, so no scanner takes this file for one that holds a key
        let armor = |kind: &str| format!("-----BEGIN {kind}-----\nb3BlbnNz\n");
        let private = "PRIVATE KEY";
        let certificate = "-----BEGIN CERTIFICATE-----\nMIIB\n";
        assert!(secret("server.pem", &armor(&format!("OPENSSH {private}"))));
        assert!(secret("server.key", &armor(&format!("RSA {private}"))));
        assert!(secret("identity.key", "AGE-SECRET-KEY-1QQQ\n"));
        assert!(secret(
            "signing.asc",
            &armor(&format!("PGP {private} BLOCK"))
        ));
        assert!(
            !secret("cacert.pem", certificate),
            "a public certificate is not a secret"
        );
        assert!(!secret(
            "public.asc",
            "-----BEGIN PGP PUBLIC KEY BLOCK-----\n"
        ));
    }
}
