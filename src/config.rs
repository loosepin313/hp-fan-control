//! Per-fan control configuration, stored in a plain text file.
//!
//! The default location is `/etc/z440fan/z440fan.conf`. Each line configures
//! one fan in the form:
//!
//! ```text
//! fan_<name>:<mode>,<min_rpm>,<max_rpm>[,<temp_source>]
//! ```
//!
//! where `<name>` is one of `cpu`, `rear`, `front`, `mem0`, `mem1`, and
//! `<mode>` is one of `bios`, `manual`, `curve`, `off`. The `min_rpm` and
//! `max_rpm` values record the fan's operating range. `z440fan fan_scan`
//! measures them and writes them back to this file.
//!
//! `fan_scan` can also record the fan's real PWM span as two numeric fields
//! placed right after `max_rpm`:
//! `fan_<name>:<mode>,<min_rpm>,<max_rpm>,<min_pwm>,<max_pwm>[,<temp_source>]`.
//! When present, duty percentages map onto `[min_pwm, max_pwm]` instead of the
//! channel default, so each fan is driven across its own real span. `0` means
//! unknown and falls back to the default.
//!
//! The optional `<temp_source>` says where a `curve` fan reads its temperature
//! from: `cpu` (the EC CPU sensor, the default), `gpu[:PCI[:LABEL]]` for an
//! amdgpu sensor discovered by PCI address, or `sysfs:PATH` for a hwmon file
//! directly. See [`crate::temp_source`].

use std::fs;
use std::path::{Path, PathBuf};

use crate::temp_source::TempSource;

/// Default config file location.
pub const DEFAULT_CONFIG_PATH: &str = "/etc/z440fan/z440fan.conf";

/// How a fan is controlled.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum FanMode {
    /// HP BIOS keeps control of this fan.
    #[default]
    Bios,
    /// Fixed duty set by a manual command.
    Manual,
    /// Temperature-driven curve.
    Curve,
    /// Fan is absent or disabled, so nothing drives it.
    Off,
}

impl FanMode {
    /// Parses a mode token. `auto` is an alias for `bios`, `none` for `off`.
    pub fn parse(token: &str) -> Result<FanMode, String> {
        match token.trim().to_ascii_lowercase().as_str() {
            "bios" | "auto" => Ok(FanMode::Bios),
            "manual" => Ok(FanMode::Manual),
            "curve" => Ok(FanMode::Curve),
            "off" | "none" => Ok(FanMode::Off),
            other => Err(format!(
                "unknown fan mode '{other}' (use bios, manual, curve or off)"
            )),
        }
    }

    /// The canonical token written back to the config file.
    pub fn as_str(self) -> &'static str {
        match self {
            FanMode::Bios => "bios",
            FanMode::Manual => "manual",
            FanMode::Curve => "curve",
            FanMode::Off => "off",
        }
    }
}

/// The five configurable fans.
///
/// `mem0` and `mem1` are the two memory fan tachometers. They share one PWM
/// register, so they always spin at the same speed, but each has its own
/// tachometer reading.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FanKey {
    Cpu,
    Rear,
    Front,
    Mem0,
    Mem1,
}

impl FanKey {
    pub const COUNT: usize = 5;
    pub const ALL: [FanKey; FanKey::COUNT] = [
        FanKey::Cpu,
        FanKey::Rear,
        FanKey::Front,
        FanKey::Mem0,
        FanKey::Mem1,
    ];

    /// Stable index used to address the settings array.
    pub fn index(self) -> usize {
        match self {
            FanKey::Cpu => 0,
            FanKey::Rear => 1,
            FanKey::Front => 2,
            FanKey::Mem0 => 3,
            FanKey::Mem1 => 4,
        }
    }

    /// The name used in the config file and on the command line.
    pub fn name(self) -> &'static str {
        match self {
            FanKey::Cpu => "cpu",
            FanKey::Rear => "rear",
            FanKey::Front => "front",
            FanKey::Mem0 => "mem0",
            FanKey::Mem1 => "mem1",
        }
    }

    /// Parses a fan name. Case-insensitive.
    pub fn from_name(name: &str) -> Option<FanKey> {
        match name.trim().to_ascii_lowercase().as_str() {
            "cpu" => Some(FanKey::Cpu),
            "rear" => Some(FanKey::Rear),
            "front" => Some(FanKey::Front),
            "mem0" => Some(FanKey::Mem0),
            "mem1" => Some(FanKey::Mem1),
            _ => None,
        }
    }
}

