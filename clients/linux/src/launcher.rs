//! `open "name"` on Linux: folders and allowed links through xdg-open, apps
//! through their `.desktop` entries (gio launch, gtk-launch, Exec fallback).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Launcher, OpenInfo};

pub struct LinuxLauncher;

impl Launcher for LinuxLauncher {
    fn open(&mut self, name: &str, target: Option<&str>) -> Result<OpenInfo, String> {
        open_target(name, target)
    }
}

fn open_target(raw: &str, target: Option<&str>) -> Result<OpenInfo, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("open_not_found".into());
    }
    if let Some(scheme) = scheme_of(name) {
        match scheme.as_str() {
            "http" | "https" => {
                validate_url(name)?;
                open_with_xdg(name)?;
                return Ok(OpenInfo {
                    kind: "url",
                    opened_app: None,
                });
            }
            "mailto" => {
                validate_mailto(name)?;
                open_with_xdg(name)?;
                return Ok(OpenInfo {
                    kind: "draft",
                    opened_app: None,
                });
            }
            _ => return Err("open_scheme_refused: only HTTP, HTTPS and mailto drafts are supported".into()),
        }
    }
    if let Some(path) = existing_path(name) {
        open_with_xdg(&path.to_string_lossy())?;
        let kind = if path.is_dir() { "folder" } else { "file" };
        return Ok(OpenInfo { kind, opened_app: None });
    }
    if let Some(path) = named_folder(name) {
        if !path.exists() {
            return Err("open_not_found".into());
        }
        open_with_xdg(&path.to_string_lossy())?;
        let kind = if path.is_dir() { "folder" } else { "file" };
        return Ok(OpenInfo { kind, opened_app: None });
    }
    if is_explicit_path(name) {
        return Err("open_not_found".into());
    }
    if let Some(url) = site_alias_url(name) {
        open_with_xdg(&url)?;
        return Ok(OpenInfo {
            kind: "url",
            opened_app: None,
        });
    }
    if let Some(preferred) = mail_alias(name) {
        let entries = desktop_entries();
        let entry = best_match(&entries, preferred).ok_or_else(|| "open_not_found".to_string())?;
        if let Some(t) = target
            && !entry.matches_target(t)
        {
            return Err("off_target_app".into());
        }
        launch_desktop(&entry)?;
        return Ok(OpenInfo {
            kind: "app",
            opened_app: Some(entry.name.clone()),
        });
    }

    let entries = desktop_entries();
    let entry = match best_match(&entries, name) {
        Some(entry) => entry,
        None => {
            // A bare website address ("youtube.com", "www.youtube.com") is a
            // link, not an app name: open it with the default browser.
            if let Some(url) = bare_website_url(name) {
                open_with_xdg(&url)?;
                return Ok(OpenInfo {
                    kind: "url",
                    opened_app: None,
                });
            }
            return Err("open_not_found".into());
        }
    };
    if let Some(t) = target
        && !entry.matches_target(t)
    {
        return Err("off_target_app".into());
    }
    launch_desktop(&entry)?;
    Ok(OpenInfo {
        kind: "app",
        opened_app: Some(entry.name.clone()),
    })
}

fn scheme_of(name: &str) -> Option<String> {
    let idx = name.find(':')?;
    let scheme = &name[..idx];
    if scheme.is_empty() || !scheme.as_bytes()[0].is_ascii_alphabetic() {
        return None;
    }
    if !scheme
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    Some(scheme.to_ascii_lowercase())
}

fn bad_url_chars(s: &str) -> bool {
    if s.chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\\' | '<' | '>'))
    {
        return true;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() || !bytes[i + 1].is_ascii_hexdigit() || !bytes[i + 2].is_ascii_hexdigit() {
                return true;
            }
            i += 3;
            continue;
        }
        i += 1;
    }
    false
}

