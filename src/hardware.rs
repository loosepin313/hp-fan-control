//! Low-level driver for the HP Z440's Nuvoton NPCD379H Super I/O hardware monitor.
//!
//! The EC exposes a 16-page window of x86 I/O ports at `0x0800..=0x08FE` with the
//! page selector at `0x08FF`. On Linux those ports are reachable through
//! `/dev/port` (root required, no kernel driver).
//!
//! The register map, write sequences and safety limits are ported 1:1 from
//! mihaisg/HP-Z440-Fan-Control (`Source/Hardware/Z440Hardware.cs`,
//! `Source/Helpers/Variables.cs`).

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

// ---------------------------------------------------------------------------
// Register map (offsets from HWM_BASE)
// ---------------------------------------------------------------------------

/// Base I/O port for the NPCD379H hardware monitor window (0x0800-0x08FE).
pub const HWM_BASE: u16 = 0x0800;
/// Page selector I/O port for the NPCD379H HWM window.
pub const HWM_PAGE_PORT: u16 = 0x08FF;

// Page 0 — thermal sensors and tachometers (read-only)
/// Page 0, 0x04: host write control. Clear bit 0 to unlock Page 1 writes,
/// set bit 0 to commit and relock.
pub const REG_HOST_WRITE_CTRL: u8 = 0x04;
/// CPU thermal sensor (°C).
pub const REG_TEMP_CPU: u8 = 0x50;
/// Ambient intake thermal sensor (°C).
pub const REG_TEMP_AMBIENT: u8 = 0x54;
/// Memory fan 1 tachometer, 16-bit LE (high byte at +1).
pub const REG_TACH_MEM1: u8 = 0x64;
/// Memory fan 2 tachometer, 16-bit LE (high byte at +1).
pub const REG_TACH_MEM2: u8 = 0x66;
/// Rear exhaust fan tachometer, 16-bit LE (high byte at +1).
pub const REG_TACH_REAR: u8 = 0x6A;
/// Front PCIe fan tachometer, 16-bit LE (high byte at +1).
pub const REG_TACH_FRONT: u8 = 0x6E;
/// CPU cooler fan tachometer, 16-bit LE (high byte at +1).
pub const REG_TACH_CPU: u8 = 0x72;

// Page 1 — PWM outputs and coupling mask (writable)
/// Independent CPU cooler PWM register.
pub const REG_PWM_CPU: u8 = 0x98;
/// Shared Memory fan 1 & 2 PWM register.
pub const REG_PWM_MEM: u8 = 0x9A;
/// Rear exhaust fan PWM register.
pub const REG_PWM_REAR: u8 = 0x9C;
/// Front PCIe fan PWM register.
pub const REG_PWM_FRONT: u8 = 0x9D;
/// Rear cross-channel coupling mask. Bits 0 & 1 link CPU/Front into Rear.
pub const REG_REAR_COUPLE_MASK: u8 = 0xA9;

/// Factory HP BIOS coupling enabled (default boot state).
pub const COUPLE_BIOS: u8 = 0x03;
/// All four PWM channels unlinked for independent software control.
pub const COUPLE_UNLINKED: u8 = 0x00;

// ---------------------------------------------------------------------------
// Safety limits
// ---------------------------------------------------------------------------

/// Absolute hardware safety floor for a PWM byte.
pub const MIN_SAFE_PWM: u8 = 0x14;
/// Maximum allowed PWM byte (0xFF is reserved as the invalid bus sentinel).
pub const MAX_SAFE_PWM: u8 = 0xFE;
/// Floating/unresponsive Super I/O bus readback sentinel.
pub const INVALID_BUS_READ: u8 = 0xFF;
/// Minimum UI duty percentage.
pub const MIN_DUTY_PCT: i32 = 5;
/// Maximum UI duty percentage.
pub const MAX_DUTY_PCT: i32 = 100;

