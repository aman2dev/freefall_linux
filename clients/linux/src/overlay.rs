//! Bridge from core overlay events to the small X11/XWayland helper
//! (`freefall-overlay`): a click-through HUD and animated Drop cursor.
//!
//! The helper is a separate process so a crash or missing X display never
//! affects the client. It is spawned only for real (non-`--fake`) runs and can
//! be disabled with `FREEFALL_OVERLAY=off`; an explicit binary path in
//! `FREEFALL_OVERLAY` overrides discovery.

use std::env;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};

use freefall_client_core::overlay::{OverlayEvent, OverlayObserver, compact};

pub struct OverlayBridge {
    child: Child,
    stdin: Option<ChildStdin>,
}

/// Spawn the overlay helper if it can be found and started.
pub fn spawn() -> Option<Box<dyn OverlayObserver>> {
    match env::var("FREEFALL_OVERLAY").ok().and_then(|v| {
        let t = v.trim().to_string();
        (!t.is_empty()).then_some(t)
    }) {
        Some(v) if matches!(v.to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no" | "none") => {
            eprintln!("freefall-linux: HUD/cursor overlay disabled (FREEFALL_OVERLAY={v})");
            return None;
        }
        Some(path) => return spawn_path(PathBuf::from(path)),
        None => {}
    }
    let Some(path) = default_path() else {
        eprintln!(
            "freefall-linux: overlay helper 'freefall-overlay' not found; HUD and Drop cursor unavailable. \
             Build it with ./build-freefall-linux-client.sh or set FREEFALL_OVERLAY=/path/to/freefall-overlay"
        );
        return None;
    };
    spawn_path(path)
}

fn default_path() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("freefall-overlay"));
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    candidates.push(manifest.join("../target/release/freefall-overlay"));
    candidates.push(manifest.join("overlay/freefall-overlay"));
    candidates.into_iter().find(|p| p.is_file())
}

/// Find the XWayland auth cookie when the desktop did not export XAUTHORITY
/// (for example when Freefall is started from a launcher with a minimal env).
fn discover_xauthority() -> Option<PathBuf> {
    if env::var_os("XAUTHORITY").is_some_and(|v| !v.is_empty()) {
        return None;
    }
    if let Some(runtime) = env::var_os("XDG_RUNTIME_DIR") {
        if let Ok(entries) = std::fs::read_dir(PathBuf::from(runtime)) {
            let mut found: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with(".mutter-Xwaylandauth"))
                })
                .collect();
            found.sort();
            if let Some(p) = found.pop() {
                return Some(p);
            }
        }
    }
    let home_cookie = PathBuf::from(env::var_os("HOME")?).join(".Xauthority");
    home_cookie.is_file().then_some(home_cookie)
}

fn spawn_path(path: PathBuf) -> Option<Box<dyn OverlayObserver>> {
    let display = env::var("DISPLAY")
        .ok()
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty());
    let mut command = Command::new(&path);
    if display.is_none() {
        if let Some(auth) = discover_xauthority() {
            command.env("XAUTHORITY", auth);
        }
    }
    let mut child = match command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            eprintln!(
                "freefall-linux: could not start overlay helper {}: {err}",
                path.display()
            );
            return None;
        }
    };
    let Some(stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    eprintln!(
        "freefall-linux: HUD/cursor overlay started ({})",
        display
            .as_deref()
            .map(|d| format!("display {d}"))
            .unwrap_or_else(|| "auto display".into())
    );
    let mut bridge = OverlayBridge {
        child,
        stdin: Some(stdin),
    };
    bridge.send("state\tidle\tFreefall\t\n");
    Some(Box::new(bridge))
}

impl OverlayBridge {
    fn send(&mut self, line: &str) {
        let Some(stdin) = self.stdin.as_mut() else {
            return;
        };
        if stdin.write_all(line.as_bytes()).is_err() || stdin.flush().is_err() {
            self.stdin = None;
        }
    }
}

