//! Telling the system how much a thread matters.

/// Marks the calling thread as background work: it runs when nothing
/// else wants the processor, and on the efficient cores where the system
/// has them. Without effect where the system has no such notion or
/// refuses.
pub fn work_in_background() {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    // SAFETY: plain system calls on the calling thread's own id.
    unsafe {
        // On Linux a nice value set by thread id applies to that thread
        // alone.
        let me = libc::gettid();
        libc::setpriority(libc::PRIO_PROCESS as _, me as libc::id_t, 19);
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    // SAFETY: changes the calling thread's own class only.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
    #[cfg(windows)]
    // SAFETY: the pseudo-handle of the calling thread is always valid.
    unsafe {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentThread() -> *mut core::ffi::c_void;
            fn SetThreadPriority(thread: *mut core::ffi::c_void, priority: i32) -> i32;
        }
        // Background mode: lowest processor, disk and memory priority.
        const THREAD_MODE_BACKGROUND_BEGIN: i32 = 0x0001_0000;
        SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
}

/// Marks the calling thread as one that feeds audio: when it wants the
/// processor it should get it ahead of ordinary work. It asks for little
/// of it. Without effect where the system refuses, as Linux does for a
/// program without the right to raise its priority.
pub fn work_promptly() {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    // SAFETY: plain system calls on the calling thread's own id.
    unsafe {
        // The priority Android gives its own audio threads.
        libc::setpriority(libc::PRIO_PROCESS as _, libc::gettid() as libc::id_t, -16);
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    // SAFETY: changes the calling thread's own class only.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
    }
    #[cfg(windows)]
    // SAFETY: the pseudo-handle of the calling thread is always valid.
    unsafe {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentThread() -> *mut core::ffi::c_void;
            fn SetThreadPriority(thread: *mut core::ffi::c_void, priority: i32) -> i32;
        }
        const THREAD_PRIORITY_HIGHEST: i32 = 2;
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
}

/// The calling thread's nice value, where there is such a thing.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn niceness() -> Option<i32> {
    // SAFETY: a query about the calling thread.
    Some(unsafe { libc::getpriority(libc::PRIO_PROCESS as _, libc::gettid() as libc::id_t) })
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub fn niceness() -> Option<i32> {
    None
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(target_os = "linux")]
    fn a_background_thread_is_as_nice_as_can_be_and_others_are_not() {
        let before = super::niceness();
        let inside = std::thread::spawn(|| {
            super::work_in_background();
            super::niceness()
        })
        .join()
        .unwrap();
        assert_eq!(inside, Some(19));
        assert_eq!(super::niceness(), before, "the calling thread was changed too");
    }
}
