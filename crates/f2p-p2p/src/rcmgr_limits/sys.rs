//! Runtime probing of total memory and the file-descriptor limit.

/// Total physical memory: `MemTotal` from `/proc/meminfo` on unix; on
/// Windows, `GlobalMemoryStatusEx`. `0` (the `None` case) makes `scale` fall
/// back to the base limits, which is the behaviour when the value cannot be
/// read.
pub fn total_memory() -> i64 {
    #[cfg(unix)]
    {
        if let Ok(s) = std::fs::read_to_string("/proc/meminfo")
            && let Some(kb) = parse_meminfo_total(&s)
        {
            return kb.saturating_mul(1024);
        }
        0
    }
    #[cfg(windows)]
    {
        windows_total_memory()
    }
    #[cfg(not(any(unix, windows)))]
    {
        0
    }
}

/// Parses `MemTotal:  16384000 kB` out of `/proc/meminfo`.
#[cfg(any(unix, test))]
fn parse_meminfo_total(s: &str) -> Option<i64> {
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kb = rest.trim().trim_end_matches(" kB").trim();
            return kb.parse::<i64>().ok();
        }
    }
    None
}

/// On Windows the FD count is `usize::MAX`; on unix it reads `RLIMIT_NOFILE`.
/// `/proc/self/limits` is the same soft limit without a libc dependency and
/// works on Android.
pub fn num_fds() -> usize {
    #[cfg(windows)]
    {
        usize::MAX
    }
    #[cfg(unix)]
    {
        if let Ok(s) = std::fs::read_to_string("/proc/self/limits")
            && let Some(n) = parse_no_file_limit(&s)
        {
            return n;
        }
        0
    }
    #[cfg(not(any(unix, windows)))]
    {
        0
    }
}

/// Parse the soft `Max open files` column of `/proc/self/limits`.
#[cfg(any(unix, test))]
fn parse_no_file_limit(s: &str) -> Option<usize> {
    for line in s.lines() {
        let line = line.trim_start();
        if let Some(rest) = line.strip_prefix("Max open files") {
            // Columns: soft, hard, units.
            let soft = rest.split_whitespace().next()?;
            return soft.parse::<usize>().ok();
        }
    }
    None
}

#[cfg(windows)]
fn windows_total_memory() -> i64 {
    #[repr(C)]
    struct MemoryStatusEx {
        dw_length: u32,
        dw_memory_load: u32,
        ull_total_phys: u64,
        ull_avail_phys: u64,
        ull_total_page_file: u64,
        ull_avail_page_file: u64,
        ull_total_virtual: u64,
        ull_avail_virtual: u64,
        ull_avail_extended_virtual: u64,
    }
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(buf: *mut MemoryStatusEx) -> i32;
    }
    let mut status = MemoryStatusEx {
        dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
        dw_memory_load: 0,
        ull_total_phys: 0,
        ull_avail_phys: 0,
        ull_total_page_file: 0,
        ull_avail_page_file: 0,
        ull_total_virtual: 0,
        ull_avail_virtual: 0,
        ull_avail_extended_virtual: 0,
    };
    // SAFETY: the struct is repr(C) and sized as the API expects; the call
    // writes only into the provided buffer.
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
    if ok == 0 {
        return 0;
    }
    status.ull_total_phys as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meminfo_parsing() {
        let sample = "MemTotal:       16384000 kB\nMemFree:  100 kB\n";
        assert_eq!(parse_meminfo_total(sample), Some(16_384_000));
        assert_eq!(parse_meminfo_total("MemFree: 1 kB"), None);
        let limits = "Limit                     Soft Limit           Hard Limit           Units\nMax open files            1048576              1048576              files\n";
        assert_eq!(parse_no_file_limit(limits), Some(1_048_576));
        assert_eq!(parse_no_file_limit("Max locked memory 65536"), None);
    }
}
