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
        console::attach();
    }

    let mut settings = Settings::load();
    if let Ok(url) = std::env::var("VTS_URL")
        && let Some((host, port)) = Settings::parse_url(&url)
    {
        settings.host = host;
        settings.port = port;
    }

    if dump {
        return vts::dump(settings.url(), Settings::load_token());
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

    ui::run(settings, settings_tx, status, mic)
}

#[cfg(windows)]
mod console {
    /// A GUI-subsystem binary has no console, so a command-line mode allocates one and
    /// rebinds the standard handles before anything is printed.
    pub fn attach() {
        use std::ffi::c_void;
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

        fn wide(text: &str) -> Vec<u16> {
            text.encode_utf16().chain(std::iter::once(0)).collect()
        }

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
