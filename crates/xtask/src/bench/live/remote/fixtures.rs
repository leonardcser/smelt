//! The files, repositories and sessions of the other machine.

use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;

use protocol::{AssistantStep, Content, HistoryItem};
use smelt_core::lua::LuaRuntime;
use smelt_session::{Session, SessionStorage};

use crate::synth::save_session_with_transcript_records;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Saved sessions, all in the project `work`.
pub const SESSIONS: usize = 1_000;
/// The oldest one, with a long transcript.
pub const LONG_TITLE: &str = "zeppelin maintenance";
const LONG_TURNS: usize = 1_000;
/// The last words of its transcript.
pub const LONG_END: &str = "touchdown";
const FIRST_SESSION_MS: u64 = 1_700_000_000_000;
const FILES: usize = 20_000;
/// The only file whose name and text have these.
pub const NEEDLE_FILE: &str = "quixotic_walrus.rs";
pub const NEEDLE_TEXT: &str = "marzipan";
/// A file of 2 MiB.
pub const SOURCE: &str = "source.rs";
pub const SOURCE_LINES: usize = 40_000;

#[derive(Clone, Copy)]
pub enum Size {
    Small,
    Large,
    Huge,
}

impl Size {
    const ALL: [Self; 3] = [Self::Small, Self::Large, Self::Huge];

    pub fn name(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Large => "large",
            Self::Huge => "huge",
        }
    }

    /// Changed files, and the lines that each one gets.
    fn shape(self) -> (usize, usize) {
        match self {
            Self::Small => (5, 40),
            Self::Large => (200, 100),
            Self::Huge => (1_000, 400),
        }
    }

    /// The file and the number of the last line in the diff.
    pub fn last(self) -> (usize, usize) {
        let (files, lines) = self.shape();
        (files - 1, lines - 1)
    }

    /// A file and line in the middle of the diff, and the row that shows it.
    pub fn middle(self) -> (usize, usize, usize) {
        let (files, lines) = self.shape();
        let (file, line) = (files / 2, lines / 2);
        (file, line, file * (lines + FILE_ROWS) + FILE_ROWS + line)
    }
}

/// The rows of a file above its changed lines: its header, the start of the hunk,
/// and a fold between three lines on each side.
const FILE_ROWS: usize = 11;

/// How changed line `line` of file `file` starts.
pub fn changed(file: usize, line: usize) -> String {
    format!("let v{file:04}_{line:04}")
}

pub fn title(session: usize) -> String {
    match session {
        0 => LONG_TITLE.into(),
        _ => format!("task {session:04} {}", words(session * 7, 5).trim_end()),
    }
}

pub fn source_line(line: usize) -> String {
    format!("fn line_{line:06}()")
}

pub fn executable(path: &Path, text: &str) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
}

/// Text that compresses like source and prose do.
fn words(seed: usize, count: usize) -> String {
    const WORDS: [&str; 32] = [
        "the", "module", "returns", "an", "error", "when", "value", "is", "missing", "from",
        "config", "session", "store", "index", "query", "render", "buffer", "we", "should",
        "check", "whether", "path", "exists", "before", "reading", "it", "and", "then", "update",
        "cache", "for", "each",
    ];
    let mut state = (seed as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..count)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            format!("{} ", WORDS[(state >> 33) as usize % WORDS.len()])
        })
        .collect()
}

/// Write the home of the other machine, with the directories `places`.
pub fn write(home: &Path, places: &[&str]) -> Result<()> {
    let workspace = home.join("workspace");
    std::fs::create_dir_all(&workspace)?;
    for size in Size::ALL {
        if places.contains(&size.name()) {
            write_diff(&workspace.join(size.name()), size)?;
        }
    }
    if places.contains(&"work") {
        let work = workspace.join("work");
        write_work(&work)?;
        write_sessions(&home.join(".local/state/smelt"), &work)?;
    }
    Ok(())
}

fn git(dir: &Path, args: &[&str]) -> Result<()> {
    let status = Command::new("git")
        .args([
            "-c",
            "user.name=bench",
            "-c",
            "user.email=bench@example.invalid",
        ])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .current_dir(dir)
        .status()?;
    status.success().then_some(()).ok_or("git failed".into())
}

fn commit(dir: &Path) -> Result<()> {
    git(dir, &["init", "-q"])?;
    git(dir, &["add", "."])?;
    git(dir, &["commit", "-qm", "base"])
}

fn write_work(dir: &Path) -> Result<()> {
    for index in 0..FILES {
        let module = dir.join(format!("module{:03}", index / 100));
        if index % 100 == 0 {
            std::fs::create_dir_all(&module)?;
        }
        let text = format!("// {}\n", words(index, 12));
        std::fs::write(module.join(format!("part{:02}.rs", index % 100)), text)?;
    }
    let needle = format!("// {NEEDLE_TEXT}\n");
    std::fs::write(dir.join("module100").join(NEEDLE_FILE), needle)?;
    let mut source = String::new();
    for line in 1..=SOURCE_LINES {
        let words = words(line, 5);
        writeln!(source, "{} {{ /* {words}*/ }}", source_line(line))?;
    }
    std::fs::write(dir.join(SOURCE), source)?;
    commit(dir)
}

fn write_diff(dir: &Path, size: Size) -> Result<()> {
    let (files, lines) = size.shape();
    let path = |file: usize| dir.join(format!("src{:02}/file{file:04}.rs", file / 50));
    let base: String = (0..60)
        .map(|n| format!("// {n} {}\n", words(n, 8)))
        .collect();
    for file in 0..files {
        std::fs::create_dir_all(path(file).parent().ok_or("no parent")?)?;
        std::fs::write(path(file), &base)?;
    }
    commit(dir)?;
    for file in 0..files {
        let mut text = base.clone();
        for line in 0..lines {
            let value = words(file * lines + line, 6);
            writeln!(text, "{} = \"{value}\";", changed(file, line))?;
        }
        std::fs::write(path(file), text)?;
    }
    Ok(())
}

fn write_sessions(state: &Path, cwd: &Path) -> Result<()> {
    let lua = LuaRuntime::new();
    let storage = SessionStorage::new(state.into());
    for index in 0..SESSIONS {
        let turns = if index == 0 { LONG_TURNS } else { 6 };
        let mut session = Session::new(std::process::id(), cwd.into());
        session.id = format!("{index:064x}");
        session.title = Some(title(index));
        session.first_user_message = Some(words(index * 10_000, 20).into());
        session.created_at_ms = FIRST_SESSION_MS + index as u64 * 60_000;
        session.updated_at_ms = session.created_at_ms;
        for turn in 0..turns {
            let seed = index * 10_000 + turn;
            let mut answer = words(seed + 5_000, 160);
            if index == 0 && turn + 1 == turns {
                answer.push_str(LONG_END);
            }
            let step = AssistantStep::terminal(Some(Content::text(answer)), None, Vec::new());
            let question = HistoryItem::user(Content::text(words(seed, 20)));
            session.history.push(question);
            session.history.push(HistoryItem::Assistant(step));
        }
        save_session_with_transcript_records(&lua, &storage, &session)?;
    }
    Ok(())
}
