//! File-backed logging + dictation history, independent of journald.
//!
//! journald rate-limits the whole user session (`user@1000.service`) as ONE unit, so when any
//! other user process floods the journal (nul-launcher was seen at ~6k lines / 30 s) OUR lines
//! are silently dropped — which is exactly what happened to the HOTKEY-END / recording ENDED /
//! transcribe START lines of a truncated dictation on 2026-09-05. So every `vlog!` line is also
//! appended to a plain file, and every turn is recorded to a JSONL history with the full text.
//!
//!   ~/.cache/voicechat/voicechat.log    every diagnostic line, wall-clock stamped (rotated ~4 MB)
//!   ~/.cache/voicechat/history.jsonl    one record per dictation turn (full raw + pasted text)
//!   ~/.cache/voicechat/recordings/      ring of the last N WAVs exactly as sent to the STT
//!                                        (VOICECHAT_KEEP_RECORDINGS, default 10; 0 disables)
//!   `voicechat last [N]`                prints the last N history entries (default 10)

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

/// Log a diagnostic line to stderr (journal) AND the file log. Drop-in for `eprintln!`.
macro_rules! vlog {
    ($($arg:tt)*) => { crate::flog::line(&format!($($arg)*)) };
}

static LOCK: Mutex<()> = Mutex::new(());
const ROTATE_BYTES: u64 = 4 * 1024 * 1024;

pub fn log_path() -> PathBuf {
    crate::state::cache_dir().join("voicechat.log")
}
pub fn history_path() -> PathBuf {
    crate::state::cache_dir().join("history.jsonl")
}
pub fn recordings_dir() -> PathBuf {
    crate::state::cache_dir().join("recordings")
}

fn append(path: &PathBuf, body: &str, rotate: bool) {
    let _g = LOCK.lock();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if rotate {
        if let Ok(md) = fs::metadata(path) {
            if md.len() > ROTATE_BYTES {
                let _ = fs::rename(path, path.with_extension("log.1"));
            }
        }
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(body.as_bytes());
    }
}

pub fn line(msg: &str) {
    eprintln!("{msg}");
    append(&log_path(), &format!("[{}] {}\n", crate::clock::stamp_full(), msg), true);
}

/// One dictation turn, as recorded to history.jsonl.
pub struct Turn<'a> {
    pub started: &'a str,
    pub stop_reason: &'a str,
    pub audio_secs: f32,
    pub samples: usize,
    pub transcribe_ms: u128,
    /// "delivered" | "empty" | "too-short" | "watchdog" | "failed"
    pub outcome: &'a str,
    /// Verbatim transcript from the server (before filler stripping).
    pub raw: &'a str,
    /// What was actually pasted / put on the clipboard.
    pub text: &'a str,
    pub recording: Option<&'a str>,
}

fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o
}

pub fn record(t: &Turn) {
    let body = format!(
        "{{\"ended\":\"{}\",\"started\":\"{}\",\"stop_reason\":\"{}\",\"audio_secs\":{:.2},\
         \"samples\":{},\"transcribe_ms\":{},\"outcome\":\"{}\",\"chars\":{},\
         \"recording\":{},\"raw\":\"{}\",\"text\":\"{}\"}}\n",
        crate::clock::stamp_full(),
        esc(t.started),
        esc(t.stop_reason),
        t.audio_secs,
        t.samples,
        t.transcribe_ms,
        t.outcome,
        t.text.chars().count(),
        t.recording.map_or("null".to_string(), |p| format!("\"{}\"", esc(p))),
        esc(t.raw),
        esc(t.text),
    );
    append(&history_path(), &body, false);
}

/// How many recordings to keep on disk (VOICECHAT_KEEP_RECORDINGS, default 10; 0 = off).
fn keep_recordings() -> usize {
    std::env::var("VOICECHAT_KEEP_RECORDINGS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(10)
}

/// Save the exact WAV bytes sent to the STT server into the ring; returns the path written.
pub fn save_recording(wav: &[u8]) -> Option<PathBuf> {
    let keep = keep_recordings();
    if keep == 0 {
        return None;
    }
    let dir = recordings_dir();
    fs::create_dir_all(&dir).ok()?;
    let name = format!("{}.wav", crate::clock::stamp_full().replace([' ', ':'], "-"));
    let path = dir.join(name);
    fs::write(&path, wav).ok()?;
    // Prune oldest beyond `keep` (names sort chronologically).
    if let Ok(rd) = fs::read_dir(&dir) {
        let mut files: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().map_or(false, |x| x == "wav"))
            .collect();
        files.sort();
        if files.len() > keep {
            for old in &files[..files.len() - keep] {
                let _ = fs::remove_file(old);
            }
        }
    }
    Some(path)
}

/// Minimal JSON string-field extractor for our own history lines (no serde dependency).
fn field<'a>(line: &'a str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":\"");
    let start = line.find(&pat)? + pat.len();
    let mut out = String::new();
    let mut chars = line[start..].chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('u') => {
                    let hex: String = chars.by_ref().take(4).collect();
                    if let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                        out.push(ch);
                    }
                }
                Some(o) => out.push(o),
                None => break,
            },
            c => out.push(c),
        }
    }
    Some(out)
}

fn num_field(line: &str, key: &str) -> String {
    let pat = format!("\"{key}\":");
    line.find(&pat)
        .map(|i| {
            line[i + pat.len()..]
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect::<String>()
        })
        .unwrap_or_default()
}

/// `voicechat last [N]` — print the last N turns (default 10), newest last.
pub fn print_last(n: usize) {
    let content = fs::read_to_string(history_path()).unwrap_or_default();
    let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        println!("(no history yet — {})", history_path().display());
        return;
    }
    let start = lines.len().saturating_sub(n);
    for (i, l) in lines[start..].iter().enumerate() {
        let f = |k: &str| field(l, k).unwrap_or_default();
        println!(
            "#{:<3} {}  {:>6}s audio  {:>5} chars  {:<9} stop={}  rec={}",
            start + i + 1,
            f("ended"),
            num_field(l, "audio_secs"),
            num_field(l, "chars"),
            f("outcome"),
            f("stop_reason"),
            f("recording"),
        );
        let raw = f("raw");
        let text = f("text");
        println!("     {text}");
        if raw != text && !raw.is_empty() {
            println!("     (raw: {raw})");
        }
    }
}
