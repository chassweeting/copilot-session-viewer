//! The few C library calls that the standard library does not expose.
//!
//! Layouts and constants are those shared by macOS and 64-bit Linux, except
//! where they are chosen by platform below.

use std::ffi::{CStr, c_char, c_int, c_long, c_short, c_ulong};
use std::io;
use std::time::Duration;

#[cfg(not(any(
    target_os = "macos",
    all(target_os = "linux", target_pointer_width = "64")
)))]
compile_error!("copilot-sessions supports macOS and 64-bit Linux");

#[cfg(target_os = "macos")]
mod platform {
    pub const TIOCGWINSZ: std::ffi::c_ulong = 0x4008_7468;
    pub const SIGTSTP: std::ffi::c_int = 18;
    pub type PollCount = std::ffi::c_uint;
}
#[cfg(target_os = "linux")]
mod platform {
    pub const TIOCGWINSZ: std::ffi::c_ulong = 0x5413;
    pub const SIGTSTP: std::ffi::c_int = 20;
    pub type PollCount = std::ffi::c_ulong;
}

const POLLIN: c_short = 1;

#[repr(C)]
#[derive(Default)]
struct WindowSize {
    rows: u16,
    columns: u16,
    x_pixels: u16,
    y_pixels: u16,
}

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

#[repr(C)]
struct Tm {
    /// Seconds, minutes, hours, day, month, year, weekday, year day and DST.
    fields: [c_int; 9],
    offset: c_long,
    zone: *const c_char,
}

unsafe extern "C" {
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn poll(fds: *mut PollFd, count: platform::PollCount, timeout: c_int) -> c_int;
    fn raise(signal: c_int) -> c_int;
    fn localtime_r(time: *const i64, result: *mut Tm) -> *mut Tm;
    fn strftime(out: *mut c_char, size: usize, format: *const c_char, tm: *const Tm) -> usize;
}

/// Rows and columns of the terminal on standard output.
pub fn window_size() -> io::Result<(usize, usize)> {
    let mut size = WindowSize::default();
    // SAFETY: TIOCGWINSZ writes one `winsize`, which `WindowSize` mirrors.
    if unsafe { ioctl(1, platform::TIOCGWINSZ, &raw mut size) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((size.rows.into(), size.columns.into()))
}

/// Wait for standard input; false means that the time ran out.
pub fn input_ready(timeout: Duration) -> io::Result<bool> {
    let mut stdin = PollFd {
        fd: 0,
        events: POLLIN,
        revents: 0,
    };
    let timeout = c_int::try_from(timeout.as_millis()).unwrap_or(c_int::MAX);
    // SAFETY: the pointer refers to one live `PollFd`, matching the count.
    match unsafe { poll(&raw mut stdin, 1, timeout) } {
        -1 => {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(err)
            }
        }
        ready => Ok(ready > 0),
    }
}

/// Stop this process, as Ctrl-Z does; returns once it is resumed.
pub fn suspend() {
    // SAFETY: raising a signal in this process has no memory effects.
    unsafe { raise(platform::SIGTSTP) };
}

/// Local date, time and timezone abbreviation.
pub fn local_time(seconds: i64) -> Option<String> {
    let mut tm = Tm {
        fields: [0; 9],
        offset: 0,
        zone: std::ptr::null(),
    };
    let mut buffer = [0 as c_char; 80];
    // SAFETY: every pointer refers to a live local of the expected layout, and
    // `strftime` terminates its output whenever it returns a non-zero length.
    unsafe {
        let format = c"%Y-%m-%d %H:%M:%S %Z";
        if localtime_r(&seconds, &mut tm).is_null()
            || strftime(buffer.as_mut_ptr(), buffer.len(), format.as_ptr(), &tm) == 0
        {
            return None;
        }
        let text = CStr::from_ptr(buffer.as_ptr());
        Some(text.to_string_lossy().into_owned())
    }
}