/// CPU temperature (°C) that triggers the automatic 100% emergency override.
pub const EMERGENCY_TEMP_C: i32 = 85;
/// CPU temperature (°C) at or below which the emergency override releases.
pub const EMERGENCY_RELEASE_TEMP_C: i32 = 81;
/// Consecutive invalid (0 °C) CPU reads before the failsafe duty engages.
pub const MAX_INVALID_TEMP_STREAK: u32 = 3;
/// Minimum failsafe duty (%) during persistent CPU sensor faults.
pub const SENSOR_FAULT_FALLBACK_DUTY: i32 = 60;

// Fallback factory BIOS idle PWM bytes if live boot values were not captured.
pub const FACTORY_CPU: u8 = 0x25;
pub const FACTORY_REAR: u8 = 0x23;
pub const FACTORY_FRONT: u8 = 0x25;
pub const FACTORY_MEM: u8 = 0x2C;

const MAX_VALID_RPM: u32 = 12_000;
const MIN_VALID_TEMP_C: u8 = 1;
const MAX_VALID_TEMP_C: u8 = 125;
const HOST_WRITE_UNLOCK_MASK: u8 = 0xFE;
const HOST_WRITE_COMMIT_MASK: u8 = 0x01;

// ---------------------------------------------------------------------------
// Channels
// ---------------------------------------------------------------------------

/// The four software-controllable fan channels of the Z440.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Channel {
    Cpu,
    Rear,
    Front,
    Mem,
}

impl Channel {
    pub const ALL: [Channel; 4] = [Channel::Cpu, Channel::Rear, Channel::Front, Channel::Mem];

    /// Page 1 PWM register offset for this channel.
    pub fn pwm_reg(self) -> u8 {
        match self {
            Channel::Cpu => REG_PWM_CPU,
            Channel::Rear => REG_PWM_REAR,
            Channel::Front => REG_PWM_FRONT,
            Channel::Mem => REG_PWM_MEM,
        }
    }

    /// Measured effective 100% PWM byte ceiling for this channel.
    ///
    /// This is the fallback top of the duty range when a fan has no recorded
    /// PWM span. `0xFE` is the highest byte the EC accepts (`0xFF` is the
    /// invalid-bus sentinel), and a ceiling sweep confirmed the chassis fans
    /// keep gaining RPM all the way up to it.
    pub fn max_effective_pwm(self) -> u8 {
        match self {
            Channel::Cpu | Channel::Rear | Channel::Front => 0xFE,
            Channel::Mem => 0xCC,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Channel::Cpu => "cpu",
            Channel::Rear => "rear",
            Channel::Front => "front",
            Channel::Mem => "mem",
        }
    }

