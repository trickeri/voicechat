//! voicechat — headless dictation daemon. No window.
//!
//!   voicechat              run the daemon (foreground; use the systemd --user unit normally)
//!   voicechat toggle       toggle listening on the running daemon (taskbar hex / Meta+Escape)
//!   voicechat start|stop   aliases for toggle (the daemon flips its own state)
//!
//! Flow: toggle -> capture mic (publish generic JSON status) -> toggle again ->
//! NulSpeech2Text -> clipboard + smart paste -> idle.

#[macro_use]
mod flog;
mod bus;
mod capture;
mod clean;
mod clock;
mod keywatch;
mod paste;
mod rules;
mod state;
mod stt;
mod vocab;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use signal_hook::consts::{SIGINT, SIGTERM, SIGUSR1};

fn pid_file() -> PathBuf {
    let run = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/run/user/1000".into());
    PathBuf::from(run).join("voicechat.pid")
}

fn main() {
    let arg = std::env::args().nth(1).unwrap_or_default();
    match arg.as_str() {
        "toggle" | "start" | "stop" => send_toggle(),
        "" | "run" | "daemon" => run_daemon(),
        "last" | "history" => {
            let n = std::env::args().nth(2).and_then(|v| v.parse().ok()).unwrap_or(10);
            flog::print_last(n);
        }
        other => {
            vlog!("voicechat: unknown command '{other}'. Use: toggle | run | last [N]");
            std::process::exit(2);
        }
    }
}

/// CLI: signal the running daemon to toggle listening.
fn send_toggle() {
    let pid = std::fs::read_to_string(pid_file())
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok());
    match pid {
        Some(pid) => {
            // HOTKEY TRACE (1/3): this CLI is what the Meta+Escape shortcut runs. If a press
            // produced NO "toggle CLI invoked" line at all, KDE never launched us — the shortcut
            // itself didn't fire (kglobalaccel), and nothing downstream is to blame.
            vlog!(
                "voicechat: [{}] toggle CLI invoked by {} -> SIGUSR1 to daemon pid {pid}",
                clock::stamp(),
                parent_desc()
            );
            // SAFETY: kill(2) with a parsed pid and a fixed signal.
            let rc = unsafe { libc::kill(pid, SIGUSR1) };
            if rc != 0 {
                vlog!("voicechat: daemon (pid {pid}) not reachable — is it running?");
                std::process::exit(1);
            }
        }
        None => {
            vlog!("voicechat: no running daemon (missing {:?}). Start the service first.", pid_file());
            std::process::exit(1);
        }
    }
}

/// "comm (pid N)" of our parent process — who ran `voicechat toggle` (kglobalaccel/kwin for
/// the shortcut, plasmashell for the taskbar hex, a shell for a manual run).
fn parent_desc() -> String {
    let ppid = std::os::unix::process::parent_id();
    let comm = std::fs::read_to_string(format!("/proc/{ppid}/comm")).unwrap_or_default();
    format!("{} (pid {ppid})", comm.trim())
}

/// What the daemon's main loop reacts to.
enum Ev {
    /// Push-to-talk hotkey (SIGUSR1): start if idle, stop+process if listening. Carries the
    /// instant the signal arrived so a toggle stuck behind a busy main loop shows its delay.
    Toggle(Instant),
    /// Any key was pressed while listening (the any-key-stop watcher): stop+process.
    KeyFinish,
    /// SIGTERM/SIGINT: shut down.
    Shutdown,
}

struct Session {
    cap: capture::Capture,
    writer_running: Arc<AtomicBool>,
    writer: Option<thread::JoinHandle<()>>,
    keywatch: Option<keywatch::KeyWatch>,
    /// Monotonic start of the recording — for elapsed/gap math (immune to clock jumps).
    started: Instant,
    /// Wall-clock "HH:MM:SS.mmm" the recording started, so a cutoff line reads as a real
    /// timeline (started 14:23:01.100 → hotkey-end 14:23:07.900 → recording ended 14:23:07.930).
    started_wall: String,
}

