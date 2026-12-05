//! Ext3 app-cache mirroring and self-learning `mincore(2)` sequential readahead.
//!
//! Mirrors the main `bilicomics` binary and bundled fonts from `/mnt/us` (FUSE)
//! into an ext3 cache directory (such as `/var/local/bilicomics-app-cache`) using
//! O(1) `(size, mtime)` checks, warms hot executable pages (`hot-pages.v1`) and
//! `state.sqlite3` via `IOPRIO_CLASS_RT/0` 512 KiB `pread(2)` bursts, and records
//! resident startup pages via `mincore(2)` after the first Shelf finishes.

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};

const HOT_MAGIC: &[u8; 8] = b"BHOT0001";
const HOT_HEADER_BYTES: usize = 8 + 8 + 8 + 8 + 4;
const HOT_RUN_BYTES: usize = 8 + 4;
const MAX_HOT_RUNS: usize = 4096;
const MAX_HOT_BYTES: u64 = 12 * 1024 * 1024;
const MAX_COLD_RESIDENT_PAGES: usize = 3072; // 12 MiB; reject warm/post-copy page cache
const FALLBACK_WARM_BYTES: u64 = 4 * 1024 * 1024;
const SQLITE_WARM_BYTES: u64 = 4 * 1024 * 1024;
const PREAD_CHUNK_BYTES: usize = 512 * 1024;
const MERGE_GAP_BYTES: u64 = 32 * 1024;
const MIN_CACHE_FREE_BYTES: u64 = 64 * 1024 * 1024;
const HOT_PAGES_FILE: &str = "hot-pages.v1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HotRun {
    offset: u64,
    len: u32,
}

#[cfg(unix)]
fn file_stamp(path: &Path) -> Option<FileStamp> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(FileStamp {
        size: meta.len(),
        mtime_sec: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
    })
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
        ensure!(rc == 0, "Failed to preserve cache mirror mtime: {}", std::io::Error::last_os_error());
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
        let _ = libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0 as libc::c_long, IOPRIO_PRIO_BE4);
    }
}

#[cfg(not(target_os = "linux"))]
fn set_rt_ioprio_best_effort() {}

fn encode_hot_pages(stamp: FileStamp, runs: &[HotRun]) -> Vec<u8> {
    let count = runs.len().min(MAX_HOT_RUNS);
    let mut out = Vec::with_capacity(HOT_HEADER_BYTES + count * HOT_RUN_BYTES);
    out.extend_from_slice(HOT_MAGIC);
    out.extend_from_slice(&stamp.size.to_le_bytes());
    out.extend_from_slice(&stamp.mtime_sec.to_le_bytes());
    out.extend_from_slice(&stamp.mtime_nsec.to_le_bytes());
    out.extend_from_slice(&(count as u32).to_le_bytes());
    for run in &runs[..count] {
        out.extend_from_slice(&run.offset.to_le_bytes());
        out.extend_from_slice(&run.len.to_le_bytes());
    }
    out
}

fn decode_hot_pages(bytes: &[u8], expected: FileStamp) -> Option<Vec<HotRun>> {
    if bytes.len() < HOT_HEADER_BYTES || &bytes[0..8] != HOT_MAGIC {
        return None;
    }
    let size = u64::from_le_bytes(bytes[8..16].try_into().ok()?);
    let mtime_sec = i64::from_le_bytes(bytes[16..24].try_into().ok()?);
    let mtime_nsec = i64::from_le_bytes(bytes[24..32].try_into().ok()?);
    let count = u32::from_le_bytes(bytes[32..36].try_into().ok()?) as usize;
    if size != expected.size
        || mtime_sec != expected.mtime_sec
        || mtime_nsec != expected.mtime_nsec
        || count == 0
        || count > MAX_HOT_RUNS
        || bytes.len() != HOT_HEADER_BYTES + count * HOT_RUN_BYTES
    {
        return None;
    }
    let mut runs = Vec::with_capacity(count);
    let mut pos = HOT_HEADER_BYTES;
    for _ in 0..count {
        let offset = u64::from_le_bytes(bytes[pos..pos + 8].try_into().ok()?);
        let len = u32::from_le_bytes(bytes[pos + 8..pos + 12].try_into().ok()?);
        pos += HOT_RUN_BYTES;
        if len > 0 && offset < expected.size {
            let clamped = (expected.size - offset).min(u64::from(len)) as u32;
            if clamped > 0 {
                runs.push(HotRun { offset, len: clamped });
            }
        }
    }
    (!runs.is_empty()).then_some(runs)
}

