//! The checklist that picks which steps run, and the typed prompt used without a terminal.

use std::{
    fmt::Write as _,
    fs::File,
    io::{self, BufRead, IsTerminal, Read, Write as _},
    mem::{self, MaybeUninit},
    os::fd::AsRawFd,
};

use crate::ui::{self, Answers, Paint};

const HELP: &str = "↑↓ or j k move, space ticks, a ticks all, enter takes, q quits";

const PROMPT: &str = "Take which? numbers like 1 3 5-7, all, or none";

const PASTE_START: &[u8] = b"\x1b[200~";

const PASTE_END: &[u8] = b"\x1b[201~";

/// How long to wait for the rest of an arrow key after its escape byte.
const ESCAPE_WAIT_MS: libc::c_int = 30;

/// One step in the checklist: its line, and the lines shown under it, such as what it keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) line: String,
    pub(crate) below: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Key {
    Up,
    Down,
    Toggle,
    All,
    Confirm,
    Cancel,
    Other,
}

/// Where the checklist is after a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Answer {
    Open,
    /// The indexes of the ticked rows, in order.
    Taken(Vec<usize>),
    Cancelled,
}

/// The cursor and the ticks of a checklist, with no terminal attached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Checklist {
    cursor: usize,
    ticked: Vec<bool>,
}

impl Checklist {
    /// A checklist of `len` rows, none ticked.
    pub(crate) fn new(len: usize) -> Self {
        Self {
            cursor: 0,
            ticked: vec![false; len],
        }
    }

    pub(crate) fn press(&mut self, key: Key) -> Answer {
        let len = self.ticked.len();
        match key {
            Key::Up if len > 0 => {
                self.cursor = (self.cursor + len - 1) % len;
            }
            Key::Down if len > 0 => {
                self.cursor = (self.cursor + 1) % len;
            }
            Key::Toggle => {
                if let Some(tick) = self.ticked.get_mut(self.cursor) {
                    *tick = !*tick;
                }
            }
            Key::All => {
                let every = self.ticked.iter().all(|tick| *tick);
                self.ticked.fill(!every);
            }
            Key::Confirm => return Answer::Taken(self.taken()),
            Key::Cancel => return Answer::Cancelled,
            Key::Up | Key::Down | Key::Other => {}
        }
        Answer::Open
    }

    fn taken(&self) -> Vec<usize> {
        self.ticked
            .iter()
            .enumerate()
            .filter_map(|(index, tick)| tick.then_some(index))
            .collect()
    }
}

/// The keys in some bytes from the terminal.
fn decode(bytes: &[u8]) -> Vec<Key> {
    let mut keys: Vec<Key> = Vec::new();
    let mut rest = bytes;
    while let Some(&first) = rest.first() {
        let (key, used) = match rest {
            [0x1b, b'[' | b'O', b'A', ..] => (Key::Up, 3),
            [0x1b, b'[' | b'O', b'B', ..] => (Key::Down, 3),
            [0x1b, b'[' | b'O', _, ..] => (Key::Other, 3),
            _ => (byte_key(first), 1),
        };
        keys.push(key);
        rest = rest.get(used..).unwrap_or_default();
    }
    keys
}

/// Where `mark` starts in `bytes`.
fn find(bytes: &[u8], mark: &[u8]) -> Option<usize> {
    bytes.windows(mark.len()).position(|window| window == mark)
}

/**
 * Turns what the terminal sends into keys, so that only a key pressed on its own can tick or
 * take. Text between the marks of a bracketed paste is dropped. A read that holds more than
 * one key, as a paste without marks or a burst of typing gives, keeps only the keys that move
 * or quit, so pasting `cargo clean` with its newline can neither tick every row nor confirm
 **/
#[derive(Debug, Default)]
pub(crate) struct Decoder {
    pasting: bool,
    /// The end of a paste, which may hold the first bytes of a split end mark.
    carry: Vec<u8>,
}

