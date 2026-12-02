//! Running a VM: create it, show its window, and react to it stopping.
//!
//! Apple's framework is event-driven: we ask the VM to start and it calls us
//! back later on the main thread (the macOS "main queue"). So `run_vm` sets
//! everything up and then hands the main thread to the macOS event loop,
//! which draws the window and delivers those callbacks. The process exits
//! when the guest shuts down.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::Mutex;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AllocAnyThread, ClassType, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSWindow, NSWindowDelegate,
    NSWindowStyleMask,
};
use objc2_foundation::{
    NSError, NSObject, NSObjectProtocol, NSPoint, NSProcessInfo, NSRect, NSRunLoop, NSSize, NSString,
};
use objc2_virtualization::{VZVirtualMachine, VZVirtualMachineDelegate, VZVirtualMachineView};

use lodge_core::backend::RunOptions;
use lodge_core::{Error, Result, VmBundle};

use super::config::{self, Serial};
use super::lock;

thread_local! {
    /// The running VM. Only touched on the main thread, which is the only
    /// thread Apple allows to talk to a VM created with the main queue.
    static VM: RefCell<Option<Retained<VZVirtualMachine>>> = const { RefCell::new(None) };
    /// How many times the user has asked to stop: the first asks the guest
    /// nicely, the second turns the VM off.
    static STOP_REQUESTS: Cell<u32> = const { Cell::new(0) };
}

/// What to undo when the process exits, whichever way it exits.
struct Cleanup {
    lock_file: PathBuf,
    saved_terminal: Option<libc::termios>,
}

static CLEANUP: Mutex<Option<Cleanup>> = Mutex::new(None);

/// Tidies up (pid file, terminal mode) and ends the process.
fn finish(code: i32) -> ! {
    if let Ok(mut guard) = CLEANUP.lock() {
        if let Some(c) = guard.take() {
            if let Some(t) = c.saved_terminal {
                unsafe { libc::tcsetattr(0, libc::TCSANOW, &t) };
            }
            let _ = std::fs::remove_file(c.lock_file);
        }
    }
    std::process::exit(code)
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and we don't
    // implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LodgeVmDelegate"]
    struct VmDelegate;

    unsafe impl NSObjectProtocol for VmDelegate {}

    unsafe impl VZVirtualMachineDelegate for VmDelegate {
        /// The guest powered itself off (e.g. `sudo poweroff`).
        #[unsafe(method(guestDidStopVirtualMachine:))]
        fn guest_did_stop(&self, _vm: &VZVirtualMachine) {
            eprintln!("\r\nThe VM shut down.\r");
            finish(0);
        }

        /// The VM crashed or hit an unrecoverable error.
        #[unsafe(method(virtualMachine:didStopWithError:))]
        fn did_stop_with_error(&self, _vm: &VZVirtualMachine, error: &NSError) {
            eprintln!(
                "\r\nThe VM stopped with an error: {}\r",
                error.localizedDescription()
            );
            finish(1);
        }
    }
);

impl VmDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    // SAFETY: as above.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LodgeWindowDelegate"]
    struct WindowDelegate;

    unsafe impl NSObjectProtocol for WindowDelegate {}

    unsafe impl NSWindowDelegate for WindowDelegate {
        /// Closing the window is like pressing a PC's power button: the
        /// guest gets to shut down cleanly, and the window closes when it
        /// has. Closing it a second time forces the VM off.
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _sender: &NSWindow) -> bool {
            request_stop();
            false
        }
    }
);

impl WindowDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

/// Called (on the main thread) for a window close, Ctrl+C or `lodge stop`.
fn request_stop() {
    let n = STOP_REQUESTS.get() + 1;
    STOP_REQUESTS.set(n);
    let vm = VM.with_borrow(|vm| vm.clone());
    let Some(vm) = vm else { finish(0) };
    unsafe {
        if n == 1 && vm.canRequestStop() {
            match vm.requestStopWithError() {
                Ok(()) => {
                    eprintln!(
                        "Asked the guest to shut down. Close the window or press Ctrl+C again to turn it off now.\r"
                    );
                    return;
                }
                Err(e) => eprintln!(
                    "The guest didn't accept a shutdown request ({}); turning it off.\r",
                    e.localizedDescription()
                ),
            }
        }
        if vm.canStop() {
            let done = RcBlock::new(|_err: *mut NSError| finish(0));
            vm.stopWithCompletionHandler(&done);
        } else {
            finish(0);
        }
    }
}

fn macos_major() -> isize {
    NSProcessInfo::processInfo().operatingSystemVersion().majorVersion
}

/// Puts the terminal in raw mode so every key (arrows, Ctrl+C) goes to the
/// guest's serial console. Returns the old settings to restore later.
fn enter_raw_mode() -> Option<libc::termios> {
    unsafe {
        if libc::isatty(0) == 0 {
            return None;
        }
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(0, &mut t) != 0 {
            return None;
        }
        let saved = t;
        libc::cfmakeraw(&mut t);
        libc::tcsetattr(0, libc::TCSANOW, &t);
        Some(saved)
    }
}

