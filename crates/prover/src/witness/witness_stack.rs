//! Stacks for the deep Cairo witness writers (`cube_252`, `partial_ec_mul_window_bits_9/18`).

use std::cell::Cell;

pub const WITNESS_STACK_SIZE: usize = 1024 * 1024 * 8;

thread_local! {
    static HAS_WITNESS_STACK: Cell<bool> = const { Cell::new(false) };
}

pub fn mark_witness_stack_thread() {
    HAS_WITNESS_STACK.with(|marked| marked.set(true));
}

pub fn with_witness_stack<R: Send>(op: impl FnOnce() -> R + Send) -> R {
    if HAS_WITNESS_STACK.with(|marked| marked.get()) {
        return op();
    }
    rayon::ThreadPoolBuilder::new().stack_size(WITNESS_STACK_SIZE).build().unwrap().install(op)
}
