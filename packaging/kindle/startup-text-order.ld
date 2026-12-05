/* Order cold-startup text sections contiguously ahead of .text to reduce
 * random FUSE page faults on Kindle eMMC during launch-to-first-Shelf.
 * Includes process entry, Kindle backend, Slint 1.17 software renderer,
 * text shaping, startup/SQLite workers, and ONLY the Startup/Shelf UI
 * components while leaving cold screens (Account, Reader, Downloads, Search,
 * Store, Purchase, Recharge, Keyboard) and diagnostic dumps in .text. */
SECTIONS {
  .text.startup_hot : {
    /* Process entry, CLI, lifecycle signal bridge, native presentation */
    *(.text._start*)
    *(.text.__libc_start_main*)
    *(.text.main)
    *(.text.*10bilicomics4main*)
    *(.text.*10bilicomics3run*)
    *(.text.*10bilicomics14runtime_wakeup*)
    *(.text.*10bilicomics12power_events*)
    *(.text.*10bilicomics19native_presentation*)
    *(.text.*10bilicomics8platform*)
    *(.text.*10bilicomics11performance15startup_profile*)
    *(.text.*10bilicomics18shelf_render_trace*)
    *(.text.*10bilicomics17startup_admission*)

    /* Kindle backend, framebuffer, input, and external font mmap */
    *(.text.*slint_backend_kindle*)
    *(.text.*10bilicomics5fonts*)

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

    /* Tokio runtime, startup worker, SQLite/session */
    *(.text.*tokio*runtime*)
    *(.text.*10bilicomics3app7startup*)
    *(.text.*10bilicomics3app7catalog*)
    *(.text.*10bilicomics6source7session*)
    *(.text.*10bilicomics5store*)
    *(.text.*rusqlite*)
    *(.text.sqlite3*)

    /* Generated UI: AppWindow root, globals, StartupScreen, Shelf, BottomNav */
    *(.text.*slint_generatedAppWindow*InnerAppWindow*)
    *(.text.*slint_generatedAppWindow*InnerStartupScreen*)
    *(.text.*slint_generatedAppWindow*InnerComponent_startupscreen*)
    *(.text.*slint_generatedAppWindow*InnerComponent_waitingindicator*)
    *(.text.*slint_generatedAppWindow*InnerComponent_shelf*)
    *(.text.*slint_generatedAppWindow*InnerShelf*)
    *(.text.*slint_generatedAppWindow*InnerBookCover*)
    *(.text.*slint_generatedAppWindow*InnerBottomNav*)
    *(.text.*slint_generatedAppWindow*InnerComponent_bottomnav*)
    *(.text.*slint_generatedAppWindow*InnerNavigationButton*)
    *(.text.*slint_generatedAppWindow*InnerComponent_navigationbutton*)
    *(.text.*slint_generatedAppWindow*InnerCatalog*)
    *(.text.*slint_generatedAppWindow*InnerComponent_catalog*)
    *(.text.*slint_generatedAppWindow*InnerTheme*)
    *(.text.*slint_generatedAppWindow*InnerStrings*)
    *(.text.*slint_generatedAppWindow*InnerShellModel*)
    *(.text.*slint_generatedAppWindow*InnerAccountModel*)
    *(.text.*slint_generatedAppWindow*InnerAuthModel*)
    *(.text.*slint_generatedAppWindow*InnerReaderModel*)
    *(.text.*slint_generatedAppWindow*InnerDownloadModel*)
    *(.text.*slint_generatedAppWindow*InnerSleepScreenModel*)
    *(.text.*slint_generatedAppWindow*InnerComponent_icon*)
    *(.text.*slint_generatedAppWindow*InnerComponent_text*)
    *(.text.*slint_generatedAppWindow*InnerComponent_image*)
    *(.text.*slint_generatedAppWindow*InnerComponent_path*)
  }
} INSERT BEFORE .text;

/* Group hot cold-startup read-only constants (bootstrap font, Kindle backend,
 * Slint software renderer, Shelf/Startup UI tables) ahead of .rodata, while
 * deferring cold subsystems (pinyin dictionary, reader/dither tables, clap
 * help metadata, secondary screens) into .rodata.cold_deferred after .rodata. */
SECTIONS {
  .rodata.startup_hot : {
    *(.rodata.*10bilicomics5fonts*)
    *(.rodata.*10bilicomics4i18n*)
    *(.rodata.*10bilicomics4main*)
    *(.rodata.*10bilicomics3app7startup*)
    *(.rodata.*10bilicomics3app7catalog*)
    *(.rodata.*10bilicomics5store*)
    *(.rodata.*10bilicomics8platform*)
    *(.rodata.*10bilicomics12power_events*)
    *(.rodata.*10bilicomics19native_presentation*)
    *(.rodata.*slint_backend_kindle*)
    *(.rodata.*i_slint_renderer_software*)
    *(.rodata.*i_slint_core*)
    *(.rodata.*slint_generatedAppWindow*InnerAppWindow*)
    *(.rodata.*slint_generatedAppWindow*InnerStartupScreen*)
    *(.rodata.*slint_generatedAppWindow*InnerComponent_startupscreen*)
    *(.rodata.*slint_generatedAppWindow*InnerComponent_shelf*)
    *(.rodata.*slint_generatedAppWindow*InnerShelf*)
    *(.rodata.*slint_generatedAppWindow*InnerBookCover*)
    *(.rodata.*slint_generatedAppWindow*InnerBottomNav*)
    *(.rodata.*slint_generatedAppWindow*InnerTheme*)
    *(.rodata.*slint_generatedAppWindow*InnerStrings*)
    *(.rodata.*slint_generatedAppWindow*InnerShellModel*)
    *(.rodata.*slint_generatedAppWindow*InnerCatalog*)
  }
} INSERT BEFORE .rodata;

SECTIONS {
  .rodata.cold_deferred : {
    *(.rodata.*10bilicomics5input*)
    *(.rodata.*10bilicomics6reader*)
    *(.rodata.*10bilicomics3app7reading*)
    *(.rodata.*10bilicomics9downloads*)
    *(.rodata.*10bilicomics4demo*)
    *(.rodata.*10bilicomics6source6crypto*)
    *(.rodata.*clap*)
    *(.rodata.*image*)
    *(.rodata.*zune_jpeg*)
    *(.rodata.*png*)
    *(.rodata.*webp*)
    *(.rodata.*wasm*)
  }
} INSERT AFTER .rodata;
