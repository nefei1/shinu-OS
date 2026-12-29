extern crate alloc;

#[path = "../../../src/graphics.rs"]
mod graphics;

mod clock {
    pub(crate) fn performance_counter_nanos() -> Option<u64> {
        None
    }
}

mod display {
    pub(crate) fn record_scanout_elapsed_ns(_elapsed_ns: u64) {}
}
