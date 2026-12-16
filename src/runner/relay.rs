//! Sandbox-side TCP-to-Unix-socket relay (`127.0.0.1:PORT -> SOCKET`).
//!
//! Runs inside the no-network sandbox; the host bridge enforces policy.
//! Bounds simultaneous connections (4) and per-direction inactivity (660s).
//! Optional `-- CMD [ARGS...]` runs directly (no shell) only after
//! `127.0.0.1:PORT` is bound and listening, preserving exit/signal status.

use clap::Args;
use std::io;
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const CAP: usize = 4;
// Must exceed the bridge's `--idle-secs 600` (launcher.rs): a slow first byte
// is the bridge's call. A shorter relay timeout resets the worker's socket
// mid-request; the worker retries and the bridge then latches closed.
const IDLE: Duration = Duration::from_secs(660);

#[derive(Args)]
pub struct RelayArgs {
    /// Unix domain socket path to forward to
    #[arg(value_name = "SOCKET")]
    pub socket: PathBuf,
    /// Loopback TCP port to listen on (127.0.0.1 only)
    #[arg(value_name = "PORT")]
    pub port: u16,
    /// Optional worker command executed directly (no shell) after 127.0.0.1:PORT is listening
    #[arg(last = true, value_name = "CMD")]
    pub cmd: Vec<String>,
}

fn serve(c: TcpStream, sock_path: &Path) -> io::Result<()> {
    c.set_read_timeout(Some(IDLE))?;
    c.set_write_timeout(Some(IDLE))?;
    let u = UnixStream::connect(sock_path)?;
    u.set_read_timeout(Some(IDLE))?;
    u.set_write_timeout(Some(IDLE))?;
    thread::scope(|scope| {
        scope.spawn(|| {
            let _ = io::copy(&mut &u, &mut &c);
            let _ = c.shutdown(Shutdown::Write);
        });
        let _ = io::copy(&mut &c, &mut &u);
        let _ = u.shutdown(Shutdown::Write);
    });
    Ok(())
}

fn accept_loop(listener: TcpListener, sock_path: PathBuf) {
    let slots = Arc::new(tokio::sync::Semaphore::new(CAP));
    for conn in listener.incoming() {
        let Ok(c) = conn else { break };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let sock = sock_path.clone();
        thread::spawn(move || {
            let _slot = slot;
            let _ = serve(c, &sock);
        });
    }
}

pub fn run(args: RelayArgs) -> Result<u8, String> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, args.port))
        .map_err(|e| format!("bind 127.0.0.1:{}: {e}", args.port))?;
    if args.cmd.is_empty() {
        accept_loop(listener, args.socket);
        return Ok(0);
    }
    thread::spawn(move || accept_loop(listener, args.socket));

    let status = Command::new(&args.cmd[0])
        .args(&args.cmd[1..])
        .status()
        .map_err(|e| format!("spawn {}: {e}", args.cmd[0]))?;

    if let Some(code) = status.code() {
        return Ok(code as u8);
    }
    if let Some(sig) = status.signal() {
        return Ok((128 + sig) as u8);
    }
    Ok(1)
}
