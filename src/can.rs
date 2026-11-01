// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{
    Result, fail,
    protocol::{self, Config, Limits},
};
use std::{
    ffi::CString,
    io, mem,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    time::{Duration, Instant},
};

pub trait Session {
    fn identify(&mut self, config: &Config) -> Result<String>;
    fn read_limits(&mut self) -> Result<Limits>;
    fn apply(
        &mut self,
        config: &Config,
        packet: &[u8],
        scale: f64,
        guard: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()>;
}

pub struct Can {
    fd: OwnedFd,
    identified: bool,
}

impl Can {
    pub fn open(interface: &str) -> Result<Self> {
        let name = CString::new(interface)?;
        // The descriptor is owned immediately, including all error paths below.
        let raw = unsafe {
            libc::socket(
                libc::AF_CAN,
                libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                libc::CAN_RAW,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let filters = [
            libc::can_filter {
                can_id: 0x800000fe,
                can_mask: 0xc00000ff,
            },
            libc::can_filter {
                can_id: 0x80000946,
                can_mask: 0xdfffffff,
            },
        ];
        if unsafe {
            libc::setsockopt(
                raw,
                libc::SOL_CAN_RAW,
                libc::CAN_RAW_FILTER,
                filters.as_ptr().cast(),
                mem::size_of_val(&filters) as _,
            )
        } < 0
        {
            return Err(io::Error::last_os_error().into());
        }
        let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
        if index == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut address: libc::sockaddr_can = unsafe { mem::zeroed() };
        address.can_family = libc::AF_CAN as _;
        address.can_ifindex = index as _;
        if unsafe {
            libc::bind(
                raw,
                (&address as *const libc::sockaddr_can).cast(),
                mem::size_of_val(&address) as _,
            )
        } < 0
        {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self {
            fd,
            identified: false,
        })
    }

    fn drain(&self, deadline: Instant) -> Result<()> {
        let mut raw = [0u8; 72];
        for _ in 0..256 {
            if Instant::now() >= deadline {
                return fail("receive deadline exceeded");
            }
            let n =
                unsafe { libc::recv(self.fd.as_raw_fd(), raw.as_mut_ptr().cast(), raw.len(), 0) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::WouldBlock {
                    return Ok(());
                }
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e.into());
                }
            }
        }
        fail("stale frame drain limit exceeded")
    }

