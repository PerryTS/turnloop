//! What a TCP socket's readiness promises, on every Unix backend.
//!
//! A read that leaves room in its buffer ends a socket's cached readiness, and
//! write readiness is only asked for once a write has to wait. Neither may lose
//! bytes, the end of the stream, an error or a waiting write, and neither may
//! wake the loop when there is nothing to do.
#![deny(unsafe_op_in_unsafe_fn)]
#![cfg(all(
    not(loom),
    any(
        target_vendor = "apple",
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd"
    )
))]
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, Shutdown, TcpListener, TcpStream},
    os::fd::AsRawFd,
    time::{Duration, Instant},
};
use turnloop::*;

const READ: Token = Token(1);
const WRITE: Token = Token(2);
const LIMIT: Duration = Duration::from_secs(10);

/// A loop owning one end of a connection, and the blocking other end.
fn pair(pooled_buffer_size: usize) -> (Loop, Handle, TcpStream) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
    let peer = TcpStream::connect(listener.local_addr().expect("address")).expect("connect");
    let (own, _) = listener.accept().expect("accept");
    for s in [&peer, &own] {
        s.set_nodelay(true).expect("nodelay");
    }
    peer.set_read_timeout(Some(LIMIT)).expect("timeout");
    let mut l = Loop::new(Config {
        pooled_buffer_size,
        ..Config::default()
    })
    .expect("loop");
    let h = l
        .attach(Detached::from_fd(own.into()).expect("adopt"), Token(0))
        .expect("attach");
    (l, h, peer)
}

/// Everything the socket still delivers: its bytes, then the end or an error.
fn drain(l: &mut Loop, h: Handle, multishot: bool) -> (Vec<u8>, Result<()>) {
    let mut out = Completions::default();
    let mut got = Vec::new();
    let until = l.now() + LIMIT;
    let next = |l: &mut Loop| {
        if multishot {
            l.read_start(h, READ).expect("read");
        } else {
            l.read(h, ReadBuf::Pooled, READ).expect("read");
        }
    };
    next(l);
    loop {
        assert!(l.now() < until, "stuck after {} bytes", got.len());
        l.turn(Timeout::Until(until), &mut out).expect("turn");
        for c in out.drain() {
            match c.result {
                OpResult::Read { lease: Some(b), .. } => {
                    got.extend_from_slice(b.as_slice());
                    drop(b);
                    if !multishot {
                        next(l);
                    }
                }
                OpResult::Eof => return (got, Ok(())),
                OpResult::Err(e) => return (got, Err(e)),
                other => panic!("unexpected {other:?}"),
            }
        }
    }
}

#[test]
fn an_answered_request_leaves_the_loop_asleep() {
    let (mut l, h, mut peer) = pair(4096);
    let mut out = Completions::default();
    let mut waits = 0;
    for round in 0..20 {
        peer.write_all(b"question").expect("question");
        l.read(h, ReadBuf::Pooled, READ).expect("read");
        l.write(h, WriteBuf::Owned(b"answer".to_vec()), WRITE)
            .expect("write");
        let until = l.now() + LIMIT;
        let mut done = 0;
        while done < 2 {
            assert!(l.now() < until, "round {round} is stuck");
            l.turn(Timeout::Until(until), &mut out).expect("turn");
            done += out.drain().count();
        }
        let mut answer = [0; 6];
        peer.read_exact(&mut answer).expect("answer");
        assert_eq!(&answer, b"answer");
        // The next read waits; nothing the peer did since then is news.
        let idle = l.read(h, ReadBuf::Pooled, READ).expect("idle read");
        let start = Instant::now();
        let until = l.now() + Duration::from_millis(20);
        while l.now() < until {
            let info = l.turn(Timeout::Until(until), &mut out).expect("turn");
            assert_eq!(out.drain().count(), 0, "round {round}");
            waits += info.os_waits;
        }
        assert!(start.elapsed() >= Duration::from_millis(19));
        assert!(l.cancel(idle));
        let until = l.now() + LIMIT;
        let mut ended = false;
        while !ended {
            assert!(l.now() < until, "cancellation never came");
            l.turn(Timeout::Until(until), &mut out).expect("turn");
            ended = out.drain().count() > 0;
        }
    }
    // One wait per round, with room for a timer that fires a little early.
    assert!(waits <= 24, "{waits} waits in 20 idle rounds");
}

#[test]
fn the_end_right_after_the_bytes_is_not_lost() {
    for multishot in [false, true] {
        for round in 0..200u32 {
            let (mut l, h, mut peer) = pair(64);
            // Below, exactly at and above one buffer, and several of them.
            let size = [1, 63, 64, 65, 128, 1000][round as usize % 6];
            let bytes: Vec<u8> = (0..size).map(|i| (i * 7 + round as usize) as u8).collect();
            let sent = bytes.clone();
            let late = round % 3;
            let t = std::thread::spawn(move || {
                peer.write_all(&sent).expect("bytes");
                if late == 1 {
                    std::thread::yield_now();
                } else if late == 2 {
                    std::thread::sleep(Duration::from_micros(u64::from(round) * 3));
                }
                peer.shutdown(Shutdown::Write).expect("end");
                peer
            });
            let (got, end) = drain(&mut l, h, multishot);
            assert!(end.is_ok(), "round {round}: {end:?}");
            assert_eq!(got, bytes, "round {round}");
            t.join().expect("peer");
        }
    }
}

