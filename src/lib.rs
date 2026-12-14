pub mod action;
pub mod app;
pub mod cli;
pub mod events;
pub mod mise;
pub mod model;
pub mod runner;
pub mod stats;
pub mod ui;

// Instrument the known I/O adapters in unit tests, without production overhead.
#[cfg(test)]
mod render_contract {
    thread_local! {
        static IO_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub(crate) fn record_io() {
        IO_CALLS.with(|calls| calls.set(calls.get() + 1));
    }

    pub(crate) fn assert_no_io(f: impl FnOnce()) {
        let before = IO_CALLS.with(std::cell::Cell::get);
        f();
        assert_eq!(
            IO_CALLS.with(std::cell::Cell::get),
            before,
            "adapter I/O during render"
        );
    }
}
