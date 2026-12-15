//! External temperature sources for curve-mode fans.
//!
//! A curve-mode fan can follow a temperature that is not the EC's CPU sensor:
//! a sysfs hwmon file directly, or an AMD GPU junction/edge/mem sensor. GPU
//! sensors are discovered the same way gpu-fan-control discovers them — by
//! hwmon *name* (`amdgpu`) and PCI address, never by the unstable `hwmonN`
//! index, which the kernel reassigns between boots.
//!
//! Source specs (used in the fan config file and on the command line):
//!
//! ```text
//! cpu                      the EC CPU sensor (default)
//! sysfs:/path/tempN_input  a hwmon file read as millidegrees Celsius
//! gpu                      hottest amdgpu sensor across all cards
//! gpu:0000:04:00.0         one card, junction label (the default label)
//! gpu:0000:04:00.0:mem     one card, explicit label
//! gpu:edge                 hottest card, explicit label
//! ```

use std::fs;
use std::path::{Path, PathBuf};

/// Where a curve-mode fan reads its temperature from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TempSource {
    /// The EC CPU sensor (the historical behaviour).
    #[default]
    Cpu,
    /// A hwmon `tempN_input` file, read as millidegrees Celsius.
    Sysfs(PathBuf),
    /// An amdgpu hwmon temperature sensor, discovered by PCI address and
    /// label. `pci: None` means "the hottest sensor across all amdgpu cards".
    Gpu { pci: Option<String>, label: String },
}

/// A resolved external source: the sysfs file(s) to read.
///
/// More than one file means "hottest of" — the max valid reading wins. That
/// happens for `gpu` without a PCI filter, where every amdgpu card
/// contributes one candidate file.
#[derive(Clone, Debug)]
pub struct Resolved {
    /// Candidate `tempN_input` files, millidegrees Celsius.
    pub files: Vec<PathBuf>,
}

impl TempSource {
    /// Parses a source spec. See the module docs for the accepted forms.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let spec = spec.trim();
        if spec.is_empty() || spec.eq_ignore_ascii_case("cpu") {
            return Ok(TempSource::Cpu);
        }

        if let Some(path) = spec.strip_prefix("sysfs:") {
            let path = PathBuf::from(path.trim());
            if path.as_os_str().is_empty() {
                return Err(
                    "sysfs: needs a path (e.g. sysfs:/sys/class/hwmon/hwmon2/temp2_input)"
                        .to_string(),
                );
            }
            return Ok(TempSource::Sysfs(path));
        }

        if let Some(rest) = spec.strip_prefix("gpu") {
            let rest = rest.strip_prefix(':').map(str::trim).unwrap_or("");
            let (pci, label) = match split_leading_pci(rest) {
                Some((pci, label)) => (Some(pci), label),
                None => (None, rest.to_string()),
            };
            if !label.is_empty() && !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return Err(format!(
                    "invalid temp label '{label}' in '{spec}' (use letters, digits or _)"
                ));
            }
            let label = if label.is_empty() { "junction".to_string() } else { label };
            return Ok(TempSource::Gpu { pci, label });
        }

        Err(format!(
            "unknown temp source '{spec}' (use cpu, gpu[:PCI[:LABEL]], or sysfs:PATH)"
        ))
    }

    /// The canonical spec string written back to the config file.
    pub fn as_str(&self) -> String {
        match self {
            TempSource::Cpu => "cpu".to_string(),
            TempSource::Sysfs(p) => format!("sysfs:{}", p.display()),
            TempSource::Gpu { pci, label } => {
                let explicit_label = label != "junction";
                match pci {
                    Some(p) if explicit_label => format!("gpu:{p}:{label}"),
                    Some(p) => format!("gpu:{p}"),
                    None if explicit_label => format!("gpu:{label}"),
                    None => "gpu".to_string(),
                }
            }
        }
    }

    /// Human-readable description for logs and status output.
    pub fn describe(&self) -> String {
        match self {
            TempSource::Cpu => "cpu sensor".to_string(),
            TempSource::Sysfs(p) => format!("sysfs {}", p.display()),
            TempSource::Gpu { pci, label } => match pci {
                Some(p) => format!("gpu {p} {label}"),
                None => format!("hottest gpu {label}"),
            },
        }
    }

    /// Resolves the source to concrete sysfs file(s).
    ///
    /// Returns `Ok(None)` for the EC CPU sensor, which the curve loop reads
    /// from telemetry instead of a file.
    pub fn resolve(&self) -> Result<Option<Resolved>, String> {
        match self {
            TempSource::Cpu => Ok(None),
            TempSource::Sysfs(p) => {
                if !p.is_file() {
                    return Err(format!("temp source file {} does not exist", p.display()));
                }
                Ok(Some(Resolved {
                    files: vec![p.clone()],
                }))
            }
            TempSource::Gpu { pci, label } => {
                let files = discover_amdgpu(Path::new("/sys/class/hwmon"), pci.as_deref(), label)?;
                Ok(Some(Resolved { files }))
            }
        }
    }
}