fn run_daemon() {
    // Single-instance pid file.
    let _ = std::fs::write(pid_file(), std::process::id().to_string());
    state::write("idle", 0.0);
    vlog!("voicechat: daemon up (pid {}), endpoint {}", std::process::id(), stt::endpoint());

    // Transcript broadcast socket: every transcript is pushed here for any app to consume.
    let bus = bus::Bus::start();

    let (tx, rx) = mpsc::channel::<Ev>();
    let sig_tx = tx.clone();
    let mut signals = signal_hook::iterator::Signals::new([SIGUSR1, SIGTERM, SIGINT])
        .expect("register signals");
    thread::spawn(move || {
        for sig in signals.forever() {
            let ev = if sig == SIGUSR1 {
                // HOTKEY TRACE (2/3): logged from the signal thread, so it appears even while
                // the main loop is busy transcribing/pasting.
                vlog!("voicechat: [{}] SIGUSR1 received", clock::stamp());
                Ev::Toggle(Instant::now())
            } else {
                Ev::Shutdown
            };
            let _ = sig_tx.send(ev);
        }
    });

    let mut session: Option<Session> = None;
    // The push-to-talk hotkey is seen by both the global shortcut (-> Toggle) and the
    // any-key watcher (-> KeyFinish). When a KeyFinish stops a recording, swallow the
    // Toggle echo that lands right after so it doesn't immediately start a new one.
    let mut last_keystop: Option<Instant> = None;
    const ECHO_GUARD: Duration = Duration::from_millis(600);

    for ev in rx {
        match ev {
            Ev::Toggle(received) => {
                // HOTKEY TRACE (3/3): what the daemon decided. A toggle that waited behind a
                // long transcribe/paste is flagged — it lands late and can look "ignored".
                let queued_ms = received.elapsed().as_millis();
                vlog!(
                    "voicechat: [{}] toggle handled — state={}, queued {}ms{}",
                    clock::stamp(),
                    if session.is_some() { "listening" } else { "idle" },
                    queued_ms,
                    if queued_ms > 300 { " (DELAYED: main loop was busy)" } else { "" }
                );
                if let Some(s) = session.take() {
                    let stop_at = Instant::now();
                    // TIMELINE: this is the exact instant the END hotkey was seen by the daemon.
                    // Compare its wall-clock stamp to when you *felt* you pressed the key, and to
                    // the "recording ENDED" line below — the gap between them is the tail window
                    // where any trailing speech would be lost.
                    vlog!(
                        "voicechat: [{}] HOTKEY-END pressed (SIGUSR1 toggle) — {:.2}s into recording (started [{}])",
                        clock::stamp(),
                        s.started.elapsed().as_secs_f32(),
                        s.started_wall
                    );
                    // DIAG: a SIGUSR1 toggle is the *only* non-keyboard way a recording stops.
                    // If a cutoff shows this with no preceding any-key-stop line, a phantom
                    // toggle (taskbar hex, gesture daemon, stray `voicechat toggle`) ended it.
                    vlog!("voicechat: stop reason = SIGUSR1 toggle (hotkey / taskbar / CLI)");
                    stop_and_process(s, &bus, stop_at, "SIGUSR1-toggle"); // normal hotkey stop — no guard set
                } else if let Some(t) = last_keystop.filter(|t| t.elapsed() < ECHO_GUARD) {
                    // Previously silent: a press right after an any-key-stop is treated as the
                    // hotkey's own echo and dropped — no sound, nothing starts.
                    vlog!(
                        "voicechat: toggle IGNORED as echo of any-key-stop {}ms ago (guard {}ms) — no recording started",
                        t.elapsed().as_millis(),
                        ECHO_GUARD.as_millis()
                    );
                } else {
                    // No-focus routing: if nothing is focused (the desktop), this hotkey is an
                    // OS voice-command trigger, not dictation. Hand off to `voiceagent command`
                    // (which owns its own mic -> STT -> classify -> action) and do NOT start a
                    // recording here — otherwise we'd double-record. When a window IS focused,
                    // fall through to normal dictation below.
                    let focus = read_focus();
                    vlog!("voicechat: focus check — {}", focus.describe());
                    if focus.is_desktop() {
                        vlog!("voicechat: no focus -> handing off to `voiceagent command`");
                        spawn_voiceagent_command();
                        continue;
                    }
                    match start_listening(tx.clone()) {
                        Ok(s) => {
                            session = Some(s);
                            vlog!("voicechat: listening");
                        }
                        Err(e) => {
                            vlog!("voicechat: capture failed: {e}");
                            flash_error();
                        }
                    }
                }
            }
            Ev::KeyFinish => {
                if let Some(s) = session.take() {
                    let stop_at = Instant::now();
                    // TIMELINE: exact instant the any-key stop was seen (paired with keywatch's
                    // "any-key-stop fired on <Key>" line, which names the key). Same purpose as the
                    // SIGUSR1 branch above — anchor the END moment on the wall clock.
                    vlog!(
                        "voicechat: [{}] HOTKEY-END pressed (any-key-stop) — {:.2}s into recording (started [{}])",
                        clock::stamp(),
                        s.started.elapsed().as_secs_f32(),
                        s.started_wall
                    );
                    // DIAG: paired with the `any-key-stop fired on <Key>` line from keywatch,
                    // this confirms a keyboard key (not a signal) ended the recording.
                    vlog!("voicechat: stop reason = any-key-stop (keyboard)");
                    stop_and_process(s, &bus, stop_at, "any-key-stop");
                    last_keystop = Some(Instant::now());
                }
            }
            Ev::Shutdown => {
                vlog!("voicechat: shutting down");
                if let Some(mut s) = session.take() {
                    if let Some(kw) = s.keywatch.take() {
                        kw.stop();
                    }
                    s.writer_running.store(false, Ordering::Relaxed);
                    if let Some(h) = s.writer {
                        let _ = h.join();
                    }
                }
                let _ = std::fs::remove_file(pid_file());
                let _ = std::fs::remove_file(bus::socket_path());
                state::write("idle", 0.0);
                break;
            }
        }
    }
}

