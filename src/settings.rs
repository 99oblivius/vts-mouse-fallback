//! User settings, the parameter catalog and where per-user state lives on disk.

use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

const CURRENT_VERSION: u32 = 1;

const VENDOR_DIR: &str = "oblivius";
const APP_DIR: &str = "vts_mouse_fallback";
const SETTINGS_FILE: &str = "vts_mouse_fallback.json";
const TOKEN_FILE: &str = "vts_token.txt";
const TRACE_FILE: &str = "trace.csv";
/// Extension an unreadable settings file is renamed to instead of being overwritten.
const BROKEN_EXTENSION: &str = "json.broken";
const SCHEME: &str = "ws://";

pub const RATE_HZ: RangeInclusive<u64> = 5..=60;
pub const RAMP_MS: RangeInclusive<u64> = 0..=2000;
pub const DEBOUNCE_MS: RangeInclusive<u64> = 0..=3000;

/// Hand-moved mouse input reads as robotic when followed 1:1; voice and blink lose their
/// shape when smoothed as much.
const MOUSE_SMOOTHING: f64 = 0.6;
const OTHER_SMOOTHING: f64 = 0.2;

// ---- Choices ----------------------------------------------------------------------------

/// A setting picked from a fixed list by clicking through it.
pub trait Choice: Copy + PartialEq + 'static {
    const ALL: &'static [Self];

    fn label(self) -> &'static str;

    fn next(self) -> Self {
        let index = Self::ALL
            .iter()
            .position(|choice| *choice == self)
            .unwrap_or(0);
        Self::ALL[(index + 1) % Self::ALL.len()]
    }
}

/// What drives a rule's parameter while the fallback is active.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Source {
    MouseX,
    MouseY,
    Voice,
    Blink,
    Fixed,
}

impl Source {
    /// Mouse sources span -1..=1; all others span 0..=1.
    pub fn is_mouse(self) -> bool {
        matches!(self, Source::MouseX | Source::MouseY)
    }
}

impl Choice for Source {
    const ALL: &'static [Self] = &[
        Source::MouseX,
        Source::MouseY,
        Source::Voice,
        Source::Blink,
        Source::Fixed,
    ];

    fn label(self) -> &'static str {
        match self {
            Source::MouseX => "Mouse X",
            Source::MouseY => "Mouse Y",
            Source::Voice => "Voice",
            Source::Blink => "Blink",
            Source::Fixed => "Fixed",
        }
    }
}

/// Which tracker drives the model; it decides how the fallback injects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Tracker {
    /// VTS's own tracking. The fallback takes the parameters over ("set" mode), which also
    /// hides the tracker's glitches as it loses and finds the face.
    #[default]
    Vts,
    /// `VBridger` drives the parameters. The fallback follows its face flag and adds an
    /// offset on top ("add" mode), so it never blocks `VBridger`.
    VBridger,
}

impl Choice for Tracker {
    const ALL: &'static [Self] = &[Tracker::Vts, Tracker::VBridger];

    fn label(self) -> &'static str {
        match self {
            Tracker::Vts => "VTS",
            Tracker::VBridger => "VBridger",
        }
    }
}

// ---- Rules ------------------------------------------------------------------------------

/// Drives one VTS input parameter from a source while the face is lost.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    pub parameter: String,
    pub source: Source,
    /// Parameter values the source's lowest and highest readings map to.
    pub min: f64,
    pub max: f64,
    /// 0 follows the source as is; 1 is the heaviest smoothing.
    pub smoothing: f64,
    pub enabled: bool,
}

