//! Non-sensitive persistent configuration: cached bulb metadata, user presets,
//! and Win32 custom color dialog slots.
//!
//! Credentials (Tapo email and password) are intentionally excluded from this
//! file and stored exclusively in Windows Credential Manager.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::color::{clamp_brightness, clamp_hue_sat, clamp_kelvin};

/// Cached identity and last-known LAN address for a discovered Tapo bulb.
///
/// Bulbs are keyed permanently by `device_id` so DHCP IP changes are healed
/// cleanly without duplicating entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedBulb {
    pub device_id: String,
    pub nickname: String,
    pub model: String,
    pub mac: String,
    pub last_ip: String,
    #[serde(default = "default_port")]
    pub last_port: u16,
}

fn default_port() -> u16 {
    80
}

impl CachedBulb {
    /// Returns `"ip"` for standard port 80, or `"ip:port"` for custom ports.
    pub fn endpoint(&self) -> String {
        if self.last_port == 80 || self.last_port == 0 {
            self.last_ip.clone()
        } else {
            format!("{}:{}", self.last_ip, self.last_port)
        }
    }

    pub fn display_name(&self) -> &str {
        if self.nickname.trim().is_empty() {
            if self.model.trim().is_empty() {
                &self.last_ip
            } else {
                &self.model
            }
        } else {
            &self.nickname
        }
    }
}

/// Lighting mode saved inside a quick preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PresetMode {
    ColorTemp { kelvin: u16 },
    HueSat { hue: u16, saturation: u8 },
}

/// A named lighting preset shown in both the tray menu and control window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preset {
    pub name: String,
    pub brightness: u8,
    pub mode: PresetMode,
}

impl Preset {
    pub fn sanitized(mut self) -> Self {
        self.name = self.name.trim().to_string();
        self.brightness = clamp_brightness(self.brightness);
        self.mode = match self.mode {
            PresetMode::ColorTemp { kelvin } => PresetMode::ColorTemp {
                kelvin: clamp_kelvin(kelvin),
            },
            PresetMode::HueSat { hue, saturation } => {
                let (h, s) = clamp_hue_sat(hue, saturation);
                PresetMode::HueSat {
                    hue: h,
                    saturation: s,
                }
            }
        };
        self
    }
}

/// A user-defined group of bulbs referenced by permanent `device_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulbGroup {
    pub name: String,
    #[serde(default)]
    pub device_ids: Vec<String>,
}

impl BulbGroup {
    pub fn sanitized(mut self) -> Self {
        self.name = self.name.trim().to_string();
        let mut seen = Vec::with_capacity(self.device_ids.len());
        for id in self.device_ids.drain(..) {
            let trimmed = id.trim();
            if !trimmed.is_empty() && !seen.iter().any(|s: &String| s == trimmed) {
                seen.push(trimmed.to_string());
            }
        }
        self.device_ids = seen;
        self
    }
}

/// Persistent non-sensitive application configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub bulbs: Vec<CachedBulb>,
    #[serde(default)]
    pub groups: Vec<BulbGroup>,
    #[serde(default = "default_presets")]
    pub presets: Vec<Preset>,
    #[serde(default = "default_custom_colors")]
    pub custom_colors: [u32; 16],
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            bulbs: Vec::new(),
            groups: Vec::new(),
            presets: default_presets(),
            custom_colors: default_custom_colors(),
        }
    }
}

pub fn default_presets() -> Vec<Preset> {
    vec![
        Preset {
            name: "Warm".to_string(),
            brightness: 80,
            mode: PresetMode::ColorTemp { kelvin: 2700 },
        },
        Preset {
            name: "Daylight".to_string(),
            brightness: 100,
            mode: PresetMode::ColorTemp { kelvin: 5000 },
        },
        Preset {
            name: "Dim".to_string(),
            brightness: 15,
            mode: PresetMode::ColorTemp { kelvin: 2500 },
        },
        Preset {
            name: "Focus".to_string(),
            brightness: 100,
            mode: PresetMode::ColorTemp { kelvin: 6500 },
        },
    ]
}

fn default_custom_colors() -> [u32; 16] {
    [0x00FF_FFFF; 16]
}

/// Returns the default config file path (`%APPDATA%\tapo-tray\config.json` on Windows).
pub fn default_config_path() -> PathBuf {
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("LOCALAPPDATA"))
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));

    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));

    base.join("tapo-tray").join("config.json")
}