fn start_listening(tx: mpsc::Sender<Ev>) -> Result<Session, String> {
    let cap = capture::start()?;
    let started = Instant::now();
    let started_wall = clock::stamp();
    // TIMELINE anchor: everything downstream (hotkey-end, recording-ended, transcribe, deliver)
    // reports its offset from here, and this wall-clock is echoed on the stop lines.
    vlog!("voicechat: [{started_wall}] recording START");
    state::write("listening", 0.0);
    play_sound("VOICECHAT_SOUND_START");

    // Publish the mic level to the status file ~30 Hz for any external visualizer.
    let running = Arc::new(AtomicBool::new(true));
    let level = cap.level.clone();
    let run_flag = running.clone();
    let writer = thread::spawn(move || {
        while run_flag.load(Ordering::Relaxed) {
            state::write("listening", capture::level_of(&level));
            thread::sleep(Duration::from_millis(33));
        }
    });

    // Any key (not just the hotkey) ends the recording, unless disabled.
    let keywatch = if keywatch::enabled() {
        keywatch::spawn(move || {
            let _ = tx.send(Ev::KeyFinish);
        })
    } else {
        None
    };

    Ok(Session {
        cap,
        writer_running: running,
        writer: Some(writer),
        keywatch,
        started,
        started_wall,
    })
}

