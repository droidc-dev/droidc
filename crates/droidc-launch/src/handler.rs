//! The SIGSYS handler: where a trapped system call is answered.

use crate::calls::{dispatch, state};
use crate::nr;
use crate::sys::{eprint, raw, utoa, ENOSYS, SIGSYS};
use core::sync::atomic::{AtomicUsize, Ordering};

const SA_SIGINFO: usize = 4;
const SA_ONSTACK: usize = 0x0800_0000;
const SA_NODEFER: usize = 0x4000_0000;
#[cfg(all(target_arch = "x86_64", target_os = "none"))]
const SA_RESTORER: usize = 0x0400_0000;
const SYS_SECCOMP: i32 = 1;

/// The launcher's image, `[start, end)`. A trap on a call made from here came from a filter other
/// than the launcher's own (Android's), about a call the launcher made for the guest.
static IMAGE: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];

// Where the kernel keeps the registers in the signal frame.
#[cfg(target_arch = "x86_64")]
mod regs {
    const GREGS: usize = 40;
    pub const ARGS: [usize; 6] = [
        GREGS + 8 * 8,
        GREGS + 9 * 8,
        GREGS + 12 * 8,
        GREGS + 2 * 8,
        GREGS,
        GREGS + 8,
    ]; // rdi rsi rdx r10 r8 r9
    pub const RESULT: usize = GREGS + 13 * 8; // rax
}
#[cfg(target_arch = "aarch64")]
mod regs {
    const X0: usize = 184;
    pub const ARGS: [usize; 6] = [X0, X0 + 8, X0 + 16, X0 + 24, X0 + 32, X0 + 40];
    pub const RESULT: usize = X0;
}

#[cfg(all(target_arch = "x86_64", target_os = "none"))]
core::arch::global_asm!(
    ".global droidc_launch_restorer",
    "droidc_launch_restorer:",
    "mov rax, 15", // rt_sigreturn
    "syscall",
);

/// Answers the call for the hook, which reached it without a trap. The same contract as a system
/// call: the result, or `-errno`.
///
/// # Safety
/// The arguments must be what the kernel expects for call `n`.
pub unsafe extern "C" fn entry(
    n: usize,
    a0: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
) -> isize {
    let a = [a0, a1, a2, a3, a4, a5];
    // SAFETY: the caller's guarantee.
    unsafe { dispatch(n, a).unwrap_or_else(|| raw(n, a)) }
}

unsafe extern "C" fn on_sigsys(sig: i32, info: *mut u8, uc: *mut u8) {
    // SAFETY: the kernel's siginfo and ucontext for this signal.
    unsafe {
        let code = (info.add(8) as *const i32).read();
        if code != SYS_SECCOMP {
            return chain(sig, info, uc, None); // someone sent the signal
        }
        let call_addr = (info.add(16) as *const usize).read();
        let n = (info.add(24) as *const i32).read() as usize;
        let reg = |at: usize| uc.add(at) as *mut usize;
        if (IMAGE[0].load(Ordering::Relaxed)..IMAGE[1].load(Ordering::Relaxed)).contains(&call_addr)
        {
            // The launcher's own call, refused by Android's filter. The code that made it falls back.
            reg(regs::RESULT).write(-ENOSYS as usize);
            return;
        }
        let a = regs::ARGS.map(|at| reg(at).read());
        match dispatch(n, a) {
            Some(r) => reg(regs::RESULT).write(r as usize),
            None => chain(sig, info, uc, Some(n)),
        }
    }
}

/// A SIGSYS the launcher has no answer for goes to the guest's own handler: a sandboxed program
/// (Chromium's) answers its filter's traps there. Without one, a call gets `ENOSYS`, which is what an
/// old kernel would say and what libc falls back on.
unsafe fn chain(sig: i32, info: *mut u8, uc: *mut u8, call: Option<usize>) {
    let st = state();
    let handler = st.guest_sigsys[0];
    // SAFETY: a handler the guest registered for this signal, called as the kernel would.
    unsafe {
        if handler > 1 {
            let f: unsafe extern "C" fn(i32, *mut u8, *mut u8) = core::mem::transmute(handler);
            return f(sig, info, uc);
        }
        match call {
            Some(n) => {
                if st.trace {
                    let mut digits = [0u8; 20];
                    eprint(&[
                        b"droidc-launch: call ",
                        utoa(n, &mut digits),
                        b" is not allowed here; answering ENOSYS\n",
                    ]);
                }
                (uc.add(regs::RESULT) as *mut usize).write(-ENOSYS as usize);
            }
            // Sent with kill(): ignored if the guest ignores it, fatal otherwise, as it would be.
            None if handler == 1 => {}
            None => {
                let dfl = [0usize; 4];
                raw(
                    nr::RT_SIGACTION,
                    [SIGSYS, dfl.as_ptr() as usize, 0, 8, 0, 0],
                );
                let (pid, tid) = (
                    raw(nr::GETPID, [0; 6]) as usize,
                    raw(nr::GETTID, [0; 6]) as usize,
                );
                raw(nr::TGKILL, [pid, tid, SIGSYS, 0, 0, 0]);
            }
        }
    }
}

/// Takes the process's SIGSYS slot.
///
/// # Safety
/// Call once, before the guest runs, with the launcher's image range.
pub unsafe fn install(image: (usize, usize)) -> isize {
    IMAGE[0].store(image.0, Ordering::Relaxed);
    IMAGE[1].store(image.1, Ordering::Relaxed);
    // SA_NODEFER: a guest SIGSYS handler may itself make a trapped call. SA_ONSTACK: a Go program's
    // goroutine stack has no room for a signal frame; Go provides an alternate stack for that.
    #[cfg(all(target_arch = "x86_64", target_os = "none"))]
    let act = {
        unsafe extern "C" {
            fn droidc_launch_restorer();
        }
        [
            on_sigsys as *const () as usize,
            SA_SIGINFO | SA_NODEFER | SA_ONSTACK | SA_RESTORER,
            droidc_launch_restorer as *const () as usize,
            0,
        ]
    };
    #[cfg(not(all(target_arch = "x86_64", target_os = "none")))]
    let act = [
        on_sigsys as *const () as usize,
        SA_SIGINFO | SA_NODEFER | SA_ONSTACK,
        0,
        0,
    ];
    // SAFETY: a valid kernel sigaction.
    unsafe {
        let r = raw(
            nr::RT_SIGACTION,
            [SIGSYS, act.as_ptr() as usize, 0, 8, 0, 0],
        );
        if r < 0 {
            return r;
        }
        // The launcher may have been started with SIGSYS blocked; then the first trap would kill it.
        let set = 1u64 << (SIGSYS - 1);
        raw(
            nr::RT_SIGPROCMASK,
            [1, &set as *const u64 as usize, 0, 8, 0, 0],
        )
    }
}
