//! z440fan — HP Z440 workstation fan control for Linux.
//!
//! Talks to the Nuvoton NPCD379H Super I/O hardware monitor through the x86
//! I/O port window at 0x0800-0x08FE (page selector 0x08FF) via /dev/port.
//! The register protocol is ported from mihaisg/HP-Z440-Fan-Control (Windows).
//!
//! Requires root (port I/O access) and a kernel with CONFIG_DEVPORT.

mod config;
mod curve;
mod hardware;
mod temp_source;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use config::{Config, FanKey, FanMode, FanSettings, DEFAULT_CONFIG_PATH};
use curve::{parse_curve_points, CurveEngine, CurvePoint, DEFAULT_FALLBACK_DUTY};
use hardware::{
    default_pwm_range, percent_to_pwm, pwm_to_percent, Channel, Telemetry, Z440,
    EMERGENCY_RELEASE_TEMP_C, EMERGENCY_TEMP_C, MAX_DUTY_PCT, MAX_SAFE_PWM, MIN_DUTY_PCT,
    MIN_SAFE_PWM,
};
use temp_source::{read_hottest, Resolved, TempSource};

/// Default 4-point curve: idle / light / load / max (same as the Windows app).
const DEFAULT_CURVE: &str = "38:15,55:32,70:62,82:100";
/// Duty used for `--mem auto` before BIOS floors are captured.
const MEM_AUTO_FALLBACK_PCT: i32 = 15;
/// PID file written by the daemon so `z440fan reload` can signal it.
const PID_FILE: &str = "/run/z440fan.pid";
/// Default emergency threshold (°C) for external temp sources such as GPU
/// junction sensors. The MI50 junction critical is around 100 °C, so 95 °C
/// leaves a 5 °C margin. Override with --emergency-temp.
const SOURCE_EMERGENCY_TEMP_C: i32 = 95;
/// How far below the threshold a source emergency releases (°C), matching the
/// CPU emergency's 85 → 81 °C band.
const EMERGENCY_RELEASE_OFFSET_C: i32 = 4;

static STOP: AtomicBool = AtomicBool::new(false);
/// Set by SIGUSR1 (from `z440fan reload`) to force a config reload.
static RELOAD: AtomicBool = AtomicBool::new(false);

/// Memory fan behavior while the daemon runs.
#[derive(Clone, Debug)]
enum MemMode {
    /// Follow the captured BIOS idle floor for the memory channel.
    Auto,
    /// Fixed duty percentage.
    Fixed(i32),
    /// Follow the CPU curve.
    Follow,
    /// Take the memory fan mode from the config file (mem0). This is the default.
    FromConfig,
}

/// A manual fan duty: either a UI percentage or a raw PWM byte.
#[derive(Clone, Copy, Debug)]
enum ManualValue {
    /// UI duty percentage (5-100), scaled to the channel PWM byte.
    Percent(i32),
    /// Raw 8-bit PWM byte written directly to the register (0-255).
    Raw(u8),
}

