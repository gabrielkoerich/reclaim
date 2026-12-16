//! Colors, paths shortened to `~`, and the yes or no prompt.

use std::{
    fmt::Write as _,
    fs::File,
    io::{self, BufRead, BufReader, IsTerminal, Write as _},
    mem::MaybeUninit,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::size::{Human, Size};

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

    /// Bold green, as cargo prints `Compiling` and `Installing`.
    pub(crate) fn title(self, text: &str) -> String {
        self.wrap("1;32", text)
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

/// Lines held back and printed together, so steps that run at once never mix their lines.
#[derive(Debug, Default)]
pub(crate) struct Block {
    lines: Vec<String>,
}

impl Block {
    pub(crate) fn say(&mut self, line: &str) {
        self.lines.push(line.to_owned());
    }

    pub(crate) fn lines(self) -> Vec<String> {
        self.lines
    }

    /// Prints every line under one lock of standard output.
    pub(crate) fn print(self) {
        let _ = self.write_to(&mut io::stdout().lock());
    }

    pub(crate) fn write_to(self, out: &mut impl io::Write) -> io::Result<()> {
        let mut text = String::new();
        for line in self.lines {
            text.push_str(&line);
            text.push('\n');
        }
        out.write_all(text.as_bytes())?;
        out.flush()
    }
}

/// The frames of the loader, one braille dot moving around a cell.
const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

const FRAME_TIME: Duration = Duration::from_millis(80);

/// How many names still being measured the loader shows.
const SHOWN_PENDING: usize = 3;

#[derive(Debug)]
struct Progress {
    stopped: AtomicBool,
    total: usize,
    /// What is measured, such as `steps`.
    noun: &'static str,
    pending: Mutex<Vec<String>>,
}

/// A loader on standard error that counts what is measured and names what is still running.
#[derive(Debug)]
pub(crate) struct Spinner {
    progress: Arc<Progress>,
    animation: Option<JoinHandle<()>>,
}

impl Spinner {
    /// Starts the loader. Without a terminal it prints one line and stays quiet.
    pub(crate) fn start(names: Vec<String>, noun: &'static str, paint: Paint) -> Self {
        let progress = Arc::new(Progress {
            stopped: AtomicBool::new(false),
            total: names.len(),
            noun,
            pending: Mutex::new(names),
        });
        if !io::stderr().is_terminal() {
            note(&format!("measuring {} {noun}…", progress.total));
            return Self {
                progress,
                animation: None,
            };
        }
        let animation = {
            let progress = Arc::clone(&progress);
            thread::spawn(move || animate(&progress, paint))
        };
        Self {
            progress,
            animation: Some(animation),
        }
    }

    /// Marks one name as measured.
    pub(crate) fn done(&self, name: &str) {
        let mut pending = self.progress.pending.lock().expect("loader lock poisoned");
        if let Some(index) = pending.iter().position(|waiting| waiting == name) {
            pending.remove(index);
        }
    }

    /// Stops the loader and clears its line.
    pub(crate) fn finish(mut self) {
        self.progress.stopped.store(true, Ordering::Relaxed);
        if let Some(animation) = self.animation.take() {
            let _ = animation.join();
        }
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.progress.stopped.store(true, Ordering::Relaxed);
    }
}

fn animate(progress: &Progress, paint: Paint) {
    let mut error = io::stderr();
    for frame in FRAMES.iter().cycle() {
        if progress.stopped.load(Ordering::Relaxed) {
            break;
        }
        let (measured, names) = {
            let pending = progress.pending.lock().expect("loader lock poisoned");
            let mut names = pending
                .iter()
                .take(SHOWN_PENDING)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            if pending.len() > SHOWN_PENDING {
                let _ = write!(names, " and {} more", pending.len() - SHOWN_PENDING);
            }
            (progress.total - pending.len(), names)
        };
        let frame = paint.title(&frame.to_string());
        let line = format!(
            "measuring {measured}/{} {}…  {}",
            progress.total,
            progress.noun,
            paint.dim(&names)
        );
        let _ = write!(error, "\r\x1b[2K{frame} {line}");
        let _ = error.flush();
        thread::sleep(FRAME_TIME);
    }
    let _ = write!(error, "\r\x1b[2K");
    let _ = error.flush();
}

/// The local date of `time` as `2026-12-04`, or a dash when the clock cannot give one.
pub(crate) fn date(time: Option<SystemTime>) -> String {
    let seconds = time
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|since| libc::time_t::try_from(since.as_secs()).ok());
    let Some(seconds) = seconds else {
        return "-".to_owned();
    };
    let mut local = MaybeUninit::<libc::tm>::zeroed();
    // SAFETY: both pointers are to live values of the types localtime_r expects
    let filled = unsafe { libc::localtime_r(&raw const seconds, local.as_mut_ptr()) };
    if filled.is_null() {
        return "-".to_owned();
    }
    // SAFETY: localtime_r returned its buffer, so it filled it
    let local = unsafe { local.assume_init() };
    format!(
        "{:04}-{:02}-{:02}",
        local.tm_year + 1900,
        local.tm_mon + 1,
        local.tm_mday
    )
}

/// The path with the home folder written as `~`.
pub(crate) fn short(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// The terminal questions are asked on, read through one buffer, so an answer typed ahead for
/// the next question is not lost with the reader of the one before.
#[derive(Debug)]
pub(crate) struct Answers {
    tty: PathBuf,
    reader: Mutex<Option<(BufReader<File>, bool)>>,
}

impl Answers {
    pub(crate) fn new(tty: PathBuf) -> Self {
        Self {
            tty,
            reader: Mutex::new(None),
        }
    }

    pub(crate) fn tty(&self) -> &Path {
        &self.tty
    }

    /// Runs `read` on the reader of the terminal, opened on first use, with whether it is a
    /// terminal. `None` when it cannot be opened.
    pub(crate) fn read<T>(&self, read: impl FnOnce(&mut BufReader<File>, bool) -> T) -> Option<T> {
        let mut reader = self.reader.lock().unwrap_or_else(PoisonError::into_inner);
        if reader.is_none() {
            let file = File::open(&self.tty).ok()?;
            let terminal = file.is_terminal();
            *reader = Some((BufReader::new(file), terminal));
        }
        let (reader, terminal) = reader.as_mut()?;
        Some(read(reader, *terminal))
    }
}

/// Asks on the terminal and reads the answer. No terminal means no.
pub(crate) fn confirm(question: &str, answers: &Answers, paint: Paint) -> bool {
    answers
        .read(|reader, _| {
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
            if reader.read_line(&mut answer).is_err() {
                return false;
            }
            matches!(answer.trim_start().chars().next(), Some('y' | 'Y'))
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use std::fs;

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
    fn date_is_a_local_calendar_day() {
        let noon = UNIX_EPOCH + Duration::from_secs(365 * 24 * 60 * 60 + 12 * 60 * 60);
        assert_eq!(
            date(Some(noon)),
            "1971-01-01",
            "noon is the same day in most time zones"
        );
        assert_eq!(date(None), "-");
    }

    #[test]
    fn no_escape_codes_without_color() {
        assert_eq!(Paint(Color::Off).title("reclaim"), "reclaim");
        assert_eq!(
            Paint(Color::On).title("reclaim"),
            "\x1b[1;32mreclaim\x1b[0m"
        );
    }

    #[test]
    fn a_block_prints_its_lines_in_one_write() {
        let mut block = Block::default();
        block.say("one");
        block.say("two");
        let mut out: Vec<u8> = Vec::new();
        block.write_to(&mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "one\ntwo\n");
    }

    #[test]
    fn answers_typed_ahead_reach_the_next_question() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("answers");
        fs::write(&file, "n\ny\n").unwrap();
        let answers = Answers::new(file);
        let paint = Paint(Color::Off);
        assert!(!confirm("first", &answers, paint));
        assert!(
            confirm("second", &answers, paint),
            "the second line was lost"
        );
        assert!(!confirm("third", &answers, paint), "the end of input is no");
    }

    #[test]
    fn a_missing_terminal_answers_no() {
        let missing = Answers::new(PathBuf::from("/nonexistent/tty"));
        assert!(!confirm("trash it", &missing, Paint(Color::Off)));
    }
}
