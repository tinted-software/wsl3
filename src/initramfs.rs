//! Builds a minimal initramfs (uncompressed `newc` cpio archive — Linux's initramfs unpacker
//! accepts uncompressed cpio directly, no gzip needed) containing a static busybox and a tiny
//! `/init` script.
//!
//! The script mounts `/proc`, `/sys`, and a `devtmpfs` on `/dev` (none of which a bare
//! `init=/bin/sh` boot sets up), mounts the attached distro disk (`/dev/sda`), and
//! `switch_root`s into it to run the real distribution's own `/sbin/init` — the same shape of
//! boot a real WSL2/Hyper-V Linux VM does, minus WSL's own vsock control protocol.

use std::path::Path;

use anyhow::Context as _;

/// Static x86_64 busybox binary, fetched once via:
/// `Invoke-WebRequest https://busybox.net/downloads/binaries/1.35.0-x86_64-linux-musl/busybox -OutFile busybox`
const BUSYBOX_URL: &str = "https://busybox.net/downloads/binaries/1.35.0-x86_64-linux-musl/busybox";

const INIT_SCRIPT: &str = "#!/busybox sh
/busybox mount -t devtmpfs devtmpfs /dev
/busybox mount -t proc proc /proc
/busybox mount -t sysfs sysfs /sys
/busybox mkdir -p /mnt/root
/busybox mount -t ext4 /dev/sda /mnt/root
/busybox cp /agent /mnt/root/tmp/wsl3-agent
/busybox chmod 755 /mnt/root/tmp/wsl3-agent
/busybox chroot /mnt/root /tmp/wsl3-agent &
exec /busybox switch_root /mnt/root /sbin/init
";

/// Cross-compiled via: `cd agent && cargo zigbuild --release --target x86_64-unknown-linux-musl`
const AGENT_BINARY_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/agent/target/x86_64-unknown-linux-musl/release/wsl3-agent"
);

/// Builds (or reuses a cached copy of) the initramfs, returning its path.
pub fn build(cache_dir: &Path) -> anyhow::Result<std::path::PathBuf> {
    std::fs::create_dir_all(cache_dir).context("create initramfs cache dir")?;

    let busybox_path = cache_dir.join("busybox");
    let busybox = std::fs::read(&busybox_path).with_context(|| {
        format!(
            "read busybox binary from `{}` (fetch it first: `Invoke-WebRequest {BUSYBOX_URL} -OutFile '{}'`)",
            busybox_path.display(),
            busybox_path.display()
        )
    })?;

    if busybox.len() < 4 || busybox[0..4] != [0x7f, b'E', b'L', b'F'] {
        anyhow::bail!(
            "`{}` does not look like an ELF binary",
            busybox_path.display()
        );
    }

    let agent = std::fs::read(AGENT_BINARY_PATH).with_context(|| {
        format!("read wsl3-agent binary from `{AGENT_BINARY_PATH}` (build it first: `cd agent && cargo zigbuild --release --target x86_64-unknown-linux-musl`)")
    })?;

    let archive_path = cache_dir.join("initrd.cpio");
    let archive = build_cpio(&busybox, &agent)?;
    std::fs::write(&archive_path, archive).context("write initramfs archive")?;

    Ok(archive_path)
}

fn build_cpio(busybox: &[u8], agent: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut next_ino = 1u32;

    write_entry(
        &mut out,
        &mut next_ino,
        "init",
        0o755,
        INIT_SCRIPT.as_bytes(),
    )?;
    write_entry(&mut out, &mut next_ino, "busybox", 0o755, busybox)?;
    write_entry(&mut out, &mut next_ino, "agent", 0o755, agent)?;
    write_trailer(&mut out, next_ino)?;

    Ok(out)
}

const CPIO_MAGIC: &str = "070701";

fn write_entry(
    out: &mut Vec<u8>,
    next_ino: &mut u32,
    name: &str,
    mode: u32,
    data: &[u8],
) -> anyhow::Result<()> {
    write_header(out, *next_ino, name, 0o100000 | mode, data.len() as u32)?;
    *next_ino += 1;
    out.extend_from_slice(data);
    pad4(out);
    Ok(())
}

fn write_trailer(out: &mut Vec<u8>, ino: u32) -> anyhow::Result<()> {
    write_header(out, ino, "TRAILER!!!", 0, 0)?;
    // The cpio format conventionally pads the whole archive to a 512-byte boundary.
    while !out.len().is_multiple_of(512) {
        out.push(0);
    }
    Ok(())
}

fn write_header(
    out: &mut Vec<u8>,
    ino: u32,
    name: &str,
    mode: u32,
    filesize: u32,
) -> anyhow::Result<()> {
    let namesize = name.len() as u32 + 1; // +1 for the NUL terminator

    let header = format!(
        "{magic}{ino:08x}{mode:08x}{uid:08x}{gid:08x}{nlink:08x}{mtime:08x}{filesize:08x}{devmajor:08x}{devminor:08x}{rdevmajor:08x}{rdevminor:08x}{namesize:08x}{check:08x}",
        magic = CPIO_MAGIC,
        uid = 0,
        gid = 0,
        nlink = 1,
        mtime = 0,
        devmajor = 0,
        devminor = 0,
        rdevmajor = 0,
        rdevminor = 0,
        check = 0,
    );

    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    pad4(out);

    Ok(())
}

fn pad4(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}
