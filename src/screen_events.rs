//! A windowless CoreGraphics client has no NSApplication to dispatch its
//! WindowServer notifications. Attach the existing connection's event port
//! to the worker's main run loop once. No event tap, input monitor or timer.
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

type Ref = *const c_void;
type Next = unsafe extern "C" fn(u32) -> Ref;
struct Queue {
    connection: u32,
    next: Next,
}
static QUEUE: OnceLock<Queue> = OnceLock::new();

unsafe extern "C" {
    fn CGEventGetType(event: Ref) -> u32;
    static _dispatch_main_q: u8;
    fn dispatch_time(when: u64, delta: i64) -> u64;
    fn dispatch_after_f(
        when: u64,
        queue: Ref,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
    fn CFMachPortCreateWithPort(
        allocator: Ref,
        port: u32,
        callback: unsafe extern "C" fn(Ref, *mut c_void, isize, *mut c_void),
        context: *mut c_void,
        unused: *mut u8,
    ) -> Ref;
    fn CFMachPortCreateRunLoopSource(allocator: Ref, port: Ref, order: isize) -> Ref;
    fn CFRunLoopGetMain() -> Ref;
    fn CFRunLoopAddSource(loop_ref: Ref, source: Ref, mode: Ref);
    static kCFRunLoopDefaultMode: Ref;
}

// Coalesce a flood into bounded batches. In the idle case only the
// Mach port wakes the loop. A backlog cannot authorize automatic off.
static BACKLOG: AtomicBool = AtomicBool::new(false);

pub(super) fn backlogged() -> bool {
    BACKLOG.load(Ordering::Acquire)
}

fn drain_batch(mut take: impl FnMut() -> bool) -> bool {
    (0..64).all(|_| take())
}

unsafe extern "C" fn notified(_: Ref, _: *mut c_void, _: isize, _: *mut c_void) {
    if !backlogged() {
        drain(null_mut());
    }
}

extern "C" fn drain(_: *mut c_void) {
    let Some(q) = QUEUE.get() else { return };
    BACKLOG.store(true, Ordering::Release);
    let more = drain_batch(|| {
        // Pulling events dispatches reconfiguration callbacks. The empty
        // sentinel is itself a +1 reference on some macOS versions.
        let event = unsafe { (q.next)(q.connection) };
        if event.is_null() {
            return false;
        }
        let more = unsafe { CGEventGetType(event) != 0 };
        unsafe { super::CFRelease(event) };
        more
    });
    if more {
        unsafe {
            dispatch_after_f(
                dispatch_time(0, 50_000_000),
                (&raw const _dispatch_main_q).cast(),
                null_mut(),
                drain,
            );
        }
    } else {
        BACKLOG.store(false, Ordering::Release);
    }
}

// These optional CoreGraphics entry points are also used by Chromium's
// windowless event pump (ui/display/mac/ca_display_link_mac.mm). A missing
// symbol must never prevent the independent cable and wake guard from running.
pub(super) fn install() -> bool {
    unsafe {
        let main = libc::dlsym(libc::RTLD_DEFAULT, c"CGSMainConnectionID".as_ptr());
        let port = libc::dlsym(libc::RTLD_DEFAULT, c"CGSGetEventPort".as_ptr());
        let next = libc::dlsym(libc::RTLD_DEFAULT, c"CGEventCreateNextEvent".as_ptr());
        if main.is_null() || port.is_null() || next.is_null() {
            return false;
        }
        let main: unsafe extern "C" fn() -> u32 = std::mem::transmute(main);
        let port: unsafe extern "C" fn(u32, *mut u32) -> i32 = std::mem::transmute(port);
        let next: Next = std::mem::transmute(next);
        let connection = main();
        let mut name = 0;
        if connection == 0
            || port(connection, &mut name) != 0
            || name == 0
            || QUEUE.set(Queue { connection, next }).is_err()
        {
            return false;
        }
        // The receive right belongs to CG. Do not destroy it or replace an
        // existing CF listener. The run loop retains the installed source.
        let mut unused = 0;
        let listener = CFMachPortCreateWithPort(null(), name, notified, null_mut(), &mut unused);
        if listener.is_null() {
            return false;
        }
        if unused != 0 {
            super::CFRelease(listener);
            return false;
        }
        let source = CFMachPortCreateRunLoopSource(null(), listener, 0);
        super::CFRelease(listener);
        if source.is_null() {
            return false;
        }
        CFRunLoopAddSource(CFRunLoopGetMain(), source, kCFRunLoopDefaultMode);
        super::CFRelease(source);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::drain_batch;

    #[test]
    fn an_empty_queue_stops_immediately_and_a_burst_yields_to_the_run_loop() {
        let mut calls = 0;
        assert!(!drain_batch(|| {
            calls += 1;
            false
        }));
        assert_eq!(calls, 1);
        let mut left = 130usize;
        let mut next = || {
            if left == 0 {
                return false;
            }
            left -= 1;
            true
        };
        assert!(drain_batch(&mut next));
        assert!(drain_batch(&mut next));
        assert!(!drain_batch(&mut next));
        assert_eq!(left, 0);
    }
}
