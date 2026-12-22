//! One client session with the brain: send frames and element tables, run the
//! brain's commands through the mode gate, answer confirmations and queries.
//!
//! Defaults are the safe ones: dry-run mode (plan, post nothing), full-screen
//! capture unless the user picks Private mode, confirmations denied by a
//! client without UI, Esc twice stops everything.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use crate::backend::{AxAction, Backends};
use crate::lines::{self, Line};
use crate::media::{self, MediaKind};
use crate::overlay::{self, OverlayEvent, OverlayObserver};
use crate::plan::{self, Mapping};
use crate::privacy::{self, CaptureScope, FrameGuard, TargetBinding};
use crate::protocol::brain::Speaker as LiveSpeaker;
use crate::protocol::*;
use crate::safety::{self, ConfirmPolicy, Decision, InputArbiter, UserEvent};
use crate::transport::{Incoming, Transport};

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// `client` in session.create, e.g. "freefall-windows/0.1".
    pub client_name: String,
    pub mode: Mode,
    pub scope: CaptureScope,
    pub drive_consent: bool,
    pub confirm: ConfirmPolicy,
    /// `platform` in session.create (macos, windows, linux): the brain plans
    /// ctrl shortcuts on Windows and Linux. From the client name by default.
    pub platform: Option<String>,
}

impl ClientConfig {
    pub fn new(client_name: &str) -> Self {
        ClientConfig {
            client_name: client_name.to_string(),
            mode: Mode::DryRun,
            scope: CaptureScope::FullScreen { display: 1 },
            drive_consent: false,
            confirm: ConfirmPolicy::Deny,
            platform: platform_of(client_name).map(str::to_string),
        }
    }
}

/// Drains the user's input since the last call (the OS monitor).
pub type UserMonitor = Box<dyn FnMut() -> Vec<UserEvent>>;

const KEEP_FRAMES: usize = 16;
const KEEP_TABLES: usize = 8;
/// Keep streaming screen frames briefly after the last microphone audio so
/// the brain can finish that utterance's turn.
const AUDIO_FRAME_HOLD_S: f64 = 1.2;
/// Keep streaming screen frames while a command or task is active, and for
/// this long afterwards so the brain can see the result it asked for.
const BUSY_FRAME_HOLD_S: f64 = 4.0;

pub struct Client<T: Transport> {
    pub cfg: ClientConfig,
    t: T,
    b: Backends,
    started: Instant,
    ids: u64,
    pub session: Option<String>,
    seq: u32,
    audio_seq: u32,
    frames: VecDeque<(u32, Mapping)>,
    guard: FrameGuard,
    tables: VecDeque<(String, Vec<AxElement>)>,
    last_table: Option<(Vec<AxElement>, [u32; 2])>,
    table_serial: u32,
    arbiter: InputArbiter,
    /// Commands not finished yet, the running one first.
    queue: VecDeque<WireCommand>,
    /// When the `wait` at the front of the queue is over.
    wake: Option<Instant>,
    /// Results not sent yet.
    finished: Vec<CommandResult>,
    stopped: bool,
    /// Live mode state from the brain's `live.state` events.
    live_on: bool,
    live_provider: Option<String>,
    live_error: Option<String>,
    live_fps: Option<f64>,
    live_audio_rate: Option<u32>,
    /// Server-VAD speech state reported by `live.activity`.
    live_user_active: bool,
    live_agent_active: bool,
    /// Push-to-talk recorder is on.
    recording: bool,
    /// The last `f64` client time until which frames should keep flowing
    /// (after audio or an action), and whether a task label is active.
    frame_hold_until: f64,
    task_active: bool,
    /// Confirmed Live transcripts in order: (role, text, final).
    pub live_transcripts: Vec<(String, String, bool)>,
    /// The OS user-input monitor (low-level hooks on Windows), polled between
    /// brain messages and before every command, so takeover and Esc twice
    /// fire while a batch runs.
    monitor: Option<UserMonitor>,
    /// Local-only notes (never sent to the brain or a model).
    pub log: Vec<String>,
    /// Brain `error` events as `code: message`, for the voice loop to show.
    pub errors: Vec<String>,
    pub said: Vec<String>,
    pub labels: Vec<String>,
    pub results: Vec<CommandResult>,
    /// Optional visual overlay (Linux Drop cursor + HUD).
    observer: Option<Box<dyn OverlayObserver>>,
}

impl<T: Transport> Client<T> {
    pub fn new(cfg: ClientConfig, t: T, b: Backends) -> Self {
        let guard = FrameGuard::new(&cfg.scope);
        Client {
            cfg,
            t,
            b,
            started: Instant::now(),
            ids: 0,
            session: None,
            seq: 0,
            audio_seq: 0,
            frames: VecDeque::new(),
            guard,
            tables: VecDeque::new(),
            last_table: None,
            table_serial: 0,
            arbiter: InputArbiter::new(),
            queue: VecDeque::new(),
            wake: None,
            finished: Vec::new(),
            stopped: false,
            live_on: false,
            live_provider: None,
            live_error: None,
            live_fps: None,
            live_audio_rate: None,
            live_user_active: false,
            live_agent_active: false,
            recording: false,
            frame_hold_until: 0.0,
            task_active: false,
            live_transcripts: Vec::new(),
            monitor: None,
            log: Vec::new(),
            errors: Vec::new(),
            said: Vec::new(),
            labels: Vec::new(),
            results: Vec::new(),
            observer: None,
        }
    }

