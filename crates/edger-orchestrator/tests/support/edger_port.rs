//! The port of an `edger` binary that a test starts, and the wait until that
//! process, and not another one, is the one that answers there.
//!
//! A test that starts an sqld takes its two ports from here too, and keeps them
//! as long as that sqld lives (EDG-205).
//!
//! Included with `#[path]` by each test that starts the binary, so a single
//! target does not use every item. The tests of this file live in
//! `leadership_handover.rs`.
#![allow(dead_code)]

use std::fs;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// EdgeR writes it after it opened its port.
const LISTENING: &str = "edger listening";
const TAKEN: &str = "Address already in use";

/// A free port of the loopback, kept for the test while a clone of it lives.
///
/// The socket is bound and never listens. The kernel then gives the port to no
/// one that asks for any free port, and a program that asks for this one with
/// `SO_REUSEADDR`, as EdgeR and sqld do, still opens it.
#[derive(Clone, Debug)]
pub struct Port {
    number: u16,
    _held: Arc<tokio::net::TcpSocket>,
}

impl Port {
    pub fn free() -> Self {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_reuseaddr(true).unwrap();
        socket
            .bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .unwrap();
        Self {
            number: socket.local_addr().unwrap().port(),
            _held: Arc::new(socket),
        }
    }

    pub fn number(&self) -> u16 {
        self.number
    }
}

/// What a process that ended wrote, for the message of the test that fails.
pub fn text_of(log: &Path) -> String {
    match fs::read(log) {
        Ok(text) => String::from_utf8_lossy(&text).into_owned(),
        Err(error) => format!("{}: {error}", log.display()),
    }
}

/// Where the boot of one process is, by its own log.
#[derive(Debug, PartialEq, Eq)]
pub enum Boot {
    Waiting,
    Listening,
    /// It ended because another program had the port.
    PortTaken,
}

/// `exited` is why the process ended, asked BEFORE `log` is read, so that the
/// log of a process that ended is whole.
#[track_caller]
pub fn boot(exited: Option<String>, log: &str) -> Boot {
    match exited {
        Some(_) if log.contains(TAKEN) => Boot::PortTaken,
        Some(reason) => panic!("edger exited at boot ({reason}):\n{log}"),
        None if log.contains(LISTENING) => Boot::Listening,
        None => Boot::Waiting,
    }
}

/// Starts the binary and returns when it listens; with another port each time
/// that somebody else has the one it got. `limit` is for all of it.
#[track_caller]
pub fn start<P>(
    port: &mut Port,
    limit: Duration,
    mut spawn: impl FnMut(&Port) -> P,
    mut exited: impl FnMut(&mut P) -> Option<String>,
    log: impl Fn(&P) -> String,
) -> P {
    let deadline = Instant::now() + limit;
    loop {
        let mut process = spawn(port);
        loop {
            let ended = exited(&mut process);
            let log = log(&process);
            match boot(ended, &log) {
                Boot::Listening => return process,
                Boot::PortTaken => break,
                Boot::Waiting => {}
            }
            assert!(Instant::now() < deadline, "edger is not listening:\n{log}");
            std::thread::sleep(Duration::from_millis(20));
        }
        *port = Port::free();
    }
}

/// Killed when the wait fails.
struct Guard(Option<Child>);

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// [`start`] for a plain command, whose whole output goes to `log`.
#[track_caller]
pub fn launch(command: &mut Command, port: &mut Port, log: &Path, limit: Duration) -> Child {
    start(
        port,
        limit,
        |port| {
            // Empty, and then each writer adds at the end: with two instances on
            // one log, a place of its own would let the first one write over
            // the `edger listening` line of the second.
            fs::write(log, "").unwrap();
            let output = fs::File::options().append(true).open(log).unwrap();
            command
                .env("PORT", port.number().to_string())
                .stdout(output.try_clone().unwrap())
                .stderr(output);
            Guard(Some(command.spawn().unwrap()))
        },
        |guard| {
            let status = guard.0.as_mut().unwrap().try_wait().unwrap()?;
            Some(status.to_string())
        },
        |_| String::from_utf8_lossy(&fs::read(log).unwrap()).into_owned(),
    )
    .0
    .take()
    .unwrap()
}
