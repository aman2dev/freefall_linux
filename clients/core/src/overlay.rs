//! Visual overlay hooks: the session and voice loop report what Freefall is
//! doing, and an OS layer (the Linux client's Drop cursor + HUD) draws it.
//! Core does not depend on any toolkit; observers only receive plain data.

/// One thing to show on the overlay.
#[derive(Debug, Clone, PartialEq)]
pub enum OverlayEvent {
    /// `state` is one of idle, listening, thinking, working, waiting, paused,
    /// error, done. `label` is what the status pill says; `detail` is optional.
    State {
        state: &'static str,
        label: String,
        detail: String,
    },
    /// One activity-log line. `kind`: action, user, voice, say, error, info.
    Log { kind: &'static str, text: String },
    /// A reply to show in the spoken bubble.
    Say { text: String },
    /// Fly the Drop cursor to `x`, `y` (global points); ripple on arrival.
    Cursor { x: f64, y: f64, ripple: bool },
    /// Take the Drop cursor back to its resting place (a line that was
    /// previewed but never sent).
    Rest,
    /// Push-to-talk microphone is recording (`true`) or stopped (`false`).
    Recording(bool),
    /// Smoothed microphone loudness, 0..1.
    Mic(f64),
    /// Live mode started or stopped; `error` says why it failed to start.
    Live {
        on: bool,
        provider: Option<String>,
        error: Option<String>,
    },
    /// Live speech-to-text caption. `role` is "user" or "agent".
    Transcript {
        role: String,
        text: String,
        is_final: bool,
    },
    /// Live voice-activity update from the model's server VAD.
    LiveActivity {
        who: String,
        active: bool,
        interrupted: bool,
    },
}

pub trait OverlayObserver {
    fn event(&mut self, event: OverlayEvent);
}

/// Label the brain sends -> overlay state.
pub fn state_for_label(label: &str) -> &'static str {
    match label {
        "Listening" => "listening",
        "Thinking" => "thinking",
        "Working" => "working",
        "Waiting for you" | "Waiting" => "waiting",
        "Paused" => "paused",
        "Done" => "done",
        "Error" => "error",
        _ => "idle",
    }
}

/// Collapse whitespace/control characters and shorten for a single line.
pub fn compact(text: &str, limit: usize) -> String {
    let mut out = String::new();
    let mut count = 0;
    let mut last_space = false;
    for ch in text.chars() {
        let c = if ch.is_control() { ' ' } else { ch };
        if c == ' ' {
            if out.is_empty() || last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        if count >= limit {
            out.push('…');
            break;
        }
        out.push(c);
        count += 1;
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_keeps_lines_single_and_short() {
        assert_eq!(compact("  hello\n\tworld  ", 40), "hello world");
        assert_eq!(compact("abcdef", 3), "abc…");
        assert_eq!(compact("abc", 3), "abc");
        assert_eq!(compact("", 3), "");
    }

    #[test]
    fn labels_map_to_states() {
        assert_eq!(state_for_label("Listening"), "listening");
        assert_eq!(state_for_label("Thinking"), "thinking");
        assert_eq!(state_for_label("Working"), "working");
        assert_eq!(state_for_label("Waiting for you"), "waiting");
        assert_eq!(state_for_label("Paused"), "paused");
        assert_eq!(state_for_label("Something else"), "idle");
    }
}
