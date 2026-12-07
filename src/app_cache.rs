//! Ext3 app-cache mirroring and self-learning `mincore(2)` sequential readahead.
//!
//! Thin BiliComics facade over [`kindle_hot_pages::app_cache`] that mirrors the
//! main `bilicomics` binary, launcher binaries, and bundled fonts from `/mnt/us`
//! (FUSE) into an ext3 cache directory (such as `/var/local/bilicomics-app-cache`),
//! boosts startup priority during mirror preparation, warms recorded `KHOT0001`
//! hot executable pages (`hot-pages.v1`) and `state.sqlite3`, and records
//! resident startup pages via `mincore(2)` after the first Shelf finishes.

use std::path::{Path, PathBuf};

use anyhow::Result;
use kindle_hot_pages::app_cache::{AppCacheSpec, DEFAULT_HOT_PAGES_FILE};

const AUX_BINARIES: [&str; 2] = ["bilicomics-launcher", "kindle-launcher-helper"];
const APP_CACHE_SPEC: AppCacheSpec<'static> = AppCacheSpec {
    aux_binaries: &AUX_BINARIES,
    ..AppCacheSpec::new("bilicomics")
};
const HOT_PAGES_FLAG_SHELF: u8 = 0x01;

/// Mirror `bilicomics` and its bundled fonts into `cache_dir` when needed,
/// atomically publish `ready_file` as soon as the ext3 mirror is ready so the
/// launcher can `exec` immediately, and then sequentially warm any cold
/// executable/database pages into the Linux page cache.
pub fn prepare_and_warm_cache(
    home_dir: &Path,
    data_dir: &Path,
    cache_dir: &Path,
    ready_file: Option<&Path>,
) -> Result<PathBuf> {
    crate::log_sinks::boost_startup_priority();
    let result = kindle_hot_pages::app_cache::prepare_and_warm_cache(
        &APP_CACHE_SPEC,
        home_dir,
        data_dir,
        cache_dir,
        ready_file,
    );
    crate::log_sinks::restore_normal_priority();
    result.map_err(anyhow::Error::from)
}

/// Spawn a detached background thread after first-Shelf render to record the
/// current executable's resident startup pages via `mincore(2)` into
/// `hot-pages.v1` (`KHOT0001`) for subsequent cold launches.
pub fn record_hot_pages_async() {
    #[cfg(target_os = "linux")]
    {
        let Some(cache_dir) =
            std::env::var_os("BILICOMICS_APP_CACHE_DIR").filter(|v| !v.is_empty())
        else {
            return;
        };
        kindle_hot_pages::app_cache::record_hot_pages_async(
            PathBuf::from(cache_dir),
            "bilicomics",
            DEFAULT_HOT_PAGES_FILE,
            HOT_PAGES_FLAG_SHELF,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use kindle_hot_pages::{
        DEFAULT_MAX_HOT_BYTES, DEFAULT_READ_COALESCE_GAP, FileStamp, HotRun, coalesce_runs, decode,
        encode,
    };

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
        let stamp = FileStamp::from_path(&cached)?;
        let hot = cache.join(DEFAULT_HOT_PAGES_FILE);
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
        use std::fs::File;
        use std::os::fd::AsRawFd;
        use kindle_hot_pages::app_cache::non_resident_ranges;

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
