//! Ext3 app-cache mirroring and self-learning `mincore(2)` sequential readahead.
//!
//! Mirrors the main `bilicomics` binary, launcher binaries, and bundled fonts
//! from `/mnt/us` (FUSE) into an ext3 cache directory (such as
//! `/var/local/bilicomics-app-cache`) using O(1) FAT32-tolerant `(size, mtime)`
//! checks, warms recorded `KHOT0001` hot executable pages (`hot-pages.v1`) and
//! `state.sqlite3` via `kindle-hot-pages`, and records resident startup pages
//! via `mincore(2)` after the first Shelf finishes.

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use kindle_hot_pages::{
    DEFAULT_MAX_HOT_BYTES, DEFAULT_READ_COALESCE_GAP, FileStamp, HotRun, RecordConfig,
    RecordOutcome, coalesce_runs, decode, record_current_exe,
};

const FALLBACK_WARM_BYTES: u64 = 4 * 1024 * 1024;
const SQLITE_WARM_BYTES: u64 = 4 * 1024 * 1024;
const PREAD_CHUNK_BYTES: usize = 512 * 1024;
const MIN_CACHE_FREE_BYTES: u64 = 64 * 1024 * 1024;
const HOT_PAGES_FILE: &str = "hot-pages.v1";
const HOT_PAGES_FLAG_SHELF: u8 = 0x01;

#[cfg(unix)]
fn file_stamp(path: &Path) -> Option<FileStamp> {
    FileStamp::from_path(path).ok()
}

#[cfg(unix)]
fn stamp_matches(a: Option<FileStamp>, b: FileStamp) -> bool {
    a.is_some_and(|existing| existing.matches(&b, true))
}

#[cfg(unix)]
fn copy_file_preserving_stamp(src: &Path, dst: &Path, stamp: FileStamp, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let pending = dst.with_extension("pending");
    {
        let mut input = File::open(src)
            .with_context(|| format!("Open source {} for cache mirror", src.display()))?;
        let mut output = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&pending)
            .with_context(|| format!("Create pending cache file {}", pending.display()))?;
        let mut buf = vec![0u8; PREAD_CHUNK_BYTES];
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            output.write_all(&buf[..n])?;
        }
        output.set_permissions(fs::Permissions::from_mode(mode))?;
        // Preserve exact `(mtime_sec, mtime_nsec)` so future launches validate
        // the mirrored copy with a single O(1) stat call and zero hashing.
        use std::os::fd::AsRawFd;
        let times = [
            libc::timespec {
                tv_sec: stamp.mtime_sec as libc::time_t,
                tv_nsec: stamp.mtime_nsec as libc::c_long,
            },
            libc::timespec {
                tv_sec: stamp.mtime_sec as libc::time_t,
                tv_nsec: stamp.mtime_nsec as libc::c_long,
            },
        ];
        // SAFETY: valid open fd and 2-element timespec array.
        let rc = unsafe { libc::futimens(output.as_raw_fd(), times.as_ptr()) };
        ensure!(
            rc == 0,
            "Failed to preserve cache mirror mtime: {}",
            std::io::Error::last_os_error()
        );
    }
    fs::rename(&pending, dst)
        .with_context(|| format!("Atomically publish cache file {}", dst.display()))?;
    Ok(())
}

