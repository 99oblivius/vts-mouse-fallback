//! VTS mouse fallback: drives `VTube` Studio's tracking parameters from the mouse, voice
//! and a blink cycle whenever face tracking is lost, and hands control back when it
//! returns.
//!
//! Flags: `--headless` runs without a window, `--params` streams tracker parameters for
//! diagnosis, `--trace` writes a per-tick CSV. `VTS_URL` overrides the saved endpoint.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

/// Writes a line to stderr and drops it if stderr is gone (closed terminal, broken pipe).
macro_rules! log {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

mod audio;
mod blend;
mod settings;
mod ui;
mod vts;

use std::sync::{Arc, Mutex};

use tokio::sync::watch;

use settings::Settings;
use vts::Status;

const APP: &str = "VTS mouse fallback";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let headless = std::env::args().any(|arg| arg == "--headless");
    let dump = std::env::args().any(|arg| arg == "--params");
    let trace = std::env::args().any(|arg| arg == "--trace");

    #[cfg(windows)]
    if headless || dump {
        win32::attach_console();
    }

    let mut settings = Settings::load();
    if let Ok(url) = std::env::var("VTS_URL")
        && let Some((host, port)) = Settings::parse_url(&url)
    {
        settings.host = host;
        settings.port = port;
    }

    if dump {
        return vts::dump(&settings.url(), Settings::load_token());
    }

    let mic = audio::Mic::start(settings.mic.clone());
    let level = mic.level();

    let (settings_tx, settings_rx) = watch::channel(settings.clone());
    let status = Arc::new(Mutex::new(Status::default()));

    let worker_status = status.clone();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    std::thread::spawn(move || {
        runtime.block_on(async move {
            vts::spawn(settings_rx, worker_status, level, trace);
            std::future::pending::<()>().await;
        });
    });

    if headless {
        log!("{APP}: headless on {}", settings.url());
        loop {
            std::thread::park();
        }
    }

    // A GUI-subsystem binary has nowhere to print why its window failed or panicked. Only
    // the main thread, which runs the window, alerts: worker panics are restarted.
    #[cfg(windows)]
    {
        let print = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            print(info);
            if std::thread::current().name() == Some("main") {
                win32::alert_stopped(info);
            }
        }));
    }

    let result = ui::run(settings, settings_tx, status, mic);
    #[cfg(windows)]
    if let Err(error) = &result {
        win32::alert_stopped(error);
    }
    result
}

#[cfg(windows)]
mod win32 {
    use std::ffi::c_void;

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Tells the user why the window closed, in a modal error box; returns once dismissed.
    pub fn alert_stopped(reason: &dyn std::fmt::Display) {
        #[link(name = "user32")]
        unsafe extern "system" {
            fn MessageBoxW(
                owner: *mut c_void,
                text: *const u16,
                caption: *const u16,
                kind: u32,
            ) -> i32;
        }

        const MB_ICONERROR: u32 = 0x0000_0010;
        const MB_SETFOREGROUND: u32 = 0x0001_0000;
        const MB_TOPMOST: u32 = 0x0004_0000;

        let text = format!(
            "{} stopped: {reason}\n\nAt startup this can mean the graphics driver lacks OpenGL \
             2.0, as in a virtual machine without 3D acceleration. --headless runs the fallback \
             without a window.",
            crate::APP
        );
        let (text, caption) = (wide(&text), wide(crate::APP));
        // SAFETY: both strings are NUL-terminated UTF-16 and outlive the call; a null owner
        // is documented as allowed.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                caption.as_ptr(),
                MB_ICONERROR | MB_SETFOREGROUND | MB_TOPMOST,
            )
        };
    }

    /// A GUI-subsystem binary has no console, so a command-line mode allocates one and
    /// rebinds the standard handles before anything is printed.
    pub fn attach_console() {
        use std::ptr;

        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn AllocConsole() -> i32;
            fn CreateFileW(
                name: *const u16,
                access: u32,
                share: u32,
                attributes: *const c_void,
                disposition: u32,
                flags: u32,
                template: *mut c_void,
            ) -> *mut c_void;
            fn SetStdHandle(which: u32, handle: *mut c_void) -> i32;
            fn SetConsoleTitleW(title: *const u16) -> i32;
        }

        const GENERIC_READ: u32 = 0x8000_0000;
        const GENERIC_WRITE: u32 = 0x4000_0000;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        const OPEN_EXISTING: u32 = 3;
        const STD_INPUT: u32 = -10i32 as u32;
        const STD_OUTPUT: u32 = -11i32 as u32;
        const STD_ERROR: u32 = -12i32 as u32;
        const INVALID_HANDLE: isize = -1;

        // Every call below is best effort: on failure the program runs on without console
        // output, which `log!` already tolerates.

        // SAFETY: takes no arguments; fails harmlessly if a console already exists.
        unsafe { AllocConsole() };

        let title = wide(&format!("{} - diagnostics", crate::APP));
        // SAFETY: `title` is NUL-terminated UTF-16 and outlives the call.
        unsafe { SetConsoleTitleW(title.as_ptr()) };

        for (name, which) in [
            ("CONOUT$", STD_OUTPUT),
            ("CONOUT$", STD_ERROR),
            ("CONIN$", STD_INPUT),
        ] {
            let path = wide(name);
            // SAFETY: `path` is NUL-terminated UTF-16 and outlives the call; null security
            // attributes and template are documented as allowed.
            let handle = unsafe {
                CreateFileW(
                    path.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    ptr::null(),
                    OPEN_EXISTING,
                    0,
                    ptr::null_mut(),
                )
            };
            if handle as isize != INVALID_HANDLE {
                // SAFETY: `handle` is a valid console handle the process keeps open for
                // its lifetime, as a standard handle must be.
                unsafe { SetStdHandle(which, handle) };
            }
        }
    }
}