/// `stop_at` is the monotonic instant the END hotkey/key was seen (captured by the caller the
/// moment the event arrived, before any teardown), so every "since HOTKEY-END" delta below is
/// measured from the real key event, not from where this function happens to start running.
fn stop_and_process(mut s: Session, bus: &bus::Bus, stop_at: Instant, stop_reason: &str) {
    // Snapshot the start anchors before we move `s.cap` out via finish().
    let started = s.started;
    let started_wall = s.started_wall.clone();

    // Stop watching the keyboard first so stray keys during processing/paste are ignored.
    if let Some(kw) = s.keywatch.take() {
        kw.stop();
    }
    play_sound("VOICECHAT_SOUND_STOP");
    // Stop the level writer first so it can't overwrite the processing state.
    s.writer_running.store(false, Ordering::Relaxed);
    if let Some(h) = s.writer.take() {
        let _ = h.join();
    }

    let sample_rate = s.cap.sample_rate;
    let drain_started = Instant::now();
    let samples = s.cap.finish(); // stops parec and returns the recording
    let drain_ms = drain_started.elapsed().as_millis();
    let audio_secs = samples.len() as f32 / sample_rate as f32;
    // TIMELINE: this is when the recording actually ENDED (parec killed + buffer drained). The
    // "since HOTKEY-END" figure is the tail window — the wall-clock gap between you hitting the
    // key and audio truly stopping. If a word got clipped, compare `audio` here against how long
    // you spoke: shorter than your speech => capture stopped early (see capture.rs EOF/read-error
    // lines); matches your speech but still feels cut => it was ended early (see stop reason).
    vlog!(
        "voicechat: [{}] recording ENDED — {:.2}s audio ({} samples); \
         {}ms since HOTKEY-END (parec drain {}ms); total record window {:.2}s",
        clock::stamp(),
        audio_secs,
        samples.len(),
        stop_at.elapsed().as_millis(),
        drain_ms,
        started.elapsed().as_secs_f32(),
    );

    if samples.len() < sample_rate as usize / 5 {
        // < ~0.2 s captured — treat as a no-op tap.
        vlog!("voicechat: too little audio, ignoring");
        flog::record(&flog::Turn {
            started: &started_wall, stop_reason, audio_secs, samples: samples.len(),
            transcribe_ms: 0, outcome: "too-short", raw: "", text: "", recording: None,
        });
        state::write("idle", 0.0);
        return;
    }
    let n_samples = samples.len();

    state::write("processing", 0.0);
    let stt_started = Instant::now();
    vlog!(
        "voicechat: [{}] transcribe START ({:.2}s audio -> NulSpeech2Text)",
        clock::stamp(),
        audio_secs
    );
    // Run the STT request on a worker thread guarded by a hard watchdog. A stalled/wedged server
    // must never hang the daemon — previously a server that accepted the POST then stalled left
    // voicechat blocked forever (ureq's response read outlived its timeout, and even killing the
    // server didn't wake it), so dictation stayed dead until a manual restart. If the watchdog
    // fires we abandon the turn and settle to idle; the worker unwinds on its own once the HTTP
    // deadline (see stt::http_timeout) trips.
    let watchdog = stt::watchdog();
    let samples = Arc::new(samples);
    let (rtx, rrx) = mpsc::channel();
    let sw = samples.clone();
    let sr = sample_rate;
    thread::spawn(move || {
        let _ = rtx.send(stt::transcribe(&sw, sr));
    });
    let outcome = match rrx.recv_timeout(watchdog) {
        Ok(r) => r,
        Err(_) => {
            vlog!(
                "voicechat: [{}] transcribe WATCHDOG — no response from NulSpeech2Text within {}s; \
                 abandoning turn (daemon stays responsive)",
                clock::stamp(),
                watchdog.as_secs()
            );
            flash_error();
            flog::record(&flog::Turn {
                started: &started_wall, stop_reason, audio_secs, samples: n_samples,
                transcribe_ms: stt_started.elapsed().as_millis(), outcome: "watchdog",
                raw: "", text: "", recording: None,
            });
            return;
        }
    };
    match outcome {
        Ok(stt::Transcribed { text: raw, recording }) => {
            let transcribe_ms = stt_started.elapsed().as_millis();
            let rec_str = recording.as_ref().map(|p| p.to_string_lossy().into_owned());
            vlog!(
                "voicechat: [{}] transcribe DONE in {}ms",
                clock::stamp(),
                stt_started.elapsed().as_millis()
            );
            // Strip spoken filler words ("um", "uh", …) and apply user vocab replacements
            // (~/.config/voicechat/vocab.conf) before delivery — the raw transcript stays verbatim
            // on the STT side; this only cleans what we paste. A pure-filler utterance cleans to
            // empty and is treated the same as an empty transcript.
            let text = vocab::apply(&clean::strip_fillers(&raw));
            // HISTORY: the full turn (raw + pasted text + where the WAV is) goes to
            // ~/.cache/voicechat/history.jsonl regardless of what journald keeps.
            flog::record(&flog::Turn {
                started: &started_wall, stop_reason, audio_secs, samples: n_samples,
                transcribe_ms, outcome: if text.is_empty() { "empty" } else { "delivered" },
                raw: &raw, text: &text, recording: rec_str.as_deref(),
            });
            if !text.is_empty() {
                vlog!("voicechat: \"{text}\"");
                if let Err(e) = paste::deliver(&text, bus) {
                    vlog!("voicechat: delivery failed: {e}");
                }
                // TIMELINE close: text is on the clipboard/pasted. `chars` lets you spot a
                // truncated transcript at a glance (pair it with the audio length above); the
                // whole-turn figure is start-of-recording → delivered.
                vlog!(
                    "voicechat: [{}] DELIVERED — {} chars, {}ms since HOTKEY-END, whole turn {:.2}s (started [{}])",
                    clock::stamp(),
                    text.chars().count(),
                    stop_at.elapsed().as_millis(),
                    started.elapsed().as_secs_f32(),
                    started_wall,
                );
                state::write("done", 0.0);
                thread::sleep(Duration::from_millis(250));
                state::write("idle", 0.0);
            } else {
                vlog!("voicechat: empty transcript");
                flash_error();
            }
        }
        Err(e) => {
            vlog!("voicechat: transcribe failed: {e}");
            flog::record(&flog::Turn {
                started: &started_wall, stop_reason, audio_secs, samples: n_samples,
                transcribe_ms: stt_started.elapsed().as_millis(), outcome: "failed",
                raw: &e, text: "", recording: None,
            });
            flash_error();
        }
    }
}