impl OverlayObserver for OverlayBridge {
    fn event(&mut self, event: OverlayEvent) {
        let line = match event {
            OverlayEvent::State { state, label, detail } => format!(
                "state\t{}\t{}\t{}\n",
                field(state, 24),
                field(&label, 80),
                field(&detail, 160)
            ),
            OverlayEvent::Log { kind, text } => format!("log\t{}\t{}\n", field(kind, 16), field(&text, 220)),
            OverlayEvent::Say { text } => format!("say\t{}\n", field(&text, 300)),
            OverlayEvent::Cursor { x, y, ripple } => {
                format!("cursor\t{x:.1}\t{y:.1}\t{}\n", u8::from(ripple))
            }
            OverlayEvent::Recording(on) => format!("recording\t{}\n", u8::from(on)),
            OverlayEvent::Mic(level) => format!("mic\t{:.3}\n", level.clamp(0.0, 1.0)),
            OverlayEvent::Rest => "rest\n".to_string(),
            OverlayEvent::Live { on, provider, error } => format!(
                "live\t{}\t{}\t{}\n",
                u8::from(on),
                field(provider.as_deref().unwrap_or(""), 120),
                field(error.as_deref().unwrap_or(""), 220)
            ),
            OverlayEvent::Transcript { role, text, is_final } => format!(
                "transcript\t{}\t{}\t{}\n",
                field(&role, 16),
                u8::from(is_final),
                field(&text, 320)
            ),
            OverlayEvent::LiveActivity { who, active, interrupted } => format!(
                "activity\t{}\t{}\t{}\n",
                field(&who, 16),
                u8::from(active),
                u8::from(interrupted)
            ),
        };
        self.send(&line);
    }
}

impl Drop for OverlayBridge {
    fn drop(&mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"quit\n");
            let _ = stdin.flush();
        }
        // Give the helper a moment to exit on EOF, then make sure it is gone.
        for _ in 0..10 {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One protocol field: single line, no tabs, bounded length.
fn field(text: &str, limit: usize) -> String {
    compact(text, limit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn bridge_writes_protocol_lines_and_quits() {
        let dir = std::env::temp_dir().join(format!("freefall-overlay-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("log");
        let script = dir.join("dump.sh");
        let quoted = log.to_str().unwrap().replace('\'', "'\\''");
        std::fs::write(&script, format!("#!/bin/sh\ncat > '{quoted}'\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut b = spawn_path(script).expect("bridge");
        b.event(OverlayEvent::State {
            state: "working",
            label: "Working".into(),
            detail: "open \"x\"".into(),
        });
        b.event(OverlayEvent::Log {
            kind: "action",
            text: "click 1, 2\tnow\nplease".into(),
        });
        b.event(OverlayEvent::Cursor {
            x: 10.5,
            y: 20.25,
            ripple: true,
        });
        b.event(OverlayEvent::Recording(true));
        b.event(OverlayEvent::Mic(0.75));
        b.event(OverlayEvent::Rest);
        b.event(OverlayEvent::Say {
            text: "Hello\nworld".into(),
        });
        b.event(OverlayEvent::Live {
            on: true,
            provider: Some("gemini-live:test".into()),
            error: None,
        });
        b.event(OverlayEvent::Transcript {
            role: "agent".into(),
            text: "Opening\tit".into(),
            is_final: false,
        });
        b.event(OverlayEvent::LiveActivity {
            who: "user".into(),
            active: true,
            interrupted: false,
        });
        b.event(OverlayEvent::Live {
            on: false,
            provider: Some("gemini-live:test".into()),
            error: Some("no key\nnow".into()),
        });
        drop(b);

        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.contains("state\tidle\tFreefall\t\n"));
        assert!(text.contains("state\tworking\tWorking\topen \"x\"\n"));
        assert!(text.contains("log\taction\tclick 1, 2 now please\n"));
        assert!(text.contains("cursor\t10.5\t20.2\t1\n"));
        assert!(text.contains("recording\t1\n"));
        assert!(text.contains("mic\t0.750\n"));
        assert!(text.contains("rest\n"));
        assert!(text.contains("say\tHello world\n"));
        assert!(text.contains("live\t1\tgemini-live:test\t\n"));
        assert!(text.contains("transcript\tagent\t0\tOpening it\n"));
        assert!(text.contains("activity\tuser\t1\t0\n"));
        assert!(text.contains("live\t0\tgemini-live:test\tno key now\n"));
        assert!(text.ends_with("quit\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
