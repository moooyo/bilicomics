/* Order cold-startup text sections contiguously ahead of .text to reduce
 * random FUSE page faults on Kindle eMMC during launch-to-first-Shelf.
 * Includes the Slint 1.17 software renderer, graphics/text shaping crates
 * (parley/harfrust/skrifa/swash/zeno), and Shelf/Startup UI while leaving
 * cold screens (Reader, Purchase, Auth, Downloads, Keyboard) in .text. */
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
    *(.text.*bilicomics*shelf_render_trace*)
    *(.text.*bilicomics*startup_admission*)

    /* Kindle backend, framebuffer, input, and external font mmap */
    *(.text.*slint_backend_kindle*)
    *(.text.*bilicomics*fonts*)

    /* Slint 1.17 software renderer, window, graphics, and text shaping */
    *(.text.*i_slint_renderer_software*)
    *(.text.*i_slint_core*window*)
    *(.text.*i_slint_core*software_renderer*)
    *(.text.*i_slint_core*graphics*)
    *(.text.*i_slint_core*textlayout*)
    *(.text.*i_slint_core*item_tree*)
    *(.text.*i_slint_core*properties*)
    *(.text.*i_slint_core*model*)
    *(.text.*fontique*)
    *(.text.*parley*)
    *(.text.*harfrust*)
    *(.text.*skrifa*)
    *(.text.*read_fonts*)
    *(.text.*swash*)
    *(.text.*zeno*)

    /* Tokio runtime, startup worker, SQLite/session, and generated UI */
    *(.text.*tokio*runtime*)
    *(.text.*bilicomics*app*startup*)
    *(.text.*bilicomics*app*catalog*)
    *(.text.*bilicomics*source*session*)
    *(.text.*bilicomics*store*)
    *(.text.*rusqlite*)
    *(.text.sqlite3*)
    *(.text.*bilicomics*ui*)
    *(.text.*slint_generatedAppWindow*)
  }
} INSERT BEFORE .text;
