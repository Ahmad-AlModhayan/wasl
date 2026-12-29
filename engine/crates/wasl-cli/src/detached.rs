//! Starting `wasld` so that it holds nothing of the program that started it.

use std::io;
use std::path::Path;
use std::process::ExitStatus;

/// A service just started: enough to hear that it ended at once.
pub struct Started(imp::Child);

impl Started {
    /// How it ended; `None` while it runs.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        imp::try_wait(&mut self.0)
    }
}

/// Starts `program`, without arguments, in a process group of its own and with no terminal. It gets
/// this environment and folder, and none of this program's handles: with one on the pipe a script
/// reads this program's output from, the script would wait for as long as the service runs (#223).
pub fn start(program: &Path) -> io::Result<Started> {
    imp::start(program).map(Started)
}

/// Windows gives a child every inheritable handle, and `std::process::Command` can't be told not
/// to, so the process is made here.
#[cfg(windows)]
#[allow(unsafe_code)]
mod imp {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::os::windows::process::ExitStatusExt;
    use std::path::Path;
    use std::process::ExitStatus;
    use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        CREATE_NEW_PROCESS_GROUP, CreateProcessW, DETACHED_PROCESS, GetExitCodeProcess, PROCESS_INFORMATION,
        STARTF_USESTDHANDLES, STARTUPINFOW, WaitForSingleObject,
    };
    use windows::core::{PCWSTR, PWSTR};

    pub type Child = OwnedHandle;

    pub fn start(program: &Path) -> io::Result<Child> {
        let path: Vec<u16> = program.as_os_str().encode_wide().chain([0]).collect();
        // The first word of the command line is the program. A Windows path holds no quote.
        let quote = u16::from(b'"');
        let mut line: Vec<u16> = [quote]
            .into_iter()
            .chain(program.as_os_str().encode_wide())
            .chain([quote, 0])
            .collect();
        // Standard handles that are none: else Windows may copy this program's own.
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            dwFlags: STARTF_USESTDHANDLES,
            ..Default::default()
        };
        let mut made = PROCESS_INFORMATION::default();
        // SAFETY: `path` and `line` end in a zero and outlive the call, `line` may be written to,
        // and `startup` and `made` are whole structures of the sizes the call expects.
        unsafe {
            CreateProcessW(
                PCWSTR(path.as_ptr()),
                Some(PWSTR(line.as_mut_ptr())),
                None,
                None,
                false,
                DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
                None,
                PCWSTR::null(),
                &startup,
                &mut made,
            )
        }?;
        // SAFETY: the call succeeded, so the thread's handle is open and nobody else's to close.
        drop(unsafe { OwnedHandle::from_raw_handle(made.hThread.0) });
        // SAFETY: as for the thread's.
        Ok(unsafe { OwnedHandle::from_raw_handle(made.hProcess.0) })
    }

    pub fn try_wait(child: &mut Child) -> io::Result<Option<ExitStatus>> {
        let process = HANDLE(child.as_raw_handle());
        // SAFETY: `process` is the open handle `child` owns; waiting zero only asks.
        if unsafe { WaitForSingleObject(process, 0) } != WAIT_OBJECT_0 {
            return Ok(None);
        }
        let mut code = 0;
        // SAFETY: the same handle, and `code` is where the answer goes.
        unsafe { GetExitCodeProcess(process, &mut code) }?;
        Ok(Some(ExitStatus::from_raw(code)))
    }
}

/// Elsewhere the standard streams are the null device, so a captured run hands none of its pipes on.
#[cfg(not(windows))]
mod imp {
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::{Command, ExitStatus, Stdio};

    pub type Child = std::process::Child;

    pub fn start(program: &Path) -> io::Result<Child> {
        Command::new(program)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
    }

    pub fn try_wait(child: &mut Child) -> io::Result<Option<ExitStatus>> {
        child.try_wait()
    }
}