impl Decoder {
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Vec<Key> {
        if bytes.is_empty() {
            // The end of input
            return vec![Key::Cancel];
        }
        let mut input = mem::take(&mut self.carry);
        input.extend_from_slice(bytes);
        let mut typed: Vec<u8> = Vec::new();
        let mut rest = input.as_slice();
        loop {
            let mark = if self.pasting { PASTE_END } else { PASTE_START };
            let Some(at) = find(rest, mark) else {
                if self.pasting {
                    let kept = rest.len().saturating_sub(PASTE_END.len() - 1);
                    self.carry = rest.get(kept..).unwrap_or_default().to_vec();
                } else {
                    typed.extend_from_slice(rest);
                }
                break;
            };
            if !self.pasting {
                typed.extend_from_slice(rest.get(..at).unwrap_or_default());
            }
            self.pasting = !self.pasting;
            rest = rest.get(at + mark.len()..).unwrap_or_default();
        }
        let mut keys = decode(&typed);
        if keys.len() > 1 {
            keys.retain(|key| matches!(key, Key::Up | Key::Down | Key::Cancel));
        }
        keys
    }
}

fn byte_key(byte: u8) -> Key {
    match byte {
        b'k' => Key::Up,
        b'j' => Key::Down,
        b' ' => Key::Toggle,
        b'a' => Key::All,
        b'\r' | b'\n' => Key::Confirm,
        // Esc, q, Ctrl-C and Ctrl-D
        0x1b | b'q' | 0x03 | 0x04 => Key::Cancel,
        _ => Key::Other,
    }
}

/// The rows picked on `0..count` from text such as `1 3 5-7`, `all` or `none`, counted from 1.
pub(crate) fn parse_selection(text: &str, count: usize) -> Result<Vec<usize>, String> {
    let words: Vec<&str> = text
        .split(|letter: char| letter.is_whitespace() || letter == ',')
        .filter(|word| !word.is_empty())
        .collect();
    match words.as_slice() {
        [] | ["none"] => return Ok(Vec::new()),
        ["all"] => return Ok((0..count).collect()),
        _ => {}
    }
    let number = |word: &str| -> Result<usize, String> {
        match word.parse::<usize>() {
            Ok(number) if (1..=count).contains(&number) => Ok(number - 1),
            Ok(_) => Err(format!("{word} is not between 1 and {count}")),
            Err(_) => Err(format!("{word} is not a number")),
        }
    };
    let mut picked: Vec<usize> = Vec::new();
    for word in words {
        match word.split_once('-') {
            Some((first, last)) => {
                let (first, last) = (number(first)?, number(last)?);
                if first > last {
                    return Err(format!("{word} counts down"));
                }
                picked.extend(first..=last);
            }
            None => picked.push(number(word)?),
        }
    }
    picked.sort_unstable();
    picked.dedup();
    Ok(picked)
}

/// Whether the lines under each row fit in `height` lines of terminal with the rest.
fn shows_below(rows: &[Row], footer: &[String], height: usize) -> bool {
    let below: usize = rows.iter().map(|row| row.below.len()).sum();
    1 + rows.len() + below + footer.len() < height
}

/// The lines of the checklist. When the rows do not fit in `height`, only those around the
/// cursor are drawn.
pub(crate) fn render(
    rows: &[Row],
    footer: &[String],
    state: &Checklist,
    height: usize,
    paint: Paint,
) -> Vec<String> {
    let mut lines = vec![paint.dim(HELP)];
    let below = shows_below(rows, footer, height);
    // The help line, the footer, and a line each for the rows hidden above and below
    let room = height.saturating_sub(4 + footer.len()).max(1);
    let (first, last) = if below || rows.len() <= room {
        (0, rows.len())
    } else {
        let first = state.cursor.saturating_sub(room / 2).min(rows.len() - room);
        (first, first + room)
    };
    if first > 0 {
        lines.push(paint.dim(&format!("      {first} more above")));
    }
    for (index, row) in rows.iter().enumerate().take(last).skip(first) {
        let pointer = if index == state.cursor {
            paint.pink("›")
        } else {
            " ".to_owned()
        };
        let tick = if state.ticked.get(index).copied().unwrap_or(false) {
            paint.green("[x]")
        } else {
            "[ ]".to_owned()
        };
        lines.push(format!("{pointer} {tick} {}", row.line));
        if below {
            lines.extend(row.below.iter().cloned());
        }
    }
    if last < rows.len() {
        lines.push(paint.dim(&format!("      {} more below", rows.len() - last)));
    }
    lines.extend(footer.iter().cloned());
    lines
}