#[cfg(unix)]
fn available_space_bytes(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let probe = if path.exists() { path } else { path.parent()? };
    let c_path = CString::new(probe.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is NUL-terminated and `stat` is a valid out-pointer.
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

#[cfg(target_os = "linux")]
fn set_rt_ioprio_best_effort() {
    // IOPRIO_WHO_PROCESS = 1, IOPRIO_CLASS_BE = 2, priority = 4.
    // Because cold-page readahead runs asynchronously after `app-cache-exe` is
    // published, keep it in Best-Effort class so Linux 4.9 CFQ never lets it
    // starve the foreground nice -5 `bilicomics` process's own demand faults.
    const IOPRIO_WHO_PROCESS: libc::c_long = 1;
    const IOPRIO_PRIO_BE4: libc::c_long = (2 << 13) | 4;
    // SAFETY: read-only scheduling hint for current thread; errors are ignored.
    unsafe {
        let _ = libc::syscall(
            libc::SYS_ioprio_set,
            IOPRIO_WHO_PROCESS,
            0 as libc::c_long,
            IOPRIO_PRIO_BE4,
        );
    }
}

#[cfg(not(target_os = "linux"))]
fn set_rt_ioprio_best_effort() {}

#[cfg(unix)]
fn pread_ranges(path: &Path, ranges: &[(u64, u64)], buf: &mut [u8]) -> u64 {
    use std::os::unix::fs::FileExt;
    let Ok(file) = File::open(path) else {
        return 0;
    };
    let mut total = 0u64;
    for &(start, len) in ranges {
        let mut offset = start;
        let mut remaining = len;
        while remaining > 0 {
            let chunk = (remaining as usize).min(buf.len());
            match file.read_at(&mut buf[..chunk], offset) {
                Ok(0) => break,
                Ok(n) => {
                    total += n as u64;
                    offset += n as u64;
                    remaining = remaining.saturating_sub(n as u64);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }
    total
}

#[cfg(unix)]
fn file_prefix_range(path: &Path, max_bytes: u64) -> Option<(u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    let len = meta.len().min(max_bytes);
    (len > 0).then_some((0, len))
}

/// Filter `ranges` down to sub-ranges whose pages are not yet resident in the
/// Linux page cache (`mincore(2)`), coalescing gaps up to `DEFAULT_READ_COALESCE_GAP`.
/// Warm launches skip already-resident executable/database/font bytes with zero
/// `pread` copying and zero I/O contention against launcher setup.
#[cfg(target_os = "linux")]
fn non_resident_ranges(path: &Path, ranges: &[(u64, u64)]) -> Vec<(u64, u64)> {
    use std::os::fd::AsRawFd;

    if ranges.is_empty() {
        return Vec::new();
    }
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };
    let file_len = meta.len();
    if file_len == 0 {
        return Vec::new();
    }
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page_size <= 0 {
        return ranges.to_vec();
    }
    let page_size = page_size as u64;
    let page_mask = !(page_size - 1);

    let mut cold_runs: Vec<HotRun> = Vec::new();
    for &(start, len) in ranges {
        if start >= file_len || len == 0 {
            continue;
        }
        let clamped_end = start.saturating_add(len).min(file_len);
        let map_start = start & page_mask;
        let map_len_u64 = clamped_end.saturating_sub(map_start);
        let Ok(map_len) = usize::try_from(map_len_u64) else {
            if let Ok(len32) = u32::try_from(clamped_end - start) {
                cold_runs.push(HotRun { offset: start, len: len32 });
            }
            continue;
        };
        if map_len == 0 {
            continue;
        }
        // SAFETY: `file` is a valid readable regular file and `map_start` is page-aligned.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                map_len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                map_start as libc::off_t,
            )
        };
        if ptr == libc::MAP_FAILED {
            if let Ok(len32) = u32::try_from(clamped_end - start) {
                cold_runs.push(HotRun { offset: start, len: len32 });
            }
            continue;
        }
        let num_pages = map_len.div_ceil(page_size as usize);
        let mut resident = vec![0u8; num_pages];
        // SAFETY: `ptr..ptr+map_len` is a valid mapping and `resident` has `ceil(map_len/page_size)` bytes.
        let rc = unsafe { libc::mincore(ptr, map_len, resident.as_mut_ptr()) };
        unsafe {
            let _ = libc::munmap(ptr, map_len);
        }
        if rc != 0 {
            if let Ok(len32) = u32::try_from(clamped_end - start) {
                cold_runs.push(HotRun { offset: start, len: len32 });
            }
            continue;
        }
        let mut run_start: Option<u64> = None;
        let mut run_len = 0u64;
        for (page_idx, &flag) in resident.iter().enumerate() {
            let page_off = map_start.saturating_add((page_idx as u64).saturating_mul(page_size));
            if (flag & 1) == 0 && page_off < clamped_end {
                let page_bytes = clamped_end.saturating_sub(page_off).min(page_size);
                if run_start.is_none() {
                    run_start = Some(page_off);
                    run_len = page_bytes;
                } else {
                    run_len = run_len.saturating_add(page_bytes);
                }
            } else if let Some(off) = run_start.take() {
                if let Ok(len32) = u32::try_from(run_len)
                    && len32 > 0
                {
                    cold_runs.push(HotRun { offset: off, len: len32 });
                }
                run_len = 0;
            }
        }
        if let Some(off) = run_start.take()
            && let Ok(len32) = u32::try_from(run_len)
            && len32 > 0
        {
            cold_runs.push(HotRun { offset: off, len: len32 });
        }
    }
    coalesce_runs(cold_runs, DEFAULT_READ_COALESCE_GAP, DEFAULT_MAX_HOT_BYTES)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn non_resident_ranges(_path: &Path, ranges: &[(u64, u64)]) -> Vec<(u64, u64)> {
    ranges.to_vec()
}

#[cfg(unix)]
fn publish_ready_path(ready_file: &Path, cached_exe: &Path) -> Result<()> {
    let mut pending = ready_file.as_os_str().to_os_string();
    pending.push(".pending");
    let pending = PathBuf::from(pending);
    let mut content = cached_exe.to_string_lossy().into_owned();
    content.push('\n');
    fs::write(&pending, content.as_bytes())
        .with_context(|| format!("Write cache readiness marker {}", pending.display()))?;
    fs::rename(&pending, ready_file)
        .with_context(|| format!("Publish cache readiness marker {}", ready_file.display()))?;
    Ok(())
}

/// Mirror `bilicomics` and its bundled fonts into `cache_dir` when needed,
/// atomically publish `ready_file` as soon as the ext3 mirror is ready so the
/// launcher can `exec` immediately, and then asynchronously warm any cold
/// executable/database/font pages into the Linux page cache.
#[cfg(unix)]
pub fn prepare_and_warm_cache(
    home_dir: &Path,
    data_dir: &Path,
    cache_dir: &Path,
    ready_file: Option<&Path>,
) -> Result<PathBuf> {
    crate::log_sinks::boost_startup_priority();
    let src_exe = home_dir.join("app").join("bilicomics");
    let src_stamp = file_stamp(&src_exe)
        .with_context(|| format!("Source executable {} is missing", src_exe.display()))?;

    fs::create_dir_all(cache_dir)
        .with_context(|| format!("Create app cache directory {}", cache_dir.display()))?;
    let cached_exe = cache_dir.join("bilicomics");
    let need_exe_copy = !stamp_matches(file_stamp(&cached_exe), src_stamp);
    if need_exe_copy {
        let free = available_space_bytes(cache_dir).unwrap_or(0);
        ensure!(
            free >= src_stamp.size.saturating_add(MIN_CACHE_FREE_BYTES),
            "Insufficient free space on cache filesystem ({free} bytes available)"
        );
        copy_file_preserving_stamp(&src_exe, &cached_exe, src_stamp, 0o755)?;
        let _ = fs::remove_file(cache_dir.join(HOT_PAGES_FILE));
    }

    // Mirror launcher helper and static native launcher into ext3 cache too so
    // cold launches avoid FUSE `/mnt/us` exec latency on every startup binary.
    for helper_name in ["bilicomics-launcher", "kindle-launcher-helper"] {
        let src_aux = home_dir.join("app").join(helper_name);
        if let Some(aux_stamp) = file_stamp(&src_aux) {
            let dst_aux = cache_dir.join(helper_name);
            if !stamp_matches(file_stamp(&dst_aux), aux_stamp) {
                let free = available_space_bytes(cache_dir).unwrap_or(0);
                if free >= aux_stamp.size.saturating_add(MIN_CACHE_FREE_BYTES) {
                    let _ = copy_file_preserving_stamp(&src_aux, &dst_aux, aux_stamp, 0o755);
                }
            }
        }
    }

    // Mirror bundled external fonts into ext3 cache so first-Shelf CJK glyph
    // faults stay off `/mnt/us` FUSE.
    let src_fonts = home_dir.join("assets").join("fonts");
    let cached_fonts = cache_dir.join("fonts");
    if src_fonts.is_dir() && fs::create_dir_all(&cached_fonts).is_ok() {
        if let Ok(entries) = fs::read_dir(&src_fonts) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !name.ends_with(".otf") && !name.ends_with(".ttf") {
                    continue;
                }
                let Some(stamp) = file_stamp(&path) else {
                    continue;
                };
                let dst = cached_fonts.join(name);
                if !stamp_matches(file_stamp(&dst), stamp) {
                    let free = available_space_bytes(&cached_fonts).unwrap_or(0);
                    if free >= stamp.size.saturating_add(MIN_CACHE_FREE_BYTES) {
                        let _ = copy_file_preserving_stamp(&path, &dst, stamp, 0o644);
                    }
                }
            }
        }
    }

    // Publish readiness BEFORE cold-page readahead so `launch.sh` never blocks
    // application `exec` on slow eMMC reads.
    if let Some(ready) = ready_file {
        publish_ready_path(ready, &cached_exe)?;
    }
    crate::log_sinks::restore_normal_priority();

    let hot_path = cache_dir.join(HOT_PAGES_FILE);
    let ranges = fs::read(&hot_path)
        .ok()
        .and_then(|bytes| decode(&bytes, Some(&src_stamp), true))
        .map(|parsed| coalesce_runs(parsed.runs, DEFAULT_READ_COALESCE_GAP, DEFAULT_MAX_HOT_BYTES))
        .unwrap_or_else(|| vec![(0, src_stamp.size.min(FALLBACK_WARM_BYTES))]);

    // Check page residency first so warm launches do not waste CPU or I/O
    // copying already-cached bytes to userspace while launcher setup runs.
    let exe_cold = non_resident_ranges(&cached_exe, &ranges);
    let mut side_cold: Vec<(PathBuf, Vec<(u64, u64)>)> = Vec::new();
    let db_path = data_dir.join("state.sqlite3");
    if let Some(prefix) = file_prefix_range(&db_path, SQLITE_WARM_BYTES) {
        let cold = non_resident_ranges(&db_path, &[prefix]);
        if !cold.is_empty() {
            side_cold.push((db_path, cold));
        }
    }

    if exe_cold.is_empty() && side_cold.is_empty() {
        return Ok(cached_exe);
    }

    // Warm sequentially on one thread (`state.sqlite3` first so metadata is
    // immediately hot, then executable hot pages in ascending order).
    set_rt_ioprio_best_effort();
    let mut buf = vec![0u8; PREAD_CHUNK_BYTES];
    for (path, cold) in side_cold {
        pread_ranges(&path, &cold, &mut buf);
    }
    if !exe_cold.is_empty() {
        pread_ranges(&cached_exe, &exe_cold, &mut buf);
    }
    Ok(cached_exe)
}

#[cfg(not(unix))]
pub fn prepare_and_warm_cache(
    _home_dir: &Path,
    _data_dir: &Path,
    _cache_dir: &Path,
    _ready_file: Option<&Path>,
) -> Result<PathBuf> {
    anyhow::bail!("App cache warming is supported on Unix platforms only")
}

/// Spawn a detached background thread after first-Shelf render to record the
/// current executable's resident startup pages via `mincore(2)` into
/// `hot-pages.v1` (`KHOT0001`) for subsequent cold launches.
pub fn record_hot_pages_async() {
    #[cfg(target_os = "linux")]
    {
        let Some(cache_dir) = std::env::var_os("BILICOMICS_APP_CACHE_DIR").filter(|v| !v.is_empty())
        else {
            return;
        };
        let cache_dir = PathBuf::from(cache_dir);
        let _ = std::thread::Builder::new()
            .name("bilicomics-hot-pages".into())
            .spawn(move || {
                let _ = record_hot_pages_in(&cache_dir);
            });
    }
}

#[cfg(target_os = "linux")]
fn record_hot_pages_in(cache_dir: &Path) -> Result<usize> {
    let expected = cache_dir.join("bilicomics");
    let out_path = cache_dir.join(HOT_PAGES_FILE);
    let config = RecordConfig {
        requested_flags: HOT_PAGES_FLAG_SHELF,
        ..RecordConfig::default()
    };
    match record_current_exe(&out_path, Some(&expected), &config)? {
        RecordOutcome::Recorded { runs, .. } => Ok(runs),
        _ => Ok(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kindle_hot_pages::encode;

    #[test]
    fn hot_pages_khot0001_roundtrip_and_32k_gap_coalescing() {
        let stamp = FileStamp {
            size: 20 * 1024 * 1024,
            mtime_sec: 1_700_000_000,
            mtime_nsec: 123_456,
        };
        let runs = vec![
            HotRun { offset: 0, len: 16 * 1024 },
            HotRun { offset: 32 * 1024, len: 8 * 1024 },   // 16 KiB gap -> merges
            HotRun { offset: 128 * 1024, len: 64 * 1024 }, // 88 KiB gap -> separate
            HotRun { offset: 224 * 1024, len: 16 * 1024 }, // 32 KiB gap -> merges
        ];
        let encoded = encode(stamp, HOT_PAGES_FLAG_SHELF, &runs);
        let decoded = decode(&encoded, Some(&stamp), true).expect("valid KHOT0001 record");
        assert_eq!(decoded.flags, HOT_PAGES_FLAG_SHELF);
        assert_eq!(decoded.runs, runs);

        // Stale size must reject the old hot-pages record.
        let stale = FileStamp { size: stamp.size + 1, ..stamp };
        assert!(decode(&encoded, Some(&stale), true).is_none());

        let merged = coalesce_runs(decoded.runs, DEFAULT_READ_COALESCE_GAP, DEFAULT_MAX_HOT_BYTES);
        assert_eq!(merged, vec![(0, 40 * 1024), (128 * 1024, 112 * 1024)]);

        // Total budget cap is strictly respected.
        let capped = coalesce_runs(runs, DEFAULT_READ_COALESCE_GAP, 50 * 1024);
        assert_eq!(capped, vec![(0, 40 * 1024), (128 * 1024, 10 * 1024)]);
    }

    #[cfg(unix)]
    #[test]
    fn mirror_and_warm_cache_copies_once_and_skips_unchanged_binary() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        let data = dir.path().join("data");
        let cache = dir.path().join("cache");
        fs::create_dir_all(home.join("app"))?;
        fs::create_dir_all(home.join("assets/fonts"))?;
        fs::create_dir_all(&data)?;
        let exe_bytes = vec![0xABu8; 64 * 1024];
        fs::write(home.join("app/bilicomics"), &exe_bytes)?;
        fs::write(home.join("assets/fonts/NotoSansCJKsc-Regular.otf"), b"font-bytes")?;
        fs::write(data.join("state.sqlite3"), b"sqlite-fixture")?;

        let ready = dir.path().join("app-cache-exe");
        let cached = prepare_and_warm_cache(&home, &data, &cache, Some(&ready))?;
        assert_eq!(cached, cache.join("bilicomics"));
        assert_eq!(fs::read_to_string(&ready)?.trim(), cached.to_string_lossy());
        assert_eq!(fs::read(&cached)?, exe_bytes);
        assert_eq!(
            fs::read(cache.join("fonts/NotoSansCJKsc-Regular.otf"))?,
            b"font-bytes"
        );

        // Write a valid KHOT0001 hot-pages record and verify a second call preserves it.
        let stamp = file_stamp(&cached).unwrap();
        let hot = cache.join(HOT_PAGES_FILE);
        fs::write(
            &hot,
            encode(stamp, HOT_PAGES_FLAG_SHELF, &[HotRun { offset: 0, len: 4096 }]),
        )?;
        let cached2 = prepare_and_warm_cache(&home, &data, &cache, Some(&ready))?;
        assert_eq!(cached2, cached);
        assert!(hot.is_file());

        // Changing the source binary invalidates hot-pages.v1 and updates the cache.
        let updated = vec![0xCDu8; 68 * 1024];
        fs::write(home.join("app/bilicomics"), &updated)?;
        let cached3 = prepare_and_warm_cache(&home, &data, &cache, None)?;
        assert_eq!(fs::read(&cached3)?, updated);
        assert!(!hot.exists());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn non_resident_ranges_skips_warm_pages_and_detects_evicted_pages() -> Result<()> {
        use std::os::fd::AsRawFd;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sample.bin");
        let payload = vec![0x5Au8; 128 * 1024];
        fs::write(&path, &payload)?;

        // Freshly written file pages are resident in Linux page cache.
        let warm = non_resident_ranges(&path, &[(0, payload.len() as u64)]);
        assert!(
            warm.is_empty(),
            "Expected freshly written pages to be resident, got {warm:?}"
        );

        // Ask the kernel to drop pages via POSIX_FADV_DONTNEED and verify detection
        // if the backing filesystem evicted them (tmpfs ignores DONTNEED).
        let file = File::open(&path)?;
        unsafe {
            let _ = libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
        }
        let after = non_resident_ranges(&path, &[(0, payload.len() as u64)]);
        for &(offset, len) in &after {
            assert!(offset.saturating_add(len) <= payload.len() as u64);
            assert!(len > 0);
        }
        Ok(())
    }
}
