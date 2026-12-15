//! Anonymous pipes backed by the operating system.

pub(crate) use std::io::{PipeReader, PipeWriter};

#[cfg(not(windows))]
pub(crate) use std::io::pipe;

/// shill: on Windows, `std::io::pipe()` uses the default 4 KiB kernel buffer, causing
/// 16x more kernel transitions in pipelines and spawning heredoc writer threads for small
/// inputs. Request a 64 KiB pipe buffer via `CreatePipe` with non-inheritable handles.
#[cfg(windows)]
pub(crate) fn pipe() -> std::io::Result<(PipeReader, PipeWriter)> {
    use std::os::windows::io::{FromRawHandle as _, OwnedHandle};
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::System::Pipes::CreatePipe;

    const PIPE_BUF_BYTES: u32 = 64 * 1024;

    let mut read_handle: HANDLE = std::ptr::null_mut();
    let mut write_handle: HANDLE = std::ptr::null_mut();
    let sa = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(std::mem::size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 0,
    };
    // SAFETY: valid output pointers and SECURITY_ATTRIBUTES; handles checked on return.
    let ok = unsafe { CreatePipe(&raw mut read_handle, &raw mut write_handle, &raw const sa, PIPE_BUF_BYTES) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both handles were created by CreatePipe and are uniquely owned here.
    let reader = unsafe { OwnedHandle::from_raw_handle(read_handle) };
    let writer = unsafe { OwnedHandle::from_raw_handle(write_handle) };
    Ok((PipeReader::from(reader), PipeWriter::from(writer)))
}