/// Snapshot of the focus hint file at hotkey time, kept whole so the routing decision can be
/// logged with its evidence (contents, size, how stale).
struct Focus {
    /// Lowercased, trimmed contents ("" if missing/unreadable/empty).
    app: String,
    /// None = file missing/unreadable.
    size: Option<u64>,
    /// Age of the file's last write, if known.
    age_ms: Option<u128>,
    /// Set when the taskbar file was empty and SystemFlow's KWin-side focus overrode it.
    kwin_app: Option<String>,
}

impl Focus {
    /// True when no real application window is focused (the desktop is "focused"): the focus
    /// hint file is missing/empty, or names the shell (plasmashell). Mirrors the desktop/System
    /// detection in `rules.rs` so the no-focus hotkey routing agrees with the paste guard.
    /// Unset/missing focus file = treat as desktop (no focus), so the OS-command path is
    /// reachable without the optional focus listener installed; install it to get true
    /// dictation-vs-command switching.
    fn is_desktop(&self) -> bool {
        let app = self.kwin_app.as_deref().unwrap_or(&self.app);
        app.is_empty() || app.contains("plasmashell")
    }

    /// A 0-byte file written a few ms ago = we read it mid-rewrite (the writer truncates, then
    /// writes); an old empty file = the writer really published "nothing focused".
    fn describe(&self) -> String {
        let age = self.age_ms.map_or("?".into(), |a| format!("{a}ms"));
        let verdict = if self.is_desktop() { "desktop" } else { "dictation" };
        if let Some(k) = &self.kwin_app {
            let file = match self.size {
                None => "MISSING".to_string(),
                Some(0) => format!("EMPTY (0 bytes, written {age} ago)"),
                Some(_) => format!("'{}' (written {age} ago)", self.app),
            };
            let k = if k.is_empty() { "<desktop>" } else { k.as_str() };
            return format!("active-window {file}, but SystemFlow/KWin says '{k}' -> {verdict}");
        }
        match self.size {
            None => "active-window file MISSING -> desktop".into(),
            Some(0) => format!("active-window EMPTY (0 bytes, written {age} ago) -> desktop"),
            Some(n) => format!(
                "active-window='{}' ({n} bytes, written {age} ago) -> {}",
                self.app,
                if self.is_desktop() { "desktop" } else { "dictation" }
            ),
        }
    }
}

