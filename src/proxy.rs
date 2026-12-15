//! Fault-injecting TCP proxy used to cut or slow the links between Raft nodes.
//!
//! One proxy per directed link: node A dials the proxy's listen address, and
//! the proxy forwards to node B's real Raft port. The mode can be flipped at
//! any time:
//!  * `Pass`      forward bytes untouched
//!  * `Reset`     close every connection now and immediately close new ones (host unreachable / RST-like)
//!  * `Blackhole` accept and read, but silently discard everything (packets dropped; the sender times out)
//!  * `Delay(ms)` hold each chunk for `ms` before forwarding

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Pass,
    Reset,
    Blackhole,
    Delay(u64),
}

struct Shared {
    mode: Mutex<Mode>,
    conns: Mutex<Vec<TcpStream>>,
    stop: AtomicBool,
}

#[derive(Clone)]
pub struct Proxy {
    shared: Arc<Shared>,
    pub listen_addr: String,
}

impl Proxy {
    pub fn start(listen_addr: &str, target: &str) -> std::io::Result<Proxy> {
        let listener = TcpListener::bind(listen_addr)?;
        let shared = Arc::new(Shared {
            mode: Mutex::new(Mode::Pass),
            conns: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
        });
        let sh = shared.clone();
        let target = target.to_string();
        thread::spawn(move || {
            for conn in listener.incoming() {
                if sh.stop.load(Ordering::Relaxed) {
                    return;
                }
                let Ok(client) = conn else { continue };
                if *sh.mode.lock().unwrap() == Mode::Reset {
                    let _ = client.shutdown(Shutdown::Both);
                    continue;
                }
                let Ok(server) = TcpStream::connect_timeout(
                    &target.parse().expect("target addr"),
                    Duration::from_millis(300),
                ) else {
                    let _ = client.shutdown(Shutdown::Both);
                    continue;
                };
                let _ = client.set_nodelay(true);
                let _ = server.set_nodelay(true);
                {
                    let mut c = sh.conns.lock().unwrap();
                    c.retain(|s| s.peer_addr().is_ok());
                    if let (Ok(a), Ok(b)) = (client.try_clone(), server.try_clone()) {
                        c.push(a);
                        c.push(b);
                    }
                }
                for (from, to) in [
                    (client.try_clone(), server.try_clone()),
                    (server.try_clone(), client.try_clone()),
                ] {
                    if let (Ok(from), Ok(to)) = (from, to) {
                        let sh = sh.clone();
                        thread::spawn(move || pump(from, to, sh));
                    }
                }
            }
        });
        Ok(Proxy {
            shared,
            listen_addr: listen_addr.to_string(),
        })
    }

    pub fn set_mode(&self, mode: Mode) {
        *self.shared.mode.lock().unwrap() = mode;
        if mode == Mode::Reset {
            for s in self.shared.conns.lock().unwrap().drain(..) {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
    }

    pub fn mode(&self) -> Mode {
        *self.shared.mode.lock().unwrap()
    }

    pub fn shutdown(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.set_mode(Mode::Reset);
        let _ = TcpStream::connect(&self.listen_addr); // wake the accept loop
    }
}

fn pump(mut from: TcpStream, mut to: TcpStream, sh: Arc<Shared>) {
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        match *sh.mode.lock().unwrap_or_else(|e| e.into_inner()) {
            Mode::Pass => {}
            Mode::Reset => break,
            Mode::Blackhole => continue,
            Mode::Delay(ms) => thread::sleep(Duration::from_millis(ms)),
        }
        if to.write_all(&buf[..n]).is_err() {
            break;
        }
    }
    let _ = from.shutdown(Shutdown::Both);
    let _ = to.shutdown(Shutdown::Both);
}