fn validate_url(name: &str) -> Result<(), String> {
    if bad_url_chars(name) {
        return Err("open_invalid_url: check the address and encode spaces as %20".into());
    }
    let rest = name
        .split_once("://")
        .map(|(_, r)| r)
        .ok_or_else(|| "open_invalid_url: check the address and encode spaces as %20".to_string())?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains('%') || authority.ends_with(':') {
        return Err("open_invalid_url: check the address and encode spaces as %20".into());
    }
    Ok(())
}

/// Bare site names people say ("YouTube", "Gmail") -> the one URL to open.
fn site_alias_url(name: &str) -> Option<String> {
    match name.trim().to_ascii_lowercase().as_str() {
        "youtube" => Some("https://www.youtube.com".into()),
        "gmail" => Some("https://mail.google.com".into()),
        _ => None,
    }
}

/// "email" and "mail" name the desktop mail app, not a folder or URL.
fn mail_alias(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "email" | "e-mail" | "mail" => Some("Thunderbird"),
        _ => None,
    }
}

/// `youtube.com` or `www.youtube.com` -> `https://...`; common file names
/// like `notes.txt` are left alone and stay `open_not_found`.
fn bare_website_url(name: &str) -> Option<String> {
    if name.is_empty()
        || name.starts_with('-')
        || name.contains('/')
        || name.contains(':')
        || name.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\\' | '<' | '>'))
    {
        return None;
    }
    let host = name.strip_prefix("www.").unwrap_or(name);
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 {
        return None;
    }
    if labels.iter().any(|l| {
        l.is_empty()
            || l.len() > 63
            || l.starts_with('-')
            || l.ends_with('-')
            || !l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    }) {
        return None;
    }
    let tld = labels.last()?.to_ascii_lowercase();
    let common_tld = matches!(
        tld.as_str(),
        "com" | "org" | "net" | "edu" | "gov" | "io" | "dev" | "app" | "co" | "me" | "tv" | "ai"
            | "us" | "uk" | "ca" | "au" | "de" | "fr" | "in" | "jp" | "cn" | "br" | "nl" | "info" | "xyz"
    );
    if !(tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic())
        && (common_tld || name.starts_with("www.") || labels.len() >= 3))
    {
        return None;
    }
    Some(format!("https://{name}"))
}

fn validate_mailto(name: &str) -> Result<(), String> {
    let invalid = || "open_invalid_url: check the address and encode spaces as %20".to_string();
    if name
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\\' | '<' | '>'))
    {
        return Err(invalid());
    }
    let rest = &name[7..];
    if rest.starts_with("//") || rest.contains('#') {
        return Err(invalid());
    }
    let address = rest.split('?').next().unwrap_or("");
    let (local, domain) = address.split_once('@').ok_or_else(invalid)?;
    if local.is_empty()
        || domain.is_empty()
        || local
            .chars()
            .any(|c| matches!(c, '/' | ':' | ',' | ';' | '?' | '&' | '%'))
        || !domain
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err(invalid());
    }
    if let Some((_, query)) = rest.split_once('?') {
        for field in query.split('&') {
            let Some((key, _)) = field.split_once('=') else {
                return Err(invalid());
            };
            if !matches!(key.to_ascii_lowercase().as_str(), "subject" | "body") {
                return Err(invalid());
            }
        }
    }
    Ok(())
}

fn is_explicit_path(name: &str) -> bool {
    name.starts_with('/') || name == "~" || name.starts_with("~/") || name.starts_with("./") || name.starts_with("../")
}

fn expand_home(name: &str) -> PathBuf {
    if name == "~" || name.starts_with("~/") {
        if let Some(home) = env::var_os("HOME") {
            let mut p = PathBuf::from(home);
            let rest = name.strip_prefix("~/").or_else(|| name.strip_prefix('~')).unwrap_or("");
            if !rest.is_empty() {
                p.push(rest);
            }
            return p;
        }
    }
    PathBuf::from(name)
}

fn existing_path(name: &str) -> Option<PathBuf> {
    if !is_explicit_path(name) && !name.contains('/') {
        return None;
    }
    let path = expand_home(name);
    path.exists().then_some(path)
}