/// If `s` starts with a PCI address (`0000:04:00.0`), returns the address and
/// the remainder (after an optional `:` separator). Otherwise `None`.
fn split_leading_pci(s: &str) -> Option<(String, String)> {
    let b = s.as_bytes();
    let hex = |i: usize| b.get(i).is_some_and(|c| c.is_ascii_hexdigit());
    // DDDD:BB:DD.D — 12 characters.
    if b.len() >= 12
        && hex(0)
        && hex(1)
        && hex(2)
        && hex(3)
        && b[4] == b':'
        && hex(5)
        && hex(6)
        && b[7] == b':'
        && hex(8)
        && hex(9)
        && b[10] == b'.'
        && hex(11)
    {
        let pci = s[..12].to_string();
        let rest = &s[12..];
        // The remainder must be empty or start with ':' — anything else means
        // this was never a PCI address (e.g. a label that happens to start
        // with hex-looking characters).
        if rest.is_empty() || rest.starts_with(':') {
            return Some((pci, rest.trim_start_matches(':').to_string()));
        }
    }
    None
}

/// Finds amdgpu hwmon temperature files under `root` (usually
/// `/sys/class/hwmon`), one per matching card.
///
/// With `pci` set, only the card at that PCI address matches, and a missing
/// label is an error (the caller must not silently control on the wrong
/// sensor). Without `pci`, every amdgpu card contributes its labelled sensor,
/// falling back to the card's first temp input when the label is absent.
fn discover_amdgpu(root: &Path, pci: Option<&str>, label: &str) -> Result<Vec<PathBuf>, String> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(root)
        .map_err(|e| format!("cannot read {}: {e}", root.display()))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("hwmon"))
        })
        .collect();
    dirs.sort();

    let mut files = Vec::new();
    let mut seen_names: Vec<String> = Vec::new();

    for dir in dirs {
        let name = fs::read_to_string(dir.join("name"))
            .unwrap_or_default()
            .trim()
            .to_string();
        seen_names.push(name.clone());
        if name != "amdgpu" {
            continue;
        }
        if let Some(pci) = pci {
            let canonical = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
            if !canonical.to_string_lossy().contains(pci) {
                continue;
            }
        }

        // Collect this card's temp labels and inputs.
        let mut labelled: Option<PathBuf> = None;
        let mut first_input: Option<PathBuf> = None;
        let mut available: Vec<String> = Vec::new();
        let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
            .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name().is_some_and(|n| {
                    let n = n.to_string_lossy().to_string();
                    n.starts_with("temp") && n.ends_with("_label")
                })
            })
            .collect();
        entries.sort();
        for label_file in &entries {
            let sensor_label =
                fs::read_to_string(label_file).unwrap_or_default();
            let sensor_label = sensor_label.trim().to_string();
            let input = label_file
                .file_name()
                .map(|n| n.to_string_lossy().replace("_label", "_input"))
                .map(|n| dir.join(n));
            available.push(sensor_label.clone());
            if sensor_label == label && labelled.is_none() {
                labelled = input.clone();
            }
            if first_input.is_none() {
                first_input = input;
            }
        }

        if let Some(f) = labelled {
            files.push(f);
        } else if let Some(pci) = pci {
            return Err(format!(
                "no temp label '{label}' on the amdgpu hwmon for PCI {pci} \
                 (available labels: {})",
                if available.is_empty() { "none".to_string() } else { available.join(", ") }
            ));
        } else if let Some(f) = first_input {
            files.push(f);
        }
    }

    if files.is_empty() {
        let where_s = match pci {
            Some(p) => format!(" for PCI {p}"),
            None => String::new(),
        };
        return Err(format!(
            "no amdgpu hwmon{where_s} found (hwmon names present: {})",
            if seen_names.is_empty() { "none".to_string() } else { seen_names.join(", ") }
        ));
    }
    Ok(files)
}

