//! Minimal HCS-backed virtual machine lifecycle: create, start, and terminate a Linux utility VM
//! by direct-booting the WSL2 kernel/initrd already installed on this machine (see
//! `C:\Program Files\WSL\tools`).
//!
//! This is the seed of wsl3's own VM control, standing in for `wslservice.exe`. It does not yet
//! attach a distribution root filesystem or speak WSL's guest-side init protocol over vsock —
//! the VM boots the kernel and initrd only.

use anyhow::{Context as _, bail};
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::System::HostComputeSystem::{
    HCS_SYSTEM, HcsCloseComputeSystem, HcsCloseOperation, HcsCreateComputeSystem,
    HcsCreateOperation, HcsGetComputeSystemProperties, HcsStartComputeSystem,
    HcsTerminateComputeSystem, HcsWaitForOperationResult,
};

/// Diagnostic helper: dumps the live HCS `Properties` document for the real, currently-running
/// WSL VM, to compare its configuration against ours.
pub fn dump_wsl_vm_properties() -> anyhow::Result<String> {
    let vm_id = crate::hcs::find_running_wsl_vm_id().context("find running WSL VM")?;
    let id_string = format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        vm_id.data1,
        vm_id.data2,
        vm_id.data3,
        vm_id.data4[0],
        vm_id.data4[1],
        vm_id.data4[2],
        vm_id.data4[3],
        vm_id.data4[4],
        vm_id.data4[5],
        vm_id.data4[6],
        vm_id.data4[7]
    );

    let handle = open(&id_string).context("open real WSL VM")?;

    let operation = unsafe { HcsCreateOperation(core::ptr::null(), None) };
    if operation.is_null() {
        unsafe { HcsCloseComputeSystem(handle) };
        bail!("HcsCreateOperation failed to allocate an operation");
    }

    // SAFETY: `handle`/`operation` are valid; a null `propertyQuery` requests HCS's default
    // property set per the API contract.
    let hr = unsafe { HcsGetComputeSystemProperties(handle, operation, core::ptr::null()) };
    if hr < 0 {
        unsafe {
            HcsCloseOperation(operation);
            HcsCloseComputeSystem(handle);
        }
        bail!("HcsGetComputeSystemProperties failed: {hr:#x}");
    }

    let mut result_document: *mut u16 = core::ptr::null_mut();
    let hr = unsafe { HcsWaitForOperationResult(operation, 5000, &mut result_document) };

    unsafe {
        HcsCloseOperation(operation);
        HcsCloseComputeSystem(handle);
    }

    let json = if result_document.is_null() {
        String::new()
    } else {
        // SAFETY: `result_document` is a non-null, NUL-terminated wide string returned by HCS.
        let s = unsafe { from_wide_pub(result_document) };
        // SAFETY: allocated by HCS; must be freed with `LocalFree`.
        unsafe { LocalFree(result_document as _) };
        s
    };

    if hr < 0 {
        bail!("HcsWaitForOperationResult failed: {hr:#x} (partial result: {json})");
    }

    Ok(json)
}

/// # Safety
/// `ptr` must be a valid, NUL-terminated UTF-16 string.
unsafe fn from_wide_pub(ptr: *const u16) -> String {
    let mut len = 0usize;
    // SAFETY: caller guarantees `ptr` points to a NUL-terminated UTF-16 string.
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(core::slice::from_raw_parts(ptr, len))
    }
}

/// Owner tag used to identify wsl3-created compute systems in HCS, distinct from `WSL` (the real
/// `wslservice.exe`'s own VMs).
pub const OWNER: &str = "wsl3";

const KERNEL_PATH: &str = r"C:\Program Files\WSL\tools\kernel";
const INITRD_PATH: &str = r"C:\Program Files\WSL\tools\initrd.img";

pub struct VmConfig {
    pub memory_mb: u64,
    pub processor_count: u32,
    /// Path to an ext4-formatted `.vhdx` to attach as the boot disk (e.g. one produced by
    /// `wsl --import`). When set, the VM boots directly into it (`root=/dev/sda`) instead of
    /// using the stock WSL initrd, and `com_pipe` (if set) is wired up as its serial console.
    pub disk_path: Option<String>,
    /// Named pipe path (e.g. `\\.\pipe\wsl3-<name>-com1`) to expose as the guest's COM1, wired to
    /// `console=ttyS0` on the kernel command line.
    pub com_pipe: Option<String>,
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            memory_mb: 2048,
            processor_count: 2,
            disk_path: None,
            com_pipe: None,
        }
    }
}