const XDG_USER_DIRS: [(&str, &str); 8] = [
    ("XDG_DESKTOP_DIR", "Desktop"),
    ("XDG_DOCUMENTS_DIR", "Documents"),
    ("XDG_DOWNLOAD_DIR", "Downloads"),
    ("XDG_MUSIC_DIR", "Music"),
    ("XDG_PICTURES_DIR", "Pictures"),
    ("XDG_PUBLICSHARE_DIR", "Public"),
    ("XDG_TEMPLATES_DIR", "Templates"),
    ("XDG_VIDEOS_DIR", "Videos"),
];

/// Parse `~/.config/user-dirs.dirs` (KEY="$HOME/path" lines) into absolute
/// paths. `$HOME` and `${HOME}` are expanded; other forms are ignored.
fn parse_user_dirs(text: &str, home: &Path) -> Vec<(String, PathBuf)> {
    let home_str = home.to_string_lossy();
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let mut value = value.trim();
        if let Some(inner) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
            value = inner;
        }
        let expanded = if let Some(rest) = value.strip_prefix("${HOME}") {
            format!("{home_str}{rest}")
        } else if let Some(rest) = value.strip_prefix("$HOME") {
            format!("{home_str}{rest}")
        } else if value.starts_with('/') {
            value.to_string()
        } else {
            continue;
        };
        if !expanded.is_empty() {
            out.push((key.to_string(), PathBuf::from(expanded)));
        }
    }
    out
}

fn user_dir_entries() -> Vec<(Vec<String>, PathBuf)> {
    let Some(home) = env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let text = fs::read_to_string(home.join(".config/user-dirs.dirs")).unwrap_or_default();
    let configured = parse_user_dirs(&text, &home);
    let mut entries: Vec<(Vec<String>, PathBuf)> = Vec::new();
    entries.push((vec!["home".into(), "~".into(), "home folder".into()], home.clone()));
    for (key, default_name) in XDG_USER_DIRS {
        let path = configured
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, p)| p.clone())
            .unwrap_or_else(|| home.join(default_name));
        let mut aliases = vec![default_name.to_lowercase()];
        if key == "XDG_PUBLICSHARE_DIR" {
            aliases.push("public share".into());
            aliases.push("publicshare".into());
        }
        if let Some(base) = path.file_name().and_then(|n| n.to_str()) {
            let base = base.to_lowercase();
            if !base.is_empty() {
                aliases.push(base);
            }
        }
        aliases.sort();
        aliases.dedup();
        entries.push((aliases, path));
    }
    entries
}

fn match_named_dir(entries: &[(Vec<String>, PathBuf)], name: &str) -> Option<PathBuf> {
    let q = name.trim().trim_end_matches('/').to_lowercase();
    if q.is_empty() || q.contains('/') {
        return None;
    }
    let q = q.strip_suffix(" folder").unwrap_or(&q).trim();
    if q.is_empty() {
        return None;
    }
    entries
        .iter()
        .find(|(aliases, _)| aliases.iter().any(|a| a == q))
        .map(|(_, path)| path.clone())
}

fn named_folder(name: &str) -> Option<PathBuf> {
    match_named_dir(&user_dir_entries(), name)
}

fn xdg_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = env::var_os("HOME") {
        let home = PathBuf::from(home);
        dirs.push(home.join(".local/share/applications"));
        dirs.push(home.join(".local/share/flatpak/exports/share/applications"));
    }
    if let Some(data_home) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(data_home).join("applications"));
    }
    let data_dirs = env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    for d in data_dirs.split(':').filter(|d| !d.is_empty()) {
        dirs.push(PathBuf::from(d).join("applications"));
    }
    for extra in [
        "/var/lib/snapd/desktop/applications",
        "/var/lib/flatpak/exports/share/applications",
    ] {
        dirs.push(PathBuf::from(extra));
    }
    let mut seen = Vec::new();
    dirs.retain(|d| {
        if seen.contains(d) {
            false
        } else {
            seen.push(d.clone());
            true
        }
    });
    dirs
}

