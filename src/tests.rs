// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use protocol::{Limits, crc16, decode_limits};
use std::{cell::RefCell, rc::Rc};

fn limits(profile: usize, scale: f64) -> Limits {
    let config = Config::default();
    let v = config.profiles[profile].values;
    let factor = 24. * 60. / (0.416 * std::f64::consts::PI);
    let mut bytes = vec![91];
    for n in [
        scale,
        v[1],
        v[2] * factor,
        v[3] * factor,
        v[4],
        v[5],
        v[6],
        v[7],
        0.,
        60.,
    ] {
        bytes.extend_from_slice(&(n as f32).to_be_bytes());
    }
    bytes.push(48);
    bytes.extend_from_slice(&1f32.to_be_bytes());
    bytes.extend_from_slice(&0.416f32.to_be_bytes());
    decode_limits(&bytes).unwrap()
}

struct FakeRuntime {
    mode: Option<Mode>,
    ready: bool,
    speed: Option<f64>,
    saved: Vec<String>,
    notices: Vec<String>,
    fail_save: bool,
}
impl Default for FakeRuntime {
    fn default() -> Self {
        Self {
            mode: Some(Mode::Stationary),
            ready: true,
            speed: Some(0.),
            saved: vec![],
            notices: vec![],
            fail_save: false,
        }
    }
}
impl Runtime for FakeRuntime {
    fn mode(&mut self, _: f64) -> Result<Option<Mode>> {
        Ok(self.mode)
    }
    fn ready(&mut self) -> Result<bool> {
        Ok(self.ready)
    }
    fn speed(&mut self) -> Result<Option<f64>> {
        Ok(self.speed)
    }
    fn save(&mut self, p: &str, _: u64) -> Result<()> {
        if self.fail_save {
            return fail("save failed");
        }
        self.saved.push(p.into());
        Ok(())
    }
    fn notify(&mut self, _: &str, title: &str, _: &str, _: &str) {
        self.notices.push(title.into());
    }
    fn log(&self, _: &str) {}
}
struct FakeSession {
    reads: Vec<Limits>,
    writes: Rc<RefCell<Vec<Vec<u8>>>>,
    identified: bool,
    identify_fails: bool,
}
impl Session for FakeSession {
    fn identify(&mut self, _: &Config) -> Result<String> {
        if self.identify_fails {
            return fail("wrong identity");
        }
        self.identified = true;
        Ok("TUNU".into())
    }
    fn read_limits(&mut self) -> Result<Limits> {
        assert!(self.identified);
        if self.reads.is_empty() {
            return fail("no response");
        }
        Ok(self.reads.remove(0))
    }
    fn apply(
        &mut self,
        config: &Config,
        packet: &[u8],
        scale: f64,
        guard: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        assert!(self.identified);
        config.validate_packet(packet)?;
        guard()?;
        let mut bytes = packet.to_vec();
        bytes[5..9].copy_from_slice(&(scale as f32).to_be_bytes());
        config.validate_packet(&bytes)?;
        self.writes.borrow_mut().push(bytes);
        Ok(())
    }
}
fn run_fake(
    runtime: &mut FakeRuntime,
    reads: Vec<Limits>,
    identify_fails: bool,
) -> (Result<()>, Vec<Vec<u8>>) {
    let writes = Rc::new(RefCell::new(Vec::new()));
    let mut session = Some(FakeSession {
        reads,
        writes: writes.clone(),
        identified: false,
        identify_fails,
    });
    let result = execute(
        runtime,
        &Config::default(),
        Path::new("fixtures"),
        123,
        &mut || Ok(Box::new(session.take().unwrap())),
    );
    let packets = writes.borrow().clone();
    (result, packets)
}

