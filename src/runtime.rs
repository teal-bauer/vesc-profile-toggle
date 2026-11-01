// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{Result, fail};
use serde_json::{Value, json};
use std::{
    ffi::CString,
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    os::fd::AsRawFd,
    path::PathBuf,
    time::Duration,
};

pub trait Runtime {
    fn mode(&mut self, threshold: f64) -> Result<Option<Mode>>;
    fn ready(&mut self) -> Result<bool>;
    fn speed(&mut self) -> Result<Option<f64>>;
    fn save(&mut self, profile: &str, stamp: u64) -> Result<()>;
    fn notify(&mut self, phase: &str, title: &str, body: &str, severity: &str);
    fn log(&self, text: &str);
}
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode {
    Stationary,
    Moving,
}

pub struct Live {
    pub directory: PathBuf,
    redis: Option<BufReader<TcpStream>>,
}
impl Live {
    pub fn new() -> Self {
        Self {
            directory: std::env::var_os("VESC_PROFILE_STATE_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| "/run/vesc-profile-toggle".into()),
            redis: None,
        }
    }
    fn command(&mut self, args: &[&str]) -> Result<Value> {
        if self.redis.is_none() {
            let address: SocketAddr = std::env::var("VESC_REDIS_ADDR")
                .unwrap_or_else(|_| "127.0.0.1:6379".into())
                .parse()?;
            let stream = TcpStream::connect_timeout(&address, Duration::from_millis(400))?;
            stream.set_nodelay(true)?;
            self.redis = Some(BufReader::new(stream));
        }
        let reader = self.redis.as_mut().unwrap();
        // One absolute deadline covers the entire command, including a slow reply.
        let deadline = std::time::Instant::now() + Duration::from_millis(400);
        reader
            .get_ref()
            .set_write_timeout(Some(Duration::from_millis(400)))?;
        let mut request = format!("*{}\r\n", args.len());
        for arg in args {
            request.push_str(&format!("${}\r\n{arg}\r\n", arg.len()));
        }
        reader.get_mut().write_all(request.as_bytes())?;
        read_reply(reader, deadline, 0)
    }
    fn hmget(&mut self, hash: &str, fields: &[&str]) -> Result<Vec<String>> {
        let mut args = vec!["HMGET", hash];
        args.extend_from_slice(fields);
        let reply = self.command(&args)?;
        let values = reply.as_array().ok_or("invalid HMGET reply")?;
        if values.len() != fields.len() {
            return fail("invalid HMGET reply length");
        }
        values
            .iter()
            .map(|v| {
                if v.is_null() {
                    Ok(String::new())
                } else {
                    Ok(v.as_str().ok_or("invalid hash value")?.to_owned())
                }
            })
            .collect()
    }
    pub fn power(&mut self) -> Result<String> {
        Ok(self
            .command(&["HGET", "vehicle", "engine-power"])?
            .as_str()
            .unwrap_or("")
            .to_owned())
    }
    pub fn previous(&self) -> Result<u64> {
        match fs::read_to_string(self.directory.join("state")) {
            Ok(text) => Ok(text
                .split_whitespace()
                .nth(1)
                .ok_or("invalid saved state")?
                .parse()?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(e) => Err(e.into()),
        }
    }
    pub fn lock(&self) -> Result<File> {
        fs::create_dir_all(&self.directory)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.directory.join("lock"))?;
        let start = std::time::Instant::now();
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(file);
            }
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::WouldBlock {
                return Err(e.into());
            }
            if start.elapsed() >= Duration::from_secs(2) {
                return fail("another profile operation is still running");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn read_reply(
    reader: &mut BufReader<TcpStream>,
    deadline: std::time::Instant,
    depth: usize,
) -> Result<Value> {
    if depth > 1 {
        return fail("nested Redis reply");
    }
    let remaining = deadline
        .checked_duration_since(std::time::Instant::now())
        .ok_or("Redis deadline exceeded")?;
    reader.get_ref().set_read_timeout(Some(remaining))?;
    let mut line = Vec::new();
    reader.take(1025).read_until(b'\n', &mut line)?;
    if line.len() > 1024 || line.len() < 3 || !line.ends_with(b"\r\n") {
        return fail("invalid Redis reply");
    }
    let text = std::str::from_utf8(&line[1..line.len() - 2])?;
    match line[0] {
        b'-' => fail(format!("Redis: {text}")),
        b'+' => Ok(Value::String(text.to_owned())),
        b':' => Ok(Value::Number(text.parse::<i64>()?.into())),
        b'$' => {
            let length = text.parse::<i64>()?;
            if length == -1 {
                return Ok(Value::Null);
            }
            if !(0..=65536).contains(&length) {
                return fail("oversized Redis value");
            }
            let mut data = vec![0; length as usize + 2];
            reader.read_exact(&mut data)?;
            if !data.ends_with(b"\r\n") {
                return fail("invalid Redis bulk string");
            }
            data.truncate(length as usize);
            Ok(Value::String(String::from_utf8(data)?))
        }
        b'*' => {
            let count = text.parse::<i64>()?;
            if !(0..=16).contains(&count) {
                return fail("oversized Redis array");
            }
            let mut values = Vec::new();
            for _ in 0..count {
                values.push(read_reply(reader, deadline, depth + 1)?);
            }
            Ok(Value::Array(values))
        }
        _ => fail("invalid Redis reply type"),
    }
}

fn speed_value(text: &str) -> Option<f64> {
    text.parse::<f64>().ok().filter(|v| v.is_finite())
}

impl Runtime for Live {
    fn mode(&mut self, threshold: f64) -> Result<Option<Mode>> {
        let v = self.hmget(
            "vehicle",
            &["state", "engine-power", "brake:left", "brake:right"],
        )?;
        let e = self.hmget("engine-ecu", &["speed", "rpm"])?;
        if v == ["ready-to-drive", "on", "on", "on"] && e == ["0", "0"] {
            return Ok(Some(Mode::Stationary));
        }
        if v[0] == "ready-to-drive" && self.speed()?.is_some_and(|s| s >= threshold) {
            return Ok(Some(Mode::Moving));
        }
        Ok(None)
    }
    fn ready(&mut self) -> Result<bool> {
        let v = self.hmget(
            "vehicle",
            &["state", "engine-power", "brake:left", "brake:right"],
        )?;
        let e = self.hmget("engine-ecu", &["speed", "rpm"])?;
        Ok(v == ["ready-to-drive", "on", "on", "on"] && e == ["0", "0"])
    }
    fn speed(&mut self) -> Result<Option<f64>> {
        Ok(speed_value(&self.hmget("engine-ecu", &["speed"])?[0]))
    }
    fn save(&mut self, profile: &str, stamp: u64) -> Result<()> {
        let temporary = self.directory.join("state.new");
        let mut file = File::create(&temporary)?;
        writeln!(file, "{profile} {stamp}")?;
        file.sync_all()?;
        fs::rename(temporary, self.directory.join("state"))?;
        Ok(())
    }
    fn notify(&mut self, phase: &str, title: &str, body: &str, severity: &str) {
        let message = json!({"source":"vesc-profile", "id":phase, "title":title.chars().take(120).collect::<String>(),
            "body":body.chars().take(512).collect::<String>(), "severity":severity, "ttl_ms":10000}).to_string();
        if let Err(e) = self.command(&["PUBLISH", "scootui:notification", &message]) {
            self.log(&format!("Notification unavailable: {e}"));
        }
    }
    fn log(&self, text: &str) {
        eprintln!("{text}");
        if let Ok(text) = CString::new(text) {
            // syslog copies the message; neither format nor ident point to temporary storage.
            unsafe {
                libc::openlog(
                    c"vesc-profile-toggle".as_ptr(),
                    libc::LOG_PID,
                    libc::LOG_USER,
                );
                libc::syslog(libc::LOG_INFO, c"%s".as_ptr(), text.as_ptr());
            }
        }
    }
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