#[derive(Debug, Clone)]
struct DesktopEntry {
    path: PathBuf,
    id: String,
    name: String,
    exec: String,
    wm_class: String,
    no_display: bool,
}

impl DesktopEntry {
    fn attributes(&self) -> Vec<String> {
        let mut out = vec![
            self.name.to_lowercase(),
            self.id.to_lowercase(),
            self.id.replace('_', " ").to_lowercase(),
        ];
        if !self.wm_class.trim().is_empty() {
            out.push(self.wm_class.trim().to_lowercase());
            out.push(self.wm_class.replace('-', " ").trim().to_lowercase());
        }
        if let Some(first) = parse_exec(&self.exec).into_iter().next() {
            let base = Path::new(&first)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or(first);
            out.push(base.to_lowercase());
        }
        out.sort();
        out.dedup();
        out
    }

    fn score(&self, query: &str) -> u32 {
        let q = query.trim().to_lowercase();
        let q = q.strip_suffix(".desktop").unwrap_or(&q);
        if q.is_empty() {
            return 0;
        }
        let mut best = 0;
        for attr in self.attributes() {
            let a = attr.trim();
            if a.is_empty() {
                continue;
            }
            let score = if a == q {
                100
            } else if a.replace(['-', '_'], " ") == q {
                95
            } else if a.starts_with(q) {
                85
            } else if a.split(|c: char| !c.is_alphanumeric()).any(|w| !w.is_empty() && w == q) {
                80
            } else if a.contains(q) {
                55
            } else {
                0
            };
            best = best.max(score);
        }
        if best > 0 && self.no_display {
            best -= 10;
        }
        best
    }

    fn matches_target(&self, target: &str) -> bool {
        self.score(target) > 0
    }
}

fn unescape_desktop(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('s') => out.push(' '),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn parse_desktop(path: &Path) -> Option<DesktopEntry> {
    let text = fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    let mut name = String::new();
    let mut exec = String::new();
    let mut wm_class = String::new();
    let mut kind = String::new();
    let mut hidden = false;
    let mut no_display = false;
    let mut terminal = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry || line.starts_with('#') {
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "Name" if name.is_empty() => name = unescape_desktop(val.trim()),
            "Exec" => exec = unescape_desktop(val.trim()),
            "StartupWMClass" => wm_class = unescape_desktop(val.trim()),
            "Type" => kind = val.trim().to_string(),
            "Hidden" => hidden = val.trim().eq_ignore_ascii_case("true"),
            "NoDisplay" => no_display = val.trim().eq_ignore_ascii_case("true"),
            "Terminal" => terminal = val.trim().eq_ignore_ascii_case("true"),
            _ => {}
        }
    }
    if hidden || name.is_empty() || exec.is_empty() || (!kind.is_empty() && kind != "Application") || terminal {
        return None;
    }
    let id = path.file_stem()?.to_string_lossy().to_string();
    Some(DesktopEntry {
        path: path.to_path_buf(),
        id,
        name,
        exec,
        wm_class,
        no_display,
    })
}

fn collect_desktop_files(dir: &Path, depth: u8, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if p.is_dir() && depth > 0 {
            collect_desktop_files(&p, depth - 1, out);
        } else if p.extension().and_then(|e| e.to_str()) == Some("desktop") {
            out.push(p);
        }
    }
}

fn desktop_entries() -> Vec<DesktopEntry> {
    let dirs = xdg_dirs();
    let mut out = Vec::new();
    let mut seen = Vec::new();
    for dir in dirs {
        let mut files = Vec::new();
        collect_desktop_files(&dir, 2, &mut files);
        files.sort();
        for file in files {
            if let Some(id) = file.file_name().and_then(|s| s.to_str()) {
                if seen.iter().any(|s| s == id) {
                    continue;
                }
            }
            if let Some(e) = parse_desktop(&file) {
                if let Some(id) = file.file_name().and_then(|s| s.to_str()) {
                    seen.push(id.to_string());
                }
                out.push(e);
            }
        }
    }
    out
}

