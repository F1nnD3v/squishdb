//! Free disk space, which `std` does not report.

use std::path::Path;

/// Bytes that this process may still write to the volume of `dir`, or `None` where the platform
/// is not covered or the call fails.
#[cfg(windows)]
pub(crate) fn free_bytes(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;

    extern "system" {
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            available: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
    }

    let dir: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut available = 0u64;
    let null = std::ptr::null_mut();
    // SAFETY: `dir` ends with a NUL, and the call accepts null for the two values nobody reads.
    let ok = unsafe { GetDiskFreeSpaceExW(dir.as_ptr(), &mut available, null, null) };
    (ok != 0).then_some(available)
}

/// `f_frsize` is the second 8-byte word of `statvfs` on both systems. `f_bavail` is the fifth word
/// on Linux and a 32-bit value at byte 24 on macOS.
#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64",
    target_endian = "little"
))]
pub(crate) fn free_bytes(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;

    extern "C" {
        fn statvfs(path: *const std::ffi::c_char, buf: *mut u64) -> i32;
    }

    let dir = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut stat = [0u64; 32];
    // SAFETY: `dir` ends with a NUL, and 256 bytes hold the struct (112 on Linux, 64 on macOS).
    if unsafe { statvfs(dir.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return None;
    }
    let blocks = if cfg!(target_os = "macos") { stat[3] & 0xFFFF_FFFF } else { stat[4] };
    blocks.checked_mul(stat[1])
}

#[cfg(not(any(
    windows,
    all(
        any(target_os = "linux", target_os = "macos"),
        target_pointer_width = "64",
        target_endian = "little"
    )
)))]
pub(crate) fn free_bytes(_: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn reports_a_plausible_size() {
        let free = super::free_bytes(&std::env::temp_dir());
        if cfg!(any(windows, all(target_os = "linux", target_arch = "x86_64"))) {
            // Between 1 MiB and 1 EiB, so a misread field fails.
            assert!((1 << 20..1 << 60).contains(&free.unwrap()), "{free:?}");
        }
        assert_eq!(super::free_bytes(std::path::Path::new("no/such/dir")), None);
    }
}