/// Tracker parameters VTS accepts on injection, with a default source and range.
pub const CATALOG: &[(&str, Source, f64, f64)] = &[
    ("FaceAngleX", Source::MouseX, -30.0, 30.0),
    ("FaceAngleY", Source::MouseY, -30.0, 30.0),
    ("FaceAngleZ", Source::MouseY, -6.0, 6.0),
    ("FacePositionX", Source::MouseX, -6.0, 6.0),
    ("FacePositionY", Source::MouseY, -6.0, 6.0),
    ("EyeLeftX", Source::MouseX, -1.0, 1.0),
    ("EyeLeftY", Source::MouseY, -1.0, 1.0),
    ("EyeRightX", Source::MouseX, -1.0, 1.0),
    ("EyeRightY", Source::MouseY, -1.0, 1.0),
    ("EyeOpenLeft", Source::Blink, 0.0, 1.0),
    ("EyeOpenRight", Source::Blink, 0.0, 1.0),
    ("MouthSmile", Source::MouseY, -1.0, 1.0),
    ("MouthOpen", Source::Voice, 0.0, 1.0),
    ("MouthX", Source::MouseX, -1.0, 1.0),
    ("Brows", Source::MouseY, -1.0, 1.0),
    ("BrowLeftY", Source::MouseY, -1.0, 1.0),
    ("BrowRightY", Source::MouseY, -1.0, 1.0),
];

const ENABLED_BY_DEFAULT: &[&str] = &["FaceAngleX", "FaceAngleY", "MouthOpen"];

pub fn default_rule(parameter: &str) -> Option<Rule> {
    CATALOG
        .iter()
        .find(|(name, ..)| *name == parameter)
        .map(|(name, source, min, max)| Rule {
            parameter: (*name).to_owned(),
            source: *source,
            min: *min,
            max: *max,
            smoothing: if source.is_mouse() {
                MOUSE_SMOOTHING
            } else {
                OTHER_SMOOTHING
            },
            enabled: ENABLED_BY_DEFAULT.contains(name),
        })
}

fn catalog_rules() -> Vec<Rule> {
    CATALOG
        .iter()
        .filter_map(|(name, ..)| default_rule(name))
        .collect()
}

// ---- Settings ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    /// Time for a full blend between tracking and fallback.
    pub ramp_ms: u64,
    /// Engage: how long the face must stay lost before the fallback takes over.
    pub debounce_lost_ms: u64,
    /// Release: how long the face must stay found before control is handed back.
    pub debounce_found_ms: u64,
    pub rate_hz: u64,
    pub tracker: Tracker,
    /// UI zoom factor.
    pub scale: f32,
    /// Input device name as `audio::devices` lists it; `None` is the system default.
    pub mic: Option<String>,
    pub rules: Vec<Rule>,
    /// Written as `CURRENT_VERSION` on every save. A file without it predates the
    /// per-user data directory, which is the only thing that triggers adoption.
    pub version: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            host: "127.0.0.1".to_owned(),
            port: 8001,
            ramp_ms: 500,
            debounce_lost_ms: 50,
            debounce_found_ms: 250,
            rate_hz: 60,
            tracker: Tracker::Vts,
            scale: 1.0,
            mic: None,
            rules: catalog_rules(),
            version: 0,
        }
    }
}

impl Settings {
    pub fn url(&self) -> String {
        format!("{SCHEME}{}:{}", self.host.trim(), self.port)
    }

    /// Accepts `ws://host:port` (scheme and path optional) and returns host and port.
    pub fn parse_url(url: &str) -> Option<(String, u16)> {
        let rest = url
            .trim()
            .trim_start_matches(SCHEME)
            .trim_start_matches("wss://");
        let rest = rest.split('/').next()?;
        let (host, port) = rest.rsplit_once(':')?;
        Some((host.to_owned(), port.parse().ok()?))
    }

    pub fn load() -> Self {
        let existing = Self::read();

        let needs_adoption = match &existing {
            Some(settings) => settings.version < CURRENT_VERSION,
            None => true,
        };

        if !needs_adoption {
            return existing.expect("checked above");
        }

        if existing.is_none() {
            Self::set_aside_unreadable();
        }

        let _ = std::fs::create_dir_all(base_dir());
        Self::adopt_adjacent();

        let mut settings = Self::read().or(existing).unwrap_or_default();
        settings.version = CURRENT_VERSION;
        settings.save();
        settings
    }

    pub fn save(&self) {
        let mut stamped = self.clone();
        stamped.version = CURRENT_VERSION;

        if let Ok(text) = serde_json::to_string_pretty(&stamped) {
            let _ = write_atomic(&settings_path(), text.as_bytes());
        }
    }

