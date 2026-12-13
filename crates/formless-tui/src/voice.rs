//! Explicit, client-local voice helpers (#627). No audio file or daemon RPC.
//! Commands come from the user's config, never the transcript or a project.
use super::{App, Event, Frame, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MessageInfo, View};
use formless_core::config::VoiceCfg;
use formless_runtime::process_group::SupervisedProcess;
use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    widgets::{Clear, Paragraph},
};
use std::{
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, &'static str>;
const PCM_RATE: usize = 16_000;
const MAX_PCM: usize = PCM_RATE * 2 * 60;
const MAX_TEXT: usize = 64 * 1024;
const RECORD: &str =
    "Check microphone access and [voice].record: supply mono 16 kHz s16le PCM on stdout.";
const TRANSCRIBE: &str =
    "Check [voice].transcribe: read WAV from stdin and write a UTF-8 transcript to stdout.";
const SPEAK: &str =
    "Check [voice].speak: configure a local speech command that reads UTF-8 from stdin.";
const CONFIGURE: &str = "For F8 dictation configure [voice].record and [voice].transcribe with absolute executable paths in config.toml.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Record,
    Transcribe,
    Speak,
}
impl Mode {
    fn note(self) -> &'static str {
        match self {
            Self::Record => RECORD,
            Self::Transcribe => TRANSCRIBE,
            Self::Speak => SPEAK,
        }
    }
}

fn configured(argv: &[String]) -> bool {
    argv.first().is_some_and(|exe| {
        Path::new(exe).is_absolute()
            && (!cfg!(windows) || exe.to_ascii_lowercase().ends_with(".exe"))
    })
}

// The UI owns the process group. A blocked pipe must not keep it from
// handling Escape, loss of focus, a Session change or shutdown.
struct Job {
    mode: Mode,
    child: SupervisedProcess,
    output: Receiver<Result<Vec<u8>>>,
    deadline: Instant,
}

