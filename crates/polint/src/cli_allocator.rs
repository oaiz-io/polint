// Parallel parsing and graph construction allocate many short-lived buffers.
// Select the allocator in the executable and its test harness so that a
// downstream library user remains free to choose a global allocator.
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;
