//! Push-to-talk voice input for the Linux client.
//!
//! A local Unix socket accepts one-line commands from the desktop shortcut
//! helper: `toggle`, `start`, `stop`, `cancel`, `status` and `quit`. While
//! recording, `parecord` (or `pw-record`) streams PCM16 24 kHz mono chunks,
//! sent to the brain as [`MediaKind::AudioIn`](crate::media::MediaKind)
//! binary frames. Stopping sends `input.audio.end`; the brain transcribes,
//! plans and sends commands back through the ordinary session loop.

use std::env;
use std::fs::{self, Permissions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::overlay;
use crate::session::Client;
use crate::transport::Transport;

const RATE: u32 = 24_000;
const READ_CHUNK: usize = 3_840; // 80 ms of PCM16 mono at 24 kHz
const POLL: Duration = Duration::from_millis(20);

/// Where the shortcut helper finds the client when `--voice-socket` is not set.
pub fn default_socket() -> PathBuf {
    match env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir).join("freefall-voice.sock"),
        _ => PathBuf::from("/tmp/freefall-voice.sock"),
    }
}

struct SocketGuard(PathBuf);
impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// One microphone recording. Kills the recorder on drop so no process lingers.
struct Recorder {
    child: Child,
    handle: Option<JoinHandle<()>>,
    rx: Receiver<Vec<u8>>,
    bytes: usize,
}

impl Recorder {
    fn start() -> Result<Recorder, String> {
        let device = env::var("FREEFALL_MIC_DEVICE").ok().filter(|s| !s.trim().is_empty());
        let mut errors = Vec::new();
        let mut attempts: Vec<(&str, Command)> = Vec::new();

        let mut parecord = Command::new("parecord");
        parecord.args([
            "--raw",
            "--format=s16le",
            "--rate=24000",
            "--channels=1",
            "--latency-msec=20",
            "--client-name=Freefall",
        ]);
        parecord.arg(format!("--device={}", device.as_deref().unwrap_or("@DEFAULT_SOURCE@")));
        attempts.push(("parecord", parecord));

        let mut pw_record = Command::new("pw-record");
        pw_record.args(["--rate=24000", "--channels=1", "--format=s16", "--latency=20ms"]);
        if let Some(dev) = device.as_deref().filter(|d| *d != "@DEFAULT_SOURCE@") {
            pw_record.arg("--target").arg(dev);
        }
        pw_record.arg("-");
        attempts.push(("pw-record", pw_record));

        for (name, mut cmd) in attempts {
            cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
            match cmd.spawn() {
                Ok(mut child) => {
                    let Some(stdout) = child.stdout.take() else {
                        errors.push(format!("{name}: no stdout"));
                        continue;
                    };
                    let (tx, rx) = mpsc::channel::<Vec<u8>>();
                    let handle = thread::spawn(move || {
                        let mut out = stdout;
                        // Optional raw PCM dump for microphone diagnosis.
                        let mut dump = env::var_os("FREEFALL_VOICE_DUMP")
                            .and_then(|p| fs::File::create(p).ok());
                        let mut buf = [0u8; READ_CHUNK];
                        loop {
                            match out.read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => {
                                    if let Some(file) = dump.as_mut() {
                                        let _ = file.write_all(&buf[..n]);
                                    }
                                    if tx.send(buf[..n].to_vec()).is_err() {
                                        break;
                                    }
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                                Err(_) => break,
                            }
                        }
                    });
                    return Ok(Recorder {
                        child,
                        handle: Some(handle),
                        rx,
                        bytes: 0,
                    });
                }
                Err(e) => errors.push(format!("{name}: {e}")),
            }
        }
        Err(format!("no microphone recorder started ({})", errors.join("; ")))
    }

