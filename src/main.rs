// SPDX-License-Identifier: GPL-3.0-or-later
mod can;
mod protocol;
mod runtime;

use can::Session;
use protocol::{CONFIG_KEYS, Config, GEOMETRY_KEYS, close};
use runtime::{Live, Mode, Runtime};
use std::{
    env,
    io::Read,
    path::{Path, PathBuf},
    time::Instant,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(message.into().into())
}

fn execute(
    runtime: &mut dyn Runtime,
    config: &Config,
    frames: &Path,
    stamp: u64,
    open: &mut dyn FnMut() -> Result<Box<dyn Session>>,
) -> Result<()> {
    let start = Instant::now();
    let mut attempted = false;
    let mut stage = "trigger";
    let result = (|| -> Result<()> {
        let Some(mode) = runtime.mode(config.moving_min_kmh)? else {
            runtime.log("Seat button press did not qualify for a profile change");
            return Ok(());
        };
        stage = "ECU identification";
        runtime.notify(
            "trigger",
            "Profile toggle triggered",
            "Reading ECU profile.",
            "info",
        );
        let mut session = open()?;
        let identity = session.identify(config)?;
        stage = "initial readback";
        let initial = session.read_limits()?;
        let current = config.identify_current(&initial);
        let label = current
            .map(|i| config.profiles[i].label.as_str())
            .unwrap_or("unrecognized limits");
        runtime.notify(
            "readback",
            "ECU profile readback",
            &format!("{identity}: {label}."),
            if current.is_some() { "info" } else { "warning" },
        );
        runtime.log(&format!(
            "Identified {identity}; readback profile={label} (mode={mode:?})"
        ));
        let Some(current) = current else {
            runtime.save("unknown", stamp)?;
            return fail("ECU limits match neither saved profile; left unchanged");
        };
        if mode == Mode::Stationary && initial[0] != 0. {
            return fail("standstill braking scale is not zero; left unchanged");
        }
        runtime.save(&config.profiles[current].name, stamp)?;
        let desired = 1 - current;
        let profile = &config.profiles[desired];
        let packet = protocol::load_profile(
            &frames.join(format!("{}.frames", profile.name)),
            config,
            desired,
        )?;
        stage = "pre-application readback";
        let latest = session.read_limits()?;
        let changed: Vec<_> = (0..15).filter(|&i| !close(initial[i], latest[i])).collect();
        if !changed.is_empty() {
            runtime.log(&format!("ECU fields moved between reads: {changed:?}"));
        }
        if CONFIG_KEYS.iter().any(|&i| !close(initial[i], latest[i]))
            || config.identify_current(&latest) != Some(current)
        {
            runtime.save("unknown", stamp)?;
            return fail("ECU preset changed during operation; no write attempted");
        }
        if mode == Mode::Stationary {
            if !runtime.ready()? || latest[0] != 0. {
                return fail(
                    "scooter moved, brakes released or braking scale changed; no write attempted",
                );
            }
        } else {
            let speed = runtime.speed()?;
            if runtime.mode(config.moving_min_kmh)? != Some(Mode::Moving) || speed.is_none() {
                return fail(
                    "scooter no longer qualifies for an in-motion switch; no write attempted",
                );
            }
            let speed = speed.unwrap();
            let cap = profile.values[3] * 3.6;
            if cap < speed {
                runtime.save(&config.profiles[current].name, stamp)?;
                runtime.notify(
                    "application",
                    "Profile switch blocked",
                    &format!(
                        "{speed:.0} km/h is above the {} limit of {cap:.0} km/h; kept {}.",
                        profile.label, config.profiles[current].label
                    ),
                    "warning",
                );
                runtime.log(&format!(
                    "In-motion switch to {} refused: {speed:.1} km/h exceeds {cap:.1} km/h cap",
                    profile.name
                ));
                return Ok(());
            }
        }
        stage = "application";
        runtime.notify(
            "application",
            "Applying profile",
            &format!("Applying {} in RAM only.", profile.label),
            "info",
        );
        session.apply(config, &packet, latest[0], &mut || {
            if !attempted {
                runtime.save("unknown", stamp)?;
                attempted = true;
            }
            Ok(())
        })?;
        stage = "verification readback";
        let observed = session.read_limits()?;
        if config.classify(&observed) != Some(desired) {
            return fail("readback does not match the requested profile");
        }
        if GEOMETRY_KEYS
            .iter()
            .any(|&i| !close(initial[i], observed[i]))
        {
            return fail("unexpected geometry change");
        }
        runtime.save(&profile.name, stamp)?;
        runtime.notify(
            "readback",
            "ECU readback verified",
            &format!("{identity}: {} confirmed.", profile.label),
            "success",
        );
        runtime.notify(
            "application",
            "Profile verified",
            &format!("{} applied and confirmed by ECU readback.", profile.label),
            "success",
        );
        runtime.log(&format!(
            "Applied and verified {}; RAM only; {} ms",
            profile.name,
            start.elapsed().as_millis()
        ));
        Ok(())
    })();
    if let Err(ref e) = result {
        let suffix = if attempted {
            "Do not assume the profile changed."
        } else {
            "No profile write attempted."
        };
        runtime.log(&format!("Failed at {stage}: {e}. {suffix}"));
        if stage.contains("readback") || stage == "ECU identification" {
            runtime.notify("readback", "ECU readback failed", &e.to_string(), "warning");
        }
        runtime.notify(
            "application",
            if attempted {
                "Profile not verified"
            } else {
                "Profile toggle skipped"
            },
            &format!("{e}. {suffix}"),
            "warning",
        );
    }
    result
}

