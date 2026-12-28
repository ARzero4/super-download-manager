//! Disk I/O: positioned writes, sparse preallocation, durable sync.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// Create (or open) the partial file and size it to `len` without a zero-fill stall.
///
/// On NTFS a write far past the valid-data length forces the kernel to zero-fill the gap
/// synchronously (Edge's multi-GB "stall" bug). Marking the file sparse avoids that: only
/// the ranges we actually write get allocated. We never use `SetFileValidData` (needs admin
/// rights and can expose stale disk contents).
pub fn open_part_file(path: &Path, len: Option<u64>, create_new: bool) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.read(true).write(true);
    if create_new {
        o.create_new(true);
    }
    let f = o.open(path)?;
    if create_new {
        set_sparse(&f);
        if let Some(len) = len {
            f.set_len(len)?;
        }
    }
    Ok(f)
}

#[cfg(windows)]
fn set_sparse(f: &File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
    let mut returned = 0u32;
    // Best effort: FAT32/exFAT don't support sparse files; we simply continue.
    unsafe {
        DeviceIoControl(
            f.as_raw_handle() as _,
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        );
    }
}

#[cfg(not(windows))]
fn set_sparse(_f: &File) {
    // ftruncate already produces a sparse file on ext4/APFS/btrfs/xfs.
}

/// Write all of `buf` at absolute `offset`, independent of the file cursor.
pub fn write_all_at(f: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    while !buf.is_empty() {
        let n = write_at(f, buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "failed to write"));
        }
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(windows)]
fn write_at(f: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    f.seek_write(buf, offset)
}

#[cfg(unix)]
fn write_at(f: &File, buf: &[u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    f.write_at(buf, offset)
}

/// Write `data` to `path` atomically: temp file, fsync, rename over the target.
pub fn atomic_write(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = crate::filename::with_suffix(path, ".tmp");
    {
        let mut f = File::create(&tmp)?;
        io::Write::write_all(&mut f, data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

/// Bytes available to this user on the volume holding `path` (or its nearest existing
/// ancestor, since the destination folder may not exist yet). `None` if unknown.
pub fn free_space(path: &Path) -> Option<u64> {
    let mut p = path;
    while !p.exists() {
        p = p.parent()?;
    }
    free_space_impl(p)
}

#[cfg(windows)]
fn free_space_impl(p: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0u64;
    // SAFETY: `wide` is NUL-terminated and outlives the call; the out pointer is valid.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) };
    (ok != 0).then_some(free)
}

#[cfg(not(windows))]
fn free_space_impl(_p: &Path) -> Option<u64> {
    None
}