/// Settings for one fan.
#[derive(Clone, Debug)]
pub struct FanSettings {
    /// Control mode for this fan.
    pub mode: FanMode,
    /// Lowest speed the fan sustains, in RPM. 0 means unknown or absent.
    pub min_rpm: u32,
    /// Highest speed the fan reaches, in RPM. 0 means unknown or absent.
    pub max_rpm: u32,
    /// Lowest PWM byte the fan uses. 0 means unknown; the safety floor applies.
    pub min_pwm: u8,
    /// Highest PWM byte the fan uses. 0 means unknown; the channel ceiling applies.
    pub max_pwm: u8,
    /// Temperature source for `curve` mode. Defaults to the EC CPU sensor.
    pub temp_source: TempSource,
}

impl Default for FanSettings {
    fn default() -> Self {
        Self {
            // Curve is the default so the daemon drives fans out of the box.
            // Set a fan to `bios`, `manual` or `off` to change that.
            mode: FanMode::Curve,
            min_rpm: 0,
            max_rpm: 0,
            min_pwm: 0,
            max_pwm: 0,
            temp_source: TempSource::default(),
        }
    }
}

/// The full fan configuration.
#[derive(Clone, Debug, Default)]
pub struct Config {
    fans: [FanSettings; FanKey::COUNT],
}

impl Config {
    /// Reads the settings for one fan.
    pub fn get(&self, key: FanKey) -> FanSettings {
        self.fans[key.index()].clone()
    }

    /// Replaces the settings for one fan.
    pub fn set(&mut self, key: FanKey, settings: FanSettings) {
        self.fans[key.index()] = settings;
    }

    /// Loads the config from a path. A missing file yields the defaults.
    pub fn load(path: &Path) -> Result<Config, String> {
        if !path.exists() {
            return Ok(Config::default());
        }
        let text = fs::read_to_string(path)
            .map_err(|e| format!("cannot read config {}: {e}", path.display()))?;
        Config::parse(&text)
    }

    /// Parses the config text. Blank lines and `#` comments are skipped.
    pub fn parse(text: &str) -> Result<Config, String> {
        let mut config = Config::default();
        for (lineno, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let at = lineno + 1;

            let (key, value) = line.split_once(':').ok_or_else(|| {
                format!("line {at}: expected 'fan_<name>:<mode>,<min_rpm>,<max_rpm>[,<temp_source>]'")
            })?;
            let key = key.trim();
            let fan_name = key.strip_prefix("fan_").ok_or_else(|| {
                format!("line {at}: key '{key}' must start with 'fan_'")
            })?;
            let fan_key = FanKey::from_name(fan_name)
                .ok_or_else(|| format!("line {at}: unknown fan '{fan_name}'"))?;

            let parts: Vec<&str> = value.split(',').map(|p| p.trim()).collect();
            let mode_token = parts.first().copied().unwrap_or("");
            let min_token = parts.get(1).copied().unwrap_or("");
            let max_token = parts.get(2).copied().unwrap_or("");

            // After max_rpm the line carries either the optional PWM span (two
            // numeric fields, then an optional temp source) or, in the legacy
            // layout, just a temp source. Detect the layout by testing whether
            // fields 3 and 4 are both PWM bytes.
            let mut min_pwm = 0u8;
            let mut max_pwm = 0u8;
            let src_token;
            if parts.len() >= 5 && parts[3].parse::<u8>().is_ok() && parts[4].parse::<u8>().is_ok()
            {
                min_pwm = parts[3].parse().unwrap_or(0);
                max_pwm = parts[4].parse().unwrap_or(0);
                src_token = parts.get(5).copied().unwrap_or("");
                if parts.len() > 6 {
                    return Err(format!("line {at}: too many comma-separated values"));
                }
            } else {
                src_token = parts.get(3).copied().unwrap_or("");
                if parts.len() > 4 {
                    return Err(format!("line {at}: too many comma-separated values"));
                }
            }

            let mode = FanMode::parse(mode_token).map_err(|e| format!("line {at}: {e}"))?;
            let min_rpm: u32 = min_token
                .parse()
                .map_err(|_| format!("line {at}: invalid min_rpm '{min_token}'"))?;
            let max_rpm: u32 = max_token
                .parse()
                .map_err(|_| format!("line {at}: invalid max_rpm '{max_token}'"))?;
            let temp_source = if src_token.is_empty() {
                TempSource::default()
            } else {
                TempSource::parse(src_token).map_err(|e| format!("line {at}: {e}"))?
            };

            config.set(
                fan_key,
                FanSettings {
                    mode,
                    min_rpm,
                    max_rpm,
                    min_pwm,
                    max_pwm,
                    temp_source,
                },
            );
        }
        Ok(config)
    }

