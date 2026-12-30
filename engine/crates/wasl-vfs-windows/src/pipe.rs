//! The daemon's named pipe with its own access rule. `wasl-ipc` and the workspace forbid `unsafe`,
//! and tokio takes an access rule only as a raw pointer, so `wasld` gives [`create`] to `wasl-ipc`
//! ([`crate::volume`] serves it the same way).

use std::io;

use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::core::HSTRING;

/// Makes one instance of the pipe `name` that only the current user and SYSTEM may open, add an
/// instance to or change. Nothing is inherited or added by Windows. An error makes no pipe: there
/// is no fallback to Windows' default rule.
pub fn create(options: &ServerOptions, name: &str) -> io::Result<NamedPipeServer> {
    let sid = crate::win::user_sid()?;
    create_as(options, name, &format!("D:P(A;;GA;;;{sid})(A;;GA;;;SY)"))
}

/// [`create`] with the access rule `sddl` (Windows' text form of one). Public for the tests that
/// play another user's process.
#[doc(hidden)]
pub fn create_as(options: &ServerOptions, name: &str, sddl: &str) -> io::Result<NamedPipeServer> {
    let mut rule = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the text is a live, NUL-terminated HSTRING; `rule` is a live pointer the call sets to
    // a self-relative descriptor it allocates with LocalAlloc, freed below exactly once.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(sddl),
            SDDL_REVISION_1,
            &mut rule,
            None,
        )
    }
    .map_err(io::Error::from)?;
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: rule.0,
        bInheritHandle: false.into(),
    };
    // SAFETY: the pointer is to a live, fully set SECURITY_ATTRIBUTES whose descriptor is the valid
    // one made above; both outlive the call, and Windows copies the descriptor into the pipe.
    let pipe = unsafe { options.create_with_security_attributes_raw(name, (&raw mut attributes).cast()) };
    // SAFETY: `rule` came from LocalAlloc in the conversion above, is freed only here, and nothing
    // reads it after this.
    unsafe { LocalFree(Some(HLOCAL(rule.0))) };
    pipe
}