fn config() -> Result<Config> {
    let explicit = env::var_os("VESC_PROFILE_CONFIG");
    let path = explicit
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(|| "/data/extensions/vesc-profiles/config.json".into());
    if explicit.is_some() || path.exists() {
        Config::load(&path)
    } else {
        Ok(Config::default())
    }
}

fn run(runtime: &mut Live) -> Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args == ["--version"] {
        println!("vesc-profile-toggle {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let config = config()?;
    let frames = env::var_os("VESC_PROFILE_FRAMES")
        .map(PathBuf::from)
        .unwrap_or_else(|| "/data/extensions/vesc-profiles".into());
    if args == ["--check"] {
        for (i, p) in config.profiles.iter().enumerate() {
            protocol::load_profile(&frames.join(format!("{}.frames", p.name)), &config, i)?;
        }
        println!("Configuration and both RAM-only presets verified; no Redis or CAN access");
        return Ok(());
    }
    if !args.is_empty() && args != ["reset"] {
        return fail("usage: vesc-profile-toggle [--check|--version|reset]");
    }
    let _lock = runtime.lock()?;
    if args == ["reset"] {
        if runtime.power()? != "off" {
            return fail("manual reset requires ECU power off");
        }
        return runtime.save("unknown", 0);
    }
    let mut body = Vec::new();
    std::io::stdin().take(65537).read_to_end(&mut body)?;
    if body.len() > 65536 {
        return fail("event exceeds byte limit");
    }
    let event: serde_json::Value = serde_json::from_slice(&body)?;
    if !event.is_object() {
        return fail("event must be an object");
    }
    let stamp = event["ts"]
        .as_u64()
        .filter(|v| *v > 0)
        .ok_or("invalid event timestamp")?;
    let topic = env::var("LS_TOPIC").unwrap_or_default();
    match topic.as_str() {
        "input.engine-power" | "vehicle.engine-power.changed" => {
            if stamp <= runtime.previous()? {
                runtime.log(&format!("Skipped superseded power event {stamp}"));
                return Ok(());
            }
            let target = env::var("LS_TO").unwrap_or_default();
            if target != "on" && target != "off" {
                return fail("invalid power event");
            }
            if runtime.power()? == target {
                runtime.save("unknown", stamp)?;
                runtime.log("Power changed; active profile must be read from ECU");
            }
            Ok(())
        }
        "button.seatbox.press" => {
            let interface = env::var("VESC_CAN_INTERFACE").unwrap_or_else(|_| "can0".into());
            execute(runtime, &config, &frames, stamp, &mut || {
                Ok(Box::new(can::Can::open(&interface)?))
            })
        }
        _ => fail("unsupported trigger"),
    }
}

fn main() {
    unsafe {
        libc::umask(0o077);
    }
    let mut runtime = Live::new();
    if let Err(e) = run(&mut runtime) {
        runtime.log(&format!("Profile helper failed: {e}"));
        // Execution failures already publish their outcome; pre-execution failures
        // are logged without attempting another potentially failed Redis command.
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests;
