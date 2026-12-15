# AGENTS.md — installing and operating z440fan

Instructions for future agents deploying this project. Read this before you
touch a target machine.

## What this project is

A single Rust binary that drives the fans of an **HP Z440 workstation** over
the Nuvoton NPCD379H Super I/O through `/dev/port`. It exists because the
Z440's fan controller has **no Linux hwmon driver**. There is no `pwmN` sysfs
file to write to. That is why the companion project gpu-fan-control cannot
drive this box. See `README.md` for the protocol and the CLI.

## Deployment target

One HP Z440 workstation, reachable over ssh under an alias of your choice.
It runs Rocky Linux 10.3, two passive MI50s, a Quadro K620 for display, and
ROCm.

## Target machine facts (measured, do not re-derive)

- Two MI50s: `0000:04:00.0` under bridge chain `00:02.0/02:00.0/03:00.0`
  (SLOT 2, front of chassis) and `0000:07:00.0` under
  `00:03.0/05:00.0/06:00.0` (SLOT 5, rear). The Quadro K620 is in SLOT 1.
- Fan assignment in `/etc/z440fan/z440fan.conf`: **front fan follows the
  MI50 at 04:00.0, rear fan follows the MI50 at 07:00.0**. If the physical
  assignment turns out to be the other way around, swap the PCI addresses in
  the config — nothing else changes.
- The EC drives all four fan channels. Measured front fan range: **1626 RPM
  at the 5% floor (0x14), ~7556 RPM at the true 100% ceiling (0xFE)**. The
  old code capped 100% at 0x80 and under-drove the fan — a bug, now fixed.
  The config's `max_rpm` (7509) is the fan's real maximum, not stale.
- The **LM96163** on i2c-0 (addr 0x4c, hwmon `lm96163`) exposes a `pwm1`
  output, but **no fan is wired to it**: `pwm1=0` while every fan spins under
  EC/BIOS control. Earlier hand-rolled tools drove that output
  (`z440-fan`, `z440-fanloop`, removed 2026-12-14). Do not reintroduce them.
  z440fan is the only fan controller on this box.
- MI50 junction critical is **105 °C** (emerg 110 °C, per `sensors`). The
  source emergency default of 95 °C leaves a 10 °C margin.
- `sudo`'s `secure_path` does **not** include `/usr/local/bin`. Use the full
  path: `sudo /usr/local/bin/z440fan ...`.
- The git repo on the target has **no credentials**. Its `origin` is a
  bundle at `/tmp/hp-fan-control.bundle`. To update it:
  `git bundle create /tmp/hp-fan-control.bundle --all` locally, scp it over,
  then `git fetch origin && git reset --hard origin/<branch>` there.
- Build on the target: `cargo build --release` (Rocky 10 ships rust 1.97).
  Install with `sudo install -m 0755 target/release/z440fan /usr/local/bin/`.

## Install procedure

```bash
TARGET=<your-target>   # ssh alias for the Z440

# 1. sync the tree (bundle for git, rsync for the working tree)
git bundle create /tmp/hp-fan-control.bundle --all
scp /tmp/hp-fan-control.bundle "$TARGET":/tmp/
rsync -a --exclude .git --exclude target ./ "$TARGET":~/hp-fan-control/
ssh "$TARGET" 'cd ~/hp-fan-control && git fetch origin && \
    git reset --hard origin/main && \
    cargo build --release && \
    sudo install -m 0755 target/release/z440fan /usr/local/bin/z440fan'

# 2. config: /etc/z440fan/z440fan.conf, one line per fan, see README.
#    (Older builds used /etc/z440fan/fancontrol.conf. Move it if upgrading.)
#    A backup of the pre-GPU-source config is at
#    /etc/z440fan/fancontrol.conf.bak.YYYYMMDD.

# 3. service
ssh "$TARGET" 'sudo cp ~/hp-fan-control/z440fan-daemon.service /etc/systemd/system/ && \
    sudo systemctl daemon-reload && sudo systemctl enable --now z440fan-daemon.service'
```

## Verifying a real installation

`systemctl is-active` is not enough. Prove the fans move and that each fan
follows its own sensor.

```bash
# Sources resolve and read live junction temps:
ssh "$TARGET" 'sudo /usr/local/bin/z440fan status'

# Each EC channel drives its fan (front should swing hard):
ssh "$TARGET" 'sudo /usr/local/bin/z440fan manual front=5'
sleep 6
ssh "$TARGET" 'sudo /usr/local/bin/z440fan status | grep front'
ssh "$TARGET" 'sudo /usr/local/bin/z440fan manual front=100'
sleep 8
ssh "$TARGET" 'sudo /usr/local/bin/z440fan status | grep front'
ssh "$TARGET" 'sudo /usr/local/bin/z440fan auto'
```

Under load, each fan must track its own card. A 2048x2048 HIP matmul burn
compiled with `hipcc -O2 --offload-arch=gfx906` pushes both MI50 junctions
from ~37 °C to ~80 °C in about 100 s (power cap 140 W). With the daemon
running, the journal must show front and rear duties climbing independently
as their cards heat. `z440fan auto` or SIGTERM must then restore BIOS control
(coupling mask back to 0x03).

The deployed curve is `38:15,55:30,70:55,82:80,92:100`, tuned for the
target's passive MI50s against the true `0xFE` ceiling. It keeps idle at the fan floor
(~1440 RPM), ramps through load, and reserves 100% for 92 °C+, just below the
95 °C source-emergency latch. The old `38:15,55:32,70:62,82:100` was tuned
against the buggy `0x80` ceiling and is too aggressive now that 100% means
7556 RPM. Re-tune against the real workload if the fans or cards change.

## Gotchas

- The daemon takes the fans from BIOS control while it runs. If it is
  SIGKILLed or the box loses power, fans stay at the last commanded speed
  until the next boot or `sudo /usr/local/bin/z440fan auto`.
- A missing temp source label is a **startup error**, not a silent fallback
  (unlike gpu-fan-control, which falls back to temp1). The daemon exits,
  systemd retries, and BIOS keeps fan control in the meantime — that is the
  safe failure direction here.
- `z440fan status` shows configured temp sources and their live readings.
  Use it to check wiring before and after any config change. The daemon
  reloads the config file on change, so edits apply without a restart.
- Tests: `cargo test` (27 tests, pure logic, runs anywhere).
  `cargo clippy` must stay warning-free.