#[test]
fn toggles_both_directions_and_preserves_scale() {
    for before in 0..2 {
        for scale in [0., 0.25] {
            let mut runtime = FakeRuntime {
                mode: Some(if scale == 0. {
                    Mode::Stationary
                } else {
                    Mode::Moving
                }),
                speed: Some(30.),
                ..Default::default()
            };
            let (rc, writes) = run_fake(
                &mut runtime,
                vec![
                    limits(before, scale),
                    limits(before, scale),
                    limits(1 - before, scale),
                ],
                false,
            );
            rc.unwrap();
            assert_eq!(writes.len(), 1);
            assert_eq!(&writes[0][5..9], &(scale as f32).to_be_bytes());
            assert_eq!(
                &writes[0][9..],
                &Config::default().profiles[1 - before].packet()[9..]
            );
            assert_eq!(
                runtime.saved.last().unwrap(),
                &Config::default().profiles[1 - before].name
            );
        }
    }
}
#[test]
fn identifies_looser_shared_caps_but_requires_exact_writeback() {
    let mut config = Config::default();
    for p in &mut config.profiles {
        p.values[2] = -5. / 3.6;
        p.values[7] = 15_000.;
    }
    for i in 0..2 {
        let mut live = limits(i, 0.);
        assert_eq!(config.identify_current(&live), Some(i));
        assert_eq!(config.classify(&live), None);
        live[7] = 15_000.;
        assert_eq!(config.identify_current(&live), Some(i));
        live[7] = 7_500.;
        assert_eq!(config.identify_current(&live), None);
    }
    config.profiles[1].values[2] = -4. / 3.6;
    assert_eq!(config.identify_current(&limits(0, 0.)), None);
}