    fn recv(&self, deadline: Instant) -> Result<(u32, Vec<u8>)> {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return fail("receive deadline exceeded");
            }
            let mut poll = libc::pollfd {
                fd: self.fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let n = unsafe {
                libc::poll(
                    &mut poll,
                    1,
                    remaining.as_millis().max(1).min(i32::MAX as u128) as i32,
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e.into());
            }
            if n == 0 {
                return fail("receive deadline exceeded");
            }
            let mut raw = [0u8; 72];
            let n =
                unsafe { libc::recv(self.fd.as_raw_fd(), raw.as_mut_ptr().cast(), raw.len(), 0) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) {
                    continue;
                }
                return Err(e.into());
            }
            if n != 16 || raw[4] > 8 {
                return fail("invalid classic CAN frame");
            }
            let id = u32::from_ne_bytes(raw[..4].try_into()?);
            if id & 0xe0000000 != 0x80000000 {
                return Ok((u32::MAX, vec![]));
            }
            return Ok((id & 0x1fffffff, raw[8..8 + raw[4] as usize].to_vec()));
        }
    }

    fn send(&self, kind: u32, data: &[u8]) -> Result<()> {
        if data.len() > 8 {
            return fail("oversized CAN payload");
        }
        let mut raw = [0u8; 16];
        raw[..4].copy_from_slice(&(0x80000046 | (kind << 8)).to_ne_bytes());
        raw[4] = data.len() as u8;
        raw[8..8 + data.len()].copy_from_slice(data);
        // Never retry a write: a partial operation must not become a second application.
        if unsafe { libc::send(self.fd.as_raw_fd(), raw.as_ptr().cast(), raw.len(), 0) } != 16 {
            return fail(format!(
                "CAN write failed; not retried: {}",
                io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    fn wait_live(&self) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(1);
        self.drain(deadline)?;
        for _ in 0..256 {
            let (id, data) = self.recv(deadline)?;
            if id == 0x946 && data.len() == 8 {
                return Ok(());
            }
        }
        fail("liveness frame budget exceeded")
    }

    fn request(&self, op: u8) -> Result<Vec<u8>> {
        if ![0, 91].contains(&op) {
            return fail("only read-only opcodes 0 and 91 permitted");
        }
        let deadline = Instant::now() + Duration::from_millis(750);
        self.drain(deadline)?;
        self.send(8, &[254, 0, op])?;
        let mut reply = Reply::default();
        for _ in 0..256 {
            let (id, data) = self.recv(deadline)?;
            if let Some(packet) = reply.accept(id, &data, op)? {
                return Ok(packet);
            }
        }
        fail("response frame budget exceeded")
    }
}

#[derive(Default)]
struct Reply {
    packet: Vec<u8>,
}
impl Reply {
    fn accept(&mut self, id: u32, data: &[u8], op: u8) -> Result<Option<Vec<u8>>> {
        if id == u32::MAX || id & 255 != 254 {
            return Ok(None);
        }
        match id >> 8 {
            5 | 6 => {
                let head = if id >> 8 == 5 { 1 } else { 2 };
                if data.len() <= head {
                    return fail("short fragment");
                }
                let offset = if head == 1 {
                    data[0] as usize
                } else {
                    u16::from_be_bytes(data[..2].try_into()?) as usize
                };
                if offset != self.packet.len() || self.packet.len() + data.len() - head > 512 {
                    return fail("fragment offset / capacity mismatch");
                }
                self.packet.extend_from_slice(&data[head..]);
            }
            7 => {
                if data.len() != 6 || data[..2] != [70, 1] {
                    return fail("unexpected response sender or mode");
                }
                let size = u16::from_be_bytes(data[2..4].try_into()?) as usize;
                let crc = u16::from_be_bytes(data[4..6].try_into()?);
                if self.packet.is_empty()
                    || size != self.packet.len()
                    || crc != protocol::crc16(&self.packet)
                {
                    return fail("response length / CRC mismatch");
                }
                if self.packet[0] == op {
                    return Ok(Some(mem::take(&mut self.packet)));
                }
                self.packet.clear();
            }
            8 => {
                if data.len() < 3 || data[..2] != [70, 1] || !self.packet.is_empty() {
                    return fail("unexpected short response");
                }
                if data[2] == op {
                    return Ok(Some(data[2..].to_vec()));
                }
            }
            _ => (),
        }
        Ok(None)
    }
}

impl Session for Can {
    fn identify(&mut self, config: &Config) -> Result<String> {
        self.identified = false;
        self.wait_live()?;
        let identity = protocol::identify(&self.request(0)?, config)?;
        self.identified = true;
        Ok(identity)
    }
    fn read_limits(&mut self) -> Result<Limits> {
        if !self.identified {
            return fail("same-session identification required");
        }
        protocol::decode_limits(&self.request(91)?)
    }
    fn apply(
        &mut self,
        config: &Config,
        packet: &[u8],
        scale: f64,
        guard: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        if !self.identified {
            return fail("same-session identification required");
        }
        config.validate_packet(packet)?;
        if !scale.is_finite() || !(0. ..=1.).contains(&scale) {
            return fail("braking scale out of range");
        }
        let mut packet = packet.to_vec();
        packet[5..9].copy_from_slice(&(scale as f32).to_be_bytes());
        config.validate_packet(&packet)?;
        for offset in (0..packet.len()).step_by(7) {
            let mut data = vec![offset as u8];
            data.extend_from_slice(&packet[offset..(offset + 7).min(packet.len())]);
            guard()?;
            self.send(5, &data)?;
        }
        let mut data = vec![254, 0, 0, 37];
        data.extend_from_slice(&protocol::crc16(&packet).to_be_bytes());
        guard()?;
        self.send(7, &data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn socket_transport_roundtrip_and_ram_only_write() {
        use std::os::unix::net::UnixDatagram;
        let (ours, peer) = UnixDatagram::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut can = Can {
            fd: ours.into(),
            identified: false,
        };
        assert!(can.read_limits().is_err());
        let task = std::thread::spawn(move || {
            let frame = |id: u32, data: &[u8]| {
                let mut f = [0u8; 16];
                f[..4].copy_from_slice(&(id | 0x80000000).to_ne_bytes());
                f[4] = data.len() as u8;
                f[8..8 + data.len()].copy_from_slice(data);
                f
            };
            std::thread::sleep(Duration::from_millis(20));
            peer.send(&frame(0x946, &[0; 8])).unwrap();
            let mut f = [0; 16];
            peer.recv(&mut f).unwrap();
            assert_eq!(&f[8..11], &[254, 0, 0]);
            let firmware = [vec![0, 7, 1], b"TUNU\0".to_vec(), vec![0xab; 12]].concat();
            for (i, part) in firmware.chunks(7).enumerate() {
                let mut data = vec![(i * 7) as u8];
                data.extend_from_slice(part);
                peer.send(&frame(0x5fe, &data)).unwrap();
            }
            let crc = protocol::crc16(&firmware);
            peer.send(&frame(
                0x7fe,
                &[70, 1, 0, firmware.len() as u8, (crc >> 8) as u8, crc as u8],
            ))
            .unwrap();
            let mut packet = Vec::new();
            for _ in 0..6 {
                peer.recv(&mut f).unwrap();
                assert_eq!(u32::from_ne_bytes(f[..4].try_into().unwrap()), 0x80000546);
                assert_eq!(f[8] as usize, packet.len());
                packet.extend_from_slice(&f[9..8 + f[4] as usize]);
            }
            peer.recv(&mut f).unwrap();
            assert_eq!(u32::from_ne_bytes(f[..4].try_into().unwrap()), 0x80000746);
            assert_eq!(&f[8..12], &[254, 0, 0, 37]);
            assert_eq!(
                u16::from_be_bytes(f[12..14].try_into().unwrap()),
                protocol::crc16(&packet)
            );
            assert_eq!(&packet[..5], &[49, 0, 0, 1, 0]);
            assert_eq!(&packet[5..9], &0.25f32.to_be_bytes());
            Config::default().validate_packet(&packet).unwrap();
        });
        let config = Config::default();
        can.identify(&config).unwrap();
        let mut guarded = 0;
        can.apply(&config, &config.profiles[1].packet(), 0.25, &mut || {
            guarded += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(guarded, 7);
        task.join().unwrap();
    }
    #[test]
    fn reassemble_and_validate() {
        let mut r = Reply::default();
        assert!(r.accept(0x946, &[0; 8], 91).unwrap().is_none());
        r.accept(0x5fe, &[0, 91, 1, 2], 91).unwrap();
        let crc = protocol::crc16(&[91, 1, 2]);
        assert_eq!(
            r.accept(0x7fe, &[70, 1, 0, 3, (crc >> 8) as u8, crc as u8], 91)
                .unwrap(),
            Some(vec![91, 1, 2])
        );
    }
    #[test]
    fn rejects_corrupt_fragments() {
        for (id, data) in [
            (0x5fe, vec![]),
            (0x5fe, vec![1, 91]),
            (0x7fe, vec![70, 1, 0, 0, 0, 0]),
            (0x8fe, vec![69, 1, 91]),
        ] {
            assert!(Reply::default().accept(id, &data, 91).is_err());
        }
        let mut r = Reply::default();
        r.accept(0x5fe, &[0, 91], 91).unwrap();
        assert!(r.accept(0x7fe, &[70, 1, 0, 1, 0, 0], 91).is_err());
    }
}
