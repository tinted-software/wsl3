//! wsl3-agent: tiny guest-side command executor for wsl3's own VM control plane.
//!
//! Listens on an `AF_VSOCK` port (the Linux-side name for a Hyper-V socket) and, for each
//! connection, reads one exec request (argv/cwd/env/uid), runs it, and streams stdout/stderr
//! chunks plus a final exit code back — the guest half of `wsl3`'s `--exec`/command support.
//!
//! Built as a static musl binary and embedded into the initramfs (see `../src/initramfs.rs`).

use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};

use serde::Deserialize;

/// Fixed vsock port the agent listens on; matches `wsl3::agent_protocol::AGENT_PORT`.
const AGENT_PORT: u32 = 9999;

const FRAME_STDOUT: u8 = 1;
const FRAME_STDERR: u8 = 2;
const FRAME_EXIT: u8 = 3;
const FRAME_ERROR: u8 = 4;

#[derive(Deserialize)]
struct ExecRequest {
    argv: Vec<String>,
    cwd: Option<String>,
    #[serde(default)]
    env: Vec<(String, String)>,
    uid: Option<u32>,
}

fn main() {
    let listen_fd = vsock_listen(AGENT_PORT).expect("bind/listen on vsock port");

    loop {
        let conn_fd = vsock_accept(listen_fd);
        match conn_fd {
            Ok(fd) => {
                // SAFETY: `fd` is a freshly accepted, owned socket file descriptor.
                let mut conn = unsafe { std::fs::File::from_raw_fd(fd) };
                if let Err(e) = handle_connection(&mut conn) {
                    let _ = write_frame(&mut conn, FRAME_ERROR, e.to_string().as_bytes());
                }
            }
            Err(e) => {
                eprintln!("wsl3-agent: accept failed: {e}");
            }
        }
    }
}

fn handle_connection(conn: &mut std::fs::File) -> std::io::Result<()> {
    let request = read_request(conn)?;

    if request.argv.is_empty() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty argv"));
    }

    let mut command = Command::new(&request.argv[0]);
    command.args(&request.argv[1..]);
    command.stdin(Stdio::null());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());

    // The agent itself is started bare from the initramfs `/init` script with no environment, so
    // spawned commands need a default `PATH` (below) to resolve non-absolute names like `echo`.
    command.env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin");
    command.env("HOME", "/root");

    if let Some(cwd) = &request.cwd {
        command.current_dir(cwd);
    }
    for (key, value) in &request.env {
        command.env(key, value);
    }
    if let Some(uid) = request.uid {
        command.uid(uid);
    }

    let mut child = command.spawn()?;

    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");

    let mut conn_out = conn.try_clone()?;
    let stdout_thread = std::thread::spawn(move || pump(&mut stdout, &mut conn_out, FRAME_STDOUT));

    let mut conn_err = conn.try_clone()?;
    let stderr_thread = std::thread::spawn(move || pump(&mut stderr, &mut conn_err, FRAME_STDERR));

    let _ = stdout_thread.join();
    let _ = stderr_thread.join();

    let status = child.wait()?;
    let code = status.code().unwrap_or(-1);
    write_frame(conn, FRAME_EXIT, &code.to_le_bytes())?;

    Ok(())
}

fn pump(from: &mut impl Read, to: &mut std::fs::File, frame_type: u8) {
    let mut buf = [0u8; 8192];
    loop {
        match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if write_frame(to, frame_type, &buf[..n]).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

fn write_frame(out: &mut std::fs::File, frame_type: u8, payload: &[u8]) -> std::io::Result<()> {
    out.write_all(&[frame_type])?;
    out.write_all(&(payload.len() as u32).to_le_bytes())?;
    out.write_all(payload)?;
    Ok(())
}

fn read_request(conn: &mut std::fs::File) -> std::io::Result<ExecRequest> {
    let mut len_buf = [0u8; 4];
    conn.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;

    let mut body = vec![0u8; len];
    conn.read_exact(&mut body)?;

    serde_json::from_slice(&body).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// # Safety-relevant notes
///
/// `sockaddr_vm` isn't in all `libc` crate versions' Linux bindings, so it's defined by hand here
/// matching `linux/vm_sockets.h`.
#[repr(C)]
struct SockaddrVm {
    svm_family: libc::sa_family_t,
    svm_reserved1: u16,
    svm_port: u32,
    svm_cid: u32,
    svm_zero: [u8; 4],
}

const AF_VSOCK: i32 = 40;
const VMADDR_CID_ANY: u32 = 0xffff_ffff;

fn vsock_listen(port: u32) -> std::io::Result<i32> {
    // SAFETY: standard socket creation; no preconditions beyond valid arguments.
    let fd = unsafe { libc::socket(AF_VSOCK, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }

    let addr = SockaddrVm {
        svm_family: AF_VSOCK as libc::sa_family_t,
        svm_reserved1: 0,
        svm_port: port,
        svm_cid: VMADDR_CID_ANY,
        svm_zero: [0; 4],
    };

    // SAFETY: `fd` is a valid, freshly created socket; `addr` is a valid, correctly-sized
    // sockaddr for `AF_VSOCK` for the duration of this call.
    let bind_result = unsafe {
        libc::bind(
            fd,
            std::ptr::addr_of!(addr).cast(),
            core::mem::size_of::<SockaddrVm>() as libc::socklen_t,
        )
    };
    if bind_result != 0 {
        return Err(std::io::Error::last_os_error());
    }

    // SAFETY: `fd` is a valid, bound socket.
    let listen_result = unsafe { libc::listen(fd, 16) };
    if listen_result != 0 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(fd)
}

fn vsock_accept(listen_fd: i32) -> std::io::Result<i32> {
    // SAFETY: `listen_fd` is a valid, listening socket; a null sockaddr out-param is allowed.
    let fd = unsafe { libc::accept(listen_fd, std::ptr::null_mut(), std::ptr::null_mut()) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(fd)
}