#[test]
fn refuses_unknown_or_changed_limits_and_geometry() {
    for field in CONFIG_KEYS.into_iter().chain([10, 11, 12]) {
        let mut changed = limits(0, 0.);
        changed[field] += changed[field].abs().max(1.) * 0.1;
        for reads in [vec![changed], vec![limits(0, 0.), changed]] {
            let (rc, writes) = run_fake(&mut FakeRuntime::default(), reads, false);
            assert!(rc.is_err(), "field {field}");
            assert!(writes.is_empty());
        }
    }
}
#[test]
fn refuses_bad_identity_or_missing_readback() {
    for (reads, identity) in [
        (vec![], true),
        (vec![], false),
        (vec![limits(0, 0.)], false),
    ] {
        let (rc, writes) = run_fake(&mut FakeRuntime::default(), reads, identity);
        assert!(rc.is_err());
        assert!(writes.is_empty());
    }
}
#[test]
fn state_or_braking_changes_prevent_writes() {
    for ready in [false, true] {
        let mut runtime = FakeRuntime {
            ready,
            ..Default::default()
        };
        let scale = if ready { 0.25 } else { 0. };
        let (rc, writes) = run_fake(
            &mut runtime,
            vec![limits(0, scale), limits(0, scale)],
            false,
        );
        assert!(rc.is_err());
        assert!(writes.is_empty());
    }
    let mut latest = limits(0, 0.);
    latest[0] = 0.25;
    let (rc, writes) = run_fake(
        &mut FakeRuntime::default(),
        vec![limits(0, 0.), latest],
        false,
    );
    assert!(rc.is_err());
    assert!(writes.is_empty());
}
#[test]
fn no_write_below_qualifying_threshold_or_above_target_cap() {
    let mut runtime = FakeRuntime {
        mode: None,
        ..Default::default()
    };
    let (rc, writes) = run_fake(&mut runtime, vec![], false);
    rc.unwrap();
    assert!(writes.is_empty());
    assert!(runtime.notices.is_empty());
    let mut runtime = FakeRuntime {
        mode: Some(Mode::Moving),
        speed: Some(40.),
        ..Default::default()
    };
    let (rc, writes) = run_fake(&mut runtime, vec![limits(0, 0.2), limits(0, 0.2)], false);
    rc.unwrap();
    assert!(writes.is_empty());
    assert!(
        runtime
            .notices
            .iter()
            .any(|n| n == "Profile switch blocked")
    );
    let mut runtime = FakeRuntime {
        mode: Some(Mode::Moving),
        speed: None,
        ..Default::default()
    };
    let (rc, writes) = run_fake(&mut runtime, vec![limits(0, 0.2), limits(0, 0.2)], false);
    assert!(rc.is_err());
    assert!(writes.is_empty());
}
#[test]
fn allows_dynamic_battery_limits_but_checks_final_readback() {
    let mut dynamic = limits(0, 0.);
    dynamic[8] = -3.;
    dynamic[9] = 80.;
    let (rc, writes) = run_fake(
        &mut FakeRuntime::default(),
        vec![limits(0, 0.), dynamic, limits(1, 0.)],
        false,
    );
    rc.unwrap();
    assert_eq!(writes.len(), 1);
    let mut runtime = FakeRuntime::default();
    let (rc, writes) = run_fake(
        &mut runtime,
        vec![limits(0, 0.), limits(0, 0.), limits(0, 0.)],
        false,
    );
    assert!(rc.is_err());
    assert_eq!(writes.len(), 1);
    assert_eq!(runtime.saved.last().unwrap(), "unknown");
    let mut geometry = limits(1, 0.);
    geometry[12] += 0.1;
    let (rc, writes) = run_fake(
        &mut FakeRuntime::default(),
        vec![limits(0, 0.), limits(0, 0.), geometry],
        false,
    );
    assert!(rc.is_err());
    assert_eq!(writes.len(), 1);
}
#[test]
fn failed_state_save_prevents_application() {
    let mut runtime = FakeRuntime {
        fail_save: true,
        ..Default::default()
    };
    let (rc, writes) = run_fake(&mut runtime, vec![limits(0, 0.), limits(0, 0.)], false);
    assert!(rc.is_err());
    assert!(writes.is_empty());
}
#[test]
fn validates_packets_crc_and_frame_files() {
    assert_eq!(crc16(b"123456789"), 0x31c3);
    let config = Config::default();
    for (i, p) in config.profiles.iter().enumerate() {
        let packet = protocol::load_profile(
            &Path::new("fixtures").join(format!("{}.frames", p.name)),
            &config,
            i,
        )
        .unwrap();
        assert_eq!(packet, p.packet());
        for index in [0, 1, 2, 3, 4, 9, 20, 36] {
            let mut corrupt = packet.clone();
            corrupt[index] ^= 1;
            assert!(config.validate_packet(&corrupt).is_err());
        }
        for scale in [f32::NAN, f32::INFINITY, -0.1, 1.1] {
            let mut corrupt = packet.clone();
            corrupt[5..9].copy_from_slice(&scale.to_be_bytes());
            assert!(config.validate_packet(&corrupt).is_err());
        }
        assert!(config.validate_packet(&packet[..36]).is_err());
    }
}
#[test]
fn firmware_identity_and_pin() {
    let mut config = Config::default();
    let packet = [vec![0, 7, 1], b"TUNU\0".to_vec(), vec![0xab; 12]].concat();
    assert!(protocol::identify(&packet, &config).is_ok());
    config.uuid = "abababababababababababab".into();
    config.hardware = Some("TUNU".into());
    config.major = Some(7);
    config.minor = Some(1);
    assert!(protocol::identify(&packet, &config).is_ok());
    config.minor = Some(2);
    assert!(protocol::identify(&packet, &config).is_err());
    config.minor = Some(1);
    config.uuid = "ffffffffffffffffffffffff".into();
    assert!(protocol::identify(&packet, &config).is_err());
    for packet in [
        vec![],
        vec![0; 15],
        vec![91; 50],
        [vec![0, 5, 1], b"TUNU\0".to_vec(), vec![0; 12]].concat(),
    ] {
        assert!(protocol::identify(&packet, &Config::default()).is_err());
    }
}
#[test]
fn malformed_limits_never_classify() {
    for packet in [vec![], vec![91; 49], vec![91; 51], vec![0; 50]] {
        assert!(decode_limits(&packet).is_err());
    }
    for i in 0..15 {
        let mut l = limits(0, 0.);
        l[i] = f64::NAN;
        if CONFIG_KEYS.contains(&i) || GEOMETRY_KEYS.contains(&i) || i == 0 {
            assert_eq!(Config::default().classify(&l), None, "{i}");
        }
    }
}