fn best_match(entries: &[DesktopEntry], name: &str) -> Option<DesktopEntry> {
    entries
        .iter()
        .filter_map(|e| {
            let s = e.score(name);
            (s > 0).then_some((s, e))
        })
        .max_by_key(|(s, _)| *s)
        .map(|(_, e)| e.clone())
}

/// Split a desktop Exec line into argv, honoring simple shell quoting.
fn parse_exec(exec: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut quote: Option<char> = None;
    let mut chars = exec.trim().chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some('"') => match c {
                '"' => quote = None,
                '\\' => {
                    if let Some(n) = chars.next() {
                        cur.push(n);
                    }
                }
                _ => cur.push(c),
            },
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                } else {
                    cur.push(c);
                }
            }
            _ => match c {
                '"' | '\'' => {
                    quote = Some(c);
                    have = true;
                }
                '\\' => {
                    if let Some(n) = chars.next() {
                        cur.push(n);
                        have = true;
                    }
                }
                c if c.is_whitespace() => {
                    if have {
                        out.push(std::mem::take(&mut cur));
                        have = false;
                    }
                }
                _ => {
                    cur.push(c);
                    have = true;
                }
            },
        }
    }
    if have {
        out.push(cur);
    }
    out.into_iter()
        .filter(|a| !(a.starts_with('%') && a.len() == 2))
        .collect()
}