struct Options {
    force: bool,
    interval: f64,
    json: bool,
    points_spec: String,
    mem_mode: MemMode,
    /// Emergency threshold (°C) for external temp sources; None = default.
    emergency_temp: Option<i32>,
    duties: Vec<(Channel, ManualValue)>,
    /// Config file override for `fan_scan` and `config`.
    config_path: Option<PathBuf>,
    /// Fans selected for `fan_scan`. Empty means all.
    scan_fans: Vec<FanKey>,
    /// PWM sweep step for `fan_scan`.
    scan_step: u8,
    /// Seconds to wait for the fan to settle at each sweep step.
    scan_settle: f64,
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    match run(argv) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(argv: Vec<String>) -> Result<(), String> {
    if argv.is_empty() {
        print_help();
        return Ok(());
    }
    match argv[0].as_str() {
        "help" | "--help" | "-h" => {
            print_help();
            return Ok(());
        }
        "version" | "--version" | "-V" => {
            println!("z440fan {} — HP Z440 fan control for Linux", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        _ => {}
    }

    let opts = parse_args(&argv)?;
    match argv[0].as_str() {
        "status" => cmd_status(&opts),
        "monitor" => cmd_monitor(&opts),
        "auto" => cmd_auto(&opts),
        "full" => cmd_full(&opts),
        "manual" => cmd_manual(&opts),
        "daemon" => cmd_daemon(&opts),
        "fan_scan" => cmd_fan_scan(&opts),
        "config" => cmd_config(&opts),
        "reload" => cmd_reload(&opts),
        other => Err(format!(
            "unknown command '{other}' (try `z440fan help`)"
        )),
    }
}

/// Parses a byte value given as decimal or 0x-prefixed hex.
fn parse_u8_flexible(value: &str) -> Option<u8> {
    let value = value.trim();
    if let Some(hex) = value.strip_prefix("0x").or(value.strip_prefix("0X")) {
        u16::from_str_radix(hex, 16).ok().and_then(|v| u8::try_from(v).ok())
    } else {
        value.parse::<u16>().ok().and_then(|v| u8::try_from(v).ok())
    }
}

// ---------------------------------------------------------------------------
// Argument parsing
// ---------------------------------------------------------------------------

fn parse_args(argv: &[String]) -> Result<Options, String> {
    let mut opts = Options {
        force: false,
        interval: 2.0,
        json: false,
        points_spec: DEFAULT_CURVE.to_string(),
        mem_mode: MemMode::FromConfig,
        emergency_temp: None,
        duties: Vec::new(),
        config_path: None,
        scan_fans: Vec::new(),
        scan_step: 0x10,
        scan_settle: 2.5,
    };

    let mut i = 1;
    while i < argv.len() {
        let arg = argv[i].clone();
        match arg.as_str() {
            "--force" => opts.force = true,
            "--json" => opts.json = true,
            "-i" | "--interval" => {
                i += 1;
                let value = argv
                    .get(i)
                    .ok_or_else(|| "--interval requires a value".to_string())?;
                opts.interval = value
                    .parse::<f64>()
                    .map_err(|_| format!("invalid interval '{value}'"))?;
                if !(0.2..=3600.0).contains(&opts.interval) {
                    return Err("interval must be between 0.2 and 3600 seconds".into());
                }
            }
            "--points" => {
                i += 1;
                opts.points_spec = argv
                    .get(i)
                    .ok_or_else(|| "--points requires a value".to_string())?
                    .clone();
            }
            "--emergency-temp" => {
                i += 1;
                let value = argv
                    .get(i)
                    .ok_or_else(|| "--emergency-temp requires a value".to_string())?;
                let t: i32 = value
                    .parse()
                    .map_err(|_| format!("invalid --emergency-temp '{value}'"))?;
                if !(30..=125).contains(&t) {
                    return Err("emergency temp must be between 30 and 125 °C".into());
                }
                opts.emergency_temp = Some(t);
            }
            "--mem" => {
                i += 1;
                let value = argv
                    .get(i)
                    .ok_or_else(|| "--mem requires a value".to_string())?;
                match value.to_ascii_lowercase().as_str() {
                    "auto" => opts.mem_mode = MemMode::Auto,
                    "follow" => opts.mem_mode = MemMode::Follow,
                    "fixed" => {
                        // `--mem fixed 20`: the percent may follow as the next token.
                        let next = argv
                            .get(i + 1)
                            .filter(|v| !v.starts_with('-'))
                            .ok_or_else(|| {
                                "--mem fixed requires a percent (e.g. --mem fixed 20)".to_string()
                            })?;
                        let pct: i32 = next
                            .parse()
                            .map_err(|_| format!("invalid percent '{next}'"))?;
                        opts.mem_mode = MemMode::Fixed(validate_pct(pct)?);
                        i += 1;
                    }
                    other => {
                        return Err(format!(
                            "unknown --mem mode '{other}' (auto, fixed N, follow)"
                        ))
                    }
                }
            }
            "--mem-percent" => {
                i += 1;
                let value = argv
                    .get(i)
                    .ok_or_else(|| "--mem-percent requires a value".to_string())?;
                let pct: i32 = value
                    .parse()
                    .map_err(|_| format!("invalid percent '{value}'"))?;
                opts.mem_mode = MemMode::Fixed(validate_pct(pct)?);
            }
            "--config" => {
                i += 1;
                let value = argv
                    .get(i)
                    .ok_or_else(|| "--config requires a value".to_string())?;
                opts.config_path = Some(PathBuf::from(value));
            }
            "--fans" => {
                i += 1;
                let value = argv
                    .get(i)
                    .ok_or_else(|| "--fans requires a value".to_string())?;
                let mut keys = Vec::new();
                for name in value.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    let key = FanKey::from_name(name).ok_or_else(|| {
                        format!("unknown fan '{name}' in --fans (use cpu, rear, front, mem0, mem1)")
                    })?;
                    if !keys.contains(&key) {
                        keys.push(key);
                    }
                }
                if keys.is_empty() {
                    return Err("--fans needs at least one fan name".to_string());
                }
                opts.scan_fans = keys;
            }
            "--step" => {
                i += 1;
                let value = argv
                    .get(i)
                    .ok_or_else(|| "--step requires a value".to_string())?;
                let step = parse_u8_flexible(value)
                    .ok_or_else(|| format!("invalid --step '{value}' (decimal or 0x hex)"))?;
                if step == 0 {
                    return Err("--step must be at least 1".to_string());
                }
                opts.scan_step = step;
            }
            "--settle" => {
                i += 1;
                let value = argv
                    .get(i)
                    .ok_or_else(|| "--settle requires a value".to_string())?;
                let secs: f64 = value
                    .parse()
                    .map_err(|_| format!("invalid --settle '{value}'"))?;
                if !(0.5..=60.0).contains(&secs) {
                    return Err("--settle must be between 0.5 and 60 seconds".to_string());
                }
                opts.scan_settle = secs;
            }
            other if other.contains('=') && !other.starts_with('-') => {
                // manual FAN=PERCENT or FAN=0xRAW pairs
                let (name, value) = other.split_once('=').unwrap();
                let value = value.trim();
                let manual = if let Some(hex) = value.strip_prefix("0x").or(value.strip_prefix("0X")) {
                    // Raw PWM byte, e.g. front=0xFF.
                    let byte: u16 = u16::from_str_radix(hex, 16)
                        .map_err(|_| format!("invalid raw PWM byte '{value}' for fan '{name}'"))?;
                    if byte > 0xFF {
                        return Err(format!("raw PWM byte {byte} out of range (0x00-0xFF)"));
                    }
                    ManualValue::Raw(byte as u8)
                } else {
                    let pct: i32 = value
                        .parse()
                        .map_err(|_| format!("invalid duty '{value}' for fan '{name}'"))?;
                    ManualValue::Percent(validate_pct(pct)?)
                };
                let name = name.trim().to_ascii_lowercase();
                if name == "all" {
                    for channel in Channel::ALL {
                        set_duty(&mut opts.duties, channel, manual);
                    }
                } else {
                    let channel = Channel::from_name(&name).ok_or_else(|| {
                        format!("unknown fan '{name}' (use cpu, rear, front, mem or all)")
                    })?;
                    set_duty(&mut opts.duties, channel, manual);
                }
            }
            other => return Err(format!("unknown option '{other}' (try `z440fan help`)")),
        }
        i += 1;
    }

    // Command-specific sanity checks.
    match argv[0].as_str() {
        "manual" if opts.duties.is_empty() => {
            return Err(
                "manual needs at least one FAN=PERCENT argument, e.g. `z440fan manual cpu=40 rear=50`"
                    .into(),
            )
        }
        "status" | "monitor" | "auto" | "full" | "fan_scan" | "config" | "daemon"
            | "reload" if !opts.duties.is_empty() =>
        {
            return Err(format!("'{}' does not take FAN=PERCENT arguments", argv[0]))
        }
        _ => {}
    }

    Ok(opts)
}

fn validate_pct(pct: i32) -> Result<i32, String> {
    if (MIN_DUTY_PCT..=MAX_DUTY_PCT).contains(&pct) {
        Ok(pct)
    } else {
        Err(format!("duty {pct}% out of range ({MIN_DUTY_PCT}-{MAX_DUTY_PCT})"))
    }
}

fn set_duty(duties: &mut Vec<(Channel, ManualValue)>, channel: Channel, value: ManualValue) {
    match duties.iter_mut().find(|(c, _)| *c == channel) {
        Some(entry) => entry.1 = value,
        None => duties.push((channel, value)),
    }
}

// ---------------------------------------------------------------------------
// Preflight checks
// ---------------------------------------------------------------------------

fn require_root() -> Result<(), String> {
    // SAFETY: geteuid is always safe to call.
    let uid = unsafe { libc::geteuid() };
    if uid != 0 {
        return Err(
            "root privileges are required to access the fan controller ports — rerun with sudo"
                .into(),
        );
    }
    Ok(())
}

/// Reads the DMI product name and refuses to touch hardware on non-Z440
/// boards unless --force is given.
fn verify_model(force: bool) -> Result<String, String> {
    let model = std::fs::read_to_string("/sys/class/dmi/id/product_name")
        .unwrap_or_default()
        .trim()
        .to_string();

    if model.to_ascii_uppercase().contains("Z440") {
        return Ok(model);
    }

    if force {
        eprintln!(
            "warning: DMI product name {:?} does not identify an HP Z440; --force given, proceeding",
            model
        );
        Ok(model)
    } else {
        Err(format!(
            "DMI product name {:?} is not an HP Z440 — refusing to touch the EC. \
             If you are certain this is a Z440, pass --force.",
            model
        ))
    }
}

fn open_hardware(force: bool) -> Result<(Z440, String), String> {
    require_root()?;
    let model = verify_model(force)?;
    let hw = Z440::open().map_err(|e| format!("cannot access /dev/port: {e}"))?;
    Ok((hw, model))
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

fn cmd_status(opts: &Options) -> Result<(), String> {
    let (mut hw, model) = open_hardware(opts.force)?;
    let tel = hw
        .poll_all()
        .map_err(|e| format!("EC poll failed: {e}"))?;
    let sources = read_source_readings(&resolve_config_path(opts));

    if opts.json {
        print!("{}", render_json(&model, &tel, &sources));
    } else {
        print!("{}", render_status(&model, &tel, &sources));
    }
    Ok(())
}

fn cmd_monitor(opts: &Options) -> Result<(), String> {
    let (mut hw, model) = open_hardware(opts.force)?;
    install_signal_handlers();

    println!("monitoring (Ctrl-C to quit)...");
    while !STOP.load(Ordering::Relaxed) {
        match hw.poll_all() {
            Ok(tel) => {
                let sources = read_source_readings(&resolve_config_path(opts));
                // Clear screen and home the cursor, then redraw.
                print!("\x1b[2J\x1b[H");
                print!("{}", render_status(&model, &tel, &sources));
                let _ = std::io::Write::flush(&mut std::io::stdout());
            }
            Err(e) => {
                eprintln!("poll failed: {e}");
            }
        }
        sleep_slice(opts.interval);
    }
    println!();
    Ok(())
}

fn cmd_auto(opts: &Options) -> Result<(), String> {
    let (mut hw, _model) = open_hardware(opts.force)?;
    let tel = hw
        .poll_all()
        .map_err(|e| format!("EC poll failed: {e}"))?;

    if tel.is_bios_coupled() {
        println!(
            "fans are already under HP BIOS control (coupling mask 0x{:02X}).",
            tel.rear_couple_mask
        );
        return Ok(());
    }

    hw.restore_bios()
        .map_err(|e| format!("BIOS restore failed: {e}"))?;
    println!(
        "restored HP BIOS fan control (coupling 0x03, factory idle floors: cpu 0x{:02X} rear 0x{:02X} front 0x{:02X} mem 0x{:02X}).",
        hw.factory_pwm(Channel::Cpu),
        hw.factory_pwm(Channel::Rear),
        hw.factory_pwm(Channel::Front),
        hw.factory_pwm(Channel::Mem),
    );
    Ok(())
}

fn cmd_full(opts: &Options) -> Result<(), String> {
    let (mut hw, _model) = open_hardware(opts.force)?;
    hw.apply_all_duties(MAX_DUTY_PCT)
        .map_err(|e| format!("PWM write failed: {e}"))?;
    println!("all fans forced to 100%. Run `z440fan auto` to hand control back to the BIOS.");
    Ok(())
}

fn cmd_manual(opts: &Options) -> Result<(), String> {
    let (mut hw, _model) = open_hardware(opts.force)?;

    // Convert every duty to a raw PWM byte so percentages and raw writes go
    // through one atomic commit.
    let writes: Vec<(u8, u8)> = opts
        .duties
        .iter()
        .map(|&(channel, value)| {
            let byte = match value {
                ManualValue::Percent(pct) => {
                    let (min, max) = default_pwm_range(channel);
                    percent_to_pwm(pct, min, max)
                }
                ManualValue::Raw(byte) => byte,
            };
            (channel.pwm_reg(), byte)
        })
        .collect();
    hw.apply_pwm_bytes(&writes)
        .map_err(|e| format!("PWM write failed: {e}"))?;

    let parts: Vec<String> = opts
        .duties
        .iter()
        .map(|&(channel, value)| match value {
            ManualValue::Percent(pct) => format!("{}={pct}%", channel.name()),
            ManualValue::Raw(byte) => format!("{}=0x{byte:02X} (raw)", channel.name()),
        })
        .collect();
    println!("applied manual duties: {}", parts.join(", "));
    println!("BIOS fan control is released. Run `z440fan auto` to restore it.");
    Ok(())
}

// ---------------------------------------------------------------------------
// fan_scan — probe each fan and record its min/max RPM into the config file
// ---------------------------------------------------------------------------

/// Lowest tach reading (RPM) that counts as "the fan is turning".
const MIN_SPIN_RPM: u32 = 60;
/// CPU temperature (°C) that aborts a fan scan.
const SCAN_MAX_CPU_TEMP: i32 = 80;

fn resolve_config_path(opts: &Options) -> PathBuf {
    opts.config_path
        .clone()
        .unwrap_or_else(|| PathBuf::from(config::DEFAULT_CONFIG_PATH))
}

/// Prints the current config file. Does not touch hardware.
fn cmd_config(opts: &Options) -> Result<(), String> {
    let path = resolve_config_path(opts);
    let existed = path.exists();
    let config = Config::load(&path)?;
    print!("{}", config.to_text());
    if !existed {
        eprintln!("(no config file at {} — showing defaults)", path.display());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// reload — tell a running daemon to re-read its config file
// ---------------------------------------------------------------------------

/// Writes the daemon PID so `z440fan reload` can find it. Best-effort: a
/// failure here only disables the reload command, not fan control.
fn write_pid_file() {
    if let Err(e) = std::fs::write(PID_FILE, format!("{}\n", std::process::id())) {
        eprintln!("warning: cannot write PID file {PID_FILE}: {e}");
    }
}

fn remove_pid_file() {
    let _ = std::fs::remove_file(PID_FILE);
}

/// True when `pid` is a live process whose executable is named `z440fan`.
/// This guards `reload` against a stale PID file that the kernel reused.
fn is_z440fan_process(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .map(|s| s.trim() == "z440fan")
        .unwrap_or(false)
}

/// Signals the running daemon to re-read its config file (SIGUSR1).
///
/// The daemon also reloads on its own when the file changes, so this command
/// is only needed to force an immediate reload.
fn cmd_reload(_opts: &Options) -> Result<(), String> {
    // Signalling the root-owned daemon needs root.
    // SAFETY: geteuid is always safe to call.
    let uid = unsafe { libc::geteuid() };
    if uid != 0 {
        return Err(
            "root privileges are required to signal the daemon — rerun with sudo".into(),
        );
    }

    let pid_text = std::fs::read_to_string(PID_FILE).map_err(|e| {
        format!("cannot read PID file {PID_FILE}: {e} — is the daemon running?")
    })?;
    let pid: i32 = pid_text.trim().parse().map_err(|_| {
        format!("invalid PID '{}' in {PID_FILE}", pid_text.trim())
    })?;

    if !is_z440fan_process(pid) {
        return Err(format!(
            "PID {pid} in {PID_FILE} is not a running z440fan process — the PID file is stale"
        ));
    }

    // SAFETY: kill() with a validated pid and a signal number is safe.
    let rc = unsafe { libc::kill(pid, libc::SIGUSR1) };
    if rc != 0 {
        return Err(format!(
            "cannot send reload signal to PID {pid}: {}",
            std::io::Error::last_os_error()
        ));
    }
    println!("sent reload signal to z440fan daemon (PID {pid})");
    Ok(())
}

/// Last-modified time of a file, or None if it cannot be read.
fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

/// The PWM channel that drives a config fan.
fn fan_key_channel(key: FanKey) -> Channel {
    match key {
        FanKey::Cpu => Channel::Cpu,
        FanKey::Rear => Channel::Rear,
        FanKey::Front => Channel::Front,
        FanKey::Mem0 | FanKey::Mem1 => Channel::Mem,
    }
}

/// The tachometer reading for a config fan.
fn fan_key_rpm(tel: &Telemetry, key: FanKey) -> u32 {
    match key {
        FanKey::Cpu => tel.rpm_cpu,
        FanKey::Rear => tel.rpm_rear,
        FanKey::Front => tel.rpm_front,
        FanKey::Mem0 => tel.rpm_mem1,
        FanKey::Mem1 => tel.rpm_mem2,
    }
}

/// Sweeps one PWM channel from 0x00 to 0xFF and polls telemetry at each step.
///
/// Stops early if Ctrl-C is pressed. Aborts if the CPU gets too hot.
fn scan_channel(
    hw: &mut Z440,
    channel: Channel,
    step: u8,
    settle: Duration,
) -> Result<Vec<(u8, Telemetry)>, String> {
    let mut samples = Vec::new();
    let mut duty: u16 = 0;
    loop {
        if STOP.load(Ordering::Relaxed) {
            break;
        }
        let byte = duty as u8;
        hw.apply_pwm_bytes(&[(channel.pwm_reg(), byte)])
            .map_err(|e| format!("PWM write failed: {e}"))?;
        std::thread::sleep(settle);
        let tel = hw.poll_all().map_err(|e| format!("EC poll failed: {e}"))?;
        if tel.cpu_temp_c > SCAN_MAX_CPU_TEMP {
            return Err(format!(
                "CPU temperature {}°C is above the {}°C scan limit — aborting",
                tel.cpu_temp_c, SCAN_MAX_CPU_TEMP
            ));
        }
        println!(
            "  0x{byte:02X}  cpu={:>5}  rear={:>5}  front={:>5}  mem0={:>5}  mem1={:>5}",
            tel.rpm_cpu,
            tel.rpm_rear,
            tel.rpm_front,
            tel.rpm_mem1,
            tel.rpm_mem2
        );
        samples.push((byte, tel));
        if duty >= 255 {
            break;
        }
        let next = (duty + u16::from(step)).min(255);
        if next == duty {
            break;
        }
        duty = next;
    }
    Ok(samples)
}

/// Derives (min_rpm, max_rpm, min_pwm, max_pwm) for one fan from a sweep.
///
/// max_rpm is the top speed seen. min_rpm is the lowest speed the fan sustains
/// while turning, ignoring stall readings below [`MIN_SPIN_RPM`]. min_pwm is
/// the lowest PWM byte that still turns the fan; max_pwm is the byte that
/// reaches the top speed, capped at the safe maximum.
fn compute_range(samples: &[(u8, Telemetry)], key: FanKey) -> (u32, u32, u8, u8) {
    let rpms: Vec<u32> = samples
        .iter()
        .map(|(_, tel)| fan_key_rpm(tel, key))
        .collect();
    let max_rpm = rpms.iter().copied().max().unwrap_or(0);
    let min_rpm = rpms
        .iter()
        .copied()
        .filter(|r| *r >= MIN_SPIN_RPM)
        .min()
        .unwrap_or(0);
    let min_pwm = samples
        .iter()
        .filter(|(_, tel)| fan_key_rpm(tel, key) >= MIN_SPIN_RPM)
        .map(|(pwm, _)| *pwm)
        .min()
        .unwrap_or(0);
    let max_pwm = if max_rpm >= MIN_SPIN_RPM {
        samples
            .iter()
            .filter(|(_, tel)| fan_key_rpm(tel, key) == max_rpm)
            .map(|(pwm, _)| *pwm)
            .min()
            .unwrap_or(0)
            .min(MAX_SAFE_PWM)
    } else {
        0
    };
    (min_rpm, max_rpm, min_pwm, max_pwm)
}

fn cmd_fan_scan(opts: &Options) -> Result<(), String> {
    let config_path = resolve_config_path(opts);
    let mut config = Config::load(&config_path)?;

    let keys: Vec<FanKey> = if opts.scan_fans.is_empty() {
        FanKey::ALL.to_vec()
    } else {
        opts.scan_fans.clone()
    };

    let (mut hw, _model) = open_hardware(opts.force)?;
    install_signal_handlers();
    set_panic_restore_hook();

    let settle = Duration::from_secs_f64(opts.scan_settle);
    eprintln!(
        "fan_scan: sweeping PWM 0x00-0xFF in 0x{:02X} steps, settling {:.1}s per step",
        opts.scan_step, opts.scan_settle
    );
    eprintln!("Ctrl-C stops the scan. BIOS fan control is restored on exit.");

    // Group the selected fans by the PWM channel that drives them, then sweep
    // each channel once. mem0 and mem1 share the memory PWM channel.
    let scan_result = (|| -> Result<(), String> {
        for channel in [Channel::Cpu, Channel::Rear, Channel::Front, Channel::Mem] {
            let channel_keys: Vec<FanKey> = keys
                .iter()
                .copied()
                .filter(|k| fan_key_channel(*k) == channel)
                .collect();
            if channel_keys.is_empty() {
                continue;
            }

            println!(
                "scanning {} (PWM 0x{:02X})...",
                channel.name(),
                channel.pwm_reg()
            );
            let samples = scan_channel(&mut hw, channel, opts.scan_step, settle)?;

            for key in channel_keys {
                let (min_rpm, max_rpm, min_pwm, max_pwm) = compute_range(&samples, key);
                let mut settings = config.get(key);
                settings.min_rpm = min_rpm;
                settings.max_rpm = max_rpm;
                settings.min_pwm = min_pwm;
                settings.max_pwm = max_pwm;
                config.set(key, settings);
                println!(
                    "  fan_{}: min_rpm={min_rpm}, max_rpm={max_rpm}, min_pwm={min_pwm}, max_pwm={max_pwm}",
                    key.name()
                );
            }
        }
        Ok(())
    })();

    // Always hand control back to the BIOS, even after an error or Ctrl-C.
    eprintln!("restoring HP BIOS fan control...");
    let restore_result = hw
        .restore_bios()
        .map_err(|e| format!("BIOS restore failed: {e}"));

    // Save whatever was measured, so a partial scan is not lost.
    match config.save(&config_path) {
        Ok(()) => println!("config written to {}", config_path.display()),
        Err(e) => eprintln!("warning: could not save config {}: {e}", config_path.display()),
    }

    scan_result?;
    restore_result?;
    Ok(())
}

fn cmd_daemon(opts: &Options) -> Result<(), String> {
    let points = parse_curve_points(&opts.points_spec)?;

    let (mut hw, _model) = open_hardware(opts.force)?;
    install_signal_handlers();
    set_panic_restore_hook();
    write_pid_file();

    let mem_desc = match &opts.mem_mode {
        MemMode::Auto => "auto (BIOS floor)".to_string(),
        MemMode::Fixed(pct) => format!("fixed {pct}%"),
        MemMode::Follow => "follow CPU curve".to_string(),
        MemMode::FromConfig => "from config (mem0)".to_string(),
    };
    let src_emergency = opts.emergency_temp.unwrap_or(SOURCE_EMERGENCY_TEMP_C);
    eprintln!(
        "daemon: points [{}] | mem: {mem_desc} | poll {:.1}s | cpu emergency >= {EMERGENCY_TEMP_C}°C | source emergency >= {src_emergency}°C (release {}°C)",
        opts.points_spec, opts.interval, src_emergency - EMERGENCY_RELEASE_OFFSET_C
    );
    eprintln!("config: {} (reloads on change or `z440fan reload`)", resolve_config_path(opts).display());
    eprintln!("Ctrl-C or SIGTERM restores HP BIOS fan control on exit.");

    let loop_result = daemon_loop(&mut hw, &points, opts);

    remove_pid_file();

    // Always try to hand control back to the BIOS, even when the loop
    // aborted on an EC error.
    eprintln!("stopping: restoring HP BIOS fan control...");
    let restore_result = hw
        .restore_bios()
        .map_err(|e| format!("BIOS restore failed: {e}"));

    loop_result?;
    restore_result?;
    println!("done — fans are back under BIOS control.");
    Ok(())
}

/// Consecutive EC poll failures tolerated before the daemon gives up.
const MAX_CONSECUTIVE_POLL_ERRORS: u32 = 3;

/// The effective PWM span for one fan: its recorded span when `fan_scan` has
/// measured one, otherwise the channel default (safety floor to ceiling).
fn pwm_range_for(settings: &FanSettings, channel: Channel) -> (u8, u8) {
    // Clamp the recorded floor into the safe range. A stored 0 (or any value
    // below the safety floor) means "unknown", so use the safety floor. A
    // hand-edited value above the safe maximum is clamped down to it, so the
    // returned span is always valid (min <= max) and cannot panic downstream.
    let min = settings.min_pwm.clamp(MIN_SAFE_PWM, MAX_SAFE_PWM);
    // Use the recorded ceiling only when it is a valid byte strictly above the
    // floor. Otherwise fall back to the channel default, never below the floor.
    let max = if settings.max_pwm > min && settings.max_pwm <= MAX_SAFE_PWM {
        settings.max_pwm
    } else {
        channel.max_effective_pwm().max(min)
    };
    (min, max)
}

/// The raw PWM byte for one channel in a given config mode, or None to skip
/// the channel entirely.
///
/// `curve` follows the CPU curve, `bios` writes the factory idle floor (the
/// closest a daemon can get to BIOS control once the channels are unlinked),
/// `off` stops the fan, and `manual` leaves the channel to `z440fan manual`.
fn mode_target(
    mode: FanMode,
    curve_duty: i32,
    hw: &Z440,
    channel: Channel,
    min_pwm: u8,
    max_pwm: u8,
) -> Option<u8> {
    match mode {
        FanMode::Curve => Some(percent_to_pwm(curve_duty, min_pwm, max_pwm)),
        FanMode::Bios => Some(hw.factory_pwm(channel)),
        FanMode::Off => Some(0x00),
        FanMode::Manual => None,
    }
}

/// The raw PWM byte for the shared memory channel, or None to skip it.
///
/// An explicit `--mem` flag wins; otherwise the mode comes from `mem0` in the
/// config file (mem0 and mem1 share one PWM register).
fn mem_target(opts: &Options, config: &Config, hw: &Z440, curve_duty: i32) -> Option<u8> {
    // mem0 and mem1 share one PWM register, so they share one span.
    let mem_settings = config.get(FanKey::Mem0);
    let (min, max) = pwm_range_for(&mem_settings, Channel::Mem);
    match opts.mem_mode {
        MemMode::Fixed(pct) => Some(percent_to_pwm(pct, min, max)),
        MemMode::Follow => Some(percent_to_pwm(curve_duty, min, max)),
        MemMode::Auto => Some(if hw.has_factory_backup() {
            hw.factory_pwm(Channel::Mem)
        } else {
            percent_to_pwm(MEM_AUTO_FALLBACK_PCT, min, max)
        }),
        MemMode::FromConfig => {
            mode_target(mem_settings.mode, curve_duty, hw, Channel::Mem, min, max)
        }
    }
}

/// One curve-mode fan: its temperature source, the curve engine evaluating
/// it, and the emergency latch for that source.
struct CurveFan {
    key: FanKey,
    source: TempSource,
    /// Resolved sysfs files; None for the EC CPU sensor.
    resolved: Option<Resolved>,
    engine: CurveEngine,
    /// Temperature seen on the previous poll (°C; 0 = invalid).
    last_temp: i32,
    /// Duty applied on the previous poll, for change logging.
    prev_duty: i32,
    /// Duty computed on the current poll.
    duty: i32,
    /// Emergency latch for this fan's source (external sources only).
    emergency: bool,
}

/// Builds one curve engine per curve-mode fan, resolving each fan's temp
/// source. Called at startup and after every successful config reload.
fn build_curve_fans(
    config: &Config,
    points: &[CurvePoint],
) -> Result<Vec<CurveFan>, String> {
    let mut fans = Vec::new();
    for key in [FanKey::Cpu, FanKey::Rear, FanKey::Front, FanKey::Mem0] {
        let settings = config.get(key);
        if settings.mode != FanMode::Curve {
            continue;
        }
        let source = settings.temp_source.clone();
        let resolved = source
            .resolve()
            .map_err(|e| format!("temp source for fan '{}': {e}", key.name()))?;
        fans.push(CurveFan {
            key,
            source,
            resolved,
            engine: CurveEngine::new(points.to_vec()),
            last_temp: 0,
            prev_duty: -1,
            duty: 0,
            emergency: false,
        });
    }
    if fans.is_empty() {
        return Err(
            "no fan is in curve mode — nothing for the daemon to do".to_string(),
        );
    }
    Ok(fans)
}

fn daemon_loop(hw: &mut Z440, points: &[CurvePoint], opts: &Options) -> Result<(), String> {
    let config_path = resolve_config_path(opts);
    let mut config = Config::load(&config_path)?;
    let mut config_mtime = file_mtime(&config_path);

    let mut curve_fans = build_curve_fans(&config, points)?;
    for fan in &curve_fans {
        eprintln!("  fan {:<5} <- {}", fan.key.name(), fan.source.describe());
    }

    let src_emergency = opts.emergency_temp.unwrap_or(SOURCE_EMERGENCY_TEMP_C);
    let src_release = src_emergency - EMERGENCY_RELEASE_OFFSET_C;

    let mut cpu_emergency = false;
    let mut prev_any_emergency = false;
    let mut last_writes: Option<Vec<(u8, u8)>> = None;
    let mut poll_errors = 0u32;

    while !STOP.load(Ordering::Relaxed) {
        // Reload the config when the file changes or a reload signal arrives.
        if RELOAD.swap(false, Ordering::Relaxed) || file_mtime(&config_path) != config_mtime {
            match Config::load(&config_path) {
                Ok(loaded) => {
                    config = loaded;
                    config_mtime = file_mtime(&config_path);
                    match build_curve_fans(&config, points) {
                        Ok(fans) => {
                            curve_fans = fans;
                            eprintln!("[{}] config reloaded", timestamp());
                        }
                        Err(e) => {
                            eprintln!(
                                "[{}] config reloaded but curve fans could not be rebuilt, \
                                 keeping previous: {e}",
                                timestamp()
                            );
                        }
                    }
                }
                Err(e) => {
                    eprintln!(
                        "[{}] config reload failed, keeping previous config: {e}",
                        timestamp()
                    );
                }
            }
        }

        let tel = match hw.poll_all() {
            Ok(tel) => {
                poll_errors = 0;
                tel
            }
            Err(e) => {
                poll_errors += 1;
                eprintln!(
                    "[{}] EC poll failed ({poll_errors}/{}): {e}",
                    timestamp(),
                    MAX_CONSECUTIVE_POLL_ERRORS
                );
                if poll_errors >= MAX_CONSECUTIVE_POLL_ERRORS {
                    return Err(format!("EC poll failed {poll_errors} times in a row: {e}"));
                }
                sleep_slice(opts.interval);
                continue;
            }
        };

        // CPU emergency state machine (EC sensor): latch at 85 °C, release at
        // 81 °C. Always active, whatever sources the curve fans use.
        if tel.cpu_temp_c >= EMERGENCY_TEMP_C {
            cpu_emergency = true;
        }
        if cpu_emergency && tel.cpu_temp_c > 0 && tel.cpu_temp_c <= EMERGENCY_RELEASE_TEMP_C {
            cpu_emergency = false;
        }

        // Per-fan temperature, duty and source emergency latch. Each curve
        // fan has its own engine, so front and rear can follow different
        // sensors with independent hysteresis and failsafes.
        for fan in &mut curve_fans {
            let temp = match &fan.source {
                TempSource::Cpu => tel.cpu_temp_c,
                _ => fan
                    .resolved
                    .as_ref()
                    .map(|r| read_hottest(&r.files))
                    .unwrap_or(0),
            };
            fan.last_temp = temp;

            if !matches!(fan.source, TempSource::Cpu) {
                if temp >= src_emergency {
                    fan.emergency = true;
                }
                if fan.emergency && temp > 0 && temp <= src_release {
                    fan.emergency = false;
                }
            }

            fan.duty = fan.engine.evaluate(temp);
        }

        // Any emergency — CPU or per-source — forces every channel to 100%,
        // so a misconfigured `off` or `manual` fan cannot stall cooling.
        let any_emergency = cpu_emergency || curve_fans.iter().any(|f| f.emergency);
        if any_emergency != prev_any_emergency {
            eprintln!(
                "[{}] emergency {} — all fans to 100%",
                timestamp(),
                if any_emergency { "ON" } else { "released" }
            );
            prev_any_emergency = any_emergency;
        }

        let duty_for = |key: FanKey| curve_fans.iter().find(|f| f.key == key).map(|f| f.duty);

        let writes: Vec<(u8, u8)> = if any_emergency {
            Channel::ALL
                .iter()
                .map(|&c| {
                    let (min, max) = default_pwm_range(c);
                    (c.pwm_reg(), percent_to_pwm(MAX_DUTY_PCT, min, max))
                })
                .collect()
        } else {
            let mut writes = Vec::with_capacity(Channel::ALL.len());
            for (key, channel) in [
                (FanKey::Cpu, Channel::Cpu),
                (FanKey::Rear, Channel::Rear),
                (FanKey::Front, Channel::Front),
            ] {
                let duty = duty_for(key).unwrap_or(MIN_DUTY_PCT);
                let settings = config.get(key);
                let (min, max) = pwm_range_for(&settings, channel);
                if let Some(byte) = mode_target(settings.mode, duty, hw, channel, min, max) {
                    writes.push((channel.pwm_reg(), byte));
                }
            }
            // `--mem follow` tracks mem0's curve when mem0 has one, otherwise
            // the cpu fan's curve.
            let mem_duty = match opts.mem_mode {
                MemMode::Follow => duty_for(FanKey::Mem0)
                    .or_else(|| duty_for(FanKey::Cpu))
                    .unwrap_or(DEFAULT_FALLBACK_DUTY),
                _ => duty_for(FanKey::Mem0).unwrap_or(MIN_DUTY_PCT),
            };
            if let Some(byte) = mem_target(opts, &config, hw, mem_duty) {
                writes.push((Channel::Mem.pwm_reg(), byte));
            }
            writes
        };

        // Re-apply when the writes changed, or when the EC re-coupled the fans
        // back to BIOS control (e.g. after sleep/hibernate resets).
        let changed = last_writes != Some(writes.clone());
        let recoupled = tel.is_bios_coupled();
        if changed || recoupled {
            hw.apply_pwm_bytes(&writes)
                .map_err(|e| format!("PWM write failed: {e}"))?;
            if changed {
                for fan in &mut curve_fans {
                    if fan.duty != fan.prev_duty {
                        eprintln!(
                            "[{}] {}: {}°C -> {}%{}",
                            timestamp(),
                            fan.key.name(),
                            fan.last_temp,
                            fan.duty,
                            if fan.emergency { " (emergency)" } else { "" },
                        );
                        fan.prev_duty = fan.duty;
                    }
                }
            }
            last_writes = Some(writes);
        }

        sleep_slice(opts.interval);
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Output rendering
// ---------------------------------------------------------------------------

/// One configured external temp source and its live reading, for status.
struct SourceReading {
    fan: &'static str,
    spec: String,
    temp_c: i32,
    error: Option<String>,
}

/// Reads every non-cpu temp source from the config file and reports its live
/// temperature. Used by `status` and `monitor` so the sensor wiring can be
/// verified without running the daemon.
fn read_source_readings(config_path: &Path) -> Vec<SourceReading> {
    let config = match Config::load(config_path) {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for key in FanKey::ALL {
        let settings = config.get(key);
        if matches!(settings.temp_source, TempSource::Cpu) {
            continue;
        }
        let spec = settings.temp_source.as_str();
        match settings.temp_source.resolve() {
            Ok(Some(resolved)) => out.push(SourceReading {
                fan: key.name(),
                spec,
                temp_c: read_hottest(&resolved.files),
                error: None,
            }),
            Ok(None) => {}
            Err(e) => out.push(SourceReading {
                fan: key.name(),
                spec,
                temp_c: 0,
                error: Some(e),
            }),
        }
    }
    out
}

fn render_status(model: &str, tel: &Telemetry, sources: &[SourceReading]) -> String {
    let mut out = String::new();
    let mode = if tel.is_bios_coupled() {
        format!("BIOS auto (coupling mask 0x{:02X})", tel.rear_couple_mask)
    } else {
        format!("software control (coupling mask 0x{:02X})", tel.rear_couple_mask)
    };

    let _ = writeln!(out, "HP Z440 Fan Control — status");
    let _ = writeln!(out, "  board:    {model}");
    let _ = writeln!(out, "  control:  {mode}");
    let _ = writeln!(out, "  CPU temp: {} °C", fmt_temp(tel.cpu_temp_c));
    let _ = writeln!(
        out,
        "  ambient:  {} °C",
        fmt_temp(tel.ambient_temp_c)
    );
    if !sources.is_empty() {
        let _ = writeln!(out, "  temp sources:");
        for s in sources {
            match &s.error {
                None => {
                    let _ = writeln!(
                        out,
                        "    {:<6} <- {:<28} {} °C",
                        s.fan,
                        s.spec,
                        fmt_temp(s.temp_c)
                    );
                }
                Some(e) => {
                    let _ = writeln!(out, "    {:<6} <- {:<28} ERROR: {e}", s.fan, s.spec);
                }
            }
        }
    }
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "  {:<7} {:>6} {:>9} {:>6}",
        "fan", "rpm", "pwm", "duty"
    );

    let rows = [
        ("cpu", tel.rpm_cpu, tel.pwm_byte(Channel::Cpu), Channel::Cpu),
        ("rear", tel.rpm_rear, tel.pwm_byte(Channel::Rear), Channel::Rear),
        ("front", tel.rpm_front, tel.pwm_byte(Channel::Front), Channel::Front),
        ("mem 1", tel.rpm_mem1, tel.pwm_byte(Channel::Mem), Channel::Mem),
        ("mem 2", tel.rpm_mem2, tel.pwm_byte(Channel::Mem), Channel::Mem),
    ];
    for (name, rpm, pwm, channel) in rows {
        let (min, max) = default_pwm_range(channel);
        let duty = pwm_to_percent(pwm, min, max);
        let rpm_s = if rpm == 0 { "—" } else { &rpm.to_string() };
        let pwm_s = if pwm == hardware::INVALID_BUS_READ {
            "0xFF".to_string()
        } else {
            format!("0x{pwm:02X}")
        };
        let duty_s = if duty == 0 { "—".to_string() } else { format!("{duty}%") };
        let _ = writeln!(out, "  {name:<7} {rpm_s:>6} {pwm_s:>9} {duty_s:>6}");
    }
    out
}

fn render_json(model: &str, tel: &Telemetry, sources: &[SourceReading]) -> String {
    let fan = |name: &str, rpm: u32, channel: Channel| {
        let pwm = tel.pwm_byte(channel);
        let (min, max) = default_pwm_range(channel);
        format!(
            "    \"{name}\": {{\"rpm\": {rpm}, \"pwm_byte\": {pwm}, \"duty_pct\": {}}}",
            pwm_to_percent(pwm, min, max)
        )
    };

    let mut sources_json = String::from("  \"temp_sources\": {}");
    if !sources.is_empty() {
        let mut body = String::new();
        for (i, s) in sources.iter().enumerate() {
            let comma = if i + 1 < sources.len() { "," } else { "" };
            match &s.error {
                None => {
                    let _ = writeln!(
                        body,
                        "    \"{}\": {{\"spec\": \"{}\", \"temp_c\": {}}}{}",
                        s.fan,
                        json_escape(&s.spec),
                        s.temp_c,
                        comma
                    );
                }
                Some(e) => {
                    let _ = writeln!(
                        body,
                        "    \"{}\": {{\"spec\": \"{}\", \"temp_c\": 0, \"error\": \"{}\"}}{}",
                        s.fan,
                        json_escape(&s.spec),
                        json_escape(e),
                        comma
                    );
                }
            }
        }
        sources_json = format!("  \"temp_sources\": {{\n{}}}", body.trim_end_matches('\n'));
    }

    format!(
        concat!(
            "{{\n",
            "  \"model\": \"{}\",\n",
            "  \"bios_coupled\": {},\n",
            "  \"cpu_temp_c\": {},\n",
            "  \"ambient_temp_c\": {},\n",
            "  \"rear_couple_mask\": \"0x{:02X}\",\n",
            "  \"fans\": {{\n",
            "{},\n",
            "{},\n",
            "{},\n",
            "{},\n",
            "{}\n",
            "  }},\n",
            "{},\n",
            "}}\n"
        ),
        json_escape(model),
        tel.is_bios_coupled(),
        tel.cpu_temp_c,
        tel.ambient_temp_c,
        tel.rear_couple_mask,
        fan("cpu", tel.rpm_cpu, Channel::Cpu),
        fan("rear", tel.rpm_rear, Channel::Rear),
        fan("front", tel.rpm_front, Channel::Front),
        fan("mem1", tel.rpm_mem1, Channel::Mem),
        fan("mem2", tel.rpm_mem2, Channel::Mem),
        sources_json,
    )
}

fn fmt_temp(temp_c: i32) -> String {
    if temp_c <= 0 {
        "invalid".to_string()
    } else {
        temp_c.to_string()
    }
}

fn json_escape(input: &str) -> String {
    let mut out = String::new();
    for c in input.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Signals, panic hook, sleeping
// ---------------------------------------------------------------------------

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

extern "C" fn on_reload_signal(_sig: libc::c_int) {
    RELOAD.store(true, Ordering::Relaxed);
}

fn install_signal_handlers() {
    // SAFETY: installing handlers for SIGINT/SIGTERM/SIGHUP/SIGUSR1 with a
    // simple flag-setting handler is async-signal-safe.
    unsafe {
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::signal(sig, on_signal as *const () as usize);
        }
        // SIGUSR1 asks the daemon to re-read its config file.
        libc::signal(libc::SIGUSR1, on_reload_signal as *const () as usize);
    }
}

/// Best-effort BIOS restore if the process panics, so fans do not stay
/// pinned at the last commanded speed.
fn set_panic_restore_hook() {
    std::panic::set_hook(Box::new(|info| {
        eprintln!("z440fan panicked: {info}");
        eprintln!("attempting best-effort BIOS fan restore...");
        remove_pid_file();
        if let Ok(mut hw) = Z440::open() {
            let _ = hw.restore_bios();
        }
    }));
}

/// Sleeps for `total` seconds in short slices so signals are noticed quickly.
fn sleep_slice(total_secs: f64) {
    let step = Duration::from_millis(200);
    let mut left = Duration::from_secs_f64(total_secs.max(0.0));
    while left > Duration::ZERO && !STOP.load(Ordering::Relaxed) {
        let slice = step.min(left);
        std::thread::sleep(slice);
        left -= slice;
    }
}

fn timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as _)
        .unwrap_or(0);
    // SAFETY: localtime_r with a valid pointer and zeroed tm struct.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&secs, &mut tm).is_null() {
            return String::new();
        }
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    }
}

// ---------------------------------------------------------------------------
// Help
// ---------------------------------------------------------------------------

fn print_help() {
    println!(
        "\
z440fan {} — HP Z440 fan control for Linux

Usage:
  z440fan status  [--json] [--force]         show temps, RPMs and PWM duties
  z440fan monitor [-i SECS] [--force]        live telemetry display (Ctrl-C quits)
  z440fan auto    [--force]                  hand fans back to HP BIOS control
  z440fan full    [--force]                  force all fans to 100% (panic mode)
  z440fan manual  FAN=PERCENT [...] [--force]
                                             fixed duties, e.g.:
                                             z440fan manual cpu=40 rear=50 front=50 mem=30
  z440fan daemon  [OPTIONS] [--force]        temperature-driven fan daemon
  z440fan fan_scan [OPTIONS] [--force]       probe each fan, write min/max RPM to config
  z440fan config  [--config PATH]            show the fan control config file
  z440fan reload                             tell the daemon to re-read its config
  z440fan help | version

Daemon options:
  --points SPEC       curve as TEMP:DUTY pairs, e.g. 38:15,55:32,70:62,82:100
                      (default: {DEFAULT_CURVE})
  --emergency-temp N  emergency threshold (°C) for external temp sources
                      (default: {SOURCE_EMERGENCY_TEMP_C}); fans go to 100% at
                      N and release at N-{EMERGENCY_RELEASE_OFFSET_C}
  --mem auto          memory fans follow the BIOS idle floor (default)
  --mem fixed N       memory fans at fixed duty N% (5-100)
  --mem follow        memory fans follow the cpu fan's curve
  -i, --interval S    poll interval in seconds (default: 2)

fan_scan options:
  --config PATH       config file (default: {DEFAULT_CONFIG_PATH})
  --fans LIST         comma-separated fans to scan (default: all)
  --step HEX          PWM sweep step, decimal or 0x hex (default: 0x10)
  --settle SECS       seconds to settle at each step (default: 2.5)

Config file format (one line per fan):
  fan_<name>:<mode>,<min_rpm>,<max_rpm>[,<min_pwm>,<max_pwm>][,<temp_source>]
  name: cpu, rear, front, mem0, mem1
  mode: curve (follow the curve) | bios (idle floor) | manual (z440fan manual) | off (stop)
  min_pwm/max_pwm: real PWM span recorded by fan_scan (optional)
  temp_source (curve fans, optional — default cpu):
      cpu                    the EC CPU sensor
      gpu                    hottest amdgpu junction across all cards
      gpu:0000:04:00.0       amdgpu card at that PCI address, junction sensor
      gpu:0000:04:00.0:mem   ... with an explicit label (edge, junction, mem)
      sysfs:PATH             any hwmon tempN_input file
  The daemon reads this file and reloads it when it changes.
  `z440fan reload` forces an immediate reload of a running daemon.

Fans: cpu, rear, front, mem (mem1/mem2 alias mem), all

Safety:
  * CPU >= {EMERGENCY_TEMP_C}°C forces 100% until <= {EMERGENCY_RELEASE_TEMP_C}°C (curve mode)
  * an external source >= {SOURCE_EMERGENCY_TEMP_C}°C (or --emergency-temp) does the same
  * 3 invalid reads floor that fan's curve at 60% (sensor-fault failsafe)
  * daemon/manual/full release BIOS control; `z440fan auto` restores it
  * the daemon restores BIOS control on Ctrl-C/SIGTERM and on panic
  * fan_scan aborts if CPU > {SCAN_MAX_CPU_TEMP}°C and restores BIOS control on exit

Requires: root, /dev/port, an HP Z440 (use --force to override the DMI check).
",
        env!("CARGO_PKG_VERSION")
    );
}