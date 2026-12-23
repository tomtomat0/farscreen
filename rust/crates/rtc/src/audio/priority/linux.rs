//! The nice value of the thread.

/// That of PulseAudio's own threads.
const NICE: i32 = -11;

/// Better scheduling under load. It ends with the thread.
pub(crate) struct Priority(());

/// Threads work without it, too: systems only allow it to users with a `nice` limit, which those
/// that make music often have. Waking up on time does not need it.
pub(crate) fn prioritize() -> Priority {
    // SAFETY: plain calls. Linux applies the nice value to the given thread alone.
    unsafe {
        let thread = libc::gettid();
        libc::setpriority(libc::PRIO_PROCESS, thread as libc::id_t, NICE);
    }
    Priority(())
}