impl AppConfig {
    /// Loads configuration from `path`, returning defaults if the file does not exist.
    pub fn load_from(path: &Path) -> io::Result<Self> {
        match fs::read_to_string(path) {
            Ok(raw) => {
                let mut cfg: AppConfig = serde_json::from_str(&raw).map_err(|err| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid config JSON: {err}"),
                    )
                })?;
                cfg.groups = cfg
                    .groups
                    .into_iter()
                    .map(BulbGroup::sanitized)
                    .filter(|g| !g.name.is_empty() && !g.device_ids.is_empty())
                    .collect();
                if cfg.presets.is_empty() {
                    cfg.presets = default_presets();
                } else {
                    cfg.presets = cfg.presets.into_iter().map(Preset::sanitized).collect();
                }
                Ok(cfg)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err),
        }
    }

    /// Saves configuration atomically via a temporary sibling file + rename.
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let json = serde_json::to_string_pretty(self).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("serialize failed: {err}"),
            )
        })?;

        let tmp_path = path.with_extension("json.tmp");
        fs::write(&tmp_path, json)?;

        if let Err(rename_err) = fs::rename(&tmp_path, path) {
            // Fallback for older Windows filesystems when target already exists.
            let _ = fs::remove_file(path);
            if let Err(err) = fs::rename(&tmp_path, path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(if rename_err.kind() == io::ErrorKind::PermissionDenied {
                    rename_err
                } else {
                    err
                });
            }
        }

        Ok(())
    }

    /// Inserts or updates a cached bulb by `device_id`.
    pub fn upsert_bulb(&mut self, bulb: CachedBulb) {
        if let Some(existing) = self
            .bulbs
            .iter_mut()
            .find(|b| b.device_id == bulb.device_id)
        {
            *existing = bulb;
        } else {
            self.bulbs.push(bulb);
        }
        self.bulbs.sort_by(|a, b| {
            a.display_name()
                .to_lowercase()
                .cmp(&b.display_name().to_lowercase())
        });
    }

    /// Inserts or replaces a preset by case-insensitive name.
    pub fn upsert_preset(&mut self, preset: Preset) -> bool {
        let preset = preset.sanitized();
        if preset.name.is_empty() {
            return false;
        }
        if let Some(existing) = self
            .presets
            .iter_mut()
            .find(|p| p.name.eq_ignore_ascii_case(&preset.name))
        {
            *existing = preset;
        } else {
            self.presets.push(preset);
        }
        true
    }

    /// Removes a preset by case-insensitive name.
    pub fn remove_preset(&mut self, name: &str) -> bool {
        let before = self.presets.len();
        self.presets.retain(|p| !p.name.eq_ignore_ascii_case(name));
        self.presets.len() != before
    }

    /// Finds a bulb group by case-insensitive name.
    pub fn find_group(&self, name: &str) -> Option<&BulbGroup> {
        self.groups
            .iter()
            .find(|g| g.name.eq_ignore_ascii_case(name))
    }

    /// Inserts or replaces a bulb group by case-insensitive name.
    pub fn upsert_group(&mut self, group: BulbGroup) -> bool {
        let group = group.sanitized();
        if group.name.is_empty() || group.device_ids.is_empty() {
            return false;
        }
        if let Some(existing) = self
            .groups
            .iter_mut()
            .find(|g| g.name.eq_ignore_ascii_case(&group.name))
        {
            *existing = group;
        } else {
            self.groups.push(group);
        }
        self.groups
            .sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        true
    }

    /// Removes a bulb group by case-insensitive name.
    pub fn remove_group(&mut self, name: &str) -> bool {
        let before = self.groups.len();
        self.groups.retain(|g| !g.name.eq_ignore_ascii_case(name));
        self.groups.len() != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_seeds_expected_presets() {
        let cfg = AppConfig::default();
        assert_eq!(cfg.presets.len(), 4);
        assert_eq!(cfg.presets[0].name, "Warm");
        assert_eq!(cfg.presets[1].name, "Daylight");
        assert_eq!(cfg.presets[2].name, "Dim");
        assert_eq!(cfg.presets[3].name, "Focus");
        assert!(cfg.groups.is_empty());
    }

    #[test]
    fn save_and_load_roundtrip_contains_no_credentials() {
        let dir = std::env::temp_dir().join(format!("tapo_tray_cfg_test_{}", std::process::id()));
        let path = dir.join("config.json");

        let mut cfg = AppConfig::default();
        cfg.upsert_bulb(CachedBulb {
            device_id: "DEV123".to_string(),
            nickname: "Desk Lamp".to_string(),
            model: "L530E".to_string(),
            mac: "AA-BB-CC-DD-EE-FF".to_string(),
            last_ip: "192.168.1.45".to_string(),
            last_port: 80,
        });
        assert!(cfg.upsert_group(BulbGroup {
            name: "Ceiling".to_string(),
            device_ids: vec!["DEV123".to_string()],
        }));
        assert!(cfg.upsert_preset(Preset {
            name: "Cyan Vibe".to_string(),
            brightness: 70,
            mode: PresetMode::HueSat {
                hue: 190,
                saturation: 95,
            },
        }));

        cfg.save_to(&path).expect("save config");
        let raw = fs::read_to_string(&path).expect("read raw json");
        assert!(!raw.contains("password"));
        assert!(!raw.contains("email"));
        assert!(!raw.contains("username"));

        let loaded = AppConfig::load_from(&path).expect("load config");
        assert_eq!(loaded, cfg);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn upsert_bulb_replaces_ip_for_same_device_id() {
        let mut cfg = AppConfig::default();
        cfg.upsert_bulb(CachedBulb {
            device_id: "ID1".to_string(),
            nickname: "Ceiling".to_string(),
            model: "L530E".to_string(),
            mac: "11-22-33".to_string(),
            last_ip: "192.168.1.10".to_string(),
            last_port: 80,
        });
        cfg.upsert_bulb(CachedBulb {
            device_id: "ID1".to_string(),
            nickname: "Ceiling".to_string(),
            model: "L530E".to_string(),
            mac: "11-22-33".to_string(),
            last_ip: "192.168.1.99".to_string(),
            last_port: 80,
        });
        assert_eq!(cfg.bulbs.len(), 1);
        assert_eq!(cfg.bulbs[0].last_ip, "192.168.1.99");
    }

    #[test]
    fn preset_crud_sanitizes_and_deduplicates_case_insensitively() {
        let mut cfg = AppConfig::default();
        assert!(!cfg.upsert_preset(Preset {
            name: "   ".to_string(),
            brightness: 50,
            mode: PresetMode::ColorTemp { kelvin: 3000 },
        }));

        assert!(cfg.upsert_preset(Preset {
            name: "warm".to_string(),
            brightness: 0,
            mode: PresetMode::ColorTemp { kelvin: 9999 },
        }));
        let warm = cfg.presets.iter().find(|p| p.name == "warm").unwrap();
        assert_eq!(warm.brightness, 1);
        assert_eq!(warm.mode, PresetMode::ColorTemp { kelvin: 6500 });

        assert!(cfg.remove_preset("WARM"));
        assert!(!cfg.remove_preset("nonexistent"));
    }

    #[test]
    fn group_crud_sanitizes_deduplicates_and_loads_legacy_config() {
        let mut cfg = AppConfig::default();
        assert!(!cfg.upsert_group(BulbGroup {
            name: "  ".to_string(),
            device_ids: vec!["D1".to_string()],
        }));
        assert!(!cfg.upsert_group(BulbGroup {
            name: "Empty".to_string(),
            device_ids: vec![],
        }));

        assert!(cfg.upsert_group(BulbGroup {
            name: " Ceiling ".to_string(),
            device_ids: vec!["D1".to_string(), "D2".to_string(), "D1".to_string()],
        }));
        assert_eq!(cfg.groups.len(), 1);
        assert_eq!(cfg.groups[0].name, "Ceiling");
        assert_eq!(cfg.groups[0].device_ids, vec!["D1", "D2"]);

        // Case-insensitive update replaces existing entry.
        assert!(cfg.upsert_group(BulbGroup {
            name: "ceiling".to_string(),
            device_ids: vec!["D2".to_string(), "D3".to_string()],
        }));
        assert_eq!(cfg.groups.len(), 1);
        assert_eq!(
            cfg.find_group("CEILING").unwrap().device_ids,
            vec!["D2", "D3"]
        );

        assert!(cfg.remove_group("CEILING"));
        assert!(cfg.groups.is_empty());

        // Legacy JSON without `groups` field must deserialize cleanly.
        let legacy: AppConfig =
            serde_json::from_str(r#"{"bulbs":[],"presets":[]}"#).expect("legacy json");
        assert!(legacy.groups.is_empty());
    }
}