fn make_window(mtm: MainThreadMarker, vm: &VmBundle, machine: &VZVirtualMachine) -> Retained<NSWindow> {
    let cfg = &vm.config;
    // Window size in points. On a Retina screen one point is two pixels, so
    // a 1920x1080 guest display fits a 960x540-point window pixel-for-pixel;
    // don't go below 1024 wide so text stays readable on non-Retina screens.
    let width = (cfg.display.width as f64 / 2.0).max(1024.0);
    let height = width * cfg.display.height as f64 / cfg.display.width as f64;
    let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, height));
    let style = NSWindowStyleMask::Titled
        | NSWindowStyleMask::Closable
        | NSWindowStyleMask::Miniaturizable
        | NSWindowStyleMask::Resizable;
    unsafe {
        let window = NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            rect,
            style,
            NSBackingStoreType::Buffered,
            false,
        );
        // We own the window from Rust; don't let AppKit free it on close.
        window.setReleasedWhenClosed(false);
        window.setTitle(&NSString::from_str(&format!("{} (Lodge)", cfg.name)));

        let view = VZVirtualMachineView::new(mtm);
        view.setVirtualMachine(Some(machine));
        // Send Cmd+Tab and friends to the guest while the window is focused.
        view.setCapturesSystemKeys(true);
        if macos_major() >= 14 {
            // Let the guest resize its screen when the window is resized
            // (macOS 14+ only; calling it on 13 would crash).
            view.setAutomaticallyReconfiguresDisplay(true);
        }
        window.setContentView(Some(view.as_super()));
        window.makeFirstResponder(Some(view.as_super().as_super()));
        window.center();
        window
    }
}

/// Boots the VM and runs until it stops. Only returns on a setup error; on a
/// normal shutdown the process exits from `finish`.
pub fn run_vm(vm: &VmBundle, opts: &RunOptions) -> Result<()> {
    let mtm = MainThreadMarker::new()
        .ok_or_else(|| Error::Backend("VMs must be started from the main thread".into()))?;
    let serial = if opts.headless {
        Serial::Terminal
    } else {
        Serial::LogFile
    };
    let conf = config::build(vm, serial)?;

    lock::write(vm).map_err(|e| Error::Backend(format!("writing run.pid: {e}")))?;
    *CLEANUP.lock().unwrap() = Some(Cleanup {
        lock_file: vm.run_lock_path(),
        saved_terminal: None,
    });

    // Ctrl+C, `lodge stop` (SIGTERM) and closing the terminal (SIGHUP) all
    // become a polite shutdown request. Signals arrive on a background
    // thread, so hop to the main thread before touching the VM.
    let mut signals = signal_hook::iterator::Signals::new([libc::SIGINT, libc::SIGTERM, libc::SIGHUP])
        .map_err(|e| Error::Backend(format!("installing signal handlers: {e}")))?;
    std::thread::spawn(move || {
        for _ in signals.forever() {
            DispatchQueue::main().exec_async(request_stop);
        }
    });

    let machine = unsafe { VZVirtualMachine::initWithConfiguration(VZVirtualMachine::alloc(), &conf) };
    let delegate = VmDelegate::new(mtm);
    unsafe { machine.setDelegate(Some(ProtocolObject::from_ref(&*delegate))) };
    VM.set(Some(machine.clone()));

    let name = vm.name().to_string();
    let started = RcBlock::new(move |err: *mut NSError| match unsafe { err.as_ref() } {
        Some(err) => {
            eprintln!("'{name}' failed to start: {}\r", err.localizedDescription());
            finish(1);
        }
        None => eprintln!("'{name}' is running.\r"),
    });
    unsafe { machine.startWithCompletionHandler(&started) };

    if opts.headless {
        if let Some(saved) = enter_raw_mode() {
            if let Some(c) = CLEANUP.lock().unwrap().as_mut() {
                c.saved_terminal = Some(saved);
            }
        }
        eprintln!(
            "Serial console attached (Linux needs console=hvc0). Stop it with `lodge stop {}` from another terminal.\r",
            vm.name()
        );
        // Service main-queue callbacks forever; `finish` exits the process.
        NSRunLoop::mainRunLoop().run();
    } else {
        let app = NSApplication::sharedApplication(mtm);
        // A normal Dock app, so the window can take keyboard focus.
        app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
        let window = make_window(mtm, vm, &machine);
        let window_delegate = WindowDelegate::new(mtm);
        window.setDelegate(Some(ProtocolObject::from_ref(&*window_delegate)));
        window.makeKeyAndOrderFront(None);
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        app.run();
        // `run` only returns if something calls -[NSApp stop:]; keep the
        // delegates alive until then.
        drop(window_delegate);
    }
    drop(delegate);
    finish(0)
}
