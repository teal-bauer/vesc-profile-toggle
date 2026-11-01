// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::{net::TcpListener, thread, time::Instant};

fn fake_redis(replies: Vec<Vec<Option<&'static str>>>) -> (Live, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let task = thread::spawn(move || {
        let (peer, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(peer);
        for reply in replies {
            let request =
                read_reply(&mut reader, Instant::now() + Duration::from_secs(2), 0).unwrap();
            assert_eq!(request[0], "HMGET");
            assert_eq!(request.as_array().unwrap().len() - 2, reply.len());
            let mut body = format!("*{}\r\n", reply.len());
            for value in reply {
                match value {
                    Some(s) => body.push_str(&format!("${}\r\n{s}\r\n", s.len())),
                    None => body.push_str("$-1\r\n"),
                }
            }
            reader.get_mut().write_all(body.as_bytes()).unwrap();
        }
    });
    (
        Live {
            directory: PathBuf::new(),
            redis: Some(BufReader::new(stream)),
        },
        task,
    )
}

#[test]
fn qualifies_only_observed_zero_speed_and_rpm() {
    for speed in [Some("0"), None, Some(""), Some("NaN")] {
        let mut replies = vec![
            vec![Some("ready-to-drive"), Some("on"), Some("on"), Some("on")],
            vec![speed, Some("0")],
        ];
        if speed != Some("0") {
            replies.push(vec![speed]);
        }
        let (mut live, task) = fake_redis(replies);
        assert_eq!(
            live.mode(25.).unwrap(),
            if speed == Some("0") {
                Some(Mode::Stationary)
            } else {
                None
            }
        );
        task.join().unwrap();
    }
    let (mut live, task) = fake_redis(vec![
        vec![Some("stand-by"), None, Some("off"), Some("off")],
        vec![None, None],
    ]);
    assert_eq!(live.mode(25.).unwrap(), None);
    task.join().unwrap();
    let (mut live, task) = fake_redis(vec![
        vec![Some("ready-to-drive"), Some("on"), Some("off"), Some("off")],
        vec![Some("30"), Some("900")],
        vec![Some("30")],
    ]);
    assert_eq!(live.mode(25.).unwrap(), Some(Mode::Moving));
    task.join().unwrap();
}

#[test]
fn rejects_oversized_redis_response_without_allocating() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut peer, _) = listener.accept().unwrap();
    peer.write_all(b"$999999999\r\n").unwrap();
    assert!(
        read_reply(
            &mut BufReader::new(stream),
            Instant::now() + Duration::from_secs(1),
            0
        )
        .is_err()
    );
}
