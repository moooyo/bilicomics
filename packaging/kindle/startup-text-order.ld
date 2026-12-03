/* Order cold-startup text sections contiguously ahead of .text to reduce
 * random FUSE page faults on Kindle eMMC during launch-to-first-Shelf.
 * Unmatched globs are harmlessly ignored across all ARMv7 binaries. */
SECTIONS {
  .text.startup_hot : {
    /* Process entry, CLI, lifecycle signal bridge, native presentation */
    *(.text._start*)
    *(.text.__libc_start_main*)
    *(.text.main)
    *(.text.*bilicomics*main*)
    *(.text.*bilicomics*run*)
    *(.text.*bilicomics*runtime_wakeup*)
    *(.text.*bilicomics*power_events*)
    *(.text.*bilicomics*native_presentation*)
    *(.text.*bilicomics*platform*)
    *(.text.*bilicomics*performance*startup_profile*)

    /* Kindle backend, framebuffer, input, and external font mmap */
    *(.text.*slint_backend_kindle*)
    *(.text.*bilicomics*fonts*)

    /* Slint window, software renderer, and font shaping/rasterization */
    *(.text.*i_slint_core*window*)
    *(.text.*i_slint_core*software_renderer*)
    *(.text.*i_slint_core*graphics*)
    *(.text.*i_slint_core*textlayout*)
    *(.text.*fontique*)
    *(.text.*skrifa*)
    *(.text.*read_fonts*)
    *(.text.*swash*)
    *(.text.*rustybuzz*)

    /* Tokio runtime, startup worker, SQLite/session, and generated UI */
    *(.text.*tokio*runtime*)
    *(.text.*bilicomics*app*startup*)
    *(.text.*bilicomics*source*session*)
    *(.text.*bilicomics*store*)
    *(.text.*rusqlite*)
    *(.text.sqlite3*)
    *(.text.*bilicomics*ui*)
    *(.text.*slint_generatedAppWindow*)
  }
} INSERT BEFORE .text;
