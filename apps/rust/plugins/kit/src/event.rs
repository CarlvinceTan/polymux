//! Named events: how the server asks a windowless Windows plugin to stop.

use std::{
    ffi::OsStr,
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
};
use windows_sys::Win32::{
    Foundation::HANDLE,
    System::Threading::{
        CreateEventW, INFINITE, OpenEventW, SYNCHRONIZATION_SYNCHRONIZE, SetEvent,
        WaitForSingleObject,
    },
};

fn wide(name: &str) -> Vec<u16> {
    OsStr::new(name).encode_wide().chain([0]).collect()
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the handle was just returned to us and is ours to close.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle as _) })
}

/// Resolves once the event `name` is set. A detached thread waits, so it never
/// holds up exit.
pub(crate) fn signalled(name: &str) -> io::Result<tokio::sync::oneshot::Receiver<()>> {
    // SAFETY: the name is NUL-terminated.
    let event = owned(unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, wide(name).as_ptr()) })?;
    let (done, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        // SAFETY: the handle stays open for the wait.
        if unsafe { WaitForSingleObject(event.as_raw_handle() as HANDLE, INFINITE) } == 0 {
            let _ = done.send(());
        }
    });
    Ok(receiver)
}

/// A manual-reset named event, unset, as the server makes for each plugin.
pub(crate) fn create(name: &str) -> io::Result<OwnedHandle> {
    // SAFETY: the name is NUL-terminated; default security.
    owned(unsafe { CreateEventW(std::ptr::null(), 1, 0, wide(name).as_ptr()) })
}

pub(crate) fn set(event: &OwnedHandle) -> bool {
    // SAFETY: the handle is open.
    unsafe { SetEvent(event.as_raw_handle() as HANDLE) != 0 }
}