/// Asks which rows to take: a checklist on a terminal, a typed answer otherwise. `None` when
/// the user quits. No terminal at all takes nothing.
pub(crate) fn pick(
    rows: &[Row],
    footer: &[String],
    answers: &Answers,
    paint: Paint,
) -> Option<Vec<usize>> {
    let Ok(terminal) = File::options().read(true).write(true).open(answers.tty()) else {
        return Some(Vec::new());
    };
    if terminal.is_terminal() {
        match checklist(rows, footer, terminal, paint) {
            Ok(answer) => return answer,
            Err(error) => ui::note(&format!("the checklist failed: {error}")),
        }
    } else {
        // A pipe opened again through /dev/stdin is also a writer, held it keeps EOF away
        drop(terminal);
    }
    // A terminal echoes the answer, a file does not
    let picked = answers.read(|reader, terminal| typed(rows, footer, reader, !terminal, paint));
    Some(picked.unwrap_or_default())
}

fn typed(
    rows: &[Row],
    footer: &[String],
    answers: impl BufRead,
    echo: bool,
    paint: Paint,
) -> Vec<usize> {
    for (index, row) in rows.iter().enumerate() {
        ui::say(&format!("{:>4}  {}", index + 1, row.line));
        for line in &row.below {
            ui::say(line);
        }
    }
    for line in footer {
        ui::say(line);
    }
    let mut answers = answers.lines();
    loop {
        let mut out = io::stdout();
        let asked = write!(out, "{} {PROMPT} ", paint.pink("?"));
        if asked.and_then(|()| out.flush()).is_err() {
            return Vec::new();
        }
        let Some(Ok(answer)) = answers.next() else {
            ui::say("");
            return Vec::new();
        };
        if echo {
            ui::say(&answer);
        }
        match parse_selection(&answer, rows.len()) {
            Ok(picked) => return picked,
            Err(error) => ui::say(&format!("  {}", paint.red(&error))),
        }
    }
}

fn checklist(
    rows: &[Row],
    footer: &[String],
    mut terminal: File,
    paint: Paint,
) -> io::Result<Option<Vec<usize>>> {
    let height = Raw::height(&terminal);
    if !shows_below(rows, footer, height) {
        // Too long to draw under each row, so the kept items stay above the checklist
        for row in rows.iter().filter(|row| !row.below.is_empty()) {
            writeln!(terminal, "      {}", row.line)?;
            for line in &row.below {
                writeln!(terminal, "{line}")?;
            }
        }
    }
    let raw = Raw::enter(&terminal)?;
    let mut state = Checklist::new(rows.len());
    let mut decoder = Decoder::default();
    let mut drawn = 0;
    loop {
        let lines = render(rows, footer, &state, height, paint);
        let mut frame = String::new();
        if drawn > 1 {
            let _ = write!(frame, "\x1b[{}A", drawn - 1);
        }
        frame.push_str("\r\x1b[J");
        frame.push_str(&lines.join("\r\n"));
        terminal.write_all(frame.as_bytes())?;
        terminal.flush()?;
        drawn = lines.len();
        let keys = decoder.feed(&raw.read(&mut terminal)?);
        let answer = keys
            .into_iter()
            .map(|key| state.press(key))
            .find(|answer| *answer != Answer::Open);
        match answer {
            None | Some(Answer::Open) => {}
            Some(Answer::Taken(picked)) => {
                drop(raw);
                writeln!(terminal)?;
                return Ok(Some(picked));
            }
            Some(Answer::Cancelled) => {
                drop(raw);
                writeln!(terminal)?;
                return Ok(None);
            }
        }
    }
}

