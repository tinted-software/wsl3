//! Interactive serial console over a Hyper-V COM port's named pipe (see `vm::VmConfig::com_pipe`).
//!
//! HCS creates the named pipe server when the VM starts; we connect as an ordinary named-pipe
//! client and forward stdin/stdout, much like a serial terminal emulator.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::io::AsRawHandle as _;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::Context as _;
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

/// Set by [`interactive`] so the Ctrl+C handler can forward `ETX` (0x03) into the guest console
/// instead of letting Windows kill this process (its default behavior for Ctrl+C).
static CTRL_C_TARGET: OnceLock<Mutex<File>> = OnceLock::new();

/// Connects to the guest's serial console pipe, retrying while HCS is still creating it, then
/// blocks forwarding stdin/stdout until the pipe closes (the VM stopped) or stdin hits EOF.
///
/// Ctrl+C is forwarded to the guest (as it would be for a real serial terminal) rather than
/// killing this process, since the shell/program running in the VM is usually the intended
/// target of an interrupt, not our console client.
pub fn interactive(pipe_path: &str) -> anyhow::Result<()> {
    let pipe = connect_with_retry(pipe_path).context("connect to console pipe")?;

    let ctrl_c_pipe = pipe
        .try_clone()
        .context("clone console pipe handle for Ctrl+C forwarding")?;
    if CTRL_C_TARGET.set(Mutex::new(ctrl_c_pipe)).is_ok() {
        // SAFETY: `ctrl_c_handler` matches the `PHANDLER_ROUTINE` signature and remains valid for
        // the process lifetime (it's a plain `fn`, not a closure).
        unsafe {
            SetConsoleCtrlHandler(Some(ctrl_c_handler), 1);
        }
    }

    let mut reader = pipe.try_clone().context("clone console pipe handle")?;
    let writer_thread = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut stdout = std::io::stdout();
        let start = std::time::Instant::now();
        loop {
            let handle = reader.as_raw_handle();
            let mut total_bytes_avail = 0u32;
            let res = unsafe {
                windows_sys::Win32::System::Pipes::PeekNamedPipe(
                    handle as _,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    &mut total_bytes_avail,
                    std::ptr::null_mut(),
                )
            };
            if res == 0 {
                break;
            }
            if total_bytes_avail == 0 {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }

            let read_start = std::time::Instant::now();
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    tracing::debug!(
                        n,
                        elapsed_ms = start.elapsed().as_millis(),
                        read_ms = read_start.elapsed().as_millis(),
                        "console: read from guest"
                    );
                    if stdout.write_all(&buf[..n]).is_err() || stdout.flush().is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let mut pipe = pipe;
    let mut stdin = std::io::stdin();
    let mut buf = [0u8; 4096];
    loop {
        match stdin.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let write_start = std::time::Instant::now();
                let result = pipe.write_all(&buf[..n]);
                tracing::debug!(
                    n,
                    write_ms = write_start.elapsed().as_millis(),
                    "console: wrote to guest"
                );
                if result.is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }

    let _ = writer_thread.join();

    Ok(())
}

/// `PHANDLER_ROUTINE` invoked by Windows on Ctrl+C/Ctrl+Break/close; forwards `ETX` to the guest
/// and reports the signal as handled (non-zero) so Windows does not terminate this process.
unsafe extern "system" fn ctrl_c_handler(_ctrl_type: u32) -> i32 {
    if let Some(pipe) = CTRL_C_TARGET.get()
        && let Ok(mut pipe) = pipe.lock()
    {
        let _ = pipe.write_all(&[0x03]);
    }
    1
}

fn connect_with_retry(pipe_path: &str) -> anyhow::Result<File> {
    const ATTEMPTS: u32 = 100;

    let mut last_err = None;
    for _ in 0..ATTEMPTS {
        match OpenOptions::new().read(true).write(true).open(pipe_path) {
            Ok(file) => return Ok(file),
            Err(e) => last_err = Some(e),
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    Err(last_err.unwrap()).with_context(|| {
        format!("open console pipe `{pipe_path}` (timed out waiting for the VM to create it)")
    })
}
