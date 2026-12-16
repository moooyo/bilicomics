//! Zero-Slint native Kindle E-ink manga frontend built directly atop
//! `kindle-eink-ui`, `kindle-comic-kit`, `kindle-fonts::SharedAssetStore`,
//! `kindle-imaging`, and `bilicomics`'s domain, SQLite store, online source,
//! and download manager.

pub mod app;
pub mod backend_worker;
pub mod bench;
pub mod fonts;
pub mod imaging;
pub mod state;

#[cfg(test)]
mod tests;

pub use app::{BiliAction, BiliEinkApp};
pub use backend_worker::{
    BackendCommand, BackendEvent, BackendWorkerHandle, IMAGE_TOKEN_BATCH_WINDOW,
    ONLINE_PAGES_DISK_QUOTA_BYTES, enforce_online_pages_quota, plan_online_fetch_windows,
};
pub use bench::{PerfBenchReport, run_perf_benchmark};
pub use fonts::{SharedFontReport, load_shared_fonts};
pub use imaging::{
    ComicImageOptions, MangaImagePipeline, decode_image_to_gray8, encode_preencoded_canvas,
    prepare_manga_page, render_qr_image,
};
pub use kindle_app_shell::ShelfSort;
pub use state::{
    AppConfig, DetailFilter, ExploreTab, ReaderOverlay, Screen, ShelfFilter, UnlockQuoteState,
};
