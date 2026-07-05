//! Discovers the VM ID of the running WSL2 utility VM via the Host Compute System (HCS) API,
//! so we can open a Hyper-V socket to it (see [`crate::hvsocket`]).

use anyhow::{Context as _, bail};
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::System::HostComputeSystem::{
    HcsCreateOperation, HcsEnumerateComputeSystems, HcsWaitForOperationResult,
};
use windows_sys::core::GUID;

/// Enumerates HCS compute systems, optionally filtered by a `SystemQuery` JSON document (e.g.
/// `{"Owners":["wsl3"]}`), returning the parsed JSON array of compute system properties.
pub fn enumerate(query: Option<&str>) -> anyhow::Result<serde_json::Value> {
    let query = query.map(to_wide);

    // SAFETY: `context` and `callback` are both allowed to be null per the HCS API contract; we
    // poll synchronously with `HcsWaitForOperationResult` instead of using a completion callback.
    let operation = unsafe { HcsCreateOperation(core::ptr::null(), None) };
    if operation.is_null() {
        bail!("HcsCreateOperation failed to allocate an operation");
    }

    let query_ptr = query.as_ref().map_or(core::ptr::null(), |q| q.as_ptr());

    // SAFETY: `operation` was just created above and is valid; `query_ptr` is either null or a
    // NUL-terminated wide string kept alive for the duration of this call.
    let hr = unsafe { HcsEnumerateComputeSystems(query_ptr, operation) };
    if hr < 0 {
        // SAFETY: `operation` is a valid handle owned by this function.
        unsafe { windows_sys::Win32::System::HostComputeSystem::HcsCloseOperation(operation) };
        bail!("HcsEnumerateComputeSystems failed: {hr:#x}");
    }

    let mut result_document: *mut u16 = core::ptr::null_mut();

    // SAFETY: `operation` is valid; `result_document` is an out-param per the HCS API contract.
    let hr = unsafe { HcsWaitForOperationResult(operation, 5000, &mut result_document) };

    // SAFETY: `operation` is a valid handle owned by this function and is no longer needed.
    unsafe { windows_sys::Win32::System::HostComputeSystem::HcsCloseOperation(operation) };

    if hr < 0 {
        if !result_document.is_null() {
            // SAFETY: `result_document` was allocated by HCS and must be freed with `LocalFree`.
            unsafe { LocalFree(result_document as _) };
        }
        bail!("HcsWaitForOperationResult failed: {hr:#x}");
    }

    if result_document.is_null() {
        bail!("HcsEnumerateComputeSystems returned no result document");
    }

    // SAFETY: `result_document` is a non-null, NUL-terminated wide string returned by HCS.
    let json = unsafe { from_wide(result_document) };

    // SAFETY: `result_document` was allocated by HCS and must be freed with `LocalFree`.
    unsafe { LocalFree(result_document as _) };

    serde_json::from_str(&json).context("parse HCS enumerate result as JSON")
}

/// Enumerates HCS compute systems owned by WSL and returns the GUID of the first one that is
/// running.
pub fn find_running_wsl_vm_id() -> anyhow::Result<GUID> {
    let systems = enumerate(Some("{\"Owners\":[\"WSL\"]}"))?;
    parse_vm_id(&systems)
}

fn parse_vm_id(systems: &serde_json::Value) -> anyhow::Result<GUID> {
    let systems = systems
        .as_array()
        .context("HCS enumerate result is not a JSON array")?;

    for system in systems {
        let state = system
            .get("State")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if state != "Running" {
            continue;
        }

        let Some(id) = system.get("Id").and_then(|v| v.as_str()) else {
            continue;
        };

        return parse_guid(id).with_context(|| format!("parse VM id `{id}`"));
    }

    bail!("no running WSL compute system found (is a WSL distro running?)")
}

pub fn parse_guid(s: &str) -> anyhow::Result<GUID> {
    let bytes = uuid_bytes(s)?;
    Ok(GUID {
        data1: u32::from_be_bytes(bytes[0..4].try_into().unwrap()),
        data2: u16::from_be_bytes(bytes[4..6].try_into().unwrap()),
        data3: u16::from_be_bytes(bytes[6..8].try_into().unwrap()),
        data4: bytes[8..16].try_into().unwrap(),
    })
}

/// Parses a `{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}`-style GUID string into its 16 big-endian
/// bytes (per the canonical GUID wire layout).
pub(crate) fn uuid_bytes(s: &str) -> anyhow::Result<[u8; 16]> {
    let s = s.trim_start_matches('{').trim_end_matches('}');
    let hex: String = s.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 {
        bail!("`{s}` is not a valid GUID");
    }

    let mut bytes = [0u8; 16];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .with_context(|| format!("parse GUID byte from `{s}`"))?;
    }

    Ok(bytes)
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(core::iter::once(0)).collect()
}

/// # Safety
///
/// `ptr` must be a valid, NUL-terminated UTF-16 string.
unsafe fn from_wide(ptr: *const u16) -> String {
    let mut len = 0usize;
    // SAFETY: caller guarantees `ptr` points to a NUL-terminated UTF-16 string.
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = core::slice::from_raw_parts(ptr, len);
        String::from_utf16_lossy(slice)
    }
}