    /// Parses a fan name. `mem1`/`mem2` are aliases of the shared `mem` channel.
    pub fn from_name(name: &str) -> Option<Channel> {
        match name.trim().to_ascii_lowercase().as_str() {
            "cpu" => Some(Channel::Cpu),
            "rear" | "exhaust" | "system" => Some(Channel::Rear),
            "front" | "pcie" => Some(Channel::Front),
            "mem" | "mem1" | "mem2" | "memory" => Some(Channel::Mem),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Duty percentage <-> PWM byte scaling
// ---------------------------------------------------------------------------

/// Converts a duty percentage (5-100%) to a hardware PWM byte.
///
/// Scales linearly from `min_pwm` (5%) up to `max_pwm` (100%). Callers pass
/// the fan's recorded span, or [`default_pwm_range`] when it has none.
pub fn percent_to_pwm(percent: i32, min_pwm: u8, max_pwm: u8) -> u8 {
    let pct = percent.clamp(MIN_DUTY_PCT, MAX_DUTY_PCT);
    let ratio = (pct - MIN_DUTY_PCT) as f64 / (MAX_DUTY_PCT - MIN_DUTY_PCT) as f64;
    let raw = min_pwm as f64 + ratio * (max_pwm as f64 - min_pwm as f64);
    (raw.round() as i32).clamp(min_pwm as i32, max_pwm as i32) as u8
}

/// The default PWM span for a channel: the safety floor up to the channel's
/// measured 100% ceiling. Used when a fan has no recorded PWM span.
pub fn default_pwm_range(channel: Channel) -> (u8, u8) {
    (MIN_SAFE_PWM, channel.max_effective_pwm())
}

/// Converts a raw PWM register byte back to its effective duty percentage,
/// using the same `[min_pwm, max_pwm]` span as [`percent_to_pwm`].
pub fn pwm_to_percent(raw: u8, min_pwm: u8, max_pwm: u8) -> i32 {
    if raw == 0 || raw == INVALID_BUS_READ {
        return 0;
    }
    if raw <= min_pwm {
        let low = (raw as f64 / min_pwm as f64) * MIN_DUTY_PCT as f64;
        return (low.round() as i32).clamp(0, MIN_DUTY_PCT);
    }
    if raw >= max_pwm {
        return MAX_DUTY_PCT;
    }
    let ratio = (raw - min_pwm) as f64 / (max_pwm - min_pwm) as f64;
    let pct = MIN_DUTY_PCT as f64 + ratio * (MAX_DUTY_PCT - MIN_DUTY_PCT) as f64;
    (pct.round() as i32).clamp(MIN_DUTY_PCT, MAX_DUTY_PCT)
}

fn clamp_pwm_byte(duty: u8) -> u8 {
    duty.clamp(MIN_SAFE_PWM, MAX_SAFE_PWM)
}

fn sanitize_factory_pwm(value: u8, fallback: u8) -> u8 {
    let candidate = if (MIN_SAFE_PWM..=MAX_SAFE_PWM).contains(&value) {
        value
    } else {
        fallback
    };
    clamp_pwm_byte(candidate)
}

fn sanitize_temp(raw: u8) -> i32 {
    if (MIN_VALID_TEMP_C..=MAX_VALID_TEMP_C).contains(&raw) {
        raw as i32
    } else {
        0
    }
}

/// True when a Page 1 coupling mask byte has HP BIOS coupling (bits 0x03) active.
pub fn is_bios_coupled_mask(mask: u8) -> bool {
    mask != INVALID_BUS_READ && (mask & COUPLE_BIOS) == COUPLE_BIOS
}

// ---------------------------------------------------------------------------
// Telemetry snapshot
// ---------------------------------------------------------------------------

/// One atomic poll of temperatures, tachometers, PWM registers and coupling.
#[derive(Clone, Copy, Debug, Default)]
pub struct Telemetry {
    /// CPU temperature in °C; 0 means the read was invalid.
    pub cpu_temp_c: i32,
    /// Ambient intake temperature in °C; 0 means the read was invalid.
    pub ambient_temp_c: i32,
    pub rpm_mem1: u32,
    pub rpm_mem2: u32,
    pub rpm_rear: u32,
    pub rpm_front: u32,
    pub rpm_cpu: u32,
    pub pwm_cpu: u8,
    pub pwm_mem: u8,
    pub pwm_rear: u8,
    pub pwm_front: u8,
    pub rear_couple_mask: u8,
}

impl Telemetry {
    /// True while HP BIOS still owns fan control (coupling mask 0x03 active).
    pub fn is_bios_coupled(&self) -> bool {
        is_bios_coupled_mask(self.rear_couple_mask)
    }

    pub fn pwm_byte(&self, channel: Channel) -> u8 {
        match channel {
            Channel::Cpu => self.pwm_cpu,
            Channel::Rear => self.pwm_rear,
            Channel::Front => self.pwm_front,
            Channel::Mem => self.pwm_mem,
        }
    }
}

// ---------------------------------------------------------------------------
// Cross-process EC transaction lock
// ---------------------------------------------------------------------------

/// Serializes EC transactions across processes with an flock on a lock file.
///
/// Every poll/write is a short critical section (page select + register
/// access), so readers and writers can safely coexist — e.g. `monitor` can
/// run while the daemon is active.
pub struct EcLock {
    file: File,
}

impl EcLock {
    fn lock_path() -> PathBuf {
        let dir = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        dir.join(".z440fan-ec.lock")
    }

    pub fn acquire() -> io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(Self::lock_path())
            .map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("cannot open EC lock file {}: {e}", Self::lock_path().display()),
                )
            })?;
        for attempt in 0..100 {
            // SAFETY: flock on a valid fd we own; LOCK_UN is implicit on close.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(Self { file });
            }
            if attempt == 99 {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "EC transaction lock busy — another z440fan process is mid-transaction",
                ));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        unreachable!()
    }
}

impl Drop for EcLock {
    fn drop(&mut self) {
        // SAFETY: unlocking an fd we own; failure is harmless (close unlocks too).
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

// ---------------------------------------------------------------------------
// /dev/port I/O
// ---------------------------------------------------------------------------

/// Byte access to x86 I/O ports through `/dev/port`.
///
/// Uses `pread`/`pwrite` with an explicit offset so concurrent processes
/// never race on the device file position.
pub struct PortIo {
    file: File,
}

impl PortIo {
    pub fn open() -> io::Result<Self> {
        let path = Path::new("/dev/port");
        if !path.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "/dev/port not found — the kernel appears to lack CONFIG_DEVPORT",
            ));
        }
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Ok(Self { file })
    }

    pub fn read8(&self, port: u16) -> io::Result<u8> {
        let mut buf = [0u8; 1];
        // SAFETY: single-byte pread from a valid fd at a port offset.
        let n = unsafe {
            libc::pread(
                self.file.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                1,
                port as libc::off_t,
            )
        };
        if n != 1 {
            return Err(io::Error::last_os_error());
        }
        Ok(buf[0])
    }

    pub fn write8(&self, port: u16, value: u8) -> io::Result<()> {
        let buf = [value];
        // SAFETY: single-byte pwrite to a valid fd at a port offset.
        let n = unsafe {
            libc::pwrite(
                self.file.as_raw_fd(),
                buf.as_ptr().cast(),
                1,
                port as libc::off_t,
            )
        };
        if n != 1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Z440 driver
// ---------------------------------------------------------------------------

/// Thread/process-safe driver bridge for the HP Z440 NPCD379H hardware monitor.
pub struct Z440 {
    io: PortIo,
    factory_cpu: u8,
    factory_rear: u8,
    factory_front: u8,
    factory_mem: u8,
    has_factory_backup: bool,
}

impl Z440 {
    pub fn open() -> io::Result<Self> {
        Ok(Self {
            io: PortIo::open()?,
            factory_cpu: FACTORY_CPU,
            factory_rear: FACTORY_REAR,
            factory_front: FACTORY_FRONT,
            factory_mem: FACTORY_MEM,
            has_factory_backup: false,
        })
    }

    /// Captured factory BIOS idle PWM floor for a channel (fallback defaults
    /// until the first valid BIOS-coupled poll).
    pub fn factory_pwm(&self, channel: Channel) -> u8 {
        match channel {
            Channel::Cpu => self.factory_cpu,
            Channel::Rear => self.factory_rear,
            Channel::Front => self.factory_front,
            Channel::Mem => self.factory_mem,
        }
    }

    /// True once live BIOS idle floors have been snapshotted from hardware.
    pub fn has_factory_backup(&self) -> bool {
        self.has_factory_backup
    }

    fn port(offset: u8) -> u16 {
        HWM_BASE + u16::from(offset)
    }

    fn select_page(&mut self, page: u8) -> io::Result<()> {
        self.io.write8(HWM_PAGE_PORT, page & 0x0F)
    }

    /// Reads one byte from the currently selected page, retrying once on
    /// 0xFF bus turnaround glitches.
    fn read_current_page_byte(&mut self, offset: u8) -> io::Result<u8> {
        let port = Self::port(offset);
        let mut value = self.io.read8(port)?;
        if value == INVALID_BUS_READ {
            value = self.io.read8(port)?;
        }
        Ok(value)
    }

    fn raw_read(&mut self, page: u8, offset: u8) -> io::Result<u8> {
        self.select_page(page)?;
        self.read_current_page_byte(offset)
    }

    /// Reads a 16-bit little-endian tachometer pair from the active Page 0
    /// window, guarding against high-byte rollover spikes.
    fn read_word_rpm(&mut self, lo_offset: u8) -> io::Result<u32> {
        let hi_offset = lo_offset + 1;
        let hi1 = self.read_current_page_byte(hi_offset)?;
        let mut lo = self.read_current_page_byte(lo_offset)?;
        let hi2 = self.read_current_page_byte(hi_offset)?;

        // If the high byte rolled over mid-read, re-latch the low byte.
        if hi1 != hi2 {
            lo = self.read_current_page_byte(lo_offset)?;
        }

        let rpm = u32::from(lo) | (u32::from(hi2) << 8);
        Ok(if rpm == 0 || rpm >= 0xFFFF || rpm > MAX_VALID_RPM {
            0
        } else {
            rpm
        })
    }

    /// Executes Page 1 writes inside a guaranteed host-write unlock/commit
    /// bracket (Page 0 register 0x04, bit 0).
    fn host_write_commit<F>(&mut self, writes: F) -> io::Result<()>
    where
        F: FnOnce(&mut Self) -> io::Result<()>,
    {
        self.select_page(0)?;
        let ctrl = self.read_current_page_byte(REG_HOST_WRITE_CTRL)?;
        if ctrl == INVALID_BUS_READ {
            return Err(io::Error::other(
                "NPCD379H Host Write Control register (0x04) returned 0xFF; \
                 aborting Page 1 write",
            ));
        }

        // Clear bit 0 to unlock Page 1 host writes.
        self.io.write8(Self::port(REG_HOST_WRITE_CTRL), ctrl & HOST_WRITE_UNLOCK_MASK)?;

        let result = (|| {
            self.select_page(1)?;
            writes(self)
        })();

        // Always restore Page 0 and set bit 0 to commit writes and relock.
        let _ = self.select_page(0);
        self.io
            .write8(Self::port(REG_HOST_WRITE_CTRL), ctrl | HOST_WRITE_COMMIT_MASK)?;

        result
    }

    /// Snapshots live HP BIOS PWM idle floors on the first valid
    /// BIOS-coupled telemetry read.
    fn capture_factory_defaults(&mut self, tel: &Telemetry) {
        if self.has_factory_backup || !tel.is_bios_coupled() {
            return;
        }
        let valid = |v: u8| (MIN_SAFE_PWM..=MAX_SAFE_PWM).contains(&v);
        if !(valid(tel.pwm_cpu) || valid(tel.pwm_rear)) {
            return;
        }
        self.factory_cpu = sanitize_factory_pwm(tel.pwm_cpu, FACTORY_CPU);
        self.factory_rear = sanitize_factory_pwm(tel.pwm_rear, FACTORY_REAR);
        self.factory_front = sanitize_factory_pwm(tel.pwm_front, FACTORY_FRONT);
        self.factory_mem = sanitize_factory_pwm(tel.pwm_mem, FACTORY_MEM);
        self.has_factory_backup = true;
    }

    /// Polls temperatures, five fan tachometers, four PWM registers and the
    /// Rear coupling mask in one atomic transaction.
    pub fn poll_all(&mut self) -> io::Result<Telemetry> {
        let _lock = EcLock::acquire()?;

        self.select_page(0)?;
        let cpu_temp_c = sanitize_temp(self.read_current_page_byte(REG_TEMP_CPU)?);
        let ambient_temp_c = sanitize_temp(self.read_current_page_byte(REG_TEMP_AMBIENT)?);
        let rpm_mem1 = self.read_word_rpm(REG_TACH_MEM1)?;
        let rpm_mem2 = self.read_word_rpm(REG_TACH_MEM2)?;
        let rpm_rear = self.read_word_rpm(REG_TACH_REAR)?;
        let rpm_front = self.read_word_rpm(REG_TACH_FRONT)?;
        let rpm_cpu = self.read_word_rpm(REG_TACH_CPU)?;

        self.select_page(1)?;
        let pwm_front = self.read_current_page_byte(REG_PWM_FRONT)?;
        let pwm_mem = self.read_current_page_byte(REG_PWM_MEM)?;
        let pwm_rear = self.read_current_page_byte(REG_PWM_REAR)?;
        let pwm_cpu = self.read_current_page_byte(REG_PWM_CPU)?;
        let rear_couple_mask = self.read_current_page_byte(REG_REAR_COUPLE_MASK)?;
        self.select_page(0)?;

        let tel = Telemetry {
            cpu_temp_c,
            ambient_temp_c,
            rpm_mem1,
            rpm_mem2,
            rpm_rear,
            rpm_front,
            rpm_cpu,
            pwm_cpu,
            pwm_mem,
            pwm_rear,
            pwm_front,
            rear_couple_mask,
        };
        self.capture_factory_defaults(&tel);
        Ok(tel)
    }

    /// Unlinks Rear cross-channel coupling and writes the given channels
    /// (by duty percentage) inside a single atomic host-write commit.
    /// Channels absent from `duties` are left untouched.
    pub fn apply_duties(&mut self, duties: &[(Channel, i32)]) -> io::Result<()> {
        if duties.is_empty() {
            return Ok(());
        }
        let writes: Vec<(u8, u8)> = duties
            .iter()
            .map(|&(channel, pct)| {
                let (min, max) = default_pwm_range(channel);
                (channel.pwm_reg(), percent_to_pwm(pct, min, max))
            })
            .collect();
        self.apply_pwm_bytes(&writes)
    }

    /// Unlinks Rear cross-channel coupling and writes raw PWM bytes inside a
    /// single atomic host-write commit, then verifies readback.
    pub fn apply_pwm_bytes(&mut self, writes: &[(u8, u8)]) -> io::Result<()> {
        if writes.is_empty() {
            return Ok(());
        }
        let _lock = EcLock::acquire()?;

        self.host_write_commit(|hw| {
            hw.io
                .write8(Self::port(REG_REAR_COUPLE_MASK), COUPLE_UNLINKED)?;
            for &(reg, value) in writes {
                hw.io.write8(Self::port(reg), value)?;
            }
            Ok(())
        })?;

        // Verify the channels responded. A register we wrote 0xFF to reads
        // back 0xFF by design, so skip the check for those.
        self.select_page(1)?;
        for &(reg, value) in writes {
            if value == INVALID_BUS_READ {
                continue;
            }
            if self.read_current_page_byte(reg)? == INVALID_BUS_READ {
                self.select_page(0)?;
                return Err(io::Error::other(format!(
                    "PWM channel 0x{reg:02X} did not respond (readback 0xFF)"
                )));
            }
        }
        self.select_page(0)?;
        Ok(())
    }

    /// Forces every channel to a duty percentage (used by `full` / emergency).
    pub fn apply_all_duties(&mut self, percent: i32) -> io::Result<()> {
        self.apply_duties(&Channel::ALL.iter().map(|&c| (c, percent)).collect::<Vec<_>>())
    }

    /// Best-effort restoration of HP BIOS fan control: re-couples the channels
    /// (mask 0x03) and writes the captured factory idle floors. Skips the PWM
    /// write when BIOS coupling is already active, preserving live
    /// thermally-scaled speeds.
    pub fn restore_bios(&mut self) -> io::Result<()> {
        let _lock = EcLock::acquire()?;

        let coupled = self
            .raw_read(1, REG_REAR_COUPLE_MASK)
            .map(is_bios_coupled_mask)
            .unwrap_or(false);
        if coupled {
            return Ok(());
        }

        let (cpu, rear, front, mem) = (
            self.factory_cpu,
            self.factory_rear,
            self.factory_front,
            self.factory_mem,
        );
        self.host_write_commit(|hw| {
            hw.io
                .write8(Self::port(REG_REAR_COUPLE_MASK), COUPLE_BIOS)?;
            hw.io.write8(Self::port(REG_PWM_CPU), cpu)?;
            hw.io.write8(Self::port(REG_PWM_REAR), rear)?;
            hw.io.write8(Self::port(REG_PWM_FRONT), front)?;
            hw.io.write8(Self::port(REG_PWM_MEM), mem)?;
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// Tests (no hardware required)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_to_pwm_floor_and_ceiling() {
        let (min, max) = default_pwm_range(Channel::Cpu);
        assert_eq!(percent_to_pwm(5, min, max), 0x14);
        assert_eq!(percent_to_pwm(100, min, max), 0xFE);
        let (mem_min, mem_max) = default_pwm_range(Channel::Mem);
        assert_eq!(percent_to_pwm(100, mem_min, mem_max), 0xCC);
        // 50% -> ratio (50-5)/95 -> 20 + 0.4737 * 234 = 130.8 -> 131
        assert_eq!(percent_to_pwm(50, min, max), 131);
        // Out-of-range input is clamped, never panics.
        assert_eq!(percent_to_pwm(0, min, max), 0x14);
        assert_eq!(percent_to_pwm(200, min, max), 0xFE);
    }

    #[test]
    fn percent_to_pwm_custom_span() {
        // A fan with a recorded span maps 5%-100% onto that span.
        assert_eq!(percent_to_pwm(5, 0x30, 0xC0), 0x30);
        assert_eq!(percent_to_pwm(100, 0x30, 0xC0), 0xC0);
        // 50% -> 0x30 + 0.4737 * (0xC0-0x30) = 48 + 68.2 = 116
        assert_eq!(percent_to_pwm(50, 0x30, 0xC0), 116);
        let byte = percent_to_pwm(50, 0x30, 0xC0);
        assert_eq!(pwm_to_percent(byte, 0x30, 0xC0), 50);
    }

    #[test]
    fn pwm_to_percent_round_trip() {
        for pct in [5, 25, 50, 75, 100] {
            for ch in Channel::ALL {
                let (min, max) = default_pwm_range(ch);
                let byte = percent_to_pwm(pct, min, max);
                assert_eq!(
                    pwm_to_percent(byte, min, max),
                    pct,
                    "round trip failed for {pct}% {ch:?}"
                );
            }
        }
        let (min, max) = default_pwm_range(Channel::Cpu);
        assert_eq!(pwm_to_percent(0, min, max), 0);
        assert_eq!(pwm_to_percent(INVALID_BUS_READ, min, max), 0);
        assert_eq!(pwm_to_percent(0xFE, min, max), 100);
        let (mem_min, mem_max) = default_pwm_range(Channel::Mem);
        assert_eq!(pwm_to_percent(0xCC, mem_min, mem_max), 100);
    }

    #[test]
    fn bios_coupling_detection() {
        assert!(is_bios_coupled_mask(0x03));
        assert!(is_bios_coupled_mask(0x07));
        assert!(!is_bios_coupled_mask(0x00));
        assert!(!is_bios_coupled_mask(0x01));
        assert!(!is_bios_coupled_mask(INVALID_BUS_READ));
    }

    #[test]
    fn channel_name_parsing() {
        assert_eq!(Channel::from_name("CPU"), Some(Channel::Cpu));
        assert_eq!(Channel::from_name(" rear "), Some(Channel::Rear));
        assert_eq!(Channel::from_name("mem2"), Some(Channel::Mem));
        assert_eq!(Channel::from_name("nonsense"), None);
    }
}