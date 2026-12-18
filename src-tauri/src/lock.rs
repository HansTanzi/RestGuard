//! Auto-lock: locks the screen when a break starts, so the user has to get up and unlock it. The overlay stays open behind the lock screen
//! and shows the rest of the break after unlocking. Failures are only logged; the overlay still enforces the break.
//! Also tells whether the screen is locked, however that happened, for the away-lock prompt (see away_lock.rs).

/// Locks the screen. Blocks briefly on Linux (runs an external command), so call it off the main thread
pub fn lock_screen() {
    if let Err(e) = imp::lock() {
        eprintln!("Failed to lock the screen: {e}");
    }
}

/// Whether the screen is locked, by RestGuard, the user or the system. False when it can't be detected.
/// Runs an external command on Linux, so only call it when the answer matters
pub fn is_locked() -> bool {
    imp::is_locked().unwrap_or(false)
}

#[cfg(windows)]
mod imp {
    pub fn lock() -> Result<(), String> {
        unsafe { windows::Win32::System::Shutdown::LockWorkStation() }.map_err(|e| e.to_string())
    }

    pub fn is_locked() -> Option<bool> {
        use windows::{
            core::PWSTR,
            Win32::System::RemoteDesktop::{
                WTSFreeMemory, WTSQuerySessionInformationW, WTSSessionInfoEx, WTSINFOEXW, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK,
            },
        };
        let mut buffer = PWSTR::null();
        let mut len = 0;
        unsafe {
            WTSQuerySessionInformationW(None, WTS_CURRENT_SESSION, WTSSessionInfoEx, &mut buffer, &mut len).ok()?;
            if buffer.is_null() {
                return None;
            }
            let locked = (len as usize >= std::mem::size_of::<WTSINFOEXW>())
                .then(|| buffer.0.cast::<WTSINFOEXW>().read_unaligned())
                .filter(|info| info.Level == 1)
                .map(|info| info.Data.WTSInfoExLevel1.SessionFlags as u32 == WTS_SESSIONSTATE_LOCK);
            WTSFreeMemory(buffer.0.cast());
            locked
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use objc2_core_foundation::{CFBoolean, CFDictionary, CFRetained, CFString, CFType};
    use std::{
        ffi::{c_char, c_int, c_void},
        process::Command,
        ptr::NonNull,
    };

    extern "C" {
        fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }
    const RTLD_LAZY: c_int = 1;

    /// SACLockScreenImmediate from the private login framework is what Ctrl+Cmd+Q calls; it has no public equivalent.
    /// Loaded at runtime so a missing symbol on a future macOS falls back instead of failing to launch
    pub fn lock() -> Result<(), String> {
        unsafe {
            let handle = dlopen(c"/System/Library/PrivateFrameworks/login.framework/Versions/Current/login".as_ptr(), RTLD_LAZY);
            if !handle.is_null() {
                let sym = dlsym(handle, c"SACLockScreenImmediate".as_ptr());
                if !sym.is_null() {
                    let lock: extern "C" fn() -> c_int = std::mem::transmute(sym);
                    lock();
                    return Ok(());
                }
            }
        }
        // Sleeping the display only locks when "Require password immediately" is set, but beats doing nothing
        let status = Command::new("pmset").arg("displaysleepnow").status().map_err(|e| e.to_string())?;
        status.success().then_some(()).ok_or_else(|| format!("pmset exited with {status}"))
    }

    /// CGSSessionScreenIsLocked is undocumented. It's only in the session dictionary while the screen is locked,
    /// so if a future macOS drops it, the screen just counts as unlocked
    pub fn is_locked() -> Option<bool> {
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGSessionCopyCurrentDictionary() -> *mut CFDictionary<CFString, CFType>;
        }
        // The returned dictionary is owned by the caller; null without a GUI session
        let session = NonNull::new(unsafe { CGSessionCopyCurrentDictionary() })?;
        let session = unsafe { CFRetained::from_raw(session) };
        let locked = session.get(&CFString::from_static_str("CGSSessionScreenIsLocked"))?;
        Some(locked.downcast_ref::<CFBoolean>().is_none_or(CFBoolean::as_bool))
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    use std::{
        process::Command,
        sync::Mutex,
        time::{Duration, Instant},
    };

    /// systemd-logind asks the desktop's locker to lock; xdg-screensaver covers desktops without logind
    const COMMANDS: &[&[&str]] = &[&["loginctl", "lock-session"], &["xdg-screensaver", "lock"]];

    pub fn lock() -> Result<(), String> {
        for args in COMMANDS {
            if let Ok(status) = Command::new(args[0]).args(&args[1..]).status() {
                if status.success() {
                    return Ok(());
                }
            }
        }
        Err("neither loginctl nor xdg-screensaver could lock the session".into())
    }

    /// Each query spawns a loginctl process and the ticker asks every round while the prompt is showing,
    /// so the result is cached briefly
    pub fn is_locked() -> Option<bool> {
        const CACHE_FOR: Duration = Duration::from_secs(2);
        static CACHE: Mutex<Option<(Instant, Option<bool>)>> = Mutex::new(None);

        let mut cache = CACHE.lock().unwrap();
        if let Some((at, locked)) = *cache {
            if at.elapsed() < CACHE_FOR {
                return locked;
            }
        }
        let locked = query_locked();
        *cache = Some((Instant::now(), locked));
        locked
    }

    /// systemd-logind's hint, which the desktop's locker sets (GNOME and KDE Plasma do)
    fn query_locked() -> Option<bool> {
        let session = std::env::var("XDG_SESSION_ID").ok()?;
        let out = Command::new("loginctl")
            .args(["show-session", &session, "--property=LockedHint", "--value"])
            .output()
            .ok()?;
        out.status.success().then(|| out.stdout.trim_ascii() == b"yes")
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_lock_state() {
        // Only needs not to crash; printed for manual checking
        println!("locked: {:?}", super::imp::is_locked());
    }
}
