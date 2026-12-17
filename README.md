# vesc-profile-toggle

A seat-button profile switcher for Librescoot, packaged as an event-service
extension. Two rules invoke a small native Rust helper that talks to a VESC-based
TUNU controller over SocketCAN and switches between two saved RAM-only limit
presets.

> **Live motor-control interface.** A profile write changes current and speed
> limits, possibly on a moving vehicle. Test with the driven wheel off the
> ground. The example presets in this repository are illustrative; replace them
> with values valid for your controller before installing.

## Gestures

Both gestures fire on `button.seatbox.press`. The rule carries no `when`
condition: the helper reads the datastore and decides, so one topic carries both
paths.

| Gesture | Qualification | Effect |
| --- | --- | --- |
| Stationary | `vehicle.state == ready-to-drive`, engine power on, both brakes on, speed and rpm zero | Toggles between the two presets |
| In motion | `vehicle.state == ready-to-drive` and `engine-ecu.speed >= 25` km/h | Toggles, but never to a preset whose limit is below the current speed |

The example presets are `default` (52 km/h forward) and `limited` (35 km/h
forward). The optional configuration file sets `moving_min_kmh` and both
presets; keep the in-motion threshold below the lower preset's cap so the switch
is reachable. When an in-motion switch would command a limit below the current
speed it is refused with a `scootui:notification` instead of a
write. A press that qualifies as neither gesture exits silently.

## Safety model

- The helper identifies the controller before any read. VESC 6.x and 7.x TUNU
  hardware are accepted; a UUID is pinned only when `VESC_PROFILE_UUID` is set.
- It requires the expected geometry (48 poles, gear 1, wheel 0.416 m) and
  identifies the active preset from the live limits. If both presets share a
  reverse speed or positive power cap, a looser live cap is accepted on input:
  the switch restores the stricter saved value. A tighter live cap still blocks
  the switch. Post-write verification requires the exact configured caps.
- A second readback before the write detects an intervening preset change. Only
  the preset fields the packet overwrites are compared. The controller
  recalculates its standstill braking scale and the battery may push
  input-current limits over CAN (`CAN_PACKET_CONF_CURRENT_LIMITS_IN`); those
  move on their own, so they are ignored and logged when they change.
- The write preserves the controller's live braking scale verbatim rather than
  forcing a value, and sends a single validated 37-byte opcode-49 packet with
  the store flag clear (RAM only, no flash, no retries).
- Post-write readback must classify as the desired preset with unchanged
  geometry. An ACK alone is not success.
- Saved state under `/run/vesc-profile-toggle` is advisory; every toggle selects
  from a fresh readback. Engine-power events mark the cache unknown.
- The bus has no exclusive-writer lock or compare-and-swap. Do not run VESC Tool
  against the controller at the same time.

## Repository layout

```
src/main.rs                     gesture qualification, selection, verification
src/protocol.rs                 profile allowlist, packet validation, readback
src/can.rs                      bounded SocketCAN transport
src/runtime.rs                  direct Redis connection, state and notifications
src/tests.rs                    native safety tests
rules/vesc-profile-toggle.toml   event-service rules
fixtures/                       example preset packets (tests and install)
src/vesc_profile_*.py            Python protocol tools and test comparison
tools/probe_reads.py             read-only consecutive-readback probe
```

The deployed layout mirrors `/data/extensions` on the MDB:

```
/data/extensions/vesc-profile-toggle.toml
/data/extensions/bin/vesc-profile-toggle
/data/extensions/vesc-profiles/config.json    # optional private allowlist
/data/extensions/vesc-profiles/default.frames
/data/extensions/vesc-profiles/limited.frames
```

## Requirements

- Librescoot MDB: ARMv7 Linux with glibc 2.34 or newer, `libgcc_s`, Valkey,
  SocketCAN `can0`, `librescoot-events.service`. No Python or CLI subprocesses
  are started by the native helper.
- Build: Rust 1.88 or newer and `arm-linux-gnueabihf-gcc`.
  Install the cross target with `rustup target add armv7-unknown-linux-gnueabihf`.
- Python 3 is needed only for the protocol comparison tests and probe tool.
- Event producers for `button.seatbox.press`, `vehicle`, and `engine-ecu`.
- A TUNU controller on CAN node 70 (VESC 6.x or 7.x).
- The installed controller application must report zero braking-current scale
  at standstill.

## Configure the presets