    /// Serializes the config to the canonical text form.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        out.push_str("# HP Z440 fan control configuration\n");
        out.push_str("# Format: fan_<name>:<mode>,<min_rpm>,<max_rpm>[,<temp_source>]\n");
        out.push_str("#   name: cpu, rear, front, mem0, mem1\n");
        out.push_str("#   mode: bios | manual | curve | off\n");
        out.push_str("#   min_rpm/max_rpm: operating range, set by `z440fan fan_scan`\n");
        out.push_str("#   min_pwm/max_pwm: optional PWM span, set by `z440fan fan_scan`\n");
        out.push_str("#   temp_source (curve fans): cpu | gpu[:PCI[:LABEL]] | sysfs:PATH\n");
        for key in FanKey::ALL {
            let s = self.get(key);
            let src = s.temp_source.as_str();
            let src_s = if src == "cpu" { String::new() } else { format!(", {src}") };
            let pwm_s = if s.min_pwm != 0 || s.max_pwm != 0 {
                format!(", {}, {}", s.min_pwm, s.max_pwm)
            } else {
                String::new()
            };
            out.push_str(&format!(
                "fan_{}: {}, {}, {}{pwm_s}{src_s}\n",
                key.name(),
                s.mode.as_str(),
                s.min_rpm,
                s.max_rpm
            ));
        }
        out
    }

    /// Writes the config to a path, creating parent directories.
    ///
    /// The write goes to a temporary file first, then is renamed into place, so
    /// an interrupted write cannot leave a half-written config.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    format!("cannot create config directory {}: {e}", parent.display())
                })?;
            }
        }

        let mut tmp_path = path.as_os_str().to_os_string();
        tmp_path.push(".tmp");
        let tmp_path = PathBuf::from(tmp_path);

        fs::write(&tmp_path, self.to_text())
            .map_err(|e| format!("cannot write {}: {e}", tmp_path.display()))?;
        fs::rename(&tmp_path, path)
            .map_err(|e| format!("cannot move config into place {}: {e}", path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_canonical_lines() {
        let text = "\
# comment
fan_cpu: bios, 1100, 2200
fan_front:curve,1600,7300
fan_mem0: off, 0, 0
";
        let config = Config::parse(text).unwrap();
        let cpu = config.get(FanKey::Cpu);
        assert_eq!(cpu.mode, FanMode::Bios);
        assert_eq!(cpu.min_rpm, 1100);
        assert_eq!(cpu.max_rpm, 2200);

        let front = config.get(FanKey::Front);
        assert_eq!(front.mode, FanMode::Curve);
        assert_eq!(front.max_rpm, 7300);

        let mem0 = config.get(FanKey::Mem0);
        assert_eq!(mem0.mode, FanMode::Off);
        assert_eq!(mem0.min_rpm, 0);
    }

    #[test]
    fn missing_file_gives_defaults() {
        let config = Config::parse("").unwrap();
        for key in FanKey::ALL {
            let s = config.get(key);
            assert_eq!(s.mode, FanMode::Curve);
            assert_eq!(s.min_rpm, 0);
            assert_eq!(s.max_rpm, 0);
        }
    }

    #[test]
    fn round_trip_is_stable() {
        let mut config = Config::default();
        config.set(
            FanKey::Front,
            FanSettings {
                mode: FanMode::Curve,
                min_rpm: 1600,
                max_rpm: 7300,
                min_pwm: 0,
                max_pwm: 0,
                temp_source: TempSource::parse("gpu:0000:04:00.0").unwrap(),
            },
        );
        let text = config.to_text();
        let reparsed = Config::parse(&text).unwrap();
        assert_eq!(reparsed.get(FanKey::Front).max_rpm, 7300);
        assert_eq!(reparsed.get(FanKey::Front).mode, FanMode::Curve);
        assert_eq!(
            reparsed.get(FanKey::Front).temp_source,
            TempSource::parse("gpu:0000:04:00.0").unwrap()
        );
        // cpu sources are not written back out, keeping the file tidy.
        assert!(text.contains("fan_front: curve, 1600, 7300, gpu:0000:04:00.0"));
        assert!(text.contains("fan_cpu: curve, 0, 0\n"));
    }

    #[test]
    fn parses_temp_source_field() {
        let text = "\
fan_front: curve, 1604, 7326, gpu:0000:04:00.0
fan_rear: curve, 643, 3683, gpu:0000:07:00.0:mem
fan_cpu: bios, 502, 3901
";
        let config = Config::parse(text).unwrap();
        assert_eq!(
            config.get(FanKey::Front).temp_source,
            TempSource::parse("gpu:0000:04:00.0").unwrap()
        );
        assert_eq!(
            config.get(FanKey::Rear).temp_source,
            TempSource::parse("gpu:0000:07:00.0:mem").unwrap()
        );
        assert_eq!(config.get(FanKey::Cpu).temp_source, TempSource::Cpu);

        // An invalid source is rejected at parse time, with the line number.
        let err = Config::parse("fan_front: curve, 1, 2, banana").unwrap_err();
        assert!(err.contains("line 1"), "{err}");
        // Five fields is still too many.
        assert!(Config::parse("fan_front: curve, 1, 2, cpu, extra").is_err());
    }

    #[test]
    fn parses_pwm_span_field() {
        let text = "\
fan_front: curve, 1427, 7509, 32, 254, gpu:0000:04:00.0
fan_rear: curve, 1632, 7490, 20, 254
fan_cpu: bios, 597, 3911
";
        let config = Config::parse(text).unwrap();

        let front = config.get(FanKey::Front);
        assert_eq!(front.min_pwm, 32);
        assert_eq!(front.max_pwm, 254);
        assert_eq!(
            front.temp_source,
            TempSource::parse("gpu:0000:04:00.0").unwrap()
        );

        // PWM span without a temp source: source falls back to cpu.
        let rear = config.get(FanKey::Rear);
        assert_eq!(rear.min_pwm, 20);
        assert_eq!(rear.max_pwm, 254);
        assert_eq!(rear.temp_source, TempSource::Cpu);

        // Legacy 3-field line: PWM span defaults to 0 (unknown).
        let cpu = config.get(FanKey::Cpu);
        assert_eq!(cpu.min_pwm, 0);
        assert_eq!(cpu.max_pwm, 0);

        // The PWM span survives a round trip.
        let reparsed = Config::parse(&config.to_text()).unwrap();
        assert_eq!(reparsed.get(FanKey::Front).min_pwm, 32);
        assert_eq!(reparsed.get(FanKey::Front).max_pwm, 254);
    }

    #[test]
    fn rejects_bad_input() {
        assert!(Config::parse("fan_cpu bios").is_err()); // no colon
        assert!(Config::parse("fan_gpu: bios, 1, 2").is_err()); // unknown fan
        assert!(Config::parse("fan_cpu: turbo, 1, 2").is_err()); // bad mode
        assert!(Config::parse("fan_cpu: bios, x, 2").is_err()); // bad min
        assert!(Config::parse("fan_cpu: bios, 1, 2, 3").is_err()); // too many
        assert!(Config::parse("cpu: bios, 1, 2").is_err()); // missing fan_ prefix
    }

    #[test]
    fn mode_aliases() {
        assert_eq!(FanMode::parse("AUTO").unwrap(), FanMode::Bios);
        assert_eq!(FanMode::parse("none").unwrap(), FanMode::Off);
        assert_eq!(FanMode::parse("bios").unwrap().as_str(), "bios");
    }
}