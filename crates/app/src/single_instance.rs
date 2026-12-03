use std::path::PathBuf;
use std::time::{Duration, Instant};

use windows::core::{w, BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM};
use windows::Win32::System::Threading::{
    CreateMutexW, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowTextW, GetWindowThreadProcessId};

/// The main window's title; also how a second launch finds the first window.
pub const WINDOW_TITLE: &str = "Sonora";

/// How long a launch waits for a Sonora that's quitting (its window already
/// gone, its apps still being given back) to finish, rather than closing
/// with nothing left open.
const QUITTING_WAIT: Duration = Duration::from_secs(15);

/// Held for the process lifetime. Two mixers would capture and mute the same
/// app sessions and fight over them, so only one instance may run.
pub struct InstanceLock(HANDLE);

impl Drop for InstanceLock {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Returns the lock if this is the only running instance, waiting up to
/// `wait` for another to quit (an update starts the new version just before
/// the old one quits). Otherwise brings the existing instance's window to
/// the front and returns `None`; one without a window is quitting, and is
/// waited for a while longer.
pub fn acquire(wait: Duration) -> Option<InstanceLock> {
    acquire_named(w!("Local\\sonora-single-instance"), wait, QUITTING_WAIT)
}

fn acquire_named(name: PCWSTR, wait: Duration, quitting_wait: Duration) -> Option<InstanceLock> {
    let deadline = Instant::now() + wait;
    let mut quitting_deadline = None;
    loop {
        let handle = unsafe { CreateMutexW(None, false, name) }.ok()?;
        if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
            return Some(InstanceLock(handle));
        }
        unsafe {
            let _ = CloseHandle(handle);
        }
        let now = Instant::now();
        if now >= deadline {
            if focus_existing_window() {
                return None;
            }
            // Reopened right after Quit: Sonora is still giving apps back.
            if *quitting_deadline.get_or_insert(now + quitting_wait) <= now {
                return None;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

struct Search {
    own_exe: PathBuf,
    found: Option<HWND>,
}

/// Shows the running instance's window; false if it has none.
fn focus_existing_window() -> bool {
    let Ok(own_exe) = std::env::current_exe() else {
        return false;
    };
    let mut search = Search { own_exe, found: None };
    unsafe {
        let _ = EnumWindows(Some(match_window), LPARAM(&mut search as *mut Search as isize));
        // It may be hidden in the tray, not just minimized.
        match search.found {
            Some(hwnd) => {
                crate::tray::show_window(hwnd);
                true
            }
            None => false,
        }
    }
}

unsafe extern "system" fn match_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let search = &mut *(lparam.0 as *mut Search);

    let mut title = [0u16; 64];
    let len = GetWindowTextW(hwnd, &mut title) as usize;
    if String::from_utf16_lossy(&title[..len]) != WINDOW_TITLE {
        return true.into();
    }

    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == std::process::id() || process_image(pid).as_ref() != Some(&search.own_exe) {
        return true.into();
    }

    search.found = Some(hwnd);
    false.into()
}

fn process_image(pid: u32) -> Option<PathBuf> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let result = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        result.ok()?;
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lock of the test's own, held by a stand-in for a Sonora with no
    /// window, as when it's quitting.
    fn stand_in(test: &str) -> (Vec<u16>, HANDLE) {
        let name: Vec<u16> =
            format!("Local\\sonora-test-{}-{test}", std::process::id()).encode_utf16().chain([0]).collect();
        let holder = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }.unwrap();
        (name, holder)
    }

    #[test]
    fn a_launch_waits_for_a_quitting_sonora_to_finish() {
        let (name, holder) = stand_in("quits");
        let holder = holder.0 as usize;
        let quitting = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            unsafe {
                let _ = CloseHandle(HANDLE(holder as _));
            }
        });
        let started = Instant::now();
        let lock = acquire_named(PCWSTR(name.as_ptr()), Duration::ZERO, Duration::from_secs(10));
        assert!(lock.is_some(), "it starts once the other one is gone");
        assert!(started.elapsed() >= Duration::from_millis(300));
        quitting.join().unwrap();
    }

    #[test]
    fn a_launch_gives_up_on_one_that_never_finishes() {
        let (name, holder) = stand_in("stuck");
        let started = Instant::now();
        assert!(acquire_named(PCWSTR(name.as_ptr()), Duration::ZERO, Duration::from_millis(300)).is_none());
        assert!(started.elapsed() >= Duration::from_millis(300));
        unsafe {
            let _ = CloseHandle(holder);
        }
        let free = acquire_named(PCWSTR(name.as_ptr()), Duration::ZERO, Duration::ZERO);
        assert!(free.is_some(), "and starts at once when nothing holds it");
    }
}
