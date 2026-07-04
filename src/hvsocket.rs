//! Minimal AF_HYPERV (Hyper-V socket) client transport, used to connect straight into a WSL2
//! utility VM's RDP server without going over TCP/IP.
//!
//! This bypasses `std::net` entirely since `AF_HYPERV` is not an IP address family: we talk to
//! Winsock directly, mirroring the approach used by other Hyper-V socket clients such as
//! wslbridge2.

use std::io::{self, Read, Write};

use anyhow::bail;
use windows_sys::Win32::Networking::WinSock::{
    self, SOCKET, WSADATA, WSAGetLastError, WSASocketW, WSAStartup, closesocket, connect, recv,
    send,
};
use windows_sys::core::GUID;

const AF_HYPERV: i32 = 34;
const HV_PROTOCOL_RAW: i32 = 1;
/// `00000000-facb-11e6-bd58-64006a7986d3`, the well-known service GUID template: the low 32 bits
/// are replaced with the target port number.
const HV_GUID_VSOCK_TEMPLATE: GUID = GUID {
    data1: 0,
    data2: 0xfacb,
    data3: 0x11e6,
    data4: [0xbd, 0x58, 0x64, 0x00, 0x6a, 0x79, 0x86, 0xd3],
};

#[repr(C)]
#[derive(Clone, Copy)]
struct SockaddrHv {
    family: u16,
    reserved: u16,
    vm_id: GUID,
    service_id: GUID,
}

/// A connected Hyper-V socket, implementing [`Read`]/[`Write`] like a regular TCP stream.
pub struct HvSocket(SOCKET);

impl HvSocket {
    /// Connects to `service_id` inside the compute system identified by `vm_id`.
    pub fn connect(vm_id: GUID, service_id: GUID) -> anyhow::Result<Self> {
        ensure_wsa_initialized()?;

        // SAFETY: `WSASocketW` is a plain FFI call; all arguments are valid per its contract
        // (`NULL` protocol info and no flags beyond `WSA_FLAG_OVERLAPPED` are allowed).
        let socket = unsafe {
            WSASocketW(
                AF_HYPERV,
                WinSock::SOCK_STREAM,
                HV_PROTOCOL_RAW,
                core::ptr::null(),
                0,
                WinSock::WSA_FLAG_OVERLAPPED,
            )
        };
        if socket == WinSock::INVALID_SOCKET {
            bail!("WSASocketW(AF_HYPERV) failed: {}", last_error());
        }

        let addr = SockaddrHv {
            family: AF_HYPERV as u16,
            reserved: 0,
            vm_id,
            service_id,
        };

        // SAFETY: `socket` was just created and is valid; `addr` is a valid, correctly-sized
        // sockaddr for the `AF_HYPERV` family for the duration of this call.
        let result = unsafe {
            connect(
                socket,
                core::ptr::addr_of!(addr).cast(),
                core::mem::size_of::<SockaddrHv>() as i32,
            )
        };
        if result != 0 {
            let err = last_error();
            // SAFETY: `socket` is a valid, owned socket handle being abandoned after this call.
            unsafe { closesocket(socket) };
            bail!("connect(AF_HYPERV) failed: {err}");
        }

        Ok(Self(socket))
    }

    /// Convenience constructor for well-known `HV_GUID_VSOCK_TEMPLATE`-based service ports, as
    /// used by WSL (e.g. port 1 for WSLg's RDP server).
    pub fn connect_vsock_port(vm_id: GUID, port: u32) -> anyhow::Result<Self> {
        let mut service_id = HV_GUID_VSOCK_TEMPLATE;
        service_id.data1 = port;
        Self::connect(vm_id, service_id)
    }
}

impl Read for HvSocket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // SAFETY: `self.0` is a valid, connected socket; `buf` is valid for `buf.len()` bytes.
        let n = unsafe { recv(self.0, buf.as_mut_ptr(), buf.len() as i32, 0) };
        if n < 0 {
            return Err(io::Error::from_raw_os_error(last_error()));
        }
        Ok(n as usize)
    }
}

impl Write for HvSocket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // SAFETY: `self.0` is a valid, connected socket; `buf` is valid for `buf.len()` bytes.
        let n = unsafe { send(self.0, buf.as_ptr(), buf.len() as i32, 0) };
        if n < 0 {
            return Err(io::Error::from_raw_os_error(last_error()));
        }
        Ok(n as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for HvSocket {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid, owned socket handle being closed exactly once.
        unsafe {
            closesocket(self.0);
        }
    }
}

fn last_error() -> i32 {
    // SAFETY: plain FFI call with no preconditions.
    unsafe { WSAGetLastError() }
}

fn ensure_wsa_initialized() -> anyhow::Result<()> {
    let mut data: WSADATA = unsafe { core::mem::zeroed() };
    // SAFETY: `data` is a valid out-param for `WSAStartup`; safe to call repeatedly (each call
    // must be paired with `WSACleanup`, which we intentionally skip since the process exits soon
    // after the single connection this tool makes).
    let result = unsafe { WSAStartup(0x0202, &mut data) };
    if result != 0 {
        bail!("WSAStartup failed: {result}");
    }
    Ok(())
}
