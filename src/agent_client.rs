//! Host-side client for `wsl3-agent` (see `agent/src/main.rs`), the guest-side command executor
//! our custom initramfs starts in the background before `switch_root`.
//!
//! Connects over a Hyper-V socket, sends one exec request, and streams stdout/stderr/exit-code
//! frames back — the transport `wsl3`'s `--exec`/command/`--cd`/`--user` support runs over.

use std::io::{Read, Write};

use anyhow::Context as _;
use serde::Serialize;

/// Must match `wsl3-agent`'s `AGENT_PORT`.
const AGENT_PORT: u32 = 9999;

const FRAME_STDOUT: u8 = 1;
const FRAME_STDERR: u8 = 2;
const FRAME_EXIT: u8 = 3;
const FRAME_ERROR: u8 = 4;

#[derive(Serialize)]
struct ExecRequest<'a> {
    argv: &'a [String],
    cwd: Option<&'a str>,
    env: Vec<(String, String)>,
    uid: Option<u32>,
}

pub struct ExecOptions<'a> {
    pub argv: &'a [String],
    pub cwd: Option<&'a str>,
    pub uid: Option<u32>,
}

/// Connects to the VM's `wsl3-agent`, runs `options`, streaming its stdout/stderr to ours, and
/// returns the guest process's exit code.
pub fn exec(vm_id: &str, options: ExecOptions<'_>) -> anyhow::Result<i32> {
    let runtime_id = crate::vm::runtime_id(vm_id).context("look up VM runtime id")?;

    let mut conn = connect_with_retry(runtime_id).context("connect to wsl3-agent")?;

    let request = ExecRequest {
        argv: options.argv,
        cwd: options.cwd,
        env: Vec::new(),
        uid: options.uid,
    };
    let body = serde_json::to_vec(&request).context("encode exec request")?;

    conn.write_all(&(body.len() as u32).to_le_bytes())
        .context("send request length")?;
    conn.write_all(&body).context("send request body")?;

    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();

    loop {
        let mut header = [0u8; 5];
        conn.read_exact(&mut header)
            .context("read response frame header")?;
        let frame_type = header[0];
        let len = u32::from_le_bytes(header[1..5].try_into().unwrap()) as usize;

        let mut payload = vec![0u8; len];
        conn.read_exact(&mut payload)
            .context("read response frame payload")?;

        match frame_type {
            FRAME_STDOUT => {
                stdout.write_all(&payload).context("write stdout")?;
                stdout.flush().ok();
            }
            FRAME_STDERR => {
                stderr.write_all(&payload).context("write stderr")?;
                stderr.flush().ok();
            }
            FRAME_EXIT => {
                let code = i32::from_le_bytes(payload[..4].try_into().context("parse exit code")?);
                return Ok(code);
            }
            FRAME_ERROR => {
                anyhow::bail!("wsl3-agent error: {}", String::from_utf8_lossy(&payload));
            }
            other => anyhow::bail!("unexpected frame type {other} from wsl3-agent"),
        }
    }
}

fn connect_with_retry(vm_id: windows_sys::core::GUID) -> anyhow::Result<crate::hvsocket::HvSocket> {
    const ATTEMPTS: u32 = 100;

    let mut last_err = None;
    for _ in 0..ATTEMPTS {
        match crate::hvsocket::HvSocket::connect_vsock_port(vm_id, AGENT_PORT) {
            Ok(socket) => return Ok(socket),
            Err(e) => last_err = Some(e),
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    Err(last_err.unwrap()).context("timed out waiting for wsl3-agent to start listening")
}