#[test]
fn bytes_in_many_small_pieces_all_arrive() {
    for multishot in [false, true] {
        let (mut l, h, mut peer) = pair(256);
        let bytes: Vec<u8> = (0..200_000u32).map(|i| (i ^ (i >> 8)) as u8).collect();
        let sent = bytes.clone();
        let t = std::thread::spawn(move || {
            let (mut at, mut step) = (0, 1);
            while at < sent.len() {
                let end = (at + step).min(sent.len());
                peer.write_all(&sent[at..end]).expect("piece");
                at = end;
                step = step * 5 % 1021 + 1;
            }
        });
        let (got, end) = drain(&mut l, h, multishot);
        t.join().expect("peer");
        assert!(end.is_ok(), "{end:?}");
        assert!(got == bytes, "{} of {} bytes", got.len(), bytes.len());
    }
}

/// A read stops in front of urgent data although more bytes follow.
#[test]
fn bytes_behind_urgent_data_are_read() {
    for multishot in [false, true] {
        // The bytes arrive while the loop reads, before it reads, or all at
        // once while it already waits: then one event announces everything.
        for arrive in ["during", "before", "waiting"] {
            let (mut l, h, mut peer) = pair(4096);
            let mut out = Completions::default();
            let next = |l: &mut Loop| {
                if multishot {
                    l.read_start(h, READ).expect("read");
                } else {
                    l.read(h, ReadBuf::Pooled, READ).expect("read");
                }
            };
            if arrive == "waiting" {
                next(&mut l);
                l.turn(Timeout::After(Duration::from_millis(5)), &mut out)
                    .expect("turn");
                assert_eq!(out.drain().count(), 0);
            }
            let urgent = |s: &TcpStream| {
                // SAFETY: live socket and one initialized byte.
                let n =
                    unsafe { libc::send(s.as_raw_fd(), b"!".as_ptr().cast(), 1, libc::MSG_OOB) };
                assert_eq!(n, 1, "urgent byte");
            };
            peer.write_all(b"before").expect("before");
            urgent(&peer);
            peer.write_all(b"behind").expect("behind");
            if arrive != "during" {
                std::thread::sleep(Duration::from_millis(20));
            }
            // The peer stays open and silent: no further event may be needed
            // for the bytes already sent.
            let mut got = Vec::new();
            let until = l.now() + LIMIT;
            if arrive != "waiting" {
                next(&mut l);
            }
            while got.len() < 12 {
                assert!(l.now() < until, "{arrive}: stuck after {got:?}");
                l.turn(Timeout::Until(until), &mut out).expect("turn");
                for c in out.drain() {
                    match c.result {
                        OpResult::Read { lease: Some(b), .. } => {
                            got.extend_from_slice(b.as_slice());
                            if !multishot {
                                next(&mut l);
                            }
                        }
                        other => panic!("unexpected {other:?} after {got:?}"),
                    }
                }
            }
            assert_eq!(got, b"beforebehind");
            drop(peer);
        }
    }
}

#[test]
fn a_write_that_has_to_wait_finishes() {
    let (mut l, h, mut peer) = pair(4096);
    let mut out = Completions::default();
    // Twice, so that a second wait is announced as well as the first.
    for round in 0..3u8 {
        let bytes: Vec<u8> = (0..12_000_000u32).map(|i| (i >> 3) as u8 ^ round).collect();
        l.write(h, WriteBuf::Owned(bytes.clone()), WRITE)
            .expect("write");
        let mut other = peer.try_clone().expect("clone");
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            let mut got = vec![0; 12_000_000];
            other.read_exact(&mut got).expect("bytes");
            got
        });
        let until = l.now() + LIMIT;
        let mut wrote = None;
        while wrote.is_none() {
            assert!(l.now() < until, "round {round}: the write never finished");
            l.turn(Timeout::Until(until), &mut out).expect("turn");
            for c in out.drain() {
                match c.result {
                    OpResult::Wrote(n) => wrote = Some(n),
                    other => panic!("unexpected {other:?}"),
                }
            }
        }
        assert_eq!(wrote, Some(bytes.len()));
        assert!(t.join().expect("peer") == bytes, "round {round}");
    }
    peer.write_all(b"still reads").expect("bytes");
    drop(peer);
    let (got, end) = drain(&mut l, h, false);
    assert!(end.is_ok() && got == b"still reads", "{got:?} {end:?}");
}

#[test]
fn a_reset_is_reported_to_reads_and_waiting_writes() {
    for waiting_write in [false, true] {
        let (mut l, h, mut peer) = pair(4096);
        let mut out = Completions::default();
        let until = l.now() + LIMIT;
        if waiting_write {
            l.write(h, WriteBuf::Owned(vec![7; 12_000_000]), WRITE)
                .expect("write");
        } else {
            peer.write_all(b"last").expect("bytes");
            l.read(h, ReadBuf::Pooled, READ).expect("read");
            while out.drain().count() == 0 {
                l.turn(Timeout::Until(until), &mut out).expect("turn");
            }
            l.read(h, ReadBuf::Pooled, READ).expect("read");
        }
        l.turn(Timeout::After(Duration::from_millis(20)), &mut out)
            .expect("turn");
        assert_eq!(out.drain().count(), 0);
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        // SAFETY: live socket, initialized option of the stated length.
        let n = unsafe {
            libc::setsockopt(
                peer.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                (&raw const linger).cast(),
                std::mem::size_of_val(&linger) as libc::socklen_t,
            )
        };
        assert_eq!(n, 0, "linger");
        drop(peer);
        let mut error = None;
        while error.is_none() {
            assert!(l.now() < until, "the reset was never reported");
            l.turn(Timeout::Until(until), &mut out).expect("turn");
            for c in out.drain() {
                match c.result {
                    OpResult::Err(e) => error = Some(e),
                    other => panic!("unexpected {other:?}"),
                }
            }
        }
        let os = error.and_then(|e| e.os);
        assert!(
            os == Some(libc::ECONNRESET) || (waiting_write && os == Some(libc::EPIPE)),
            "{error:?}"
        );
    }
}
