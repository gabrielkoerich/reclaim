//! Colors, paths shortened to `~`, and the yes or no prompt.

use std::{
    fmt::Write as _,
    fs::File,
    io::{self, BufRead, BufReader, Write as _},
    path::Path,
};

use crate::size::{Human, Size};

/// The colors of the flag, as 256-color codes, one per character of a title.
const RAINBOW: [u8; 8] = [196, 208, 226, 46, 51, 33, 129, 201];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Color {
    On,
    Off,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Paint(pub(crate) Color);

impl Paint {
    fn wrap(self, code: &str, text: &str) -> String {
        match self.0 {
            Color::On => format!("\x1b[{code}m{text}\x1b[0m"),
            Color::Off => text.to_owned(),
        }
    }

    pub(crate) fn bold(self, text: &str) -> String {
        self.wrap("1", text)
    }

    pub(crate) fn dim(self, text: &str) -> String {
        self.wrap("2", text)
    }

    pub(crate) fn red(self, text: &str) -> String {
        self.wrap("38;5;203", text)
    }

    pub(crate) fn green(self, text: &str) -> String {
        self.wrap("38;5;84", text)
    }

    pub(crate) fn yellow(self, text: &str) -> String {
        self.wrap("38;5;221", text)
    }

    pub(crate) fn pink(self, text: &str) -> String {
        self.wrap("38;5;213", text)
    }

    pub(crate) fn rainbow(self, text: &str) -> String {
        if self.0 == Color::Off {
            return text.to_owned();
        }
        let mut painted = String::new();
        for (character, color) in text.chars().zip(RAINBOW.iter().cycle()) {
            let _ = write!(painted, "\x1b[1;38;5;{color}m{character}");
        }
        painted.push_str("\x1b[0m");
        painted
    }

    /// `18.2G`, or `18.2G (frees 3.1G)` when clones outside keep most of the blocks.
    pub(crate) fn size(self, size: Size) -> String {
        let allocated = self.yellow(&Human(size.allocated).to_string());
        if size.is_mostly_shared() {
            let frees = self.yellow(&Human(size.frees).to_string());
            format!("{allocated} (frees {frees})")
        } else {
            allocated
        }
    }
}

/// Prints a line to standard output. A closed pipe, as with `| head`, is not an error.
pub(crate) fn say(line: &str) {
    let _ = writeln!(io::stdout(), "{line}");
}

/// Prints a line to standard error, for progress and errors.
pub(crate) fn note(line: &str) {
    let _ = writeln!(io::stderr(), "{line}");
}

/// The path with the home folder written as `~`.
pub(crate) fn short(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// Asks on the terminal and reads the answer from `tty`. No terminal means no.
pub(crate) fn confirm(question: &str, tty: &Path, paint: Paint) -> bool {
    let Ok(terminal) = File::open(tty) else {
        return false;
    };
    let mut out = io::stdout();
    let asked = write!(
        out,
        "  {} {question} {} ",
        paint.pink("?"),
        paint.pink("[y/N]")
    );
    if asked.and_then(|()| out.flush()).is_err() {
        return false;
    }
    let mut answer = String::new();
    if BufReader::new(terminal).read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim_start().chars().next(), Some('y' | 'Y'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_replaces_only_a_leading_home() {
        let home = Path::new("/Users/someone");
        assert_eq!(
            short(Path::new("/Users/someone/.cache/uv"), home),
            "~/.cache/uv"
        );
        assert_eq!(short(home, home), "~");
        assert_eq!(
            short(Path::new("/opt/Users/someone"), home),
            "/opt/Users/someone"
        );
    }

    #[test]
    fn size_shows_what_it_frees_only_when_that_differs() {
        let paint = Paint(Color::Off);
        let megabyte = 1024 * 1024;
        let plain = Size {
            allocated: megabyte,
            unique: megabyte,
            frees: megabyte,
        };
        let cloned = Size {
            allocated: 10 * megabyte,
            unique: 5 * megabyte,
            frees: megabyte,
        };
        assert_eq!(paint.size(plain), "1.0M");
        assert_eq!(paint.size(cloned), "10.0M (frees 1.0M)");
    }

    #[test]
    fn no_escape_codes_without_color() {
        let paint = Paint(Color::Off);
        assert_eq!(paint.rainbow("caches"), "caches");
        assert!(
            Paint(Color::On)
                .rainbow("caches")
                .contains("\x1b[1;38;5;196mc")
        );
    }

    #[test]
    fn a_missing_terminal_answers_no() {
        let missing = Path::new("/nonexistent/tty");
        assert!(!confirm("trash it", missing, Paint(Color::Off)));
    }
}
