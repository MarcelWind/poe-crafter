use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use winapi::um::winuser::{
    GetAsyncKeyState, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_HOME,
    VK_INSERT, VK_LEFT, VK_LWIN, VK_MENU, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT,
    VK_SPACE, VK_TAB, VK_UP,
};

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("reading config {path}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("parsing config {path}: {source}")]
    Parse {
        path: String,
        source: toml::de::Error,
    },
    #[error("writing config {path}: {source}")]
    Write {
        path: String,
        source: std::io::Error,
    },
    #[error("encoding config: {0}")]
    Encode(#[from] toml::ser::Error),
    #[error("invalid shortcut `{name}`: {message}")]
    InvalidShortcut { name: String, message: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shortcut {
    keys: Vec<i32>,
}

impl Shortcut {
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut keys = Vec::new();
        for part in text.split('+') {
            let token = part.trim().to_ascii_lowercase();
            if token.is_empty() {
                return Err("empty key in shortcut".to_string());
            }
            let vk = key_code(&token)?;
            if keys.contains(&vk) {
                return Err(format!("duplicate key `{token}`"));
            }
            keys.push(vk);
        }
        if keys.is_empty() {
            return Err("shortcut must contain at least one key".to_string());
        }
        if keys.len() > 4 {
            return Err("shortcut has too many keys".to_string());
        }
        Ok(Self { keys })
    }

    pub fn keys(&self) -> &[i32] {
        &self.keys
    }

    /// True while every key in the shortcut is currently held.
    pub fn is_down(&self) -> bool {
        !self.keys.is_empty() && self.keys.iter().all(|key| key_down(*key))
    }

    fn same_combo(&self, other: &Self) -> bool {
        let mut left = self.keys.clone();
        let mut right = other.keys.clone();
        left.sort_unstable();
        right.sort_unstable();
        left == right
    }
}

fn key_code(token: &str) -> Result<i32, String> {
    let token = token.trim();
    let code = match token {
        "ctrl" | "control" => VK_CONTROL,
        "alt" => VK_MENU,
        "shift" => VK_SHIFT,
        "win" | "super" | "meta" => VK_LWIN,
        "space" => VK_SPACE,
        "tab" => VK_TAB,
        "enter" | "return" => VK_RETURN,
        "escape" | "esc" => VK_ESCAPE,
        "backspace" => VK_BACK,
        "delete" | "del" => VK_DELETE,
        "insert" | "ins" => VK_INSERT,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" | "pgup" => VK_PRIOR,
        "pagedown" | "pgdn" => VK_NEXT,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        _ if token.len() == 1 && token.as_bytes()[0].is_ascii_alphabetic() => {
            token.as_bytes()[0].to_ascii_uppercase() as i32
        }
        _ if token.len() == 1 && token.as_bytes()[0].is_ascii_digit() => token.as_bytes()[0] as i32,
        _ if token.starts_with('f') => {
            let number = token[1..]
                .parse::<u32>()
                .map_err(|_| format!("unknown key `{token}`"))?;
            if !(1..=24).contains(&number) {
                return Err(format!("function key out of range: `{token}`"));
            }
            VK_F1 + (number as i32 - 1)
        }
        _ => return Err(format!("unknown key `{token}`")),
    };
    Ok(code)
}

fn key_down(vk: i32) -> bool {
    (unsafe { GetAsyncKeyState(vk) } as u16 & 0x8000) != 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotkeyConfig {
    #[serde(default = "default_start")]
    pub start: String,
    #[serde(default = "default_stop")]
    pub stop: String,
    #[serde(default = "default_calibrate")]
    pub calibrate: String,
    #[serde(default = "default_minimize")]
    pub minimize: String,
    #[serde(default = "default_restore")]
    pub restore: String,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            start: default_start(),
            stop: default_stop(),
            calibrate: default_calibrate(),
            minimize: default_minimize(),
            restore: default_restore(),
        }
    }
}

impl HotkeyConfig {
    pub fn parse(&self) -> Result<ParsedHotkeys, ConfigError> {
        let parsed = self.parse_bindings()?;
        reject_duplicate_bindings(&parsed)?;
        Ok(parsed)
    }

    fn parse_bindings(&self) -> Result<ParsedHotkeys, ConfigError> {
        Ok(ParsedHotkeys {
            start: self.parse_one("start", &self.start)?,
            stop: self.parse_one("stop", &self.stop)?,
            calibrate: self.parse_one("calibrate", &self.calibrate)?,
            minimize: self.parse_one("minimize", &self.minimize)?,
            restore: self.parse_one("restore", &self.restore)?,
        })
    }

    fn parse_one(&self, name: &str, value: &str) -> Result<Shortcut, ConfigError> {
        Shortcut::parse(value).map_err(|message| ConfigError::InvalidShortcut {
            name: name.to_string(),
            message,
        })
    }
}

fn reject_duplicate_bindings(hotkeys: &ParsedHotkeys) -> Result<(), ConfigError> {
    let bindings = [
        ("start", &hotkeys.start),
        ("stop", &hotkeys.stop),
        ("calibrate", &hotkeys.calibrate),
        ("minimize", &hotkeys.minimize),
        ("restore", &hotkeys.restore),
    ];
    for (index, (name, shortcut)) in bindings.iter().enumerate() {
        if let Some((other, _)) = bindings[index + 1..]
            .iter()
            .find(|(_, other)| shortcut.same_combo(other))
        {
            return Err(ConfigError::InvalidShortcut {
                name: (*name).to_string(),
                message: format!("duplicates `{other}`"),
            });
        }
    }
    Ok(())
}

fn default_start() -> String {
    "F9".to_string()
}

fn default_stop() -> String {
    "F12".to_string()
}

fn default_calibrate() -> String {
    "F8".to_string()
}

fn default_minimize() -> String {
    "Ctrl+F9".to_string()
}

fn default_restore() -> String {
    "Ctrl+F10".to_string()
}

#[derive(Debug, Clone)]
pub struct ParsedHotkeys {
    pub start: Shortcut,
    pub stop: Shortcut,
    pub calibrate: Shortcut,
    pub minimize: Shortcut,
    pub restore: Shortcut,
}

impl ParsedHotkeys {
    /// True while a window-control shortcut is held. Craft shortcuts yield to
    /// these so Ctrl+F9/Ctrl+F10 do not also trigger start/stop.
    pub fn window_shortcut_active(&self) -> bool {
        self.minimize.is_down() || self.restore.is_down()
    }
}

impl Default for ParsedHotkeys {
    fn default() -> Self {
        HotkeyConfig::default()
            .parse()
            .expect("default hotkeys must be valid")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateConfig {
    #[serde(default = "default_true")]
    pub check_on_startup: bool,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            check_on_startup: true,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CostConfig {
    pub compute_costs: bool,
    pub transmute: f64,
    pub alt: f64,
    pub aug: f64,
    pub regal: f64,
    pub alch: f64,
    pub scour: f64,
    pub wisdom_scroll: f64,
    pub exalted: f64,
    pub annulment: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WindowConfig {
    pub always_on_top: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    #[serde(default)]
    pub hotkeys: HotkeyConfig,
    #[serde(default)]
    pub update: UpdateConfig,
    #[serde(default)]
    pub window: WindowConfig,
    #[serde(default)]
    pub menu_horizontal: bool,
    #[serde(default)]
    pub cost_currency_per_chaos: bool,
    #[serde(default)]
    pub costs: CostConfig,
}

impl AppConfig {
    pub fn default_path() -> PathBuf {
        PathBuf::from("config.toml")
    }

    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.display().to_string(),
            source,
        })?;
        let config: Self = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.display().to_string(),
            source,
        })?;
        config.hotkeys.parse_bindings()?;
        Ok(config)
    }

    pub fn load_or_default(path: &Path) -> Result<Self, ConfigError> {
        if path.exists() {
            Self::load(path)
        } else {
            Ok(Self::default())
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        self.hotkeys.parse()?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|source| ConfigError::Write {
                    path: parent.display().to_string(),
                    source,
                })?;
            }
        }
        let text = toml::to_string_pretty(self)?;
        fs::write(path, text).map_err(|source| ConfigError::Write {
            path: path.display().to_string(),
            source,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use winapi::um::winuser::{VK_F12, VK_F8};

    #[test]
    fn parses_modifier_and_key() {
        let shortcut = Shortcut::parse("Ctrl+C").unwrap();
        assert_eq!(shortcut.keys(), &[VK_CONTROL, 'C' as i32]);
        assert_eq!(Shortcut::parse("F12").unwrap().keys(), &[VK_F12]);
        assert_eq!(
            Shortcut::parse("Shift + F8").unwrap().keys(),
            &[VK_SHIFT, VK_F8]
        );
    }

    #[test]
    fn rejects_invalid_shortcuts() {
        assert!(Shortcut::parse("").is_err());
        assert!(Shortcut::parse("Ctrl+").is_err());
        assert!(Shortcut::parse("F25").is_err());
        assert!(Shortcut::parse("Ctrl+Ctrl").is_err());
        assert!(Shortcut::parse("not-a-key").is_err());
    }

    #[test]
    fn defaults_and_round_trip() {
        let config = AppConfig::default();
        config.hotkeys.parse().unwrap();
        let encoded = toml::to_string(&config).unwrap();
        let decoded: AppConfig = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.hotkeys.start, "F9");
        assert_eq!(decoded.hotkeys.stop, "F12");
        assert_eq!(decoded.hotkeys.calibrate, "F8");
        assert_eq!(decoded.hotkeys.minimize, "Ctrl+F9");
        assert_eq!(decoded.hotkeys.restore, "Ctrl+F10");
        assert!(!decoded.window.always_on_top);
        assert!(decoded.update.check_on_startup);
        assert!(!decoded.menu_horizontal);
        assert!(!decoded.cost_currency_per_chaos);
        assert!(!decoded.costs.compute_costs);
        assert_eq!(decoded.costs.alt, 0.0);
    }

    #[test]
    fn rejects_duplicate_hotkey_combinations() {
        let config = HotkeyConfig {
            start: "F9+Ctrl".to_string(),
            ..HotkeyConfig::default()
        };
        assert!(config.parse().is_err());
    }

    #[test]
    fn load_keeps_duplicate_hotkeys_for_user_to_fix() {
        let path = std::env::temp_dir().join(format!(
            "poe-config-duplicate-hotkeys-{}.toml",
            std::process::id()
        ));
        std::fs::write(
            &path,
            r#"
[hotkeys]
start = "Ctrl+F9"
stop = "F12"
calibrate = "F8"
minimize = "Ctrl+F9"
restore = "Ctrl+F10"
"#,
        )
        .unwrap();
        let config = AppConfig::load(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(config.hotkeys.start, "Ctrl+F9");
        assert_eq!(config.hotkeys.minimize, "Ctrl+F9");
        assert!(config.hotkeys.parse().is_err());
    }

    #[test]
    fn rejects_invalid_config_value() {
        let config = AppConfig {
            hotkeys: HotkeyConfig {
                stop: "nope".to_string(),
                ..HotkeyConfig::default()
            },
            ..AppConfig::default()
        };
        assert!(config.hotkeys.parse().is_err());
    }

    #[test]
    fn ignores_legacy_copy_hotkey() {
        let config: AppConfig = toml::from_str(
            r#"
[hotkeys]
start = "F9"
stop = "F12"
calibrate = "F8"
copy = "Ctrl+C"
"#,
        )
        .unwrap();
        assert_eq!(config.hotkeys.start, "F9");
    }
}