The built-in allowlist contains the two example presets. To use other presets,
create `/data/extensions/vesc-profiles/config.json`, readable and writable only
by trusted users. Its `profiles` array must contain exactly two entries with
`name`, `label` and `values`. Each `values` array describes the 37-byte
non-persistent setup preset as eight floats:

```
(current_min_scale, current_max_scale, min_erpm_m_s, max_erpm_m_s,
 duty_min, duty_max, watt_min, watt_max)
```

Example configuration:

```json
{
  "moving_min_kmh": 25,
  "profiles": [
    {"name": "default", "label": "Default", "values": [1, 1, -1.9444444444444444, 14.444444444444445, 0.005, 0.95, -1500000, 1500000]},
    {"name": "limited", "label": "35 km/h limit", "values": [1, 1, -1.9444444444444444, 9.722222222222221, 0.005, 0.95, -1500000, 1500000]}
  ]
}
```

Optional `uuid`, `hardware`, `major` and `minor` fields pin the controller's
identity more narrowly. `VESC_PROFILE_UUID` overrides the configured UUID.
`VESC_PROFILE_CONFIG` selects a different configuration file;
`VESC_PROFILE_FRAMES`, `VESC_PROFILE_STATE_DIR`, `VESC_CAN_INTERFACE` and
`VESC_REDIS_ADDR` override the preset directory, state directory, CAN interface
and numeric Redis address (default `127.0.0.1:6379`).

The matching `<name>.frames` file at `/data/extensions/vesc-profiles/` must
byte-match its declared entry; the helper enforces this. The frame file is seven
lines: six opcode-49 fragments on CAN id `0x546` (offset byte plus payload) and
one process frame on
`0x746` carrying the length and CRC16 of the reassembled 37-byte packet. Use a
captured VESC Tool preset or generate the frames from the values you intend to
allow.

To pin one controller, set `VESC_PROFILE_UUID` to its 12-byte UUID in hex in the
event-service unit environment. Leave it unset to accept any TUNU 6.x/7.x.

## Deploy

```sh
make bundle                       # runs tests, writes dist/*.tar.gz with SHA256SUMS
scp dist/vesc-profile-toggle-*.tar.gz mdb:/data/
# Extract the selected bundle in /data and review its presets before installing.
# Stop librescoot-events before replacing the binary, then start it again.
# Preserve any installed private config.json and its matching preset files.
```

`rules/*.toml` changes require an event-service restart. Bundles install the
compiled ARM32 binary directly at `/data/extensions/bin/vesc-profile-toggle`.
No additional daemon is needed. `--version` prints the native version;
`--check` validates the configuration and both frame files without Redis or
CAN access.

## Verify

```sh
make test                                        # no hardware needed
make build-host
VESC_PROFILE_FRAMES=fixtures target/release/vesc-profile-toggle --check
```

On the MDB:

```sh
/data/extensions/bin/vesc-profile-toggle --check
redis-cli --raw HGETALL extensions                # expect rules 2, failed 0
journalctl -t vesc-profile-toggle -n 20           # helper outcomes
```

`tools/probe_reads.py` reads opcodes 0 and 91 repeatedly and prints field-level
diffs, showing which live values move between reads. It never writes:

```sh
lsc diag engine on
scp tools/probe_reads.py mdb:/tmp/
ssh mdb 'python3 /tmp/probe_reads.py --interface can0'
lsc diag engine off
```

## Protocol notes

The helper speaks the VESC packet protocol directly on `can0`:

- opcode 0 (`COMM_FW_VERSION`) for identity,
- opcode 91 (`COMM_GET_MCCONF_TEMP`) for limits; despite the name, the response
  is the live `mc_configuration` subset (10 floats, poles, gear ratio, wheel
  diameter), including values the firmware recomputes at runtime,
- opcode 49 for a non-persistent setup preset, framed with a CRC16 process
  frame.

Notifications are published on `scootui:notification` with source
`vesc-profile` and stable phase IDs (`trigger`, `readback`, `application`).
Pub/Sub delivery is best-effort and does not prove dashboard display.

## License

Copyright (C) 2026 teal-bauer.

This program is free software: you can redistribute it and/or modify it under
the terms of the GNU General Public License as published by the Free Software
Foundation, either version 3 of the License, or (at your option) any later
version. See [LICENSE](LICENSE) for the full text. This program is distributed
in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the
implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.
