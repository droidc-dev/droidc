//! The launcher binary. See the library's documentation and `docs/design/direct-launcher.md`.
//!
//! It is freestanding: no libc, linked at a fixed address (`scripts/build-launch.sh`), so that its
//! seccomp filter can tell its own system calls from the guest's by where they come from, in every
//! process of the tree. On a hosted target this file builds to a stub, which keeps `cargo build
//! --workspace` and `cargo clippy --workspace` working without the freestanding targets installed.
#![cfg_attr(target_os = "none", no_std, no_main)]

#[cfg(target_os = "none")]
mod freestanding {
    use core::arch::global_asm;

    // The kernel's stack block goes to `start` as an argument, and the launcher runs on a small stack
    // of its own: everything below the kernel's block stays free for the block the guest gets.
    #[cfg(target_arch = "x86_64")]
    global_asm!(
        ".section .bss.droidc_launch_stack, \"aw\", @nobits",
        ".balign 16",
        ".skip 0x20000",
        "droidc_launch_stack_top:",
        ".section .text._start, \"ax\"",
        ".global _start",
        "_start:",
        "mov rdi, rsp",
        "lea rsp, [rip + droidc_launch_stack_top]",
        "xor ebp, ebp",
        "call {main}",
        "ud2",
        main = sym main,
    );
    #[cfg(target_arch = "aarch64")]
    global_asm!(
        ".section .bss.droidc_launch_stack, \"aw\", @nobits",
        ".balign 16",
        ".skip 0x20000",
        "droidc_launch_stack_top:",
        ".section .text._start, \"ax\"",
        ".global _start",
        "_start:",
        "mov x0, sp",
        "adrp x1, droidc_launch_stack_top",
        "add x1, x1, :lo12:droidc_launch_stack_top",
        "mov sp, x1",
        "mov x29, xzr",
        "bl {main}",
        "brk 1",
        main = sym main,
    );

    unsafe extern "C" {
        static __ehdr_start: u8;
        static _end: u8;
    }

    unsafe extern "C" fn main(sp: *mut usize) -> ! {
        // SAFETY: `sp` is the stack the kernel built; the two symbols are the linker's bounds of this
        // image.
        unsafe {
            droidc_launch::start::start(
                sp,
                (&raw const __ehdr_start as usize, &raw const _end as usize),
            )
        }
    }

    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo) -> ! {
        droidc_launch::sys::eprint(&[b"droidc-launch: internal error\n"]);
        loop {
            // SAFETY: exit_group does not return.
            unsafe { droidc_launch::sys::raw(droidc_launch::nr::EXIT_GROUP, [134, 0, 0, 0, 0, 0]) };
        }
    }
}

#[cfg(not(target_os = "none"))]
fn main() {
    eprintln!("droidc-launch runs only as a freestanding build; see scripts/build-launch.sh");
    std::process::exit(2);
}