    pub fn load_token() -> Option<String> {
        let token = std::fs::read_to_string(token_path()).ok()?;
        Some(token.trim().to_owned())
    }

    pub fn save_token(token: &str) {
        let _ = write_atomic(&token_path(), token.as_bytes());
    }

    fn read() -> Option<Self> {
        let text = std::fs::read_to_string(settings_path()).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// A settings file that exists but cannot be read is renamed, never overwritten, so a
    /// save cut short by a crash or power loss costs the user nothing they cannot recover.
    fn set_aside_unreadable() {
        let path = settings_path();
        if !path.exists() {
            return;
        }
        let aside = path.with_extension(BROKEN_EXTENSION);
        if std::fs::rename(&path, &aside).is_ok() {
            log!("settings: unreadable, kept as {}", aside.display());
        }
    }

    /// Moves settings and token kept next to the executable by older versions into the
    /// per-user directory.
    fn adopt_adjacent() {
        for (file, target) in [(SETTINGS_FILE, settings_path()), (TOKEN_FILE, token_path())] {
            if let Some(legacy) = legacy_path(file) {
                take_file(&legacy, &target);
            }
        }
    }
}

// ---- Files ------------------------------------------------------------------------------

fn settings_path() -> PathBuf {
    base_dir().join(SETTINGS_FILE)
}

fn token_path() -> PathBuf {
    base_dir().join(TOKEN_FILE)
}

pub fn trace_path() -> PathBuf {
    base_dir().join(TRACE_FILE)
}

/// Replaces `path` only once the new contents are on disk: a crash mid-write leaves the
/// old file, not a truncated one. Readable by the owner only, as the token grants control
/// of VTS.
fn write_atomic(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temp)?;
    file.write_all(contents)?;
    file.sync_all()?;
    std::fs::rename(&temp, path)
}

/// Where per-user configuration lives under the home directory.
#[cfg(target_os = "macos")]
const HOME_CONFIG_DIR: &str = "Library/Application Support";
#[cfg(not(target_os = "macos"))]
const HOME_CONFIG_DIR: &str = ".config";

static BASE_DIR: OnceLock<PathBuf> = OnceLock::new();

fn base_dir() -> PathBuf {
    BASE_DIR.get_or_init(choose_dir).clone()
}

/// Per-user, machine-local state. Never next to the executable: that directory is
/// read-only for installed copies and pollutes a checkout.
fn choose_dir() -> PathBuf {
    let root = env_dir("LOCALAPPDATA")
        .or_else(|| env_dir("APPDATA"))
        .or_else(|| env_dir("XDG_CONFIG_HOME"))
        .or_else(|| env_dir("HOME").map(|home| home.join(HOME_CONFIG_DIR)))
        .unwrap_or_else(|| PathBuf::from("."));

    root.join(VENDOR_DIR).join(APP_DIR)
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn legacy_path(name: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join(name))
}

/// Moves a legacy file into place, never clobbering an existing destination and never
/// touching anything but the exact filenames this program uses.
fn take_file(legacy: &Path, target: &Path) {
    if target.exists() || !legacy.is_file() {
        return;
    }
    if let Some(parent) = target.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    if std::fs::rename(legacy, target).is_err() && std::fs::copy(legacy, target).is_ok() {
        let _ = std::fs::remove_file(legacy);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The README's settings table states defaults and limits; it must match the code.
    #[test]
    fn readme_states_the_coded_defaults_and_limits() {
        let readme = include_str!("../README.md");
        let defaults = Settings::default();
        let rows = [
            ("Rate", defaults.rate_hz, &RATE_HZ, "Hz"),
            ("Ramp", defaults.ramp_ms, &RAMP_MS, "ms"),
            ("Engage", defaults.debounce_lost_ms, &DEBOUNCE_MS, "ms"),
            ("Release", defaults.debounce_found_ms, &DEBOUNCE_MS, "ms"),
        ];
        for (name, default, range, unit) in rows {
            let row = format!(
                "| {name} | {default} {unit} | {}–{} {unit} |",
                range.start(),
                range.end()
            );
            assert!(readme.contains(&row), "README lacks `{row}`");
        }
    }
}
