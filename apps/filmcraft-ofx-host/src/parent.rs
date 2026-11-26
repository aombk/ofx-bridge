//! Housekeeping against plug-ins that outlive their welcome: the helper exits when FilmCraft does
//! (also while a plug-in's own window is open and the request loop can't notice the closed
//! pipe), and console windows plug-ins open for their logging are hidden.

#![allow(unsafe_code)]

/// Watches FilmCraft (`FILMCRAFT_OFX_PARENT_PID`) and ends this process when it exits.
pub fn watch() {
    let Some(pid) = std::env::var("FILMCRAFT_OFX_PARENT_PID").ok().and_then(|p| p.parse::<u32>().ok()) else { return };
    let _ = std::thread::Builder::new().name("parent-watch".into()).spawn(move || {
        imp::wait_for_exit(pid);
        log::info!("FilmCraft exited; the helper stops");
        ofx_core::stdio::fast_exit(0);
    });
}

/// Hides a console window a plug-in opened (the helper starts without one).
pub fn hide_console() {
    imp::hide_console();
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_FAILED};
    use windows_sys::Win32::System::Console::GetConsoleWindow;
    use windows_sys::Win32::System::Threading::{INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_HIDE, ShowWindow};

    pub fn wait_for_exit(pid: u32) {
        // SAFETY: a handle with SYNCHRONIZE access to the parent, waited on and closed here.
        unsafe {
            let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if h.is_null() {
                // Already gone (or not ours to watch): nothing to wait for.
                return;
            }
            if WaitForSingleObject(h, INFINITE) == WAIT_FAILED {
                CloseHandle(h);
                // Can't watch; keep running (the pipe still ends the helper normally).
                loop {
                    std::thread::park();
                }
            }
            CloseHandle(h);
        }
    }

    pub fn hide_console() {
        // SAFETY: reads this process's console window, if any, and hides it.
        unsafe {
            let w = GetConsoleWindow();
            if !w.is_null() {
                ShowWindow(w, SW_HIDE);
            }
        }
    }
}

#[cfg(unix)]
mod imp {
    pub fn wait_for_exit(pid: u32) {
        // Polls: the parent's pid becomes init's (1) or another reaper's when FilmCraft exits.
        let parent = i32::try_from(pid).unwrap_or(0);
        loop {
            // SAFETY: plain getppid.
            if unsafe { libc::getppid() } != parent {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    }

    pub fn hide_console() {}
}