    pub fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    pub fn stopped(&self) -> bool {
        self.stopped
    }

    /// Attach the visual overlay that receives [`OverlayEvent`]s.
    pub fn set_observer(&mut self, observer: Box<dyn OverlayObserver>) {
        self.observer = Some(observer);
        self.overlay_state("idle", "Freefall", "");
    }

    pub fn overlay_event(&mut self, event: OverlayEvent) {
        if let Some(observer) = self.observer.as_mut() {
            observer.event(event);
        }
    }

    pub fn overlay_state(&mut self, state: &'static str, label: &str, detail: &str) {
        self.overlay_event(OverlayEvent::State {
            state,
            label: label.to_string(),
            detail: detail.to_string(),
        });
    }

    pub fn overlay_log(&mut self, kind: &'static str, text: impl Into<String>) {
        self.overlay_event(OverlayEvent::Log {
            kind,
            text: text.into(),
        });
    }

    pub fn overlay_recording(&mut self, recording: bool) {
        self.recording = recording;
        if recording {
            self.hold_frames(AUDIO_FRAME_HOLD_S);
        }
        self.overlay_event(OverlayEvent::Recording(recording));
    }

    pub fn overlay_mic(&mut self, level: f64) {
        self.overlay_event(OverlayEvent::Mic(level));
    }

    /// Hold client frame capture open for a little while (seconds from now).
    fn hold_frames(&mut self, seconds: f64) {
        let until = self.now() + seconds;
        if until > self.frame_hold_until {
            self.frame_hold_until = until;
        }
    }

    /// Whether the client should capture and send screen frames right now:
    /// only while the user is recording/speaking, a command or task is
    /// running, or for a short hold just after one ended.
    pub fn frames_active(&self) -> bool {
        if self.stopped {
            return false;
        }
        self.recording
            || self.live_user_active
            || self.task_active
            || !self.queue.is_empty()
            || self.wake.is_some()
            || self.now() < self.frame_hold_until
    }

    pub fn recording(&self) -> bool {
        self.recording
    }

    pub fn live_active(&self) -> bool {
        self.live_on
    }

    pub fn live_provider(&self) -> Option<&str> {
        self.live_provider.as_deref()
    }

    pub fn live_error(&self) -> Option<&str> {
        self.live_error.as_deref()
    }

    pub fn live_fps(&self) -> Option<f64> {
        self.live_fps
    }

    pub fn live_audio_rate(&self) -> Option<u32> {
        self.live_audio_rate
    }

    /// Start a Live session on the brain. `provider` None uses the brain's
    /// configured Live provider; `speak` opts into model audio when available.
    pub fn start_live(&mut self, provider: Option<&str>, speak: bool) -> Result<(), String> {
        let mut data = serde_json::Map::new();
        if let Some(provider) = provider {
            data.insert("provider".into(), Value::String(provider.to_string()));
        }
        if speak {
            data.insert("speak".into(), Value::Bool(true));
        }
        // Starting Live is an explicit user choice: they consent to the
        // microphone streaming to the Live model even if local Whisper is
        // configured as the fallback outside Live mode.
        data.insert("voice_consent".into(), Value::Bool(true));
        self.send(ev::LIVE_START, &Value::Object(data))
    }

    /// Stop the Live session on the brain (the brain answers `live.state` off).
    pub fn stop_live(&mut self) -> Result<(), String> {
        self.send(ev::LIVE_STOP, &json!({}))
    }

    fn send(&mut self, kind: &str, data: &impl Serialize) -> Result<(), String> {
        self.ids += 1;
        let text = encode(kind, self.session.as_deref(), self.now(), self.ids, data);
        self.t.send_text(text)
    }

    fn binding(&self) -> Option<TargetBinding> {
        self.cfg.scope.binding()
    }

