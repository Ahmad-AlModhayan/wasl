//! The standard handles of a program that starts another which outlives it.

use std::os::windows::io::{AsRawHandle, RawHandle};
use windows::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation};

/// Keeps this process's standard handles out of the programs it starts from now on, unless they are
/// given to one. Windows hands every inheritable handle to a child, so a service left running would
/// hold the pipe its starter writes to, and whoever reads that pipe would never see it end.
pub fn keep_std_handles() {
    let std: [RawHandle; 3] = [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ];
    for handle in std {
        // SAFETY: a flag of this process's own handle is cleared; the handle is neither read nor
        // closed, and one that isn't there only makes the call fail.
        let _ = unsafe { SetHandleInformation(HANDLE(handle), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) };
    }
}
