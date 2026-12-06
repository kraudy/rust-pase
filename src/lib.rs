pub mod db;
pub mod pase;
pub mod pgm_worker;

/// Bootstrap helper to call on line 1 of `main()` before starting Tokio or any
/// worker threads.
///
/// 1. If invoked with `--pgm-worker`, enters the single-threaded isolated ILE
///    worker loop and never returns.
/// 2. Otherwise eagerly resolves PASE shim (`paseat.o`) libc symbols via
///    `pase::shim_init()`.
pub fn init_or_run_worker() {
    if std::env::args().any(|a| a == "--pgm-worker") {
        pgm_worker::run_single_threaded_loop();
    }
    pase::shim_init();
}