/**
 * The terminal in raw mode, put back as it was when dropped, which a panic does too. Signals
 * are off, so Ctrl-C comes in as a key and quits through the same path. The cursor is hidden
 * and lines do not wrap, so each redraw knows how many lines to go back up. Bracketed paste is
 * on, so the terminal marks a paste and the decoder can drop it
 **/
#[derive(Debug)]
struct Raw {
    fd: libc::c_int,
    saved: libc::termios,
}

impl Raw {
    fn enter(terminal: &File) -> io::Result<Self> {
        let fd = terminal.as_raw_fd();
        let mut saved = MaybeUninit::<libc::termios>::zeroed();
        // SAFETY: fd is open for the life of `terminal`, and saved points to a termios
        if unsafe { libc::tcgetattr(fd, saved.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: tcgetattr succeeded, so it filled the buffer
        let saved = unsafe { saved.assume_init() };
        let mut raw = saved;
        raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN);
        raw.c_iflag &= !(libc::IXON | libc::ICRNL);
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        // SAFETY: fd is open, and raw is a termios built from the one the terminal gave
        if unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &raw const raw) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut out = terminal;
        let _ = out.write_all(b"\x1b[?25l\x1b[?7l\x1b[?2004h");
        Ok(Self { fd, saved })
    }

    /// The rows of the terminal, or 24 when it does not say.
    fn height(terminal: &File) -> usize {
        let mut size = MaybeUninit::<libc::winsize>::zeroed();
        // SAFETY: the fd is open and TIOCGWINSZ writes one winsize to the pointer
        let asked =
            unsafe { libc::ioctl(terminal.as_raw_fd(), libc::TIOCGWINSZ, size.as_mut_ptr()) };
        if asked != 0 {
            return 24;
        }
        // SAFETY: the ioctl succeeded, so it filled the buffer
        let size = unsafe { size.assume_init() };
        match size.ws_row {
            0 => 24,
            rows => usize::from(rows),
        }
    }

    fn read(&self, terminal: &mut File) -> io::Result<Vec<u8>> {
        let mut bytes = [0_u8; 64];
        let mut read = terminal.read(&mut bytes)?;
        if bytes.get(..read) == Some(&[0x1b][..]) {
            // An arrow key sends its bytes together, an escape alone gets no more
            let mut waiting = libc::pollfd {
                fd: self.fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: waiting is one live pollfd, as the count of 1 says
            if unsafe { libc::poll(&raw mut waiting, 1, ESCAPE_WAIT_MS) } > 0 {
                read += terminal.read(&mut bytes[read..])?;
            }
        }
        Ok(bytes.get(..read).unwrap_or_default().to_vec())
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        // SAFETY: fd stays open while the File that lent it lives, which outlives this guard
        unsafe {
            libc::tcsetattr(self.fd, libc::TCSAFLUSH, &raw const self.saved);
        }
        let restore = b"\x1b[?25h\x1b[?7h\x1b[?2004l";
        // SAFETY: the buffer is live for the length given
        unsafe {
            libc::write(self.fd, restore.as_ptr().cast(), restore.len());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    #[cfg(target_os = "linux")]
    use std::{sync::mpsc, thread, time::Duration};

    use super::*;
    use crate::ui::Color;

    fn rows(count: usize) -> Vec<Row> {
        (1..=count)
            .map(|index| Row {
                line: format!("step {index}"),
                below: vec![format!("    kept {index}")],
            })
            .collect()
    }

    /// The answers come from a pipe opened again by its path, as with `RECLAIM_TTY=/dev/stdin`.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_wrong_typed_answer_then_the_end_of_the_pipe_takes_nothing() {
        let (reader, mut writer) = io::pipe().unwrap();
        writer.write_all(b"9\n").unwrap();
        drop(writer);
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let answers = Answers::new(PathBuf::from(format!(
                "/proc/self/fd/{}",
                reader.as_raw_fd()
            )));
            let picked = pick(&rows(2), &[], &answers, Paint(Color::Off));
            sender.send(picked).unwrap();
            drop(reader);
        });
        let picked = receiver.recv_timeout(Duration::from_secs(20));
        assert_eq!(
            picked,
            Ok(Some(Vec::new())),
            "a wrong answer then EOF must end"
        );
    }