/// Start a process detached and reap it in the background.
fn spawn_detached(mut cmd: Command) -> Result<(), String> {
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Run a launcher command briefly; a still-running child is left detached.
fn run_quick(mut cmd: Command, timeout: Duration) -> Result<(), String> {
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                return Err(format!("exited with {status}"));
            }
            Ok(None) => {}
            Err(e) => return Err(e.to_string()),
        }
        if Instant::now() >= deadline {
            thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn open_with_xdg(target: &str) -> Result<(), String> {
    let mut cmd = Command::new("xdg-open");
    cmd.arg(target);
    run_quick(cmd, Duration::from_millis(1500)).map_err(|e| format!("open_failed: xdg-open: {e}"))
}

fn launch_desktop(entry: &DesktopEntry) -> Result<(), String> {
    let mut errors = Vec::new();

    let mut gio = Command::new("gio");
    gio.arg("launch").arg(&entry.path);
    match run_quick(gio, Duration::from_millis(1200)) {
        Ok(()) => return Ok(()),
        Err(e) => errors.push(format!("gio launch: {e}")),
    }

    let mut gtk = Command::new("gtk-launch");
    gtk.arg(&entry.id);
    match run_quick(gtk, Duration::from_millis(1200)) {
        Ok(()) => return Ok(()),
        Err(e) => errors.push(format!("gtk-launch: {e}")),
    }

    let argv = parse_exec(&entry.exec);
    if let Some((prog, args)) = argv.split_first() {
        let mut cmd = Command::new(prog);
        cmd.args(args);
        match spawn_detached(cmd) {
            Ok(()) => return Ok(()),
            Err(e) => errors.push(format!("Exec: {e}")),
        }
    } else {
        errors.push("empty Exec".into());
    }
    Err(format!("open_failed: {}: {}", entry.name, errors.join("; ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_and_schemes_are_validated() {
        assert_eq!(scheme_of("https://example.com"), Some("https".into()));
        assert_eq!(scheme_of("/tmp/a:b"), None);
        assert_eq!(scheme_of("Brave web"), None);
        assert_eq!(scheme_of("Brave: web"), Some("brave".into()));
        assert!(validate_url("https://example.com/a%20b").is_ok());
        assert!(validate_url("https://example.com/a b").is_err());
        assert!(validate_url("https://example.com/%zz").is_err());
        assert!(validate_url("https://").is_err());
        assert!(validate_mailto("mailto:user@example.com?subject=Hi%20there").is_ok());
        assert!(validate_mailto("mailto:user@example.com?bcc=x@y.com").is_err());
        assert!(validate_mailto("mailto:not-an-address").is_err());
    }

    #[test]
    fn site_and_mail_aliases_are_recognized() {
        assert_eq!(site_alias_url("YouTube"), Some("https://www.youtube.com".into()));
        assert_eq!(site_alias_url("gmail"), Some("https://mail.google.com".into()));
        assert_eq!(site_alias_url("youtube.com"), None); // handled as a bare address
        assert_eq!(site_alias_url("Brave"), None);
        assert_eq!(mail_alias("email"), Some("Thunderbird"));
        assert_eq!(mail_alias("E-mail"), Some("Thunderbird"));
        assert_eq!(mail_alias("mail"), Some("Thunderbird"));
        assert_eq!(mail_alias("gmail"), None);
    }

    #[test]
    fn bare_web_addresses_become_links() {
        assert_eq!(bare_website_url("youtube.com"), Some("https://youtube.com".into()));
        assert_eq!(bare_website_url("www.youtube.com"), Some("https://www.youtube.com".into()));
        assert_eq!(bare_website_url("music.youtube.com/watch"), None); // has a path
        assert_eq!(bare_website_url("notes.txt"), None);
        assert_eq!(bare_website_url("Brave"), None);
        assert_eq!(bare_website_url("my app.com"), None);
    }

    #[test]
    fn exec_quoting_and_field_codes() {
        assert_eq!(parse_exec("/snap/bin/brave %U"), vec!["/snap/bin/brave"]);
        assert_eq!(
            parse_exec("\"/opt/My App/run\" --name \"A B\" %F"),
            vec!["/opt/My App/run", "--name", "A B"]
        );
    }

    #[test]
    fn desktop_entry_matching_is_loose_but_not_random() {
        let e = DesktopEntry {
            path: PathBuf::from("/tmp/brave_brave.desktop"),
            id: "brave_brave".into(),
            name: "Brave Web Browser".into(),
            exec: "/snap/bin/brave %U".into(),
            wm_class: "brave-browser".into(),
            no_display: false,
        };
        assert!(e.score("Brave") >= 80);
        assert!(e.score("brave web browser") == 100);
        assert!(e.matches_target("brave"));
        assert!(!e.matches_target("firefox"));
        assert_eq!(e.score("firefox"), 0);
    }

    #[test]
    fn named_folders_resolve_xdg_user_dirs() {
        let home = Path::new("/home/tester");
        let parsed = parse_user_dirs(
            "# comment\nXDG_DOWNLOAD_DIR=\"$HOME/My Downloads\"\nXDG_DESKTOP_DIR=\"${HOME}/Desktop\"\n",
            home,
        );
        assert_eq!(
            parsed,
            vec![
                ("XDG_DOWNLOAD_DIR".to_string(), home.join("My Downloads")),
                ("XDG_DESKTOP_DIR".to_string(), home.join("Desktop")),
            ]
        );
        let entries = vec![
            (
                vec!["downloads".into(), "my downloads".into()],
                home.join("My Downloads"),
            ),
            (vec!["documents".into()], home.join("Documents")),
        ];
        assert_eq!(match_named_dir(&entries, "Downloads"), Some(home.join("My Downloads")));
        assert_eq!(match_named_dir(&entries, "the my downloads folder"), None);
        assert_eq!(
            match_named_dir(&entries, "My Downloads folder"),
            Some(home.join("My Downloads"))
        );
        assert_eq!(match_named_dir(&entries, "Documents"), Some(home.join("Documents")));
        assert_eq!(match_named_dir(&entries, "Brave"), None);
        assert_eq!(match_named_dir(&entries, "~/Downloads"), None);
    }

    #[test]
    fn installed_desktop_entries_are_readable() {
        let entries = desktop_entries();
        if let Some(e) = best_match(&entries, "Brave") {
            assert!(e.name.to_lowercase().contains("brave") || e.id.to_lowercase().contains("brave"));
            assert!(e.matches_target("brave"));
        }
        if let Some(e) = best_match(&entries, "Firefox") {
            assert!(e.name.to_lowercase().contains("firefox") || e.id.to_lowercase().contains("firefox"));
        }
    }
}