    /// Send `session.create` and wait for `session.created`.
    pub fn start(&mut self, timeout: Duration) -> Result<SessionCreated, String> {
        let mut modes = vec![Mode::DryRun];
        if self.cfg.mode != Mode::DryRun {
            modes.push(self.cfg.mode);
        }
        let target_app = match &self.cfg.scope {
            CaptureScope::Private { name, .. } => Some(name.clone()),
            CaptureScope::FullScreen { .. } => None,
        };
        let mut capabilities = vec!["ax.query".to_string(), "live".to_string()];
        if target_app.is_some() {
            capabilities.push("ax.elements".to_string()); // element tables need a bound target
        }
        // The brain uses the first display until the frame metadata arrives.
        let mut displays = self.b.capture.displays();
        if self.cfg.platform.as_deref() == Some("windows")
            && let CaptureScope::Private { display, .. } = self.cfg.scope
            && let Some(index) = displays.iter().position(|d| d.id == display)
        {
            displays[..=index].rotate_right(1);
        }
        let create = SessionCreate {
            client: self.cfg.client_name.clone(),
            displays,
            modes,
            mode: self.cfg.mode,
            input_backend: if self.cfg.mode.posts_nothing() {
                "dry-run".into()
            } else {
                self.b.input.name().into()
            },
            target_app,
            capabilities,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
            platform: self.cfg.platform.clone(),
        };
        self.send(ev::SESSION_CREATE, &create)?;
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(BrainEvent::SessionCreated(c)) = self.pump(deadline - Instant::now())? {
                return Ok(c);
            }
        }
        Err("no session.created from the brain".into())
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.overlay_log("user", format!("“{}”", overlay::compact(text, 72)));
        self.hold_frames(BUSY_FRAME_HOLD_S);
        self.send(ev::INPUT_TEXT_APPEND, &json!({ "text": text }))
    }

    /// Stream one PCM16 24 kHz mono microphone chunk to the brain.
    pub fn send_audio(&mut self, pcm: &[u8]) -> Result<(), String> {
        if pcm.is_empty() {
            return Ok(());
        }
        self.hold_frames(AUDIO_FRAME_HOLD_S);
        self.audio_seq = self.audio_seq.wrapping_add(1);
        let seq = self.audio_seq;
        self.t
            .send_binary(media::encode(MediaKind::AudioIn, self.now(), seq, pcm))
    }

    /// Close the push-to-talk recording: the brain transcribes and plans it.
    /// In Live mode the microphone stream stays open and the model detects the
    /// end of the utterance itself; no local transcription runs.
    pub fn send_audio_end(&mut self) -> Result<(), String> {
        if self.live_on {
            return Ok(());
        }
        self.hold_frames(5.0);
        self.send(ev::INPUT_AUDIO_END, &json!({}))
    }

    /// Capture and send one frame if the scope allows it, then the target's
    /// element table (Private mode). Returns whether a frame was sent.
    pub fn capture_once(&mut self) -> Result<bool, String> {
        if self.stopped || self.guard.tripped().is_some() {
            return Ok(false);
        }
        // Live layout first (#748): bounds, windows and input must agree
        // with the OS right now, not with startup coordinates.
        self.b.capture.refresh();
        let display = self.cfg.scope.display();
        let bounds = self.b.capture.display_bounds(display).ok_or("unknown display")?;
        let windows = self.b.capture.windows();
        let plan = match privacy::plan_capture(&self.cfg.scope, bounds, &windows) {
            Ok(p) => p,
            Err(why) => {
                self.log.push(format!("no frame: {why:?}"));
                return Ok(false);
            }
        };
        // Commands run in this same loop, so every input acknowledged so far
        // was posted before this instant and none during the grab.
        let captured = self.now();
        let frame = self.b.capture.grab(display, &plan)?;
        if !self.guard.allow(frame.owner, self.b.probe.as_ref()) {
            self.log
                .push(format!("capture stopped: {}", self.guard.tripped().unwrap_or("guard")));
            return Ok(false);
        }
        self.seq += 1;
        let seq = self.seq;
        let size = [frame.width, frame.height];
        self.t
            .send_binary(media::encode(MediaKind::ScreenFrame, self.now(), seq, &frame.jpeg))?;
        let private = plan.keep.is_some();
        let meta = FrameMeta {
            seq,
            width: frame.width,
            height: frame.height,
            display,
            scale: frame.width as f64 / plan.region[2],
            changed_rect: None,
            region: private.then_some(plan.region),
            windows: plan.windows,
            captured: Some(captured),
        };
        self.send(ev::FRAME_META, &meta)?;
        self.frames.push_back((
            seq,
            Mapping {
                region: plan.region,
                frame: size,
            },
        ));
        while self.frames.len() > KEEP_FRAMES {
            self.frames.pop_front();
        }
        if let Some(target) = self.binding() {
            self.send_table(target, seq, plan.region, size)?;
        }
        Ok(true)
    }

    fn send_table(&mut self, target: TargetBinding, seq: u32, region: [f64; 4], size: [u32; 2]) -> Result<(), String> {
        let tree = self.b.ax.tree(target, region, size)?;
        let (elements, truncated) = privacy::element_table(&tree, target, size);
        if self.last_table.as_ref() == Some(&(elements.clone(), size))
            && let Some((table, _)) = self.tables.back()
        {
            let table = table.clone();
            return self.send(
                ev::AX_ELEMENTS,
                &AxElements {
                    table,
                    frame_seq: seq,
                    frame: size,
                    elements: None,
                    truncated: None,
                    unchanged: Some(true),
                },
            );
        }
        self.table_serial += 1;
        let table = format!("t{}", self.table_serial);
        self.tables.push_back((table.clone(), elements.clone()));
        while self.tables.len() > KEEP_TABLES {
            self.tables.pop_front();
        }
        self.last_table = Some((elements.clone(), size));
        self.send(
            ev::AX_ELEMENTS,
            &AxElements {
                table,
                frame_seq: seq,
                frame: size,
                elements: Some(elements),
                truncated: truncated.then_some(true),
                unchanged: None,
            },
        )
    }

    /// Receive and handle at most one message, and carry on after a `wait`
    /// that is over. Returns early when a `wait` ends before `timeout`.
    pub fn pump(&mut self, timeout: Duration) -> Result<Option<BrainEvent>, String> {
        let left = |t: Instant| t.saturating_duration_since(Instant::now());
        let timeout = self.wake.map_or(timeout, |t| timeout.min(left(t)));
        let text = match self.t.recv(timeout)? {
            // Only when nothing has arrived: a stop already sent comes first.
            None => return self.run_queue().map(|_| None),
            Some(Incoming::Binary(_)) => return Ok(None), // agent voice: not in this skeleton
            Some(Incoming::Closed) => return Err("brain closed the session".into()),
            Some(Incoming::Text(t)) => t,
        };
        let event = BrainEvent::parse(&text)?;
        self.handle(&event)?;
        Ok(Some(event))
    }

    fn handle(&mut self, event: &BrainEvent) -> Result<(), String> {
        match event {
            BrainEvent::SessionCreated(c) => self.session = Some(c.session.clone()),
            BrainEvent::Label(l) => {
                if matches!(l.label.as_str(), "Paused" | "Listening") {
                    // The task ended. As on macOS, what is left never runs and
                    // nothing stays held; the brain forgets its holds here too.
                    self.queue.clear();
                    self.wake = None;
                    self.release_input();
                    self.task_active = false;
                }
                if matches!(l.label.as_str(), "Thinking" | "Working") {
                    self.task_active = true;
                    self.hold_frames(BUSY_FRAME_HOLD_S);
                } else if matches!(
                    l.label.as_str(),
                    "Paused" | "Listening" | "Waiting for you" | "Waiting" | "Done" | "Error"
                ) {
                    self.task_active = false;
                    self.frame_hold_until = 0.0;
                }
                self.labels.push(l.label.clone());
                self.overlay_state(
                    overlay::state_for_label(&l.label),
                    &l.label,
                    l.detail.as_deref().unwrap_or(""),
                );
            }
            BrainEvent::Say(s) => {
                self.said.push(s.text.clone());
                self.overlay_event(OverlayEvent::Say { text: s.text.clone() });
            }
            BrainEvent::Error(e) => {
                let text = format!("{}: {}", e.code, e.message);
                self.log.push(format!("brain error {text}"));
                self.errors.push(text.clone());
                self.overlay_log("error", overlay::compact(&text, 110));
                self.overlay_state("error", "Error", &overlay::compact(&e.message, 80));
            }
            BrainEvent::Commands(c) => {
                self.hold_frames(BUSY_FRAME_HOLD_S);
                for cmd in &c.cmds {
                    self.observe_command(cmd, c.frame_seq);
                }
                self.queue.extend(c.cmds.iter().cloned());
                self.run_queue()?;
            }
            BrainEvent::SafetyStarted(s) => {
                if let Some(t) = &s.target
                    && let Some((x, y)) = self.map_cursor(t.x, t.y, s.frame_seq)
                {
                    self.overlay_event(OverlayEvent::Cursor { x, y, ripple: false });
                }
            }
            BrainEvent::SafetyFinished(s) => {
                if s.withdrawn == Some(true) {
                    self.overlay_event(OverlayEvent::Rest);
                }
            }
            BrainEvent::ConfirmRequest(r) => {
                let approved = self.cfg.confirm == ConfirmPolicy::Approve && !self.stopped;
                self.log.push(format!("confirm {:?}: {}", approved, r.summary));
                self.overlay_log("info", format!("Allow? {}", overlay::compact(&r.summary, 62)));
                self.send(
                    ev::CONFIRM_REPLY,
                    &ConfirmReply {
                        confirm_id: r.confirm_id.clone(),
                        approved,
                    },
                )?;
            }
            BrainEvent::AxQuery(q) => {
                // Only the bound target's elements; without one, nothing (no other app is read).
                let (elements, frame) = match (self.binding(), self.frames.back().map(|(_, m)| *m)) {
                    (Some(target), Some(m)) => {
                        let tree = self.b.ax.tree(target, m.region, m.frame)?;
                        (privacy::element_table(&tree, target, m.frame).0, Some(m.frame))
                    }
                    _ => (Vec::new(), None),
                };
                let app = match &self.cfg.scope {
                    CaptureScope::Private { name, .. } => Some(name.clone()),
                    CaptureScope::FullScreen { .. } => None,
                };
                self.send(
                    ev::AX_RESULT,
                    &AxResult {
                        query_id: q.query_id.clone(),
                        app,
                        elements,
                        frame,
                    },
                )?;
            }
            BrainEvent::TaskUpdated(t) => match t.state.as_str() {
                "active" | "running" | "queued" => {
                    self.task_active = true;
                    self.hold_frames(BUSY_FRAME_HOLD_S);
                }
                "done" => {
                    self.task_active = false;
                    self.overlay_log("info", "Task complete");
                    self.overlay_state("done", "Done", "");
                }
                "stopped" | "failed" | "cancelled" => {
                    self.task_active = false;
                    self.overlay_log("info", "Task stopped");
                }
                _ => {}
            },
            BrainEvent::LiveState(s) => {
                self.live_on = s.on;
                self.live_provider = s.provider.clone();
                self.live_error = s.error.clone();
                self.live_fps = s.fps;
                self.live_audio_rate = s.audio_rate;
                if s.on {
                    let provider = s.provider.as_deref().unwrap_or("live");
                    self.log.push(format!("live on: {provider}"));
                    self.overlay_log("info", format!("Live: {}", overlay::compact(provider, 56)));
                    self.overlay_state("listening", "Live", &overlay::compact(provider, 80));
                    self.overlay_event(OverlayEvent::Live {
                        on: true,
                        provider: s.provider.clone(),
                        error: None,
                    });
                } else {
                    self.live_user_active = false;
                    self.live_agent_active = false;
                    if let Some(err) = &s.error {
                        self.log.push(format!("live failed: {err}"));
                        self.errors.push(format!("live: {err}"));
                        self.overlay_log("error", overlay::compact(&format!("Live: {err}"), 110));
                        self.overlay_state("error", "Live error", &overlay::compact(err, 80));
                    } else {
                        self.log.push("live off".into());
                        self.overlay_log("info", "Live stopped");
                        self.overlay_state("idle", "Freefall", "");
                    }
                    self.overlay_event(OverlayEvent::Live {
                        on: false,
                        provider: s.provider.clone(),
                        error: s.error.clone(),
                    });
                }
            }
            BrainEvent::LiveTranscript(t) => {
                let role = match t.role {
                    LiveSpeaker::User => "user",
                    LiveSpeaker::Agent => "agent",
                };
                let is_final = t.is_final.unwrap_or(false);
                self.live_transcripts.push((role.to_string(), t.text.clone(), is_final));
                if is_final {
                    self.log.push(format!("live {role}: {}", t.text));
                }
                self.overlay_event(OverlayEvent::Transcript {
                    role: role.to_string(),
                    text: t.text.clone(),
                    is_final,
                });
            }
            BrainEvent::LiveActivity(a) => {
                let who = match a.who {
                    LiveSpeaker::User => "user",
                    LiveSpeaker::Agent => "agent",
                };
                let interrupted = a.interrupted.unwrap_or(false);
                match a.who {
                    LiveSpeaker::User => {
                        self.live_user_active = a.active;
                        if a.active {
                            self.hold_frames(AUDIO_FRAME_HOLD_S);
                        }
                    }
                    LiveSpeaker::Agent => {
                        self.live_agent_active = a.active && !interrupted;
                    }
                }
                if interrupted {
                    self.live_agent_active = false;
                }
                self.overlay_event(OverlayEvent::LiveActivity {
                    who: who.to_string(),
                    active: a.active,
                    interrupted,
                });
            }
            BrainEvent::Other(_) => {}
        }
        Ok(())
    }

    /// Tell the overlay what an incoming command is about to do, and fly the
    /// Drop cursor to its target when the command has a frame point.
    fn observe_command(&mut self, c: &WireCommand, batch_frame: Option<u32>) {
        if let Ok(line) = lines::parse(&c.line)
            && let Some(summary) = command_summary(&line, &c.line, c.target.as_ref())
        {
            self.overlay_log("action", summary);
        }
        if let Some((x, y, ripple)) = self.command_cursor(c, batch_frame) {
            self.overlay_event(OverlayEvent::Cursor { x, y, ripple });
        }
    }

    fn mapping_for(&self, seq: Option<u32>) -> Option<Mapping> {
        seq.and_then(|s| self.frames.iter().rev().find(|(n, _)| *n == s).map(|(_, m)| *m))
            .or_else(|| self.frames.back().map(|(_, m)| *m))
            .or_else(|| {
                self.last_table.as_ref().map(|(_, size)| Mapping {
                    region: [0.0, 0.0, size[0] as f64, size[1] as f64],
                    frame: *size,
                })
            })
    }

    /// Map a point in frame pixels to global points, clamped to the frame.
    fn map_cursor(&self, px: f64, py: f64, seq: Option<u32>) -> Option<(f64, f64)> {
        let mapping = self.mapping_for(seq)?;
        let w = mapping.frame[0] as i64;
        let h = mapping.frame[1] as i64;
        if w <= 0 || h <= 0 {
            return None;
        }
        let ix = (px.round() as i64).clamp(0, w - 1);
        let iy = (py.round() as i64).clamp(0, h - 1);
        mapping.to_global(ix, iy).ok()
    }

    fn command_cursor(&self, c: &WireCommand, batch_frame: Option<u32>) -> Option<(f64, f64, bool)> {
        let line = lines::parse(&c.line).ok()?;
        let seq = c.frame_seq.or(c.seq).or(batch_frame);
        let mapping = self.mapping_for(seq)?;
        let (px, py) = match &c.target {
            Some(target) => (target.x.round() as i64, target.y.round() as i64),
            None => match line.point() {
                Some((x, y)) => (x, y),
                None if matches!(&line, Line::Open { .. }) => {
                    ((mapping.frame[0] / 2) as i64, (mapping.frame[1] / 2) as i64)
                }
                None => return None,
            },
        };
        let (x, y) = mapping.to_global(px, py).ok()?;
        let ripple = matches!(
            line,
            Line::Click { .. }
                | Line::Double { .. }
                | Line::Drag { .. }
                | Line::Scroll { .. }
                | Line::PressElement { .. }
                | Line::TypeElement { .. }
                | Line::FocusElement { .. }
                | Line::Open { .. }
        ) || matches!(&line, Line::NoInput { verb } if verb == "point" || verb == "point_at");
        Some((x, y, ripple))
    }

    /// Run queued commands up to a `wait` that is not over, and send their
    /// results. It never sleeps: frames, queries and stop go on meanwhile.
    fn run_queue(&mut self) -> Result<(), String> {
        while let Some(c) = self.queue.front().cloned() {
            // The user moves first: a takeover or Esc twice since the last
            // command NACKs the rest, which then never run.
            if self.poll_user()? != Decision::Ignore {
                break;
            }
            if let Ok(Line::Wait { ms }) = lines::parse(&c.line)
                && !self.stopped
            {
                let now = Instant::now();
                if now < *self.wake.get_or_insert(now + Duration::from_millis(ms)) {
                    break;
                }
                self.wake = None;
            }
            let result = self.execute(&c);
            self.finished.push(result);
            self.queue.pop_front();
        }
        self.send_results()
    }

    fn send_results(&mut self) -> Result<(), String> {
        if self.finished.is_empty() {
            return Ok(());
        }
        self.hold_frames(BUSY_FRAME_HOLD_S);
        let results = std::mem::take(&mut self.finished);
        self.results.extend(results.iter().cloned());
        self.send(ev::COMMAND_RESULTS, &CommandResults { results })
    }

    fn execute(&mut self, c: &WireCommand) -> CommandResult {
        let outcome = self.run(c);
        let at = self.now();
        match outcome {
            Ok(observed) => {
                if let Some(name) = observed.get("opened_app").and_then(Value::as_str) {
                    self.overlay_log("info", format!("Opened {}", overlay::compact(name, 48)));
                }
                CommandResult {
                    cmd_id: c.cmd_id.clone(),
                    ok: true,
                    at,
                    error: None,
                    observed: Some(observed),
                }
            }
            Err(error) => {
                let message = match lines::parse(&c.line)
                    .ok()
                    .and_then(|line| command_summary(&line, &c.line, c.target.as_ref()))
                {
                    Some(summary) => format!("{summary}: {error}"),
                    None => error.clone(),
                };
                self.overlay_log("error", overlay::compact(&format!("Failed: {message}"), 112));
                CommandResult {
                    cmd_id: c.cmd_id.clone(),
                    ok: false,
                    at,
                    error: Some(error),
                    observed: None,
                }
            }
        }
    }

    fn run(&mut self, c: &WireCommand) -> Result<Value, String> {
        if self.stopped {
            return Err("bad_command: stopped by the user".into());
        }
        let line = lines::parse(&c.line).map_err(|e| format!("bad_command: {e}"))?;
        if !line.posts_input() {
            return Ok(json!({ "via": "noop" }));
        }
        let target = self.binding();
        safety::check_mode(self.cfg.mode, c.mode, self.cfg.drive_consent, target.is_some())?;
        if line.is_element() {
            return self.run_element(c, &line);
        }
        if matches!(&line, Line::Release { key } if key == "all") {
            if self.cfg.mode == Mode::DryRun {
                return Ok(json!({ "via": "dry-run", "planned": ["release all"] }));
            }
            // The brain's own `release all` ends a drag where the pointer is.
            let released = self.release(false);
            return Ok(json!({ "via": "hid-events", "released": released }));
        }
        if let Line::Open { target } = &line {
            return self.open(target);
        }
        let seq = c.frame_seq.or(c.seq).ok_or("no_frame_mapping")?;
        let mapping = self
            .frames
            .iter()
            .find(|(s, _)| *s == seq)
            .map(|(_, m)| *m)
            .ok_or("no_frame_mapping")?;
        let events = plan::plan(&line, &mapping)?;
        if self.cfg.mode == Mode::DryRun {
            let planned: Vec<String> = events.iter().map(ToString::to_string).collect();
            return Ok(json!({ "via": "dry-run", "planned": planned }));
        }
        match self.b.input.post(&events, self.cfg.mode, target) {
            Ok(via) => Ok(json!({ "via": via })),
            Err(e) => {
                // Part of the events may have gone out: let go of anything
                // the agent still holds before reporting the failure.
                let released = self.release_input();
                if !released.is_empty() {
                    self.log.push(format!("released after a failed post: {released:?}"));
                }
                Err(e)
            }
        }
    }

    /// Let go of every key and button the agent holds (drive mode), as a stop
    /// does: a held mouse button goes back to where it went down first.
    /// Returns the names released; a failure is logged, never fatal.
    pub fn release_input(&mut self) -> Vec<String> {
        self.release(true)
    }

    fn release(&mut self, back: bool) -> Vec<String> {
        if self.cfg.mode.posts_nothing() {
            return Vec::new();
        }
        let res = if back {
            self.b.input.let_go()
        } else {
            self.b.input.release_all()
        };
        match res {
            Ok(names) => names,
            Err(e) => {
                self.log.push(format!("release failed: {e}"));
                Vec::new()
            }
        }
    }

    /// The OS user-input monitor, polled between brain messages and before
    /// every command.
    pub fn set_user_monitor(&mut self, monitor: UserMonitor) {
        self.monitor = Some(monitor);
    }

    /// Feed everything the user did since the last poll to the session.
    /// Returns the strongest decision (KillAll over Interrupt over Ignore).
    pub fn poll_user(&mut self) -> Result<Decision, String> {
        let events = match self.monitor.as_mut() {
            Some(m) => m(),
            None => return Ok(Decision::Ignore),
        };
        let mut strongest = Decision::Ignore;
        for e in events {
            match self.on_user_event(e)? {
                Decision::KillAll => strongest = Decision::KillAll,
                Decision::Interrupt if strongest == Decision::Ignore => strongest = Decision::Interrupt,
                _ => {}
            }
        }
        Ok(strongest)
    }

    /// `open "name"`: no input events. A session with a target app opens only
    /// that app (the launcher checks the resolved app against the target).
    /// Dry-run plans it; acting calls the OS launcher.
    fn open(&mut self, name: &str) -> Result<Value, String> {
        let app = |s: &str| s.trim().to_lowercase().trim_end_matches(".exe").to_string();
        let target = match &self.cfg.scope {
            CaptureScope::Private { name, .. } => Some(name.as_str()),
            CaptureScope::FullScreen { .. } => None,
        };
        if self.cfg.mode == Mode::DryRun {
            if let Some(t) = target
                && app(name) != app(t)
            {
                return Err("off_target_app".into());
            }
            return Ok(json!({ "via": "dry-run", "planned": ["open"] }));
        }
        let info = self.b.launcher.open(name, target)?;
        let mut observed = json!({ "via": "launcher", "open": info.kind });
        if let Some(opened) = info.opened_app {
            observed["opened_app"] = json!(opened);
        }
        Ok(observed)
    }

    fn run_element(&mut self, c: &WireCommand, line: &Line) -> Result<Value, String> {
        let target = self.binding().ok_or("no_target_app")?;
        let r = c.element.as_ref().ok_or("bad_command: element line without a table")?;
        let n = match line {
            Line::PressElement { n } | Line::TypeElement { n, .. } | Line::FocusElement { n } => *n,
            _ => unreachable!(),
        };
        if n != r.n {
            return Err("bad_command: element id differs from the table reference".into());
        }
        let (_, table) = self.tables.iter().find(|(t, _)| *t == r.table).ok_or("stale_target")?;
        let el = table.iter().find(|e| e.n == Some(n)).cloned().ok_or("stale_target")?;
        // Re-read: the element must still be there with the same role, name and frame.
        let m = self.frames.back().map(|(_, m)| *m).ok_or("no_frame_mapping")?;
        let tree = self.b.ax.tree(target, m.region, m.frame)?;
        let (now, _) = privacy::element_table(&tree, target, m.frame);
        let same = |e: &AxElement| {
            e.role == el.role
                && (
                    e.title.as_ref(),
                    e.label.as_ref(),
                    e.placeholder.as_ref(),
                    e.id.as_ref(),
                ) == (
                    el.title.as_ref(),
                    el.label.as_ref(),
                    el.placeholder.as_ref(),
                    el.id.as_ref(),
                )
                && (e.x - el.x).abs() <= 1
                && (e.y - el.y).abs() <= 1
                && (e.w - el.w).abs() <= 1
                && (e.h - el.h).abs() <= 1
        };
        let current = now.into_iter().find(same).ok_or("stale_target")?;
        let action = match line {
            Line::PressElement { .. } => AxAction::Press,
            Line::FocusElement { .. } => AxAction::Focus,
            Line::TypeElement { text, .. } => AxAction::Insert(text.clone()),
            _ => unreachable!(),
        };
        if current.enabled == Some(false) && action != AxAction::Focus {
            return Err("element_disabled".into());
        }
        // Background mode must not steal foreground focus (#747): a Focus
        // action (or Press on a text field, which focuses) is refused
        // recoverably so the planner can use coordinates or ask for Drive.
        // Dry-run above already planned it without posting anything.
        if self.cfg.mode == Mode::Background
            && (matches!(action, AxAction::Focus)
                || (matches!(action, AxAction::Press)
                    && matches!(current.role.as_str(), "field" | "combobox" | "document")))
        {
            return Err(
                "background_focus: focusing would steal the foreground in Background mode; use coordinates or Drive mode"
                    .into(),
            );
        }
        let read_back = json!({ "role": current.role, "title": current.title, "label": current.label });
        if self.cfg.mode == Mode::DryRun {
            let verb = match action {
                AxAction::Press => "press",
                AxAction::Focus => "focus",
                AxAction::Insert(_) => "insert",
            };
            return Ok(json!({ "via": "dry-run", "planned": [format!("ax {verb} #{n}")], "element": read_back }));
        }
        let via = self.b.ax.act(target, &current, &action)?;
        Ok(json!({ "via": via, "element": read_back }))
    }

    /// Feed one user input event from the OS monitor. Esc twice stops the
    /// session for good; other user input NACKs what is in flight.
    ///
    /// Takeover follows the macOS client: it applies while commands are in
    /// flight or the agent holds a key or button, and not in background or
    /// guide mode (the user keeps working elsewhere there). Esc twice applies
    /// in every mode. Both let go of whatever the agent holds.
    pub fn on_user_event(&mut self, e: UserEvent) -> Result<Decision, String> {
        let interrupts = !matches!(self.cfg.mode, Mode::Background | Mode::Guide);
        let busy = interrupts && (!self.queue.is_empty() || !self.b.input.held().is_empty());
        let d = self.arbiter.observe(e, busy);
        let scope = match d {
            Decision::Ignore => return Ok(d),
            Decision::Interrupt => {
                self.overlay_log("user", "Interrupted by your input");
                NackScope::UserInput
            }
            Decision::KillAll => {
                self.stopped = true;
                self.overlay_log("error", "Stopped by you");
                self.overlay_state("paused", "Paused", "");
                NackScope::Escape
            }
        };
        let released = self.release_input();
        self.wake = None;
        let cmd_ids: Vec<String> = self.queue.drain(..).map(|c| c.cmd_id).collect();
        let at = self.now();
        self.finished.extend(cmd_ids.iter().map(|id| CommandResult {
            cmd_id: id.clone(),
            ok: false,
            at,
            error: Some("bad_command: interrupted by the user".into()),
            observed: None,
        }));
        let nack = InputNack {
            scope,
            cmd_ids,
            released,
        };
        self.send(ev::INPUT_NACK, &nack)?;
        self.send_results()?;
        Ok(d)
    }

    /// `client.state` with the pointer and held keys. `frontmost` is the
    /// frontmost app instance; only the target's name is ever sent.
    pub fn send_state(
        &mut self,
        held: Vec<String>,
        pointer: Point,
        frontmost: Option<TargetBinding>,
    ) -> Result<(), String> {
        let state = ClientState {
            held,
            frontmost_app: privacy::frontmost_for_wire(frontmost, &self.cfg.scope),
            pointer,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
        };
        self.send(ev::CLIENT_STATE, &state)
    }
}