    #[test]
    fn a_selection_takes_numbers_and_ranges() {
        assert_eq!(parse_selection("1 3 5-7", 8), Ok(vec![0, 2, 4, 5, 6]));
        assert_eq!(parse_selection("3,1 1", 3), Ok(vec![0, 2]));
        assert_eq!(parse_selection("all", 3), Ok(vec![0, 1, 2]));
        assert_eq!(parse_selection("none", 3), Ok(vec![]));
        assert_eq!(parse_selection("  ", 3), Ok(vec![]));
    }

    #[test]
    fn a_bad_selection_says_what_is_wrong() {
        for (text, wrong) in [
            ("0", "not between"),
            ("9", "not between"),
            ("x", "not a number"),
            ("3-1", "counts down"),
            ("2-", "not a number"),
            ("all 1", "not a number"),
        ] {
            let error = parse_selection(text, 4).unwrap_err();
            assert!(error.contains(wrong), "{text}: {error}");
        }
    }

    #[test]
    fn nothing_is_ticked_at_first() {
        let mut state = Checklist::new(3);
        assert_eq!(state.press(Key::Confirm), Answer::Taken(vec![]));
    }

    #[test]
    fn keys_move_and_tick() {
        let mut state = Checklist::new(3);
        for key in [Key::Down, Key::Toggle, Key::Down, Key::Down, Key::Toggle] {
            assert_eq!(state.press(key), Answer::Open);
        }
        assert_eq!(
            state.press(Key::Confirm),
            Answer::Taken(vec![0, 1]),
            "down wraps to the top"
        );
        assert_eq!(state.press(Key::Up), Answer::Open);
        assert_eq!(state.press(Key::Toggle), Answer::Open);
        assert_eq!(
            state.press(Key::Confirm),
            Answer::Taken(vec![0, 1, 2]),
            "up wraps to the bottom"
        );
        assert_eq!(state.press(Key::Toggle), Answer::Open);
        assert_eq!(
            state.press(Key::Confirm),
            Answer::Taken(vec![0, 1]),
            "space unticks"
        );
    }

    #[test]
    fn a_ticks_all_then_none() {
        let mut state = Checklist::new(3);
        state.press(Key::Toggle);
        state.press(Key::All);
        assert_eq!(state.press(Key::Confirm), Answer::Taken(vec![0, 1, 2]));
        state.press(Key::All);
        assert_eq!(state.press(Key::Confirm), Answer::Taken(vec![]));
    }

    #[test]
    fn quitting_takes_nothing() {
        let mut state = Checklist::new(2);
        state.press(Key::Toggle);
        assert_eq!(state.press(Key::Other), Answer::Open);
        assert_eq!(state.press(Key::Cancel), Answer::Cancelled);
    }

    #[test]
    fn an_empty_checklist_does_not_move() {
        let mut state = Checklist::new(0);
        for key in [Key::Up, Key::Down, Key::Toggle, Key::All] {
            assert_eq!(state.press(key), Answer::Open);
        }
        assert_eq!(state.press(Key::Confirm), Answer::Taken(vec![]));
    }

    fn feed(bytes: &[u8]) -> Vec<Key> {
        Decoder::default().feed(bytes)
    }

    #[test]
    fn bytes_become_keys() {
        for (bytes, key) in [
            (&b"\x1b[A"[..], Key::Up),
            (b"\x1bOB", Key::Down),
            (b"k", Key::Up),
            (b"j", Key::Down),
            (b" ", Key::Toggle),
            (b"a", Key::All),
            (b"\r", Key::Confirm),
            (b"\x1b", Key::Cancel),
            (b"q", Key::Cancel),
            (b"\x03", Key::Cancel),
            (b"", Key::Cancel),
            (b"3", Key::Other),
            (b"\x1b[C", Key::Other),
            (b"x", Key::Other),
        ] {
            assert_eq!(feed(bytes), [key], "{bytes:?}");
        }
    }

