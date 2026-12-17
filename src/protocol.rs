// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{Result, fail};
use serde_json::Value;
use std::{fs::File, io::Read, path::Path};

pub const CONFIG_KEYS: [usize; 7] = [1, 13, 14, 4, 5, 6, 7];
pub const GEOMETRY_KEYS: [usize; 3] = [10, 11, 12];
pub type Limits = [f64; 15];

#[derive(Clone, Debug)]
pub struct Profile {
    pub name: String,
    pub label: String,
    pub values: [f64; 8],
}

pub struct Config {
    pub profiles: [Profile; 2],
    pub moving_min_kmh: f64,
    pub uuid: String,
    pub hardware: Option<String>,
    pub major: Option<u8>,
    pub minor: Option<u8>,
}

impl Default for Config {
    fn default() -> Self {
        let values = [
            1.,
            1.,
            -7. / 3.6,
            52. / 3.6,
            0.005,
            0.95,
            -1_500_000.,
            1_500_000.,
        ];
        let mut limited = values;
        limited[3] = 35. / 3.6;
        Self {
            profiles: [
                Profile {
                    name: "default".into(),
                    label: "Default".into(),
                    values,
                },
                Profile {
                    name: "limited".into(),
                    label: "35 km/h limit".into(),
                    values: limited,
                },
            ],
            moving_min_kmh: 25.,
            uuid: String::new(),
            hardware: None,
            major: None,
            minor: None,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let value: Value = serde_json::from_slice(&bounded_read(path, 16384)?)?;
        let object = value.as_object().ok_or("configuration must be an object")?;
        for key in object.keys() {
            if ![
                "profiles",
                "moving_min_kmh",
                "uuid",
                "hardware",
                "major",
                "minor",
            ]
            .contains(&key.as_str())
            {
                return fail(format!("unknown configuration key: {key}"));
            }
        }
        let profiles = value["profiles"]
            .as_array()
            .ok_or("profiles must be an array")?;
        if profiles.len() != 2 {
            return fail("exactly two profiles required");
        }
        let mut result = Self::default();
        for (out, p) in result.profiles.iter_mut().zip(profiles) {
            out.name = p["name"].as_str().ok_or("missing profile name")?.to_owned();
            if out.name.is_empty()
                || out.name.len() > 64
                || !out
                    .name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
            {
                return fail("invalid profile name");
            }
            out.label = p["label"].as_str().unwrap_or(&out.name).to_owned();
            if out.label.len() > 240 {
                return fail("profile label too long");
            }
            let numbers = p["values"].as_array().ok_or("missing profile values")?;
            if numbers.len() != 8 {
                return fail("profile requires eight values");
            }
            for (out, v) in out.values.iter_mut().zip(numbers) {
                *out = v.as_f64().ok_or("invalid profile number")?;
            }
            let v = out.values;
            if !v.iter().all(|v| v.is_finite() && (*v as f32).is_finite())
                || !(0. ..=1.).contains(&v[0])
                || !(0. ..=1.).contains(&v[1])
                || !(-1000. ..=0.).contains(&v[2])
                || !(0. ..=1000.).contains(&v[3])
                || !(0. ..=v[5]).contains(&v[4])
                || !(0. ..=1.).contains(&v[5])
                || !(-1_500_000. ..=0.).contains(&v[6])
                || !(0. ..=1_500_000.).contains(&v[7])
            {
                return fail("profile values outside bounds");
            }
        }
        if result.profiles[0].name == result.profiles[1].name
            || result.profiles[0].packet()[9..] == result.profiles[1].packet()[9..]
        {
            return fail("profiles must be distinct");
        }
        result.moving_min_kmh = value["moving_min_kmh"]
            .as_f64()
            .ok_or("missing moving_min_kmh")?;
        if !result.moving_min_kmh.is_finite() || result.moving_min_kmh < 0. {
            return fail("invalid moving threshold");
        }
        result.uuid = value["uuid"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !result.uuid.is_empty()
            && (result.uuid.len() != 24 || !result.uuid.bytes().all(|c| c.is_ascii_hexdigit()))
        {
            return fail("invalid UUID");
        }
        result.hardware = value
            .get("hardware")
            .map(|v| v.as_str().map(str::to_owned).ok_or("invalid hardware"))
            .transpose()?;
        result.major = optional_byte(&value, "major")?;
        result.minor = optional_byte(&value, "minor")?;
        Ok(result)
    }

    pub fn validate_packet(&self, packet: &[u8]) -> Result<()> {
        if packet.len() != 37 || packet[..5] != [49, 0, 0, 1, 0] {
            return fail("packet is not a RAM-only setup preset");
        }
        let scale = float(&packet[5..9]);
        if !scale.is_finite()
            || !(0. ..=1.).contains(&scale)
            || !self.profiles.iter().any(|p| p.packet()[9..] == packet[9..])
        {
            return fail("packet contains unapproved limits");
        }
        Ok(())
    }

    // A controller restart can restore looser reverse and watt limits. Only
    // normalize shared caps that the selected preset will tighten, never lift.
    pub fn identify_current(&self, l: &Limits) -> Option<usize> {
        let mut current = *l;
        let [a, b] = &self.profiles;
        if a.values[2] == b.values[2] && l[13] < a.values[2] {
            current[13] = a.values[2];
        }
        if a.values[7] == b.values[7] && l[7] > a.values[7] {
            current[7] = a.values[7];
        }
        self.classify(&current)
    }

    pub fn classify(&self, l: &Limits) -> Option<usize> {
        if l[10] != 48. || !(0. ..=1.).contains(&l[0]) || !close(l[11], 1.) || !close(l[12], 0.416)
        {
            return None;
        }
        self.profiles.iter().position(|p| {
            CONFIG_KEYS
                .iter()
                .zip(&p.values[1..])
                .all(|(&key, &v)| close(l[key], v))
        })
    }
}

fn optional_byte(value: &Value, key: &str) -> Result<Option<u8>> {
    value
        .get(key)
        .map(|v| {
            v.as_u64()
                .filter(|n| *n <= 255)
                .map(|n| n as u8)
                .ok_or_else(|| format!("invalid {key}").into())
        })
        .transpose()
}

impl Profile {
    pub fn packet(&self) -> Vec<u8> {
        let mut packet = vec![49, 0, 0, 1, 0];
        for v in self.values {
            packet.extend_from_slice(&(v as f32).to_be_bytes());
        }
        packet
    }
}

pub fn bounded_read(path: &Path, max: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take((max + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > max {
        return fail("file exceeds byte limit");
    }
    Ok(bytes)
}

pub fn close(a: f64, b: f64) -> bool {
    a.is_finite() && b.is_finite() && (a - b).abs() <= 1e-5_f64.max(1e-5 * a.abs().max(b.abs()))
}

pub fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0_u16;
    for b in data {
        crc ^= (*b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

fn float(bytes: &[u8]) -> f64 {
    f32::from_be_bytes(bytes[..4].try_into().unwrap()) as f64
}

pub fn decode_limits(packet: &[u8]) -> Result<Limits> {
    if packet.len() != 50 || packet[0] != 91 {
        return fail("expected exact 50-byte opcode 91 response");
    }
    let mut l = [0.; 15];
    for (i, v) in l[..10].iter_mut().enumerate() {
        *v = float(&packet[1 + i * 4..]);
    }
    l[10] = packet[41] as f64;
    l[11] = float(&packet[42..]);
    l[12] = float(&packet[46..]);
    if !l[..13].iter().all(|v| v.is_finite())
        || !(0. ..=1.).contains(&l[0])
        || !(0. ..=1.).contains(&l[1])
        || !(-1e6..=0.).contains(&l[2])
        || !(0. ..=1e6).contains(&l[3])
        || !(0. ..=l[5]).contains(&l[4])
        || !(0. ..=1.).contains(&l[5])
        || !(-1.5e6..=0.).contains(&l[6])
        || !(0. ..=1.5e6).contains(&l[7])
        || !(-1e4..=0.).contains(&l[8])
        || !(0. ..=1e4).contains(&l[9])
        || !(2. ..=254.).contains(&l[10])
        || !(l[10] as u8).is_multiple_of(2)
        || l[11] <= 0.
        || l[11] >= 100.
        || l[12] <= 0.05
        || l[12] >= 2.
    {
        return fail("limits or geometry outside sane bounds");
    }
    let factor = l[10] / 2. * 60. * l[11] / (l[12] * std::f64::consts::PI);
    l[13] = l[2] / factor;
    l[14] = l[3] / factor;
    Ok(l)
}

pub fn identify(packet: &[u8], config: &Config) -> Result<String> {
    if !(16..=512).contains(&packet.len()) || packet[0] != 0 {
        return fail("invalid firmware response");
    }
    let end = packet[3..]
        .iter()
        .position(|b| *b == 0)
        .ok_or("missing hardware name")?
        + 3;
    if !(4..=67).contains(&end) || packet.len() < end + 13 || !packet[3..end].is_ascii() {
        return fail("invalid hardware name / UUID");
    }
    let hardware = std::str::from_utf8(&packet[3..end])?;
    let uuid: String = packet[end + 1..end + 13]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let required_uuid = std::env::var("VESC_PROFILE_UUID")
        .unwrap_or_else(|_| config.uuid.clone())
        .trim()
        .to_ascii_lowercase();
    if ![6, 7].contains(&packet[1])
        || !hardware.starts_with("TUNU")
        || config.major.is_some_and(|v| v != packet[1])
        || config.minor.is_some_and(|v| v != packet[2])
        || config.hardware.as_ref().is_some_and(|v| v != hardware)
        || (!required_uuid.is_empty() && required_uuid != uuid)
    {
        return fail("firmware / hardware / UUID identity mismatch");
    }
    Ok(format!(
        "{hardware} {}.{}, UUID {uuid}",
        packet[1], packet[2]
    ))
}

pub fn load_profile(path: &Path, config: &Config, profile: usize) -> Result<Vec<u8>> {
    let raw = bounded_read(path, 4096)?;
    let text = std::str::from_utf8(&raw)?;
    if !text.is_ascii() {
        return fail("non-ASCII profile");
    }
    let mut frames = Vec::new();
    for line in text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let parts: Vec<_> = line.split_whitespace().collect();
        if !(2..=9).contains(&parts.len())
            || !parts[0].starts_with("0x")
            || !(3..=10).contains(&parts[0].len())
        {
            return fail("invalid frame line");
        }
        let id = u32::from_str_radix(&parts[0][2..], 16)?;
        let mut data = Vec::new();
        for p in &parts[1..] {
            if p.len() != 4 || !p.starts_with("0x") {
                return fail("invalid frame byte");
            }
            data.push(u8::from_str_radix(&p[2..], 16)?);
        }
        frames.push((id, data));
    }
    if frames.len() != 7 {
        return fail("expected six fragments and one process frame");
    }
    let mut packet = Vec::new();
    for (i, (id, data)) in frames[..6].iter().enumerate() {
        if *id != 0x546 || data.len() != (37 - i * 7).min(7) + 1 || data[0] as usize != packet.len()
        {
            return fail("invalid fragment offset / length / ID");
        }
        packet.extend_from_slice(&data[1..]);
    }
    let mut expected = vec![254, 0, 0, 37];
    expected.extend_from_slice(&crc16(&packet).to_be_bytes());
    if frames[6] != (0x746, expected) || packet != config.profiles[profile].packet() {
        return fail("profile is not the exact declared preset / CRC");
    }
    config.validate_packet(&packet)?;
    Ok(packet)
}