fn read_focus() -> Focus {
    let file = std::env::var("VOICECHAT_ACTIVE_WINDOW_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| state::cache_dir().join("active-window"));
    let md = std::fs::metadata(&file).ok();
    let app = std::fs::read_to_string(&file)
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    // The taskbar writes "" whenever focus is on something that isn't a taskbar entry (popups,
    // OSDs, overlays) — not only the desktop — which misrouted Meta+Esc to the voice agent.
    // When it says empty, ask SystemFlow (KWin's own activeWindow, republished on every focus
    // change into layers.json) whether the desktop is REALLY focused.
    let kwin_app = if app.is_empty() { kwin_focus() } else { None };
    Focus {
        app,
        size: md.as_ref().map(|m| m.len()),
        age_ms: md
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .map(|d| d.as_millis()),
        kwin_app,
    }
}

/// KWin's focused app from SystemFlow's `~/.cache/systemflow/layers.json`: Some("") when the
/// desktop (or nothing) is focused, Some(app) for a real window, None if unavailable.
fn kwin_focus() -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let json = std::fs::read_to_string(format!("{home}/.cache/systemflow/layers.json")).ok()?;
    kwin_focus_from(&json)
}

fn kwin_focus_from(json: &str) -> Option<String> {
    let field = |key: &str| -> Option<&str> {
        let i = json.find(&format!("\"{key}\":"))? + key.len() + 3;
        let rest = &json[i..];
        let end = rest.find([',', '}'])?;
        Some(rest[..end].trim())
    };
    if field("activeIsDesktop")? == "true" {
        return Some(String::new());
    }
    let app = field("activeApp")?.trim_matches('"').to_lowercase();
    Some(app)
}

/// Launch the OS voice-command agent (`voiceagent command`) detached. Overridable via
/// `VOICECHAT_OSCOMMAND_CMD` (whitespace-split argv) for forks / testing.
fn spawn_voiceagent_command() {
    let cmd = std::env::var("VOICECHAT_OSCOMMAND_CMD").unwrap_or_default();
    let argv: Vec<String> = if cmd.trim().is_empty() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/home".into());
        vec![format!("{home}/.local/bin/voiceagent"), "command".into()]
    } else {
        cmd.split_whitespace().map(str::to_string).collect()
    };
    let (prog, args) = argv.split_first().expect("non-empty argv");
    match std::process::Command::new(prog).args(args).spawn() {
        Ok(child) => {
            // Reap it so it doesn't linger as a zombie.
            thread::spawn(move || {
                let mut c = child;
                let _ = c.wait();
            });
        }
        Err(e) => vlog!("voicechat: failed to launch `{prog}`: {e}"),
    }
}

/// Play a notification sound (non-blocking) if `env_var` points at an existing audio file.
/// voicechat.service / config.env.example ship these vars enabled by default, pointing at the
/// start/stop sounds in `sounds/`; users replace those files, point elsewhere, or comment the
/// lines out to go silent. Unset or missing-file = no sound (so a bad path is never fatal).
fn play_sound(env_var: &str) {
    let Ok(path) = std::env::var(env_var) else {
        return;
    };
    if path.is_empty() || !std::path::Path::new(&path).exists() {
        return;
    }
    if let Ok(child) = std::process::Command::new("pw-play").arg(&path).spawn() {
        thread::spawn(move || {
            let mut c = child;
            let _ = c.wait();
        });
    }
}

/// Briefly publish an error state, then settle back to idle.
fn flash_error() {
    state::write("error", 0.0);
    thread::sleep(Duration::from_millis(1100));
    state::write("idle", 0.0);
}

#[cfg(test)]
mod tests {
    use super::kwin_focus_from;

    #[test]
    fn kwin_focus_parses_layers_json() {
        let app = r#"{"activeLayer":0,"activeWindow":"{x}","activeApp":"com.mitchellh.Ghostty","activeIsDesktop":false,"apps":{}}"#;
        assert_eq!(kwin_focus_from(app).as_deref(), Some("com.mitchellh.ghostty"));
        let desk = r#"{"activeApp":"org.kde.plasmashell","activeIsDesktop":true}"#;
        assert_eq!(kwin_focus_from(desk).as_deref(), Some(""));
        let none = r#"{"activeApp":"","activeIsDesktop":true}"#;
        assert_eq!(kwin_focus_from(none).as_deref(), Some(""));
        // Old SystemFlow without the fields -> no opinion, keep the taskbar's answer.
        assert_eq!(kwin_focus_from(r#"{"activeLayer":0}"#), None);
    }
}