/// Exit, an error or a panic: never leave a key or button down.
impl<T: Transport> Drop for Client<T> {
    fn drop(&mut self) {
        let _ = self.release_input();
    }
}

/// One short activity-log line for a command, or `None` for silent lines.
fn command_summary(line: &Line, raw: &str, target: Option<&Target>) -> Option<String> {
    let summary = match line {
        Line::Move { x, y } => format!("move {x}, {y}"),
        Line::Click { x, y, button, count } => {
            let name = match button {
                lines::Button::Left => "click",
                lines::Button::Right => "right-click",
                lines::Button::Middle => "middle-click",
            };
            let mut s = format!("{name} {x}, {y}");
            if *count > 1 {
                s.push_str(&format!(" ×{count}"));
            }
            s
        }
        Line::Double { x, y } => format!("double-click {x}, {y}"),
        Line::Drag { x1, y1, x2, y2 } => format!("drag ({x1}, {y1}) → ({x2}, {y2})"),
        Line::Scroll { x, y, dx, dy } => format!("scroll {dx}, {dy} at {x}, {y}"),
        Line::Type { text } => format!("type \"{}\"", overlay::compact(text, 34)),
        Line::Press { keys } => format!("press {}", keys.join("+")),
        Line::Hold { key } => format!("hold {key}"),
        Line::Release { key } => format!("release {key}"),
        Line::PressElement { n } => format!("click #{n}"),
        Line::TypeElement { n, text } => format!("type #{n} \"{}\"", overlay::compact(text, 30)),
        Line::FocusElement { n } => format!("focus #{n}"),
        Line::Open { target } => format!("open \"{}\"", overlay::compact(target, 44)),
        Line::NoInput { verb } if verb == "point" || verb == "point_at" => {
            let label = raw
                .split_once('"')
                .and_then(|(_, rest)| rest.rsplit_once('"').map(|(s, _)| s));
            match label {
                Some(text) if !text.trim().is_empty() => {
                    format!("point at \"{}\"", overlay::compact(text, 40))
                }
                _ => match target {
                    Some(t) => format!("point at {}, {}", t.x.round() as i64, t.y.round() as i64),
                    None => overlay::compact(raw, 56),
                },
            }
        }
        Line::NoInput { .. } | Line::Wait { .. } => return None,
    };
    Some(overlay::compact(&summary, 96))
}