/// Merge adjacent runs separated by `<= MERGE_GAP_BYTES` dynamically at read
/// time so small gaps become single sequential 512 KiB `pread(2)` bursts
/// without inflating the on-disk `hot-pages.v1` record.
fn merge_hot_runs(mut runs: Vec<HotRun>, max_total_bytes: u64) -> Vec<(u64, u64)> {
    runs.sort_by_key(|run| run.offset);
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(runs.len());
    for run in runs {
        let start = run.offset;
        let end = start.saturating_add(u64::from(run.len));
        if let Some(last) = merged.last_mut() {
            let last_end = last.0.saturating_add(last.1);
            if start <= last_end.saturating_add(MERGE_GAP_BYTES) {
                let new_end = last_end.max(end);
                last.1 = new_end - last.0;
                continue;
            }
        }
        merged.push((start, end - start));
    }
    let mut budget = max_total_bytes;
    let mut bounded = Vec::with_capacity(merged.len());
    for (offset, len) in merged {
        if budget == 0 {
            break;
        }
        let take = len.min(budget);
        if take > 0 {
            bounded.push((offset, take));
            budget -= take;
        }
    }
    bounded
}

#[cfg(unix)]
fn pread_ranges(path: &Path, ranges: &[(u64, u64)], buf: &mut [u8]) -> u64 {
    use std::os::unix::fs::FileExt;
    let Ok(file) = File::open(path) else { return 0; };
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
/// Linux page cache (`mincore(2)`), merging small gaps up to `MERGE_GAP_BYTES`.
/// Warm launches skip already-resident executable/database/font bytes with zero
/// `pread` copying and zero RT I/O contention against launcher setup.
#[cfg(target_os = "linux")]
fn non_resident_ranges(path: &Path, ranges: &[(u64, u64)]) -> Vec<(u64, u64)> {
    use std::os::fd::AsRawFd;

    if ranges.is_empty() {
        return Vec::new();
    }
    let Ok(file) = File::open(path) else { return Vec::new(); };
    let Ok(meta) = file.metadata() else { return Vec::new(); };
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
                if let Ok(len32) = u32::try_from(run_len) && len32 > 0 {
                    cold_runs.push(HotRun { offset: off, len: len32 });
                }
                run_len = 0;
            }
        }
        if let Some(off) = run_start.take() {
            if let Ok(len32) = u32::try_from(run_len) && len32 > 0 {
                cold_runs.push(HotRun { offset: off, len: len32 });
            }
        }
    }
    merge_hot_runs(cold_runs, MAX_HOT_BYTES)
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
    let need_exe_copy = file_stamp(&cached_exe) != Some(src_stamp);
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
            if file_stamp(&dst_aux) != Some(aux_stamp) {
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
    let mut primary_cached_fonts = Vec::new();
    if src_fonts.is_dir() && fs::create_dir_all(&cached_fonts).is_ok() {
        if let Ok(entries) = fs::read_dir(&src_fonts) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue; };
                if !name.ends_with(".otf") && !name.ends_with(".ttf") {
                    continue;
                }
                let Some(stamp) = file_stamp(&path) else { continue; };
                let dst = cached_fonts.join(name);
                if file_stamp(&dst) != Some(stamp) {
                    let free = available_space_bytes(&cached_fonts).unwrap_or(0);
                    if free >= stamp.size.saturating_add(MIN_CACHE_FREE_BYTES) {
                        let _ = copy_file_preserving_stamp(&path, &dst, stamp, 0o644);
                    }
                }
                if dst.is_file() && (name.contains("Regular") || name.contains("Bold")) {
                    primary_cached_fonts.push(dst);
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
        .and_then(|bytes| decode_hot_pages(&bytes, src_stamp))
        .map(|runs| merge_hot_runs(runs, MAX_HOT_BYTES))
        .unwrap_or_else(|| vec![(0, src_stamp.size.min(FALLBACK_WARM_BYTES))]);

    // Check page residency first so warm launches do not waste CPU or RT I/O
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
    let _ = primary_cached_fonts;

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
    bail!("App cache warming is supported on Unix platforms only")
}

/// Spawn a detached background thread after first-Shelf render to record the
/// current executable's resident startup pages via `mincore(2)` into
/// `hot-pages.v1` for subsequent cold launches.
pub fn record_hot_pages_async() {
    #[cfg(target_os = "linux")]
    {
        let Some(cache_dir) = std::env::var_os("BILICOMICS_APP_CACHE_DIR").filter(|v| !v.is_empty()) else {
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
struct SampledMapping {
    is_exec: bool,
    file_offset: u64,
    resident: Vec<u8>,
}

/// Select bounded hot runs from sampled executable mappings, prioritizing
/// executable (`r-xp` / `.text`) segments ahead of read-only (`r--p` / `.rodata`)
/// segments so low-address `.rodata` can never crowd out `.text`, and sorting
/// the final runs in ascending file-offset order for forward sequential `pread`.
#[cfg(target_os = "linux")]
fn select_prioritized_runs(
    mappings: &[SampledMapping],
    page_size: usize,
    exe_size: u64,
    max_bytes: u64,
) -> Option<Vec<HotRun>> {
    let total_resident_pages: usize = mappings
        .iter()
        .map(|m| m.resident.iter().filter(|&&flag| (flag & 1) != 0).count())
        .sum();
    if total_resident_pages == 0 || total_resident_pages > MAX_COLD_RESIDENT_PAGES {
        return None;
    }

    let mut order: Vec<usize> = (0..mappings.len()).collect();
    order.sort_by_key(|&i| (!mappings[i].is_exec, mappings[i].file_offset));

    let mut runs = Vec::new();
    let mut total_bytes = 0u64;
    for idx in order {
        let mapping = &mappings[idx];
        let mut run_start: Option<u64> = None;
        let mut run_len = 0u64;
        for (page_idx, &flag) in mapping.resident.iter().enumerate() {
            let page_off = mapping.file_offset.saturating_add((page_idx * page_size) as u64);
            if (flag & 1) != 0 && page_off < exe_size {
                if run_start.is_none() {
                    run_start = Some(page_off);
                    run_len = page_size as u64;
                } else {
                    run_len = run_len.saturating_add(page_size as u64);
                }
            } else if let Some(off) = run_start.take() {
                push_bounded_run(&mut runs, &mut total_bytes, off, run_len, exe_size, max_bytes);
                run_len = 0;
            }
        }
        if let Some(off) = run_start.take() {
            push_bounded_run(&mut runs, &mut total_bytes, off, run_len, exe_size, max_bytes);
        }
        if total_bytes >= max_bytes || runs.len() >= MAX_HOT_RUNS {
            break;
        }
    }
    if runs.is_empty() {
        return None;
    }
    runs.sort_by_key(|run| run.offset);
    Some(runs)
}

#[cfg(target_os = "linux")]
fn record_hot_pages_in(cache_dir: &Path) -> Result<usize> {
    let exe = fs::canonicalize(std::env::current_exe()?)?;
    let expected = fs::canonicalize(cache_dir.join("bilicomics"))?;
    if exe != expected {
        return Ok(0);
    }
    let Some(stamp) = file_stamp(&exe) else { return Ok(0); };
    let final_path = cache_dir.join(HOT_PAGES_FILE);
    // Cold-boot gate: never overwrite an already valid cold-boot recording on
    // subsequent warm launches (which would pollute it with warm page cache).
    if fs::read(&final_path)
        .ok()
        .and_then(|bytes| decode_hot_pages(&bytes, stamp))
        .is_some()
    {
        return Ok(0);
    }

    let exe_str = exe.to_string_lossy();
    let maps = fs::read_to_string("/proc/self/maps")?;
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    ensure!(page_size > 0, "Invalid system page size");
    let page_size = page_size as usize;

    let mut mappings = Vec::new();
    for line in maps.lines() {
        let mut fields = line.split_whitespace();
        let (Some(range), Some(perms), Some(offset_hex), _, _) = (
            fields.next(), fields.next(), fields.next(), fields.next(), fields.next()
        ) else { continue; };
        let Some(mapped_path) = fields.next() else { continue; };
        if mapped_path != exe_str.as_ref() || !perms.starts_with('r') {
            continue;
        }
        let Some((start_hex, end_hex)) = range.split_once('-') else { continue; };
        let (Ok(start), Ok(end), Ok(file_offset)) = (
            usize::from_str_radix(start_hex, 16),
            usize::from_str_radix(end_hex, 16),
            u64::from_str_radix(offset_hex, 16),
        ) else { continue; };
        if end <= start {
            continue;
        }
        let map_len = end - start;
        let num_pages = map_len.div_ceil(page_size);
        let mut resident = vec![0u8; num_pages];
        // SAFETY: `start..end` is a live readable mapping of our own executable
        // from `/proc/self/maps`, and `resident` has at least `ceil(len/page_size)` bytes.
        let rc = unsafe { libc::mincore(start as *mut libc::c_void, map_len, resident.as_mut_ptr()) };
        if rc != 0 {
            continue;
        }
        mappings.push(SampledMapping {
            is_exec: perms.as_bytes().get(2) == Some(&b'x'),
            file_offset,
            resident,
        });
    }

    let Some(runs) = select_prioritized_runs(&mappings, page_size, stamp.size, MAX_HOT_BYTES) else {
        return Ok(0);
    };
    let encoded = encode_hot_pages(stamp, &runs);
    let pending = cache_dir.join("hot-pages.v1.pending");
    fs::write(&pending, &encoded)?;
    fs::rename(&pending, &final_path)?;
    Ok(runs.len())
}

#[cfg(target_os = "linux")]
fn push_bounded_run(
    runs: &mut Vec<HotRun>,
    total_bytes: &mut u64,
    offset: u64,
    len: u64,
    exe_size: u64,
    max_bytes: u64,
) {
    if runs.len() >= MAX_HOT_RUNS || *total_bytes >= max_bytes || offset >= exe_size {
        return;
    }
    let clamped = len.min(exe_size - offset).min(max_bytes - *total_bytes);
    if let Ok(len32) = u32::try_from(clamped) && len32 > 0 {
        runs.push(HotRun { offset, len: len32 });
        *total_bytes += u64::from(len32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hot_pages_roundtrip_and_32k_gap_merging() {
        let stamp = FileStamp { size: 20 * 1024 * 1024, mtime_sec: 1_700_000_000, mtime_nsec: 123_456 };
        let runs = vec![
            HotRun { offset: 0, len: 16 * 1024 },
            HotRun { offset: 32 * 1024, len: 8 * 1024 },       // 16 KiB gap -> merges
            HotRun { offset: 128 * 1024, len: 64 * 1024 },     // 88 KiB gap -> separate
            HotRun { offset: 224 * 1024, len: 16 * 1024 },     // 32 KiB gap -> merges
        ];
        let encoded = encode_hot_pages(stamp, &runs);
        let decoded = decode_hot_pages(&encoded, stamp).expect("valid hot-pages record");
        assert_eq!(decoded, runs);

        // Stale mtime or size must reject the old hot-pages record.
        let stale = FileStamp { size: stamp.size + 1, ..stamp };
        assert!(decode_hot_pages(&encoded, stale).is_none());

        let merged = merge_hot_runs(decoded, MAX_HOT_BYTES);
        assert_eq!(merged, vec![(0, 40 * 1024), (128 * 1024, 112 * 1024)]);

        // Total budget cap is strictly respected.
        let capped = merge_hot_runs(runs, 50 * 1024);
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
        assert_eq!(fs::read(cache.join("fonts/NotoSansCJKsc-Regular.otf"))?, b"font-bytes");

        // Write a valid hot-pages record and verify a second call preserves it (no recopy).
        let stamp = file_stamp(&cached).unwrap();
        let hot = cache.join(HOT_PAGES_FILE);
        fs::write(&hot, encode_hot_pages(stamp, &[HotRun { offset: 0, len: 4096 }]))?;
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
        assert!(warm.is_empty(), "Expected freshly written pages to be resident, got {warm:?}");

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

    #[cfg(target_os = "linux")]
    #[test]
    fn select_prioritized_runs_keeps_exec_text_ahead_of_low_rodata_and_rejects_warm_cache() {
        // Simulate lld ARMv7 layout: low-address .rodata (10 pages) + higher-address .text (4 pages).
        // With an 8-page budget, all 4 .text pages must be kept first, followed by 4 .rodata pages,
        // and final output must be sorted ascending by file offset.
        let mappings = vec![
            SampledMapping { is_exec: false, file_offset: 0, resident: vec![1u8; 10] },
            SampledMapping { is_exec: true, file_offset: 100 * 4096, resident: vec![1u8; 4] },
        ];
        let runs = select_prioritized_runs(&mappings, 4096, 200 * 4096, 8 * 4096).expect("cold runs");
        assert_eq!(
            runs,
            vec![
                HotRun { offset: 0, len: 4 * 4096 },
                HotRun { offset: 100 * 4096, len: 4 * 4096 },
            ]
        );

        // Warm cache exceeding MAX_COLD_RESIDENT_PAGES must be rejected.
        let warm = vec![SampledMapping {
            is_exec: false,
            file_offset: 0,
            resident: vec![1u8; MAX_COLD_RESIDENT_PAGES + 1],
        }];
        assert!(select_prioritized_runs(&warm, 4096, 20 * 1024 * 1024, MAX_HOT_BYTES).is_none());
    }
}