    #[test]
    fn a_read_of_many_keys_only_moves_or_quits() {
        assert_eq!(feed(b"j \x1b[B3q"), [Key::Down, Key::Down, Key::Cancel]);
        assert_eq!(feed(b" \r"), [], "a burst must not tick or confirm");
        assert_eq!(feed(b" \x1b"), [Key::Cancel]);
    }

    #[test]
    fn a_paste_ticks_nothing_and_takes_nothing() {
        let mut state = Checklist::new(3);
        let mut decoder = Decoder::default();
        for key in decoder.feed(b"cargo clean\n") {
            assert_eq!(state.press(key), Answer::Open, "{key:?}");
        }
        assert_eq!(state.press(Key::Confirm), Answer::Taken(vec![]));
    }

    #[test]
    fn a_bracketed_paste_is_dropped() {
        let mut decoder = Decoder::default();
        assert_eq!(decoder.feed(b"\x1b[200~a\r\x1b[201~"), []);
        // A paste over three reads, with its end mark split
        assert_eq!(decoder.feed(b"\x1b[200~ a"), []);
        assert_eq!(decoder.feed(b"\r\x1b[2"), []);
        assert_eq!(decoder.feed(b"01~"), []);
        assert_eq!(
            decoder.feed(b" "),
            [Key::Toggle],
            "keys after the paste count"
        );
        assert_eq!(decoder.feed(b"j\x1b[200~\r\x1b[201~"), [Key::Down]);
    }

    #[test]
    fn digits_do_nothing() {
        let mut state = Checklist::new(3);
        let mut decoder = Decoder::default();
        // One read per key as a terminal gives them, then a read of two keys
        for bytes in [&b"1"[..], b"2", b"12", b"3"] {
            for key in decoder.feed(bytes) {
                assert_eq!(key, Key::Other, "{bytes:?}");
                assert_eq!(state.press(key), Answer::Open, "{bytes:?}");
            }
        }
        assert_eq!(decoder.feed(b"12"), [], "a read of many keys drops digits");
        state.press(Key::Toggle);
        assert_eq!(
            state.press(Key::Confirm),
            Answer::Taken(vec![0]),
            "the cursor stayed on the first row"
        );
    }

    #[test]
    fn typing_asks_again_after_a_mistake() {
        let rows = rows(4);
        let paint = Paint(Color::Off);
        let answers = io::Cursor::new("x\n5\n2-3\n");
        assert_eq!(typed(&rows, &[], answers, false, paint), [1, 2]);
        let answers = io::Cursor::new("x\n");
        assert_eq!(
            typed(&rows, &[], answers, false, paint),
            Vec::<usize>::new(),
            "the end of input takes nothing"
        );
    }

    #[test]
    fn no_terminal_takes_nothing() {
        let missing = Answers::new(PathBuf::from("/nonexistent/tty"));
        assert_eq!(
            pick(&rows(2), &[], &missing, Paint(Color::Off)),
            Some(vec![])
        );
    }

    #[test]
    fn the_checklist_draws_ticks_the_cursor_and_kept_lines() {
        let paint = Paint(Color::Off);
        let mut state = Checklist::new(2);
        state.press(Key::Toggle);
        state.press(Key::Down);
        let footer = vec!["nothing to do: a".to_owned()];
        let lines = render(&rows(2), &footer, &state, 40, paint);
        assert_eq!(
            lines[1..],
            [
                "  [x] step 1",
                "    kept 1",
                "› [ ] step 2",
                "    kept 2",
                "nothing to do: a"
            ]
        );
    }

    #[test]
    fn a_short_terminal_draws_the_rows_around_the_cursor() {
        let paint = Paint(Color::Off);
        let mut state = Checklist::new(30);
        for _ in 0..15 {
            state.press(Key::Down);
        }
        let lines = render(&rows(30), &[], &state, 10, paint);
        assert!(lines.len() <= 10, "{lines:?}");
        assert!(
            lines.iter().any(|line| line == "› [ ] step 16"),
            "{lines:?}"
        );
        assert!(lines.iter().all(|line| !line.contains("kept")), "{lines:?}");
        assert!(
            lines.iter().any(|line| line.contains("more above")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("more below")),
            "{lines:?}"
        );
    }
}
