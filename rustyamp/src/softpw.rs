//! PipeWire's library, looked for when the program runs.
//!
//! Linked in the ordinary way, a program that can play through PipeWire
//! does not start on a system without PipeWire's library. So the handful
//! of its functions that are used are defined here instead, each as a
//! jump through an entry of a table, and the table is filled from the
//! library if it can be opened. Where it cannot, PipeWire is not there
//! to play through either, and the outputs are ALSA's.
//!
//! The functions must not be called before [`ready`] has said yes.

use std::ffi::CStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

macro_rules! soft {
    ($($name:ident)*) => {
        #[cfg(target_arch = "x86_64")]
        std::arch::global_asm!(
            ".macro RA_PW name",
            ".text",
            ".globl \\name",
            ".hidden \\name",
            ".type \\name, @function",
            "\\name:",
            "jmp qword ptr [rip + ra_pw_slot_\\name]",
            ".size \\name, . - \\name",
            ".section .data.rustyamp_pw, \"aw\"",
            "ra_pw_slot_\\name: .quad 0",
            ".endm",
            ".section .data.rustyamp_pw, \"aw\"",
            ".balign 8",
            ".globl rustyamp_pw_slots",
            ".hidden rustyamp_pw_slots",
            "rustyamp_pw_slots:",
            $(concat!("RA_PW ", stringify!($name)),)*
            ".text",
        );
        #[cfg(target_arch = "aarch64")]
        std::arch::global_asm!(
            ".macro RA_PW name",
            ".text",
            ".balign 4",
            ".globl \\name",
            ".hidden \\name",
            ".type \\name, %function",
            "\\name:",
            // x16 is the register set aside for jumps like this one.
            "adrp x16, ra_pw_slot_\\name",
            "ldr x16, [x16, :lo12:ra_pw_slot_\\name]",
            "br x16",
            ".size \\name, . - \\name",
            ".section .data.rustyamp_pw, \"aw\"",
            "ra_pw_slot_\\name: .quad 0",
            ".endm",
            ".section .data.rustyamp_pw, \"aw\"",
            ".balign 8",
            ".globl rustyamp_pw_slots",
            ".hidden rustyamp_pw_slots",
            "rustyamp_pw_slots:",
            $(concat!("RA_PW ", stringify!($name)),)*
            ".text",
        );

        /// The functions, in the order of the table.
        const NAMES: &[&CStr] = &[$(
            // SAFETY: the text ends in the one zero byte it holds.
            unsafe { CStr::from_bytes_with_nul_unchecked(concat!(stringify!($name), "\0").as_bytes()) }
        ),*];
    };
}

soft! {
    pw_context_connect pw_context_destroy pw_context_new pw_core_disconnect pw_deinit pw_init
    pw_main_loop_destroy pw_main_loop_get_loop pw_main_loop_new pw_main_loop_quit pw_main_loop_run
    pw_properties_free pw_properties_new pw_properties_set pw_proxy_destroy pw_proxy_get_type
    pw_stream_add_listener pw_stream_connect pw_stream_dequeue_buffer pw_stream_destroy
    pw_stream_disconnect pw_stream_get_time_n pw_stream_new pw_stream_queue_buffer pw_stream_set_active
    pw_stream_update_properties
}

extern "C" {
    /// The table the functions jump through, one entry each.
    static rustyamp_pw_slots: [AtomicUsize; NAMES.len()];
}

/// Whether PipeWire's library is there and its functions can be called.
/// The first call looks; the answer does not change. Setting
/// `RUSTYAMP_NO_PIPEWIRE=1` makes the answer no.
pub fn ready() -> bool {
    static READY: OnceLock<bool> = OnceLock::new();
    *READY.get_or_init(|| {
        // A way to keep to ALSA where PipeWire is there but not wanted.
        if std::env::var_os("RUSTYAMP_NO_PIPEWIRE").is_some_and(|v| !v.is_empty() && v != "0") {
            return false;
        }
        // SAFETY: a name that ends in a zero byte; the library is never
        // closed, so what is found in it stays where it is.
        let library = unsafe { libc::dlopen(c"libpipewire-0.3.so.0".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if library.is_null() {
            return false;
        }
        let mut found = Vec::with_capacity(NAMES.len());
        for name in NAMES {
            // SAFETY: an open library and a name that ends in a zero byte.
            let function = unsafe { libc::dlsym(library, name.as_ptr()) };
            if function.is_null() {
                // An older library than the one this was built for.
                return false;
            }
            found.push(function as usize);
        }
        for (slot, function) in unsafe { rustyamp_pw_slots.iter() }.zip(found) {
            slot.store(function, Ordering::Release);
        }
        true
    })
}