/// A running (or created) HCS compute system, owned by this process.
pub struct Vm {
    handle: HCS_SYSTEM,
    id: String,
}

// SAFETY: `HCS_SYSTEM` is an opaque HCS-managed handle; the HCS API itself is thread-safe for use
// across threads (per the Host Compute System API documentation), so it's fine to move between
// threads within this process.
unsafe impl Send for Vm {}

impl Vm {
    /// Creates and starts a new compute system named `id`, or reattaches to it if it already
    /// exists (e.g. a previous `wsl3` invocation for the same distribution is still running).
    pub fn create_and_start(id: &str, config: &VmConfig) -> anyhow::Result<Self> {
        match state_of(id)?.as_deref() {
            Some("Running") => {
                let handle = open(id).context("reattach to running VM")?;
                return Ok(Self {
                    handle,
                    id: id.to_owned(),
                });
            }
            // Stale/crashed registration (e.g. a previous kernel panic); clear it before
            // recreating so `HcsCreateComputeSystem` doesn't fail with "already exists".
            Some(_) => {
                let _ = terminate_by_id(id);
            }
            None => {}
        }

        let document = build_document(config).context("build compute system document")?;

        let handle = create(id, &document).context("HcsCreateComputeSystem")?;

        if let Err(e) = start(handle) {
            // SAFETY: `handle` was just created above by `create` and is not used afterwards.
            unsafe { HcsCloseComputeSystem(handle) };
            return Err(e).context("HcsStartComputeSystem");
        }

        Ok(Self {
            handle,
            id: id.to_owned(),
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        // SAFETY: `self.handle` is a valid, owned compute system handle being closed exactly once.
        unsafe {
            HcsCloseComputeSystem(self.handle);
        }
    }
}

/// Terminates and unregisters the wsl3-owned compute system named `id`, if it exists.
pub fn terminate_by_id(id: &str) -> anyhow::Result<()> {
    let handle = open(id).context("open compute system")?;
    let result = terminate(handle);
    // SAFETY: `handle` was just opened above and is not used afterwards.
    unsafe { HcsCloseComputeSystem(handle) };
    result
}

/// Lists wsl3-owned compute systems as `(id, state)` pairs.
pub fn list() -> anyhow::Result<Vec<(String, String)>> {
    let query = format!("{{\"Owners\":[\"{OWNER}\"]}}");
    let systems = crate::hcs::enumerate(Some(&query))?;
    let systems = systems
        .as_array()
        .context("HCS enumerate result is not a JSON array")?;

    Ok(systems
        .iter()
        .filter_map(|system| {
            let id = system.get("Id")?.as_str()?.to_owned();
            let state = system
                .get("State")
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown")
                .to_owned();
            Some((id, state))
        })
        .collect())
}

/// Returns the `State` of the compute system named `id` (per HCS's own vocabulary, e.g.
/// `"Running"`), or `None` if it doesn't exist.
fn state_of(id: &str) -> anyhow::Result<Option<String>> {
    let query = serde_json::json!({ "Ids": [id] }).to_string();
    let systems = crate::hcs::enumerate(Some(&query))?;
    let systems = systems
        .as_array()
        .context("HCS enumerate result is not a JSON array")?;

    Ok(systems
        .first()
        .and_then(|system| system.get("State"))
        .and_then(|v| v.as_str())
        .map(str::to_owned))
}

/// Returns the underlying Hyper-V VM GUID (HCS's `RuntimeId`, distinct from the human-chosen
/// `id`/`Id` name) for the compute system named `id` — needed to open a Hyper-V socket to it.
pub fn runtime_id(id: &str) -> anyhow::Result<windows_sys::core::GUID> {
    let query = serde_json::json!({ "Ids": [id] }).to_string();
    let systems = crate::hcs::enumerate(Some(&query))?;
    let systems = systems
        .as_array()
        .context("HCS enumerate result is not a JSON array")?;

    let runtime_id = systems
        .first()
        .and_then(|system| system.get("RuntimeId"))
        .and_then(|v| v.as_str())
        .with_context(|| format!("no RuntimeId found for compute system `{id}`"))?;

    crate::hcs::parse_guid(runtime_id)
}

fn build_document(config: &VmConfig) -> anyhow::Result<String> {
    let mut chipset = serde_json::json!({});
    let mut devices = serde_json::json!({
        "HvSocket": {
            "HvSocketConfig": {
                "DefaultBindSecurityDescriptor": "D:P(A;;FA;;;WD)",
                "DefaultConnectSecurityDescriptor": "D:P(A;;FA;;;WD)",
            }
        }
    });

    match &config.disk_path {
        // Boot our own tiny busybox-based initramfs (see `initramfs.rs`), which mounts
        // /proc,/sys,/dev, mounts the attached disk, and `switch_root`s into the real
        // distribution's own `/sbin/init`. Not the stock WSL initrd (it implements its own
        // vsock-based init protocol against `wslservice.exe`, which we don't speak).
        Some(disk_path) => {
            // `console=ttyS0,115200` + `8250_core.*`: matches Microsoft's own LCOW kernel cmdline
            // (hcsshim's `create_lcow.go`) for this exact ComPorts/serial-console setup. Without
            // an explicit baud rate the console defaults to a much slower rate, which combined
            // with Hyper-V's emulated-UART overhead made every command's output crawl.
            let kernel_cmdline =
                "rootwait 8250_core.nr_uarts=1 8250_core.skip_txen_test=1 console=ttyS0,115200 earlyprintk=ttyS0,115200 panic=-1".to_owned();

            let initramfs_dir = std::env::temp_dir().join("wsl3-initramfs");
            let initrd_path = crate::initramfs::build(&initramfs_dir)
                .context("build initramfs")?
                .to_string_lossy()
                .into_owned();

            chipset["LinuxKernelDirect"] = serde_json::json!({
                "KernelFilePath": KERNEL_PATH,
                "InitRdPath": initrd_path,
                "KernelCmdLine": kernel_cmdline,
            });

            devices["Scsi"] = serde_json::json!({
                "primary": {
                    "Attachments": {
                        "0": {
                            "Type": "VirtualDisk",
                            "Path": disk_path,
                        }
                    }
                }
            });
        }
        None => {
            chipset["LinuxKernelDirect"] = serde_json::json!({
                "KernelFilePath": KERNEL_PATH,
                "InitRdPath": INITRD_PATH,
                "KernelCmdLine": "initrd=\\initrd.img panic=-1 nr_cpus=2 quiet",
            });
        }
    }

    if let Some(com_pipe) = &config.com_pipe {
        devices["ComPorts"] = serde_json::json!({
            "0": { "NamedPipe": com_pipe }
        });
    }

    let document = serde_json::json!({
        "Owner": OWNER,
        "SchemaVersion": { "Major": 2, "Minor": 1 },
        // `false`: the VM must survive `wsl3`'s own process exiting, since there is no resident
        // service (yet) holding a handle open the way `wslservice.exe` does for real WSL2 VMs.
        "ShouldTerminateOnLastHandleClosed": false,
        "VirtualMachine": {
            "StopOnReset": true,
            "Chipset": chipset,
            "ComputeTopology": {
                "Memory": {
                    "SizeInMB": config.memory_mb,
                    // Fixed memory: `AllowOvercommit: true` enables the `hv_balloon` dynamic
                    // memory driver, whose host negotiation was observed to stall boot (and
                    // seemingly other vmbus channel setup, e.g. storvsc) for ~50 seconds.
                    "AllowOvercommit": false,
                },
                "Processor": {
                    "Count": config.processor_count,
                }
            },
            "Devices": devices
        }
    })
    .to_string();

    Ok(document)
}

fn create(id: &str, document: &str) -> anyhow::Result<HCS_SYSTEM> {
    let id_wide = to_wide(id);
    let document_wide = to_wide(document);

    // SAFETY: null context/callback are allowed per the HCS API contract; we poll synchronously.
    let operation = unsafe { HcsCreateOperation(core::ptr::null(), None) };
    if operation.is_null() {
        bail!("HcsCreateOperation failed to allocate an operation");
    }

    let mut handle: HCS_SYSTEM = core::ptr::null_mut();

    // SAFETY: `id_wide`/`document_wide` are valid NUL-terminated wide strings kept alive for the
    // duration of this call; `operation` is valid; `handle` is a valid out-param;
    // `securityDescriptor` is required to be null per the API contract.
    let hr = unsafe {
        HcsCreateComputeSystem(
            id_wide.as_ptr(),
            document_wide.as_ptr(),
            operation,
            core::ptr::null(),
            &mut handle,
        )
    };
    if hr < 0 {
        // SAFETY: `operation` is a valid handle owned by this function.
        unsafe { HcsCloseOperation(operation) };
        bail!("HcsCreateComputeSystem failed: {hr:#x}");
    }

    let result = wait(operation, "create compute system");

    // SAFETY: `operation` is a valid handle owned by this function and no longer needed.
    unsafe { HcsCloseOperation(operation) };

    if let Err(e) = result {
        // SAFETY: `handle` was populated by `HcsCreateComputeSystem` above and is not used
        // afterwards on this error path.
        unsafe { HcsCloseComputeSystem(handle) };
        return Err(e);
    }

    Ok(handle)
}

fn open(id: &str) -> anyhow::Result<HCS_SYSTEM> {
    use windows_sys::Win32::System::HostComputeSystem::HcsOpenComputeSystem;

    const GENERIC_ALL: u32 = 0x1000_0000;

    let id_wide = to_wide(id);
    let mut handle: HCS_SYSTEM = core::ptr::null_mut();

    // SAFETY: `id_wide` is a valid NUL-terminated wide string for the duration of this call;
    // `handle` is a valid out-param; `requestedAccess` must be `GENERIC_ALL` per the API contract.
    let hr = unsafe { HcsOpenComputeSystem(id_wide.as_ptr(), GENERIC_ALL, &mut handle) };
    if hr < 0 {
        bail!("HcsOpenComputeSystem failed: {hr:#x} (is `{id}` a running wsl3 VM?)");
    }

    Ok(handle)
}

fn start(handle: HCS_SYSTEM) -> anyhow::Result<()> {
    // SAFETY: null context/callback are allowed per the HCS API contract; we poll synchronously.
    let operation = unsafe { HcsCreateOperation(core::ptr::null(), None) };
    if operation.is_null() {
        bail!("HcsCreateOperation failed to allocate an operation");
    }

    // SAFETY: `handle` is a valid compute system handle; `operation` is valid; `options` must be
    // null per the API contract.
    let hr = unsafe { HcsStartComputeSystem(handle, operation, core::ptr::null()) };
    if hr < 0 {
        // SAFETY: `operation` is a valid handle owned by this function.
        unsafe { HcsCloseOperation(operation) };
        bail!("HcsStartComputeSystem failed: {hr:#x}");
    }

    let result = wait(operation, "start compute system");

    // SAFETY: `operation` is a valid handle owned by this function and no longer needed.
    unsafe { HcsCloseOperation(operation) };

    result
}

fn terminate(handle: HCS_SYSTEM) -> anyhow::Result<()> {
    // SAFETY: null context/callback are allowed per the HCS API contract; we poll synchronously.
    let operation = unsafe { HcsCreateOperation(core::ptr::null(), None) };
    if operation.is_null() {
        bail!("HcsCreateOperation failed to allocate an operation");
    }

    // SAFETY: `handle` is a valid compute system handle; `operation` is valid; `options` must be
    // null per the API contract.
    let hr = unsafe { HcsTerminateComputeSystem(handle, operation, core::ptr::null()) };
    if hr < 0 {
        // SAFETY: `operation` is a valid handle owned by this function.
        unsafe { HcsCloseOperation(operation) };
        bail!("HcsTerminateComputeSystem failed: {hr:#x}");
    }

    let result = wait(operation, "terminate compute system");

    // SAFETY: `operation` is a valid handle owned by this function and no longer needed.
    unsafe { HcsCloseOperation(operation) };

    result
}

fn wait(
    operation: windows_sys::Win32::System::HostComputeSystem::HCS_OPERATION,
    what: &str,
) -> anyhow::Result<()> {
    let mut result_document: *mut u16 = core::ptr::null_mut();

    // SAFETY: `operation` is valid; `result_document` is an out-param per the HCS API contract.
    let hr = unsafe { HcsWaitForOperationResult(operation, 30_000, &mut result_document) };

    if !result_document.is_null() {
        // SAFETY: `result_document` was allocated by HCS and must be freed with `LocalFree`.
        unsafe { LocalFree(result_document as _) };
    }

    if hr < 0 {
        bail!("failed to {what}: {hr:#x}");
    }

    Ok(())
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(core::iter::once(0)).collect()
}