    /// Send everything the recorder produced since the last call.
    fn drain<T: Transport>(&mut self, c: &mut Client<T>) -> Result<(), String> {
        let mut level = 0.0f64;
        let mut heard = false;
        loop {
            match self.rx.try_recv() {
                Ok(chunk) => {
                    self.bytes += chunk.len();
                    level = level.max(pcm_level(&chunk));
                    heard = true;
                    c.send_audio(&chunk)?;
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        if heard {
            c.overlay_mic(level);
        }
        Ok(())
    }

    /// Stop, flush what the recorder already wrote, then send `input.audio.end`.
    fn stop<T: Transport>(&mut self, c: &mut Client<T>) -> Result<f64, String> {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        self.drain(c)?;
        c.send_audio_end()?;
        let secs = self.bytes as f64 / 2.0 / RATE as f64;
        Ok(secs)
    }

    fn cancel(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_command(stream: &mut UnixStream) -> Option<String> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let mut line = String::new();
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    Some(line.trim().to_lowercase())
}

fn reply(stream: &mut UnixStream, message: &str) {
    let _ = stream.write_all(message.as_bytes());
    let _ = stream.write_all(b"\n");
    let _ = stream.flush();
}

fn notify(body: &str) {
    let body: String = body.chars().take(240).collect();
    let _ = Command::new("notify-send")
        .args(["-a", "Freefall", "Freefall", &body])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// RMS loudness of a PCM16LE chunk, widened a little so speech fills 0..1.
fn pcm_level(chunk: &[u8]) -> f64 {
    let mut sum = 0.0;
    let mut n = 0usize;
    for pair in chunk.chunks_exact(2) {
        let sample = i16::from_le_bytes([pair[0], pair[1]]) as f64 / 32768.0;
        sum += sample * sample;
        n += 1;
    }
    if n == 0 {
        return 0.0;
    }
    ((sum / n as f64).sqrt() * 5.0).clamp(0.0, 1.0)
}

fn start_recording<T: Transport>(
    c: &mut Client<T>,
    recorder: &mut Option<Recorder>,
    output: &mut dyn FnMut(String),
    stream: &mut UnixStream,
) {
    if recorder.is_some() {
        reply(stream, "recording");
        return;
    }
    match Recorder::start() {
        Ok(rec) => {
            *recorder = Some(rec);
            c.overlay_recording(true);
            c.overlay_state("listening", "Listening", "Microphone on");
            c.overlay_log("voice", "Microphone on");
            output("voice: listening (press Ctrl+Space again to stop)".into());
            reply(stream, "recording");
        }
        Err(e) => {
            c.overlay_log("error", overlay::compact(&format!("voice: {e}"), 112));
            c.overlay_state("error", "Error", &overlay::compact(&e, 80));
            output(format!("voice: {e}"));
            reply(stream, &format!("error: {e}"));
        }
    }
}

fn stop_recording<T: Transport>(
    recorder: &mut Option<Recorder>,
    c: &mut Client<T>,
    output: &mut dyn FnMut(String),
    stream: &mut UnixStream,
) -> Result<(), String> {
    let Some(mut rec) = recorder.take() else {
        reply(stream, "idle");
        return Ok(());
    };
    match rec.stop(c) {
        Ok(secs) => {
            c.overlay_recording(false);
            if c.live_active() {
                c.overlay_state("listening", "Live", "Microphone off");
                c.overlay_log("voice", "Microphone off (Live)");
                output("voice: sent to Live".into());
                reply(stream, "listening");
            } else {
                c.overlay_state("thinking", "Thinking", "Transcribing");
                c.overlay_log("voice", format!("Transcribing {secs:.1}s voice..."));
                output(format!("voice: transcribing {secs:.1}s..."));
                reply(stream, "transcribing");
            }
            Ok(())
        }
        Err(e) => {
            c.overlay_recording(false);
            c.overlay_log("error", overlay::compact(&format!("voice: {e}"), 112));
            reply(stream, &format!("error: could not send audio: {e}"));
            Err(e)
        }
    }
}

/// Keep the session open, handle push-to-talk commands, and print command
/// results and spoken replies as they arrive.
pub fn run_voice_loop<T: Transport>(
    c: &mut Client<T>,
    socket: Option<&str>,
    output: &mut dyn FnMut(String),
) -> Result<(), String> {
    let path = match socket.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => PathBuf::from(s),
        None => default_socket(),
    };
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create voice socket directory {}: {e}", parent.display()))?;
    }
    if path.exists() {
        let _ = fs::remove_file(&path);
    }
    let listener =
        UnixListener::bind(&path).map_err(|e| format!("cannot listen on voice socket {}: {e}", path.display()))?;
    let _guard = SocketGuard(path.clone());
    let _ = fs::set_permissions(&path, Permissions::from_mode(0o600));
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("voice socket nonblocking: {e}"))?;
    output(format!(
        "voice: ready on {} (Ctrl+Space toggles the microphone)",
        path.display()
    ));

    let mut recorder: Option<Recorder> = None;
    let mut last_frame = Instant::now();
    let mut was_active = false;
    let mut results_shown = 0usize;
    let mut said_shown = 0usize;
    let mut errors_shown = 0usize;
    let mut transcripts_shown = 0usize;
    let mut quit = false;

    while !quit {
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let Some(cmd) = read_command(&mut stream) else {
                        continue;
                    };
                    match cmd.as_str() {
                        "start" => start_recording(c, &mut recorder, output, &mut stream),
                        "toggle" => {
                            if recorder.is_some() {
                                stop_recording(&mut recorder, c, output, &mut stream)?;
                            } else {
                                start_recording(c, &mut recorder, output, &mut stream);
                            }
                        }
                        "stop" => stop_recording(&mut recorder, c, output, &mut stream)?,
                        "cancel" => {
                            if let Some(mut rec) = recorder.take() {
                                rec.cancel();
                                c.overlay_recording(false);
                                c.overlay_log("voice", "Recording cancelled");
                                c.overlay_state("listening", "Listening", "");
                                output("voice: cancelled".into());
                            }
                            reply(&mut stream, "idle");
                        }
                        "status" => reply(&mut stream, if recorder.is_some() { "recording" } else { "idle" }),
                        "quit" | "exit" => {
                            quit = true;
                            reply(&mut stream, "bye");
                        }
                        "" => reply(&mut stream, "error: empty command"),
                        other => reply(&mut stream, &format!("error: unknown command {other}")),
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(format!("voice socket accept: {e}")),
            }
            if quit {
                break;
            }
        }
        if quit {
            break;
        }

        c.poll_user()?;
        if c.stopped() {
            break;
        }
        c.pump(POLL)?;
        if c.stopped() {
            break;
        }
        if let Some(rec) = recorder.as_mut() {
            rec.drain(c)?;
        }
        while results_shown < c.results.len() {
            let r = &c.results[results_shown];
            output(format!(
                "{} ok={} {}",
                r.cmd_id,
                r.ok,
                r.error.as_deref().unwrap_or_default()
            ));
            results_shown += 1;
        }
        while said_shown < c.said.len() {
            output(format!("say: {}", c.said[said_shown]));
            said_shown += 1;
        }
        while errors_shown < c.errors.len() {
            let msg = c.errors[errors_shown].clone();
            errors_shown += 1;
            output(format!("error: {msg}"));
            notify(&msg);
        }
        while transcripts_shown < c.live_transcripts.len() {
            let (role, text, is_final) = c.live_transcripts[transcripts_shown].clone();
            transcripts_shown += 1;
            if is_final {
                output(format!("{role}: {text}"));
            }
        }
        // Screen frames only while recording or while an action/task runs
        // (plus a short hold after). The first active frame goes right away,
        // then at most one per second, the Live model's video cap.
        let active = c.frames_active();
        if active && (!was_active || last_frame.elapsed() >= Duration::from_secs(1)) {
            c.capture_once()?;
            last_frame = Instant::now();
        }
        was_active = active;
    }
    if let Some(mut rec) = recorder.take() {
        rec.cancel();
    }
    Ok(())
}