impl Job {
    fn start(mode: Mode, argv: &[String], input: Vec<u8>) -> Result<Self> {
        let note = mode.note();
        if !configured(argv) {
            return Err(note);
        }
        let exe = Path::new(&argv[0]);
        let mut cmd = Command::new(exe);
        cmd.args(&argv[1..])
            .current_dir(exe.parent().ok_or(note)?)
            .env_clear()
            .stdin(if mode == Mode::Record {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .stdout(if mode == Mode::Speak {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .stderr(Stdio::null());
        for name in [
            "HOME",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "SYSTEMROOT",
            "WINDIR",
            "TMPDIR",
            "TMP",
            "TEMP",
            "LANG",
            "LC_ALL",
            "XDG_RUNTIME_DIR",
            "PULSE_SERVER",
            "DBUS_SESSION_BUS_ADDRESS",
        ] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        let mut child = SupervisedProcess::spawn(cmd).map_err(|_| note)?;
        let (stdin, stdout, _) = child.take_pipes();
        let (tx, output) = mpsc::sync_channel(1);
        let limit = if mode == Mode::Record {
            MAX_PCM
        } else {
            MAX_TEXT
        };
        std::thread::Builder::new()
            .name("voice-pipe".into())
            .spawn(move || {
                let result = (|| {
                    if let Some(mut pipe) = stdin {
                        pipe.write_all(&input).map_err(|_| note)?;
                    }
                    let mut bytes = Vec::new();
                    if let Some(pipe) = stdout {
                        pipe.take(limit as u64 + 1)
                            .read_to_end(&mut bytes)
                            .map_err(|_| note)?;
                        if bytes.len() > limit {
                            return Err(note);
                        }
                    }
                    Ok(bytes)
                })();
                let _ = tx.send(result);
            })
            .map_err(|_| note)?;
        let seconds = match mode {
            Mode::Record => 60,
            Mode::Transcribe => 120,
            Mode::Speak => 600,
        };
        Ok(Self {
            mode,
            child,
            output,
            deadline: Instant::now() + Duration::from_secs(seconds),
        })
    }

    fn finish(mut self) -> Result<Vec<u8>> {
        let note = self.mode.note();
        // Release stops a streaming recorder; a nonzero exit is expected
        // only in that case. Other helpers must have exited successfully.
        let recording = self.mode == Mode::Record && !self.child.has_exited().map_err(|_| note)?;
        let status = self.child.finish().map_err(|_| note)?;
        if !recording && !status.success() {
            return Err(note);
        }
        self.output
            .recv_timeout(Duration::from_millis(250))
            .map_err(|_| note)?
    }
}

fn wav(pcm: &[u8]) -> Result<Vec<u8>> {
    if pcm.is_empty() || pcm.len() > MAX_PCM || !pcm.len().is_multiple_of(2) {
        return Err(RECORD);
    }
    let mut bytes = Vec::with_capacity(pcm.len() + 44);
    bytes.extend(b"RIFF");
    bytes.extend((pcm.len() as u32 + 36).to_le_bytes());
    bytes.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    bytes.extend((PCM_RATE as u32).to_le_bytes());
    bytes.extend((PCM_RATE as u32 * 2).to_le_bytes());
    bytes.extend(b"\x02\0\x10\0data");
    bytes.extend((pcm.len() as u32).to_le_bytes());
    bytes.extend(pcm);
    Ok(bytes)
}

#[derive(Default)]
pub(super) struct Voice {
    cfg: VoiceCfg,
    invalid_patterns: bool,
    job: Option<Job>,
    // A held key first arms a draft. Only an actually painted indicator may
    // start the process, and the draft must still match when STT completes.
    draft: Option<(String, String, usize)>,
    pressed: bool,
    run: Option<String>,
    answer: Option<Result<String>>,
}

impl Voice {
    pub fn new(cfg: VoiceCfg, patterns: &[String]) -> Self {
        // The client and daemon are separate processes. Install this profile's
        // redaction rules here too before retaining any answer for playback.
        let invalid_patterns =
            configured(&cfg.speak) && !formless_core::secrets::set_patterns(patterns).is_empty();
        Self {
            cfg,
            invalid_patterns,
            ..Default::default()
        }
    }

    pub fn enabled(&self) -> bool {
        configured(&self.cfg.record) && configured(&self.cfg.transcribe)
    }

    pub fn configured_to_speak(&self) -> bool {
        configured(&self.cfg.speak)
    }

    pub fn stop(&mut self) {
        self.draft = None;
        self.job = None;
    }

    pub fn reset(&mut self) {
        self.stop();
        self.run = None;
        self.answer = None;
    }

    // Do not retain or speak deltas, reasoning, intermediate tool messages,
    // truncated placeholders, or responses to an unsuccessful Run.
    pub fn observe(&mut self, ev: &Event) -> bool {
        if !self.configured_to_speak() {
            return false;
        }
        match ev {
            Event::RunStarted { run_id, .. } => {
                self.run = Some(run_id.clone());
                self.answer = None;
            }
            Event::MessageComplete {
                run_id, message, ..
            } if self.run.as_ref() == Some(run_id) => {
                self.answer = final_text(message, false, self.invalid_patterns);
            }
            Event::MessageAppended { message, .. }
                if self.run.is_some() && message.role == "assistant" =>
            {
                self.answer = final_text(message, true, self.invalid_patterns);
            }
            Event::RunFinished { run_id, status, .. } if self.run.as_ref() == Some(run_id) => {
                self.run = None;
                if status != "completed" {
                    self.answer = None;
                }
                return self.answer.is_some();
            }
            Event::RunPaused { run_id, .. } | Event::StreamRestarted { run_id, .. }
                if self.run.as_ref() == Some(run_id) =>
            {
                self.answer = None;
            }
            _ => {}
        }
        false
    }

    // Skipping an individual answer is not a fault in the speech helper.
    pub fn auto_speak(&mut self, enabled: &mut bool) -> Result<()> {
        if let Some(Err(note)) = self.answer {
            return Err(note);
        }
        self.speak().inspect_err(|_| *enabled = false)
    }

    pub fn speak(&mut self) -> Result<()> {
        if !self.configured_to_speak() {
            return Err(SPEAK);
        }
        let Some(text) = self.answer.as_ref().filter(|_| self.run.is_none()) else {
            return Err("Wait for a complete answer in this Session before using /speak.");
        };
        let text = text.as_deref().map_err(|note| *note)?;
        self.job = None;
        self.job = Some(Job::start(
            Mode::Speak,
            &self.cfg.speak,
            text.as_bytes().to_vec(),
        )?);
        Ok(())
    }

    fn release(&mut self) -> Result<()> {
        if self
            .job
            .as_ref()
            .is_some_and(|job| job.mode == Mode::Record)
        {
            let pcm = self.job.take().unwrap().finish()?;
            self.job = Some(Job::start(
                Mode::Transcribe,
                &self.cfg.transcribe,
                wav(&pcm)?,
            )?);
        } else if self.job.is_none() {
            // A quick tap released before the next frame never records.
            self.draft = None;
        }
        Ok(())
    }

    pub fn poll(&mut self) -> Result<Option<String>> {
        let Some(job) = &mut self.job else {
            return Ok(None);
        };
        if Instant::now() >= job.deadline {
            self.stop();
            return Err(
                "Voice helper timed out. Hold F8 for less than one minute or check [voice].",
            );
        }
        if !job.child.has_exited().map_err(|_| job.mode.note())? {
            return Ok(None);
        }
        let mode = job.mode;
        let bytes = self.job.take().unwrap().finish()?;
        match mode {
            Mode::Speak => Ok(None),
            Mode::Record => Err(RECORD),
            Mode::Transcribe => {
                let transcript = std::str::from_utf8(&bytes).map_err(|_| TRANSCRIBE)?.trim();
                if transcript.is_empty()
                    || transcript
                        .chars()
                        .any(|c| c.is_control() && !c.is_whitespace())
                {
                    return Err(TRANSCRIBE);
                }
                Ok(Some(transcript.replace("\r\n", "\n").replace('\r', "\n")))
            }
        }
    }

    fn label(&self) -> Option<&'static str> {
        match self.job.as_ref().map(|job| job.mode) {
            Some(Mode::Speak) => Some("Speaking | Esc: stop"),
            Some(Mode::Transcribe) => Some("Transcribing | Esc: cancel"),
            Some(Mode::Record) | None if self.draft.is_some() => {
                Some("MIC RECORDING | release F8 to transcribe | Esc: cancel")
            }
            _ => None,
        }
    }
}

fn final_text(
    message: &MessageInfo,
    require_harness: bool,
    invalid_patterns: bool,
) -> Option<Result<String>> {
    if message.role != "assistant" || message.content.trim().is_empty() {
        return None;
    }
    let meta: serde_json::Value =
        serde_json::from_str(message.meta.as_deref().unwrap_or("{}")).ok()?;
    if (require_harness && !meta["harness"].is_string())
        || meta["placeholder"] == true
        || meta["truncated"] == true
        // A completed Run can still carry nonempty text from an early
        // provider stop. Ordinary answers have no stored stop reason.
        || !meta["stop_reason"].is_null()
        || !meta["tool_calls"].is_null()
    {
        return None;
    }
    // A long message is not a reason to keep a second copy of it in the UI.
    Some(if message.content.len() > MAX_TEXT {
        Err("This answer exceeds the 64 KiB speech limit. Ask for a shorter answer.")
    } else if invalid_patterns {
        Err("Speech skipped. Fix invalid security.secret_patterns in config.toml and restart.")
    } else if formless_core::secrets::scan(&message.content).is_some() {
        Err("Speech skipped. This answer matches a redaction rule.")
    } else {
        Ok(message.content.clone())
    })
}

impl App {
    fn can_dictate(&self) -> bool {
        self.view == View::Chat
            && self.focused
            && self.current.is_some()
            && self.find.is_none()
            && self.input.searching().is_none()
            && self.input.selection().is_none()
            && self.current_question().is_none()
            && self.approvals.is_empty()
            && self.promotions.is_empty()
            && self.editing_id.is_none()
            && self.editing_queued.is_none()
            && self.bulk.is_none()
            && self.import_mode.is_none()
            && self.instructing.is_none()
            && self.renaming.is_none()
            && self.switcher.is_none()
            && !self.search_mode
            && self.wizard.is_none()
            && self.editor.is_none()
            && self.pager.is_none()
            && !self.topic.has_permission()
            && !self.hunk_review_is_visible()
            && !self.quit_confirm
            && !self.should_quit
    }

    pub(super) fn voice_arm(&mut self, key: &KeyEvent) -> bool {
        if key.code != KeyCode::F(8) || !key.modifiers.is_empty() || !self.can_dictate() {
            return false;
        }
        if key.kind != KeyEventKind::Press || self.voice.pressed {
            return true;
        }
        if cfg!(windows) || self.enhanced_keys {
            self.voice.pressed = true;
        }
        if !self.voice.enabled()
            || !Path::new(&self.voice.cfg.record[0]).is_file()
            || !Path::new(&self.voice.cfg.transcribe[0]).is_file()
        {
            self.notes.push(CONFIGURE.into());
        } else if !cfg!(windows) && !self.enhanced_keys {
            self.notes
                .push("F8 dictation needs a terminal reporting key release, such as kitty.".into());
        } else {
            self.voice.stop();
            self.voice.draft = Some((
                self.current.clone().unwrap(),
                self.input.expanded(),
                self.input.cursor_byte(),
            ));
        }
        true
    }

    pub(super) fn voice_control(&mut self, key: &KeyEvent) -> bool {
        if key.code == KeyCode::F(8) && key.kind == KeyEventKind::Release {
            self.voice.pressed = false;
            if let Err(note) = self.voice.release() {
                self.voice_failed(note);
            }
            return true;
        }
        if self.voice.label().is_some()
            && key.kind == KeyEventKind::Press
            && (key.code == KeyCode::Esc
                || (key.code == KeyCode::Char('c')
                    && key.modifiers.contains(KeyModifiers::CONTROL)))
        {
            self.voice.stop();
            return true;
        }
        // Never interpret Enter while a dictated draft is unfinished.
        self.voice.draft.is_some()
    }

    pub(super) fn voice_draw(&self, frame: &mut Frame) {
        if let Some(label) = self.voice.label() {
            let area = frame.area();
            let bar = Rect::new(area.x, area.y, area.width, area.height.min(1));
            frame.render_widget(Clear, bar);
            frame.render_widget(
                Paragraph::new(label)
                    .style(Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)),
                bar,
            );
        }
    }

    pub(super) fn voice_after_draw(&mut self, area: Rect) {
        if self.voice.draft.is_none() {
            return;
        }
        if area.width < 16 || area.height == 0 || !self.can_dictate() {
            self.voice_failed(
                "Dictation cancelled. Keep the composer and microphone indicator visible.",
            );
        } else if self.voice.job.is_none() {
            match Job::start(Mode::Record, &self.voice.cfg.record, Vec::new()) {
                Ok(job) => self.voice.job = Some(job),
                Err(note) => self.voice_failed(note),
            }
        }
    }

    pub(super) fn voice_failed(&mut self, note: &str) {
        self.voice.stop();
        self.notes.push(note.into());
    }

    pub(super) fn voice_tick(&mut self) {
        if self.voice.draft.is_some() && !self.can_dictate() {
            self.voice.stop();
            return;
        }
        match self.voice.poll() {
            Ok(Some(text)) => {
                let Some((session, before, cursor)) = self.voice.draft.take() else {
                    return;
                };
                if self.is_current(&session)
                    && self.input.cursor_byte() == cursor
                    && self.input.expanded() == before
                {
                    self.input.insert_str(&text);
                    self.input.set_literal(true);
                    self.notes
                        .push("Dictated draft: review and press Enter to send.".into());
                } else {
                    self.notes
                        .push("Draft changed; dictation discarded.".into());
                }
            }
            Ok(None) => {}
            Err(note) => self.voice_failed(note),
        }
    }
}

#[cfg(test)]
#[path = "voice_tests.rs"]
mod tests;