/// Reads the hottest valid temperature across `files`, in °C.
/// Returns 0 when no file yields a valid reading (the curve engine treats
/// that as a sensor fault).
pub fn read_hottest(files: &[PathBuf]) -> i32 {
    let mut best = 0;
    for f in files {
        if let Some(t) = read_temp_c(f) {
            if t > best {
                best = t;
            }
        }
    }
    best
}

/// Reads one hwmon `tempN_input` file (millidegrees Celsius) and validates
/// the result. `None` when unreadable or out of the plausible range.
fn read_temp_c(path: &Path) -> Option<i32> {
    let raw = fs::read_to_string(path).ok()?;
    let milli: i64 = raw.trim().parse().ok()?;
    let t = (milli / 1000) as i32;
    if (1..=125).contains(&t) {
        Some(t)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cpu_specs() {
        assert_eq!(TempSource::parse("cpu").unwrap(), TempSource::Cpu);
        assert_eq!(TempSource::parse("CPU").unwrap(), TempSource::Cpu);
        assert_eq!(TempSource::parse("").unwrap(), TempSource::Cpu);
    }

    #[test]
    fn parses_sysfs_spec() {
        let s = TempSource::parse("sysfs:/sys/class/hwmon/hwmon2/temp2_input").unwrap();
        assert_eq!(
            s,
            TempSource::Sysfs(PathBuf::from("/sys/class/hwmon/hwmon2/temp2_input"))
        );
        assert!(TempSource::parse("sysfs:").is_err());
    }

    #[test]
    fn parses_gpu_specs() {
        assert_eq!(
            TempSource::parse("gpu").unwrap(),
            TempSource::Gpu { pci: None, label: "junction".into() }
        );
        assert_eq!(
            TempSource::parse("gpu:0000:04:00.0").unwrap(),
            TempSource::Gpu { pci: Some("0000:04:00.0".into()), label: "junction".into() }
        );
        assert_eq!(
            TempSource::parse("gpu:0000:07:00.0:mem").unwrap(),
            TempSource::Gpu { pci: Some("0000:07:00.0".into()), label: "mem".into() }
        );
        assert_eq!(
            TempSource::parse("gpu:edge").unwrap(),
            TempSource::Gpu { pci: None, label: "edge".into() }
        );
        // Hex-looking garbage after a PCI address is not a valid label.
        assert!(TempSource::parse("gpu:0000:04:00.0bad").is_err());
        assert!(TempSource::parse("banana").is_err());
        assert!(TempSource::parse("gpu:0000:04:00.0:me m").is_err());
    }

    #[test]
    fn as_str_round_trips() {
        for spec in [
            "cpu",
            "gpu",
            "gpu:0000:04:00.0",
            "gpu:0000:07:00.0:mem",
            "gpu:edge",
            "sysfs:/tmp/x/temp1_input",
        ] {
            let parsed = TempSource::parse(spec).unwrap();
            assert_eq!(TempSource::parse(&parsed.as_str()).unwrap(), parsed, "spec {spec}");
        }
    }

    #[test]
    fn splits_leading_pci() {
        assert_eq!(
            split_leading_pci("0000:04:00.0:mem"),
            Some(("0000:04:00.0".into(), "mem".into()))
        );
        assert_eq!(
            split_leading_pci("0000:04:00.0"),
            Some(("0000:04:00.0".into(), "".into()))
        );
        assert_eq!(split_leading_pci("junction"), None);
        // Hex-looking but not a PCI address (wrong separator position).
        assert_eq!(split_leading_pci("0000-04:00.0"), None);
    }

    /// Minimal RAII temp directory (the crate has no dev-dependencies).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let mut p = std::env::temp_dir();
            p.push(format!("z440fan-test-{}-{nanos}-{n}", std::process::id()));
            fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Builds a fake sysfs tree and runs discovery against it.
    fn fake_hwmon() -> (TempDir, PathBuf) {
        let dir = TempDir::new();
        let path = dir.path().to_path_buf();
        (dir, path)
    }

    /// Creates a fake amdgpu/other card. The real `/sys/class/hwmon/hwmonN`
    /// entries are symlinks into the PCI device path, and discovery relies on
    /// `canonicalize` resolving them, so the fixture mirrors that: real files
    /// under `devices/<pci>/hwmon/<hwmonN>` plus a symlink at the root.
    fn write_card(root: &Path, pci: &str, hwmon: &str, name: &str, labels: &[(&str, &str)]) {
        let real = root.join("devices").join(pci).join("hwmon").join(hwmon);
        fs::create_dir_all(&real).unwrap();
        fs::write(real.join("name"), name).unwrap();
        for (i, (label, milli)) in labels.iter().enumerate() {
            let n = i + 1;
            fs::write(real.join(format!("temp{n}_label")), label).unwrap();
            fs::write(real.join(format!("temp{n}_input")), milli).unwrap();
        }
        std::os::unix::fs::symlink(&real, root.join(hwmon)).unwrap();
    }

    #[test]
    fn discovers_labelled_gpu_sensor() {
        let (_tmp, root) = fake_hwmon();
        write_card(
            &root,
            "0000:04:00.0",
            "hwmon2",
            "amdgpu",
            &[("edge", "37000"), ("junction", "39000"), ("mem", "42000")],
        );
        write_card(&root, "0000:07:00.0", "hwmon3", "amdgpu", &[("edge", "36000")]);
        write_card(&root, "0000:00:1f.3", "hwmon1", "lm96163", &[("temp1", "32000")]);

        let files = discover_amdgpu(&root, Some("0000:04:00.0"), "junction").unwrap();
        assert_eq!(files.len(), 1);
        assert!(files[0].to_string_lossy().ends_with("hwmon2/temp2_input"));

        // Hottest mode: both amdgpu cards contribute (the one without a
        // junction label falls back to its first sensor); the lm96163 does not.
        let files = discover_amdgpu(&root, None, "junction").unwrap();
        assert_eq!(files.len(), 2);
        assert!(files.iter().any(|f| f.to_string_lossy().ends_with("hwmon3/temp1_input")));
    }

    #[test]
    fn missing_label_is_an_error_with_pci_filter() {
        let (_tmp, root) = fake_hwmon();
        write_card(&root, "0000:04:00.0", "hwmon2", "amdgpu", &[("edge", "37000")]);

        let err = discover_amdgpu(&root, Some("0000:04:00.0"), "junction").unwrap_err();
        assert!(err.contains("junction"), "{err}");
        assert!(err.contains("edge"), "{err}");
    }

    #[test]
    fn missing_amdgpu_is_an_error() {
        let (_tmp, root) = fake_hwmon();
        write_card(&root, "0000:00:1f.3", "hwmon1", "lm96163", &[("temp1", "32000")]);
        assert!(discover_amdgpu(&root, None, "junction").is_err());
        assert!(discover_amdgpu(&root, Some("0000:04:00.0"), "junction").is_err());
    }

    #[test]
    fn reads_millidegrees_and_validates() {
        let dir = TempDir::new();
        let p = dir.path().join("temp2_input");
        fs::write(&p, "39000\n").unwrap();
        assert_eq!(read_temp_c(&p), Some(39));
        fs::write(&p, "0").unwrap();
        assert_eq!(read_temp_c(&p), None); // 0 °C is not plausible
        fs::write(&p, "garbage").unwrap();
        assert_eq!(read_temp_c(&p), None);
        fs::write(&p, "200000").unwrap();
        assert_eq!(read_temp_c(&p), None); // 200 °C is not plausible

        let files = vec![p.clone()];
        assert_eq!(read_hottest(&files), 0); // garbage -> invalid -> 0
    }

    #[test]
    fn hottest_wins_across_files() {
        let dir = TempDir::new();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::write(&a, "37000").unwrap();
        fs::write(&b, "45000").unwrap();
        assert_eq!(read_hottest(&[a.clone(), b.clone()]), 45);
        fs::write(&b, "oops").unwrap();
        assert_eq!(read_hottest(&[a, b]), 37); // invalid file ignored
    }
}