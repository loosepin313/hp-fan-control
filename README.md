# z440fan — HP Z440 fan control for Linux

Quiet, temperature-aware fan control for the **HP Z440 workstation** running
Linux. A single Rust binary, no kernel module, no Docker. It talks directly to
the motherboard's Nuvoton **NPCD379H** Super I/O hardware monitor through
`/dev/port`.

The hardware protocol is ported 1:1 from the excellent Windows utility
[mihaisg/HP-Z440-Fan-Control](https://github.com/mihaisg/HP-Z440-Fan-Control)
(register map, unlock/commit write sequence, safety limits and failsafes).

> [!CAUTION]
> This software overrides firmware-managed fan control by writing raw I/O
> ports. It is provided **as is**, without warranty of any kind. You assume
> full responsibility for system stability, thermal management and hardware
> integrity. Developed and verified against the Z440 (`212B` board) protocol.
> The tool refuses to run on other boards unless you pass `--force`.

## Quick install

One-shot installer. It builds from source, installs the binary, writes a
default config, and enables the `z440fan-daemon` service:

```bash
curl -fsSL https://your-git-instance/hp-fan-control/raw/branch/main/bootstrap.sh | sudo bash
```

(Replace `your-git-instance` with the URL of the git instance hosting this
repo.)

It needs `cargo` and `git`. Run from an existing clone instead, and it builds
in place: `sudo ./bootstrap.sh`. Review `/etc/z440fan/z440fan.conf` afterwards,
because the default puts every fan on the CPU curve.

## Why this works on Linux

The Windows app needs a signed-kernel-driver workaround (`inpoutx64.sys`) to
reach x86 I/O ports. Linux already exposes the full port space through
`/dev/port`, so a root process can read/write the EC window directly:

| What | Where |
| --- | --- |
| HWM port window | `0x0800–0x08FE` (offsets from `HWM_BASE`) |
| Page selector | `0x08FF` (`0x00` = Page 0, `0x01` = Page 1) |
| Port access | `/dev/port` via `pread`/`pwrite` (atomic per byte, multi-process safe) |

Requirements: **root**, a kernel with `CONFIG_DEVPORT` (enabled on all major
distros), and an HP Z440.

## Build & install

```bash
cargo build --release
sudo install -m 0755 target/release/z440fan /usr/local/bin/
```

Or with `cargo install --path .` (installs to `~/.cargo/bin`).

## Usage

```bash
# What the EC sees right now (temps, RPMs, PWM duties, BIOS coupling)
sudo z440fan status
sudo z440fan status --json        # scriptable output

# Live telemetry display (read-only, safe to run alongside the daemon)
sudo z440fan monitor -i 2

# Fixed manual duties (5-100%)
sudo z440fan manual cpu=40 rear=50 front=50 mem=30
sudo z440fan manual all=60        # every channel at once

# Panic mode: everything at 100%
sudo z440fan full

# Temperature-driven fan daemon (4-point curve, 2 °C hysteresis)
sudo z440fan daemon --points 38:15,55:32,70:62,82:100 --mem auto

# Probe every fan and record its min/max RPM into the config file
sudo z440fan fan_scan

# Show the config file
z440fan config

# Tell a running daemon to re-read its config file
sudo z440fan reload

# Hand the fans back to HP BIOS control at any time
sudo z440fan auto
```

### Daemon mode

`z440fan daemon` polls each fan's temperature source and drives the
curve-mode fans along a piecewise-linear curve with the same semantics as
the Windows app:

- **2 °C hysteresis** — fans increase immediately and decrease only after a
  2 °C drop.
- **Duties are monotonic** — a dip in the curve table can never slow a fan down.
- **Emergency override** — CPU ≥ 85 °C, or an external source ≥ 95 °C, forces
  100% until 4 °C below.
- **Sensor-fault failsafe** — 3 consecutive invalid reads floor that fan's
  duty at 60%.
- **Per-fan config** — the daemon reads the config file and follows each fan's
  mode. It reloads the file when it changes, or on demand with `z440fan reload`.
- **Memory fans** — by default the memory channel follows the `mem0` mode from
  the config file. Pass `--mem auto`, `--mem fixed N` or `--mem follow` to
  override it.
- **Wake recovery** — if the EC re-couples the fans to BIOS control (for example
  after sleep or hibernate), the daemon re-applies the curve automatically.
- **Clean exit** — Ctrl-C, SIGTERM or a panic restore the factory BIOS coupling
  mask and idle floors before the process ends.

If the daemon is `SIGKILL`ed or the machine loses power, fans stay at the last
commanded speed until the next boot or `sudo z440fan auto`.

### systemd

Run the daemon as a service (example unit in [`z440fan-daemon.service`](z440fan-daemon.service)):

```bash
sudo cp z440fan-daemon.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now z440fan-daemon.service
```

`ExecStop` runs `z440fan auto`, so `systemctl stop` also restores BIOS control.

### Config file and fan_scan

`z440fan fan_scan` probes each fan and records its operating range in the config
file. The default config path is `/etc/z440fan/z440fan.conf`.

If you upgrade from an older build, the config file used to live at
`/etc/z440fan/fancontrol.conf`. Move it to the new path.

Each line configures one fan:

```text
fan_<name>:<mode>,<min_rpm>,<max_rpm>[,<min_pwm>,<max_pwm>][,<temp_source>]
```

- `name` is one of `cpu`, `rear`, `front`, `mem0`, `mem1`.
- `mode` is one of `curve`, `bios`, `manual`, `off`. The default is `curve`.
  - `curve` — the fan follows its temperature source's curve (see
    `temp_source` below).
  - `bios` — the fan runs at the factory BIOS idle floor. The daemon unlinks
    the channels, so this is the closest it can get to BIOS control.
  - `manual` — the daemon skips this fan. Drive it with `z440fan manual`.
  - `off` — the fan is stopped (PWM `0x00`).
- `min_rpm` and `max_rpm` record the fan operating range.
- `min_pwm` and `max_pwm` (optional) record the fan's real PWM span. When
  present, duty percentages map onto `[min_pwm, max_pwm]` instead of the
  channel default. `fan_scan` records them. `0` means unknown.
- `temp_source` (optional, curve fans) says where the fan reads its temperature
  from. The default is `cpu`, the EC CPU sensor.

### Driving fans from GPU temperature sensors

A box with passively cooled GPUs (AMD Instinct MI25/MI50/MI60 and friends)
can drive each chassis fan from the GPU it cools. Each curve-mode fan gets its
own temperature source and its own curve engine. The front fan can follow one
card while the rear fan follows another:

```text
fan_front: curve, 1604, 7326, gpu:0000:04:00.0
fan_rear:  curve, 643, 3683, gpu:0000:07:00.0
fan_cpu:   bios, 502, 3901
```

Source specs:

| spec | meaning |
| --- | --- |
| `cpu` | the EC CPU sensor (default) |
| `gpu` | hottest amdgpu junction across all cards |
| `gpu:0000:04:00.0` | the amdgpu card at that PCI address, junction sensor |
| `gpu:0000:04:00.0:mem` | … with an explicit label (`edge`, `junction`, `mem`) |
| `sysfs:PATH` | any hwmon `tempN_input` file, read as millidegrees °C |

GPU sensors are discovered by hwmon *name* (`amdgpu`) and PCI address. They
are never found by the unstable `hwmonN` index, which the kernel reassigns
between boots. Use the `junction` label: it is the hotspot and it runs away
first.

Each source has its own emergency latch. The default is 95 °C, and it releases
4 °C below. Override with `--emergency-temp`. If any source latches, or the
CPU reaches 85 °C, every fan goes to 100%. A source that stops reporting
floors that fan's curve at 60% after 3 consecutive invalid reads.

`z440fan status` resolves the configured sources and shows their live
readings, so the wiring can be verified without running the daemon.

The daemon reads this file at startup and reloads it whenever it changes.
`z440fan reload` forces an immediate reload. A thermal emergency (CPU ≥ 85 °C)
forces every channel to 100% no matter its mode.

`fan_scan` sweeps each fan PWM from `0x00` to `0xFF` and reads the tachometer at
each step. It writes the results back to the config file. `max_rpm` is the top
speed. `min_rpm` is the lowest speed the fan sustains while turning. It also
records the fan's PWM span: `min_pwm` is the lowest byte that still turns the
fan, and `max_pwm` the byte that reaches the top speed.

```bash
sudo z440fan fan_scan                      # scan all fans
sudo z440fan fan_scan --fans front         # scan one fan
sudo z440fan fan_scan --step 0x20 --settle 4   # coarser, slower sweep
z440fan config                             # show the config file
```

The scan restores BIOS control on exit. It aborts if the CPU passes 80 °C. A
longer `--settle` gives more accurate top speeds, because a fan needs time to
reach full speed.

`mem0` and `mem1` are the two memory fan tachometers. They share one PWM
register, so they always spin at the same speed. If no memory fan is installed,
their values stay at 0.

## Fan channels

| Channel | PWM register (Page 1) | Tachometer (Page 0) | 100% ceiling |
| --- | --- | --- | --- |
| `cpu` | `0x98` | `0x72` | `0xFE` |
| `rear` (exhaust) | `0x9C` | `0x6A` | `0xFE` |
| `front` (PCIe) | `0x9D` | `0x6E` | `0xFE` |
| `mem` (fans 1+2, shared) | `0x9A` | `0x64` / `0x66` | `0xCC` |

Duty percentages map linearly from the `0x14` hardware floor up to each
channel's measured ceiling. When `fan_scan` has recorded a fan's PWM span, the
top of the range is that fan's `max_pwm` instead. Temperatures: CPU `0x50`,
ambient `0x54` (Page 0).

## Write protocol (for the curious)

Every speed change runs under an `flock` EC transaction lock:

1. Select Page 0 (`0x08FF ← 0x00`).
2. Read host write control `0x0804`. Abort on a `0xFF` bus glitch.
3. Write `ctrl & 0xFE` to `0x0804` (unlock Page 1 writes).
4. Select Page 1 (`0x08FF ← 0x01`).
5. Write coupling mask `0x08A9 ← 0x00` (unlink Rear from CPU/Front) and the
   target PWM bytes (`0x98`, `0x9A`, `0x9C`, `0x9D`), clamped to `0x14–0xFE`
   and read back for verification.
6. Select Page 0, write `ctrl | 0x01` to `0x0804` (commit + relock).

`z440fan auto` reverses step 5 with coupling `0x03` and the factory idle
floors captured at the first BIOS-coupled poll (fallbacks: CPU `0x25`,
Rear `0x23`, Front `0x25`, Mem `0x2C`).

## Development

```bash
cargo test        # unit tests for scaling, curve math, hysteresis, failsafes
cargo clippy      # lint
```

## Credits

- [mihaisg/HP-Z440-Fan-Control](https://github.com/mihaisg/HP-Z440-Fan-Control) —
  the Windows original whose reverse-engineered register map this ports.
- [kiwimato/hpz-ecfan](https://github.com/kiwimato/hpz-ecfan) — earlier work
  on HP Z-series EC fan control from Linux.

## License

MIT