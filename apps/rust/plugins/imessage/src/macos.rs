//! What the plugin asks macOS without ever raising a privacy prompt: whether it may send Apple events to Messages,
//! and a watch on Messages' folder so new messages are read as they land.

use std::sync::mpsc::SyncSender;

/// Whether this process may automate Messages, as far as macOS will say without asking the user.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Automation {
    Granted,
    Denied,
    /// Not decided yet; asking would raise a prompt, so the plugin doesn't.
    Undecided,
    /// Messages isn't running, so macOS can't say.
    Unknown,
}

impl Automation {
    pub fn name(self) -> &'static str {
        match self {
            Self::Granted => "granted",
            Self::Denied => "denied",
            Self::Undecided => "undecided",
            Self::Unknown => "unknown",
        }
    }

    /// Sending is tried only once it's granted, or while macOS can't tell because Messages is closed.
    pub fn may_send(self) -> bool {
        matches!(self, Self::Granted | Self::Unknown)
    }
}

/// Maps `AEDeterminePermissionToAutomateTarget`'s answer.
pub fn automation_from(status: i32) -> Automation {
    match status {
        0 => Automation::Granted,
        -1743 => Automation::Denied,
        -1744 => Automation::Undecided,
        _ => Automation::Unknown,
    }
}

#[cfg(target_os = "macos")]
mod ffi {
    use std::ffi::c_void;

    #[repr(C)]
    pub struct AEDesc {
        pub descriptor_type: u32,
        pub data_handle: *mut c_void,
    }

    pub type Callback = extern "C" fn(*const c_void, *mut c_void, usize, *mut c_void, *const u32, *const u64);

    #[repr(C)]
    pub struct Context {
        pub version: isize,
        pub info: *mut c_void,
        pub retain: *const c_void,
        pub release: *const c_void,
        pub describe: *const c_void,
    }

    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        pub fn AECreateDesc(kind: u32, data: *const c_void, size: isize, result: *mut AEDesc) -> i16;
        pub fn AEDisposeDesc(desc: *mut AEDesc) -> i16;
        pub fn AEDeterminePermissionToAutomateTarget(target: *const AEDesc, class: u32, id: u32, ask: u8) -> i32;
        pub fn FSEventStreamCreate(
            allocator: *const c_void,
            callback: Callback,
            context: *const Context,
            paths: *const c_void,
            since: u64,
            latency: f64,
            flags: u32,
        ) -> *mut c_void;
        pub fn FSEventStreamSetDispatchQueue(stream: *mut c_void, queue: *mut c_void);
        pub fn FSEventStreamStart(stream: *mut c_void) -> u8;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub static kCFTypeArrayCallBacks: c_void;
        pub fn CFStringCreateWithCString(allocator: *const c_void, text: *const i8, encoding: u32) -> *const c_void;
        pub fn CFArrayCreate(allocator: *const c_void, values: *const *const c_void, count: isize, callbacks: *const c_void) -> *const c_void;
        pub fn CFRelease(value: *const c_void);
    }

    unsafe extern "C" {
        pub fn dispatch_queue_create(label: *const i8, attr: *const c_void) -> *mut c_void;
    }
}

/// Asks macOS whether Messages may be automated, with `askUserIfNeeded` false so no prompt appears.
#[cfg(target_os = "macos")]
pub fn automation() -> Automation {
    const BUNDLE: &[u8] = b"com.apple.MobileSMS";
    const TYPE_BUNDLE_ID: u32 = u32::from_be_bytes(*b"bund");
    const WILDCARD: u32 = u32::from_be_bytes(*b"****");
    let mut target = ffi::AEDesc { descriptor_type: 0, data_handle: std::ptr::null_mut() };
    // SAFETY: the bundle id outlives the call, and the descriptor is disposed of once used.
    unsafe {
        if ffi::AECreateDesc(TYPE_BUNDLE_ID, BUNDLE.as_ptr().cast(), BUNDLE.len() as isize, &mut target) != 0 {
            return Automation::Unknown;
        }
        let status = ffi::AEDeterminePermissionToAutomateTarget(&target, WILDCARD, WILDCARD, 0);
        ffi::AEDisposeDesc(&mut target);
        automation_from(status)
    }
}

#[cfg(not(target_os = "macos"))]
pub fn automation() -> Automation {
    Automation::Unknown
}

#[cfg(target_os = "macos")]
extern "C" fn changed(
    _stream: *const std::ffi::c_void,
    info: *mut std::ffi::c_void,
    _count: usize,
    _paths: *mut std::ffi::c_void,
    _flags: *const u32,
    _ids: *const u64,
) {
    // SAFETY: `info` is the sender `watch` leaked for the stream's whole life.
    let sender = unsafe { &*(info as *const SyncSender<()>) };
    let _ = sender.try_send(());
}

/// Signals `wake` whenever anything in `folder` changes, such as `chat.db-wal` growing. False when FSEvents can't
/// watch it, and the caller polls instead.
#[cfg(target_os = "macos")]
pub fn watch(folder: &std::path::Path, wake: SyncSender<()>) -> bool {
    use std::ffi::CString;
    const UTF8: u32 = 0x0800_0100;
    const SINCE_NOW: u64 = u64::MAX;
    const NO_DEFER_FILE_EVENTS: u32 = 0x02 | 0x10;
    let Ok(path) = CString::new(folder.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: CoreFoundation objects are released once the stream holds them; the sender and queue live as long
    // as the stream, which runs until the process exits.
    unsafe {
        let text = ffi::CFStringCreateWithCString(std::ptr::null(), path.as_ptr(), UTF8);
        if text.is_null() {
            return false;
        }
        let values = [text];
        let paths = ffi::CFArrayCreate(std::ptr::null(), values.as_ptr(), 1, std::ptr::addr_of!(ffi::kCFTypeArrayCallBacks).cast());
        ffi::CFRelease(text);
        if paths.is_null() {
            return false;
        }
        let context = ffi::Context {
            version: 0,
            info: Box::into_raw(Box::new(wake)).cast(),
            retain: std::ptr::null(),
            release: std::ptr::null(),
            describe: std::ptr::null(),
        };
        let stream = ffi::FSEventStreamCreate(std::ptr::null(), changed, &context, paths, SINCE_NOW, 0.3, NO_DEFER_FILE_EVENTS);
        ffi::CFRelease(paths);
        if stream.is_null() {
            return false;
        }
        let queue = ffi::dispatch_queue_create(c"polymux.imessage.watch".as_ptr(), std::ptr::null());
        ffi::FSEventStreamSetDispatchQueue(stream, queue);
        ffi::FSEventStreamStart(stream) != 0
    }
}

#[cfg(not(target_os = "macos"))]
pub fn watch(_folder: &std::path::Path, _wake: SyncSender<()>) -> bool {
    false
}

/// This Mac's major macOS version, from `sw_vers`.
pub fn major() -> u32 {
    std::process::Command::new("/usr/bin/sw_vers")
        .arg("-productVersion")
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|text| text.trim().split('.').next()?.parse().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automation_answers_map_without_asking() {
        assert_eq!(automation_from(0), Automation::Granted);
        assert_eq!(automation_from(-1743), Automation::Denied);
        assert_eq!(automation_from(-1744), Automation::Undecided);
        assert_eq!(automation_from(-600), Automation::Unknown);
        assert!(Automation::Granted.may_send() && !Automation::Denied.may_send() && !Automation::Undecided.may_send());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_change_in_the_folder_wakes_the_reader() {
        let dir = std::env::temp_dir().join(format!("polymux-imessage-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        let (wake, woken) = std::sync::mpsc::sync_channel(1);
        assert!(watch(&dir, wake));
        std::thread::sleep(std::time::Duration::from_millis(300));
        std::fs::write(dir.join("chat.db-wal"), b"x").unwrap();
        assert!(woken.recv_timeout(std::time::Duration::from_secs(5)).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }
}
