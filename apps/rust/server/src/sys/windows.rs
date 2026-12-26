//! Windows equivalents of the Unix calls in `sys`.
//!
//! - Handle-relative opens use `NtCreateFile` with the pinned directory as root, so
//!   a renamed or replaced parent cannot redirect them, exactly as `openat` does.
//! - `O_NOFOLLOW` opens the final component itself (`FILE_OPEN_REPARSE_POINT`) and
//!   refuses it when it is any reparse point: a symlink, junction or mount point.
//! - Process groups are job objects that end every process in them when closed.

use std::{
    collections::HashMap,
    ffi::{CStr, OsStr, OsString},
    fs::{DirBuilder, File, Metadata, OpenOptions},
    io,
    mem::{offset_of, size_of, zeroed},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt as _,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr::{null, null_mut},
    sync::{Arc, Mutex, OnceLock},
};
use windows_sys::{
    Wdk::{
        Foundation::OBJECT_ATTRIBUTES,
        Storage::FileSystem::{
            FILE_CREATE, FILE_DIRECTORY_FILE, FILE_DISPOSITION_DELETE,
            FILE_DISPOSITION_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_INFORMATION,
            FILE_DISPOSITION_INFORMATION_EX, FILE_DISPOSITION_POSIX_SEMANTICS,
            FILE_LINK_INFORMATION, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF,
            FILE_OPEN_REPARSE_POINT, FILE_RENAME_INFORMATION, FILE_SYNCHRONOUS_IO_NONALERT,
            FileDispositionInformation, FileDispositionInformationEx, FileLinkInformation,
            FileRenameInformation, NtCreateFile, NtSetInformationFile,
        },
    },
    Win32::{
        Foundation::{
            CloseHandle, ERROR_CANT_RESOLVE_FILENAME, ERROR_DIR_NOT_EMPTY, ERROR_DIRECTORY, HANDLE,
            INVALID_HANDLE_VALUE, LocalFree, NTSTATUS, RtlNtStatusToDosError, UNICODE_STRING,
        },
        NetworkManagement::IpHelper::{
            GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
            GetAdaptersAddresses, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH,
        },
        NetworkManagement::Ndis::IfOperStatusUp,
        Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            EqualSid, GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
            SECURITY_ATTRIBUTES, TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER, TokenOwner, TokenUser,
        },
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_NORMAL,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE,
            FILE_WRITE_ATTRIBUTES, GetDiskFreeSpaceExW, GetFileInformationByHandle, SYNCHRONIZE,
        },
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            IO::IO_STATUS_BLOCK,
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject, TerminateJobObject,
            },
            SystemInformation::{
                ComputerNamePhysicalDnsHostname, GetComputerNameExW, GetNativeSystemInfo,
                OSVERSIONINFOW, PROCESSOR_ARCHITECTURE_AMD64, PROCESSOR_ARCHITECTURE_ARM64,
                PROCESSOR_ARCHITECTURE_INTEL, SYSTEM_INFO,
            },
            Threading::{
                CREATE_SUSPENDED, GetCurrentProcess, OpenProcess, OpenProcessToken, OpenThread,
                PROCESS_SET_QUOTA, PROCESS_TERMINATE, ResumeThread, THREAD_SUSPEND_RESUME,
                TerminateProcess,
            },
        },
    },
};

/// Unix modes do not exist here; the user profile's permissions keep files private.
pub(crate) trait DirBuilderExt {
    fn mode(&mut self, mode: u32) -> &mut Self;
}

impl DirBuilderExt for DirBuilder {
    fn mode(&mut self, _mode: u32) -> &mut Self {
        self
    }
}

pub(crate) trait OpenOptionsExt {
    fn mode(&mut self, mode: u32) -> &mut Self;
}

impl OpenOptionsExt for OpenOptions {
    fn mode(&mut self, _mode: u32) -> &mut Self {
        self
    }
}

pub(crate) const O_RDONLY: i32 = 0;
pub(crate) const O_WRONLY: i32 = 1;
pub(crate) const O_RDWR: i32 = 2;
pub(crate) const O_CREAT: i32 = 0x40;
pub(crate) const O_EXCL: i32 = 0x80;
pub(crate) const O_NONBLOCK: i32 = 0x800;
pub(crate) const O_DIRECTORY: i32 = 0x1_0000;
pub(crate) const O_NOFOLLOW: i32 = 0x2_0000;
pub(crate) const O_CLOEXEC: i32 = 0x8_0000;
const ACCESS: i32 = 3;

/// A refused reparse point.
pub(crate) const ELOOP: i32 = ERROR_CANT_RESOLVE_FILENAME as i32;
pub(crate) const ENOTDIR: i32 = ERROR_DIRECTORY as i32;
pub(crate) const ENOTEMPTY: i32 = ERROR_DIR_NOT_EMPTY as i32;

/// Starts a child suspended, so `adopt` can put it in its job before it runs.
pub(crate) const SUSPENDED: u32 = CREATE_SUSPENDED;

fn refused() -> io::Error {
    io::Error::from_raw_os_error(ELOOP)
}

fn ntstatus(status: NTSTATUS) -> io::Result<()> {
    if status >= 0 {
        return Ok(());
    }
    // SAFETY: a pure conversion.
    Err(io::Error::from_raw_os_error(
        unsafe { RtlNtStatusToDosError(status) } as i32,
    ))
}

fn info(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
    // SAFETY: the handle is open and info is writable.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

fn reparse(file: &File) -> io::Result<bool> {
    Ok(info(file)?.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0)
}

pub(crate) fn open(
    options: &mut OpenOptions,
    path: impl AsRef<Path>,
    flags: i32,
) -> io::Result<File> {
    let mut native = 0;
    if flags & O_NOFOLLOW != 0 {
        native |= FILE_FLAG_OPEN_REPARSE_POINT;
    }
    if flags & O_DIRECTORY != 0 {
        native |= FILE_FLAG_BACKUP_SEMANTICS;
    }
    let file = options.custom_flags(native).open(path)?;
    if flags & O_NOFOLLOW != 0 && reparse(&file)? {
        return Err(refused());
    }
    if flags & O_DIRECTORY != 0 && !file.metadata()?.is_dir() {
        return Err(io::Error::from_raw_os_error(ENOTDIR));
    }
    Ok(file)
}

fn wide(name: &CStr) -> io::Result<Vec<u16>> {
    let name = name
        .to_str()
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // One component only: a separator would walk out of the pinned directory.
    if name.is_empty() || name.contains(['/', '\\']) || name == "." || name == ".." {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(OsStr::new(name).encode_wide().collect())
}

/// `NtCreateFile` relative to `dir`, never following a reparse point.
fn create(
    dir: &File,
    name: &CStr,
    access: u32,
    disposition: u32,
    options: u32,
) -> io::Result<File> {
    let name = wide(name)?;
    let bytes =
        u16::try_from(name.len() * 2).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let unicode = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: name.as_ptr() as *mut u16,
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: dir.as_raw_handle() as HANDLE,
        ObjectName: &unicode,
        // OBJ_CASE_INSENSITIVE, matching how Win32 resolves names.
        Attributes: 0x40,
        SecurityDescriptor: null(),
        SecurityQualityOfService: null(),
    };
    let mut handle: HANDLE = null_mut();
    let mut status: IO_STATUS_BLOCK = unsafe { zeroed() };
    // SAFETY: every pointer refers to a live local for the duration of the call.
    ntstatus(unsafe {
        NtCreateFile(
            &mut handle,
            access | SYNCHRONIZE | FILE_READ_ATTRIBUTES,
            &attributes,
            &mut status,
            null(),
            FILE_ATTRIBUTE_NORMAL,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            disposition,
            options | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
            null(),
            0,
        )
    })?;
    // SAFETY: NtCreateFile succeeded, so the handle is ours.
    let file = unsafe { File::from_raw_handle(handle as _) };
    if reparse(&file)? {
        return Err(refused());
    }
    Ok(file)
}

pub(crate) fn open_at(dir: &File, name: &CStr, flags: i32, _mode: u32) -> io::Result<File> {
    let mut access = match flags & ACCESS {
        O_WRONLY => FILE_GENERIC_WRITE,
        O_RDWR => FILE_GENERIC_READ | FILE_GENERIC_WRITE,
        _ => FILE_GENERIC_READ,
    };
    let mut options = 0;
    if flags & O_DIRECTORY != 0 {
        access |= FILE_LIST_DIRECTORY | FILE_TRAVERSE;
        options |= FILE_DIRECTORY_FILE;
    }
    let disposition = match (flags & O_CREAT != 0, flags & O_EXCL != 0) {
        (true, true) => FILE_CREATE,
        (true, false) => FILE_OPEN_IF,
        _ => FILE_OPEN,
    };
    create(dir, name, access, disposition, options)
}

pub(crate) fn mkdir_at(dir: &File, name: &CStr, _mode: u32) -> io::Result<()> {
    create(
        dir,
        name,
        FILE_LIST_DIRECTORY | FILE_TRAVERSE,
        FILE_CREATE,
        FILE_DIRECTORY_FILE,
    )
    .map(drop)
}

/// FILE_RENAME_INFORMATION and FILE_LINK_INFORMATION share this layout. Returns
/// the buffer and its length, which is never under the struct's own size.
fn named_info(flag: u8, root: &File, name: &CStr) -> io::Result<(Vec<u64>, usize)> {
    let name = wide(name)?;
    let offset = offset_of!(FILE_RENAME_INFORMATION, FileName);
    let size = (offset + name.len() * 2)
        .max(size_of::<FILE_RENAME_INFORMATION>())
        .max(size_of::<FILE_LINK_INFORMATION>());
    let mut buffer = vec![0u64; size.div_ceil(8)];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    // SAFETY: the buffer is 8-byte aligned and large enough for the header and name.
    unsafe {
        (*info).Anonymous.ReplaceIfExists = flag;
        (*info).RootDirectory = root.as_raw_handle() as HANDLE;
        (*info).FileNameLength = (name.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            buffer.as_mut_ptr().cast::<u8>().add(offset).cast::<u16>(),
            name.len(),
        );
    }
    Ok((buffer, size))
}

fn set_info(file: &File, buffer: *const u64, size: usize, class: i32) -> io::Result<()> {
    let mut status: IO_STATUS_BLOCK = unsafe { zeroed() };
    // SAFETY: the buffer holds `size` initialised bytes for this class.
    ntstatus(unsafe {
        NtSetInformationFile(
            file.as_raw_handle() as HANDLE,
            &mut status,
            buffer.cast(),
            size as u32,
            class,
        )
    })
}

pub(crate) fn rename_at(dir: &File, from: &CStr, to: &CStr) -> io::Result<()> {
    let file = create(dir, from, DELETE, FILE_OPEN, 0)?;
    let (buffer, size) = named_info(1, dir, to)?;
    set_info(&file, buffer.as_ptr(), size, FileRenameInformation)
}

pub(crate) fn link_at(dir: &File, from: &CStr, to: &CStr) -> io::Result<()> {
    let file = create(
        dir,
        from,
        FILE_WRITE_ATTRIBUTES,
        FILE_OPEN,
        FILE_NON_DIRECTORY_FILE,
    )?;
    let (buffer, size) = named_info(0, dir, to)?;
    set_info(&file, buffer.as_ptr(), size, FileLinkInformation)
}

pub(crate) fn unlink_at(dir: &File, name: &CStr) -> io::Result<()> {
    let file = create(dir, name, DELETE, FILE_OPEN, FILE_NON_DIRECTORY_FILE)?;
    // POSIX semantics drop the name at once, as unlink does, even while it is open.
    let posix = FILE_DISPOSITION_INFORMATION_EX {
        Flags: FILE_DISPOSITION_DELETE
            | FILE_DISPOSITION_POSIX_SEMANTICS
            | FILE_DISPOSITION_IGNORE_READONLY_ATTRIBUTE,
    };
    let done = set_info(
        &file,
        (&raw const posix).cast(),
        size_of::<FILE_DISPOSITION_INFORMATION_EX>(),
        FileDispositionInformationEx,
    );
    if done.is_ok() {
        return done;
    }
    // Volumes without POSIX deletes remove the name when the handle closes.
    let classic = FILE_DISPOSITION_INFORMATION { DeleteFile: 1 };
    set_info(
        &file,
        (&raw const classic).cast(),
        size_of::<FILE_DISPOSITION_INFORMATION>(),
        FileDispositionInformation,
    )
}

/// Windows cannot flush a directory: `FlushFileBuffers` needs a writable handle,
/// which a directory never has, and NTFS journals its entries itself.
pub(crate) fn sync_dir(_path: impl AsRef<Path>) -> io::Result<()> {
    Ok(())
}

/// See `sync_dir`.
pub(crate) fn sync_folder(_dir: &File) -> io::Result<()> {
    Ok(())
}

fn id(info: &BY_HANDLE_FILE_INFORMATION) -> (u64, u64) {
    (
        u64::from(info.dwVolumeSerialNumber),
        u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
    )
}

fn open_path(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | 0x0002_0000) // READ_CONTROL
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

pub(crate) fn file_id(file: &File) -> io::Result<(u64, u64)> {
    Ok(id(&info(file)?))
}

pub(crate) fn path_id(path: &Path) -> io::Result<(u64, u64)> {
    file_id(&open_path(path)?)
}

pub(crate) fn target_id(path: &Path) -> io::Result<(u64, u64)> {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    file_id(&file)
}

pub(crate) fn links(file: &File) -> io::Result<u64> {
    Ok(u64::from(info(file)?.nNumberOfLinks))
}

pub(crate) fn path_links(path: &Path) -> io::Result<u64> {
    links(&open_path(path)?)
}

/// The SID a token holds for `class`, copied out of its buffer.
fn token_sid(token: HANDLE, class: i32) -> io::Result<Vec<u8>> {
    let mut size = 0;
    // SAFETY: a size query with no buffer.
    unsafe { GetTokenInformation(token, class, null_mut(), 0, &mut size) };
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
    // SAFETY: the buffer holds `size` bytes.
    if unsafe { GetTokenInformation(token, class, buffer.as_mut_ptr().cast(), size, &mut size) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    // TOKEN_USER and TOKEN_OWNER both start with the SID pointer.
    let sid = if class == TokenUser {
        unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    } else {
        unsafe { (*buffer.as_ptr().cast::<TOKEN_OWNER>()).Owner }
    };
    // SAFETY: the SID lives in `buffer`; its length is 8 + 4 * sub-authority count.
    let length = 8 + 4 * usize::from(unsafe { *sid.cast::<u8>().add(1) });
    Ok(unsafe { std::slice::from_raw_parts(sid.cast::<u8>(), length) }.to_vec())
}

/// This process's user and the owner it gives new files: an elevated process
/// owns what it creates as Administrators.
fn identities() -> &'static [Vec<u8>] {
    static IDS: OnceLock<Vec<Vec<u8>>> = OnceLock::new();
    IDS.get_or_init(|| {
        let mut token: HANDLE = null_mut();
        // SAFETY: the pseudo handle needs no closing; token is writable.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Vec::new();
        }
        // SAFETY: OpenProcessToken returned an owned handle.
        let token = unsafe { OwnedHandle::from_raw_handle(token as _) };
        [TokenUser, TokenOwner]
            .into_iter()
            .filter_map(|class| token_sid(token.as_raw_handle() as HANDLE, class).ok())
            .collect()
    })
}

pub(crate) fn owned(file: &File) -> io::Result<bool> {
    let mut owner: PSID = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: the handle is open; both out pointers are writable.
    let code = unsafe {
        GetSecurityInfo(
            file.as_raw_handle() as HANDLE,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    if code != 0 {
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    let mine = identities()
        .iter()
        // SAFETY: both SIDs are valid for the comparison.
        .any(|sid| unsafe { EqualSid(sid.as_ptr() as PSID, owner) } != 0);
    // SAFETY: GetSecurityInfo allocated the descriptor with LocalAlloc.
    unsafe { LocalFree(descriptor as _) };
    Ok(mine)
}

/// Administrators stand in for root through the token's owner SID.
pub(crate) fn owned_or_root(file: &File) -> io::Result<bool> {
    owned(file)
}

/// Text a Windows call allocated with LocalAlloc, freed once copied.
fn take_text(text: *mut u16) -> String {
    // SAFETY: the caller passes a NUL-terminated string from LocalAlloc.
    unsafe {
        let length = (0..).take_while(|&i| *text.add(i) != 0).count();
        let copy = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
        LocalFree(text.cast());
        copy
    }
}

/// This process's user SID as text, such as `S-1-5-21-…`.
pub(crate) fn user_sid() -> io::Result<String> {
    let mut token: HANDLE = null_mut();
    // SAFETY: the pseudo handle needs no closing; token is writable.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken returned an owned handle.
    let token = unsafe { OwnedHandle::from_raw_handle(token as _) };
    let sid = token_sid(token.as_raw_handle() as HANDLE, TokenUser)?;
    let mut text = null_mut();
    // SAFETY: the SID is valid; the call allocates `text`.
    if unsafe { ConvertSidToStringSidW(sid.as_ptr() as PSID, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(take_text(text))
}

/// A security descriptor whose DACL admits this user alone, with nothing inherited.
pub(crate) struct OwnerOnly(PSECURITY_DESCRIPTOR);

// SAFETY: the descriptor is immutable once built and freed only on drop.
unsafe impl Send for OwnerOnly {}
unsafe impl Sync for OwnerOnly {}

impl OwnerOnly {
    pub(crate) fn new() -> io::Result<Self> {
        let sddl: Vec<u16> = OsStr::new(&format!("D:P(A;;GA;;;{})", user_sid()?))
            .encode_wide()
            .chain([0])
            .collect();
        let mut descriptor = null_mut();
        // SAFETY: the SDDL is NUL-terminated; the call allocates the descriptor.
        let built = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        };
        if built == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(descriptor))
    }

    /// Attributes for a create call; they borrow the descriptor, so keep `self` alive.
    pub(crate) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

impl Drop for OwnerOnly {
    fn drop(&mut self) {
        // SAFETY: the descriptor came from LocalAlloc.
        unsafe { LocalFree(self.0) };
    }
}

/// Whether two SIDs in SDDL text are the same account; SDDL may abbreviate one, as
/// `LA` for the built-in Administrator.
#[cfg(test)]
pub(crate) fn same_sid(a: &str, b: &str) -> bool {
    use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
    let parse = |text: &str| {
        let mut sid: PSID = null_mut();
        // SAFETY: the text is NUL-terminated; the call allocates the SID.
        let ok = unsafe { ConvertStringSidToSidW(wide_name(text).as_ptr(), &mut sid) } != 0;
        ok.then_some(sid)
    };
    let (Some(a), Some(b)) = (parse(a), parse(b)) else {
        return false;
    };
    // SAFETY: both SIDs are valid until freed below.
    let same = unsafe { EqualSid(a, b) } != 0;
    unsafe {
        LocalFree(a);
        LocalFree(b);
    }
    same
}

/// The DACL of an open kernel object, as SDDL.
#[cfg(test)]
pub(crate) fn dacl(handle: &impl AsRawHandle) -> io::Result<String> {
    use windows_sys::Win32::Security::{
        Authorization::{ConvertSecurityDescriptorToStringSecurityDescriptorW, SE_KERNEL_OBJECT},
        DACL_SECURITY_INFORMATION,
    };
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: the handle is open; the call allocates the descriptor.
    let code = unsafe {
        GetSecurityInfo(
            handle.as_raw_handle() as HANDLE,
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    if code != 0 {
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    let mut text = null_mut();
    // SAFETY: the descriptor is valid; the call allocates `text`.
    let converted = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &mut text,
            null_mut(),
        )
    };
    // SAFETY: GetSecurityInfo allocated the descriptor with LocalAlloc.
    unsafe { LocalFree(descriptor) };
    if converted == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(take_text(text))
}

pub(crate) fn mode(_info: &Metadata) -> u32 {
    0
}

pub(crate) fn set_mode(_path: impl AsRef<Path>, _mode: u32) -> io::Result<()> {
    Ok(())
}

pub(crate) fn set_file_mode(_file: &File, _mode: u32) -> io::Result<()> {
    Ok(())
}

pub(crate) fn executable(info: &Metadata, _bits: u32) -> bool {
    info.is_file()
}

pub(crate) fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let full = path.as_ref().canonicalize()?;
    let mut parts = full.components();
    let first = parts.next();
    let rest = || parts.clone().collect::<PathBuf>();
    Ok(match first {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::VerbatimDisk(drive) => {
                PathBuf::from(format!("{}:\\", char::from(drive))).join(rest())
            }
            Prefix::VerbatimUNC(server, share) => {
                let mut root = OsString::from(r"\\");
                root.push(server);
                root.push(r"\");
                root.push(share);
                root.push(r"\");
                PathBuf::from(root).join(rest())
            }
            _ => full,
        },
        _ => full,
    })
}

pub(crate) fn polymux_dir() -> Result<PathBuf, &'static str> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .map(|dir| PathBuf::from(dir).join("Polymux"))
        .ok_or("%LOCALAPPDATA% is not defined")
}

pub(crate) fn home() -> Result<PathBuf, &'static str> {
    std::env::var_os("USERPROFILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or("%USERPROFILE% is not defined")
}

/// Go's os.Hostname reads the physical DNS host name.
pub(crate) fn hostname() -> Option<String> {
    let mut size = 0;
    // SAFETY: a size query with no buffer.
    unsafe { GetComputerNameExW(ComputerNamePhysicalDnsHostname, null_mut(), &mut size) };
    let mut buffer = vec![0u16; size as usize];
    // SAFETY: the buffer holds `size` UTF-16 units.
    if unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalDnsHostname,
            buffer.as_mut_ptr(),
            &mut size,
        )
    } == 0
    {
        return None;
    }
    buffer.truncate(size as usize);
    Some(OsString::from_wide(&buffer).to_string_lossy().into_owned())
}

pub(crate) fn free_space(dir: &Path) -> Option<i64> {
    let path: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    // SAFETY: the path is NUL-terminated and free is writable.
    if unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut free, null_mut(), null_mut()) } == 0 {
        return None;
    }
    Some(i64::try_from(free).unwrap_or(i64::MAX))
}

pub(crate) fn kill(pid: u32) {
    // SAFETY: the handle, when opened, is closed below.
    unsafe {
        let process = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !process.is_null() {
            TerminateProcess(process, 1);
            CloseHandle(process);
        }
    }
}

/// Windows has no polite stop for a windowless process, so this ends it.
pub(crate) fn terminate(pid: u32) {
    kill(pid);
}

struct Job(OwnedHandle);

fn jobs() -> &'static Mutex<HashMap<u32, Arc<Job>>> {
    static JOBS: OnceLock<Mutex<HashMap<u32, Arc<Job>>>> = OnceLock::new();
    JOBS.get_or_init(Default::default)
}

pub(crate) fn kill_group(pid: u32) {
    let job = jobs().lock().unwrap().get(&pid).cloned();
    match job {
        // SAFETY: the job handle is open while the Arc lives.
        Some(job) => unsafe {
            TerminateJobObject(job.0.as_raw_handle() as HANDLE, 1);
        },
        None => kill(pid),
    }
}

/// Stop events children watch, by pid; see `stop_with`.
fn stops() -> &'static Mutex<HashMap<u32, OwnedHandle>> {
    static STOPS: OnceLock<Mutex<HashMap<u32, OwnedHandle>>> = OnceLock::new();
    STOPS.get_or_init(Default::default)
}

/// Lets `terminate_group` ask a child to stop by setting `event`, which the child
/// watches through POLYMUX_STOP_EVENT, since a windowless process gets no Ctrl+C.
pub(crate) fn stop_with(group: &Group, event: OwnedHandle) {
    stops().lock().unwrap().insert(group.pid, event);
}

/// Asks a child with a stop event to stop; ends any other at once.
pub(crate) fn terminate_group(pid: u32) {
    use windows_sys::Win32::System::Threading::SetEvent;
    if let Some(event) = stops().lock().unwrap().get(&pid) {
        // SAFETY: the event handle is open while it is in the map.
        if unsafe { SetEvent(event.as_raw_handle() as HANDLE) } != 0 {
            return;
        }
    }
    kill_group(pid);
}

/// Owns a child's job; dropping it ends whatever is still running in it.
pub(crate) struct Group {
    pid: u32,
    _job: Arc<Job>,
}

impl Drop for Group {
    fn drop(&mut self) {
        jobs().lock().unwrap().remove(&self.pid);
        stops().lock().unwrap().remove(&self.pid);
    }
}

/// Puts a child started with `SUSPENDED` in a job that ends it and everything it
/// starts, then lets it run. A failure ends the child rather than leave it loose.
pub(crate) fn adopt(pid: Option<u32>) -> io::Result<Group> {
    let pid = pid.ok_or_else(|| io::Error::other("child already exited"))?;
    let adopted = (|| {
        // SAFETY: no security attributes or name.
        let job = unsafe { CreateJobObjectW(null(), null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateJobObjectW returned an owned handle.
        let job = Job(unsafe { OwnedHandle::from_raw_handle(job as _) });
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: limits is the struct this class expects.
        if unsafe {
            SetInformationJobObject(
                job.0.as_raw_handle() as HANDLE,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the process handle is closed before returning.
        let process = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        let process = unsafe { OwnedHandle::from_raw_handle(process as _) };
        if unsafe {
            AssignProcessToJobObject(
                job.0.as_raw_handle() as HANDLE,
                process.as_raw_handle() as HANDLE,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        resume(pid)?;
        Ok(Arc::new(job))
    })();
    match adopted {
        Ok(job) => {
            jobs().lock().unwrap().insert(pid, job.clone());
            Ok(Group { pid, _job: job })
        }
        Err(error) => {
            kill(pid);
            Err(error)
        }
    }
}

/// Resumes the one thread of a process started suspended.
fn resume(pid: u32) -> io::Result<()> {
    // SAFETY: the snapshot handle is owned and closed on drop.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot as _) };
    let mut entry: THREADENTRY32 = unsafe { zeroed() };
    entry.dwSize = size_of::<THREADENTRY32>() as u32;
    let mut resumed = false;
    // SAFETY: entry is writable and sized.
    let mut more = unsafe { Thread32First(snapshot.as_raw_handle() as HANDLE, &mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == pid {
            // SAFETY: the thread handle is closed right after resuming.
            unsafe {
                let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                if !thread.is_null() {
                    resumed |= ResumeThread(thread) != u32::MAX;
                    CloseHandle(thread);
                }
            }
        }
        more = unsafe { Thread32Next(snapshot.as_raw_handle() as HANDLE, &mut entry) } != 0;
    }
    if resumed {
        Ok(())
    } else {
        Err(io::Error::other("could not resume the child"))
    }
}

/// The named event that asks a windowless process to stop, since it gets no Ctrl+C:
/// set by `host run` for its server and by the server for each plugin.
pub(crate) const STOP_EVENT: &str = "POLYMUX_STOP_EVENT";

pub(crate) fn stop_requests() -> io::Result<impl Future<Output = ()>> {
    use tokio::signal::windows::{ctrl_c, ctrl_close};
    let mut interrupt = ctrl_c()?;
    let mut close = ctrl_close()?;
    let event = match std::env::var(STOP_EVENT) {
        Ok(name) if !name.is_empty() => Some(signalled(open_event(&name)?)),
        _ => None,
    };
    Ok(async move {
        let event = async {
            match event {
                Some(event) => {
                    let _ = event.await;
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = close.recv() => {}
            _ = interrupt.recv() => {}
            _ = event => {}
        }
    })
}

fn wide_name(name: &str) -> Vec<u16> {
    OsStr::new(name).encode_wide().chain([0]).collect()
}

fn take_handle(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the caller passes a handle it just received and owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle as _) })
}

/// Holds the named mutex `name`, or `None` when another process already holds it.
pub(crate) fn hold_mutex(name: &str) -> io::Result<Option<OwnedHandle>> {
    use windows_sys::Win32::{Foundation::ERROR_ALREADY_EXISTS, System::Threading::CreateMutexW};
    // SAFETY: the name is NUL-terminated; default security.
    let handle = take_handle(unsafe { CreateMutexW(null(), 0, wide_name(name).as_ptr()) })?;
    if io::Error::last_os_error().raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) {
        return Ok(None);
    }
    Ok(Some(handle))
}

/// Whether some process holds the named mutex `name`.
pub(crate) fn mutex_exists(name: &str) -> bool {
    use windows_sys::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
    // SAFETY: the name is NUL-terminated.
    take_handle(unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, wide_name(name).as_ptr()) })
        .is_ok()
}

/// A manual-reset named event, unset.
pub(crate) fn create_event(name: &str) -> io::Result<OwnedHandle> {
    use windows_sys::Win32::System::Threading::CreateEventW;
    // SAFETY: the name is NUL-terminated; default security.
    take_handle(unsafe { CreateEventW(null(), 1, 0, wide_name(name).as_ptr()) })
}

fn open_event(name: &str) -> io::Result<OwnedHandle> {
    use windows_sys::Win32::System::Threading::{OpenEventW, SYNCHRONIZATION_SYNCHRONIZE};
    // SAFETY: the name is NUL-terminated.
    take_handle(unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, wide_name(name).as_ptr()) })
}

/// Sets the named event `name`; false when nothing has created it.
pub(crate) fn set_event(name: &str) -> io::Result<bool> {
    use windows_sys::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};
    // SAFETY: the name is NUL-terminated.
    let Ok(event) =
        take_handle(unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, wide_name(name).as_ptr()) })
    else {
        return Ok(false);
    };
    // SAFETY: the handle is open with EVENT_MODIFY_STATE.
    if unsafe { SetEvent(event.as_raw_handle() as HANDLE) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(true)
}

/// Resolves once `event` is set. A detached thread waits, so it never holds up exit.
pub(crate) fn signalled(event: OwnedHandle) -> tokio::sync::oneshot::Receiver<()> {
    use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};
    let (done, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        // SAFETY: the handle stays open for the wait.
        if unsafe { WaitForSingleObject(event.as_raw_handle() as HANDLE, INFINITE) } == 0 {
            let _ = done.send(());
        }
    });
    receiver
}

/// Leaves the console this process was started with, closing its window.
pub(crate) fn detach_console() {
    // SAFETY: no arguments; failing just means there was no console.
    unsafe { windows_sys::Win32::System::Console::FreeConsole() };
}

/// "Windows_NT", the version, and the CPU, as Node's `os` reports them.
pub(crate) fn uname() -> Option<(String, String, String)> {
    use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
    let mut version: OSVERSIONINFOW = unsafe { zeroed() };
    version.dwOSVersionInfoSize = size_of::<OSVERSIONINFOW>() as u32;
    // SAFETY: version is writable and sized.
    if unsafe { RtlGetVersion(&mut version) } < 0 {
        return None;
    }
    let mut system: SYSTEM_INFO = unsafe { zeroed() };
    // SAFETY: system is writable.
    unsafe { GetNativeSystemInfo(&mut system) };
    let machine = match unsafe { system.Anonymous.Anonymous.wProcessorArchitecture } {
        PROCESSOR_ARCHITECTURE_AMD64 => "x86_64",
        PROCESSOR_ARCHITECTURE_ARM64 => "aarch64",
        PROCESSOR_ARCHITECTURE_INTEL => "i686",
        _ => "",
    };
    Some((
        "Windows_NT".to_owned(),
        format!(
            "{}.{}.{}",
            version.dwMajorVersion, version.dwMinorVersion, version.dwBuildNumber
        ),
        machine.to_owned(),
    ))
}

/// One network interface: its name, whether it is up or loopback, and its addresses.
pub(crate) struct Adapter {
    pub(crate) name: String,
    pub(crate) up: bool,
    pub(crate) loopback: bool,
    pub(crate) addrs: Vec<std::net::IpAddr>,
}

/// Every adapter, as Go's `net.Interfaces` names them on Windows.
pub(crate) fn adapters() -> Vec<Adapter> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 15_000u32;
    let mut buffer: Vec<u64>;
    loop {
        buffer = vec![0u64; (size as usize).div_ceil(8)];
        // SAFETY: the buffer holds `size` bytes.
        let code = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_UNSPEC),
                flags,
                null(),
                buffer.as_mut_ptr().cast(),
                &mut size,
            )
        };
        match code {
            0 => break,
            // ERROR_BUFFER_OVERFLOW: retry with the size it asked for.
            111 => continue,
            _ => return Vec::new(),
        }
    }
    let mut list = Vec::new();
    let mut next = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    // SAFETY: the list lives in `buffer`, which outlives this walk.
    while let Some(adapter) = unsafe { next.as_ref() } {
        let name = unsafe { wide_text(adapter.FriendlyName) };
        let mut addrs = Vec::new();
        let mut unicast = adapter.FirstUnicastAddress;
        while let Some(entry) = unsafe { unicast.as_ref() } {
            let address = entry.Address.lpSockaddr;
            if !address.is_null() {
                match unsafe { (*address).sa_family } {
                    AF_INET => {
                        let raw = unsafe { &*address.cast::<SOCKADDR_IN>() };
                        let octets = unsafe { raw.sin_addr.S_un.S_addr }.to_ne_bytes();
                        addrs.push(std::net::IpAddr::from(octets));
                    }
                    AF_INET6 => {
                        let raw = unsafe { &*address.cast::<SOCKADDR_IN6>() };
                        addrs.push(std::net::IpAddr::from(unsafe { raw.sin6_addr.u.Byte }));
                    }
                    _ => {}
                }
            }
            unicast = entry.Next;
        }
        list.push(Adapter {
            name,
            up: adapter.OperStatus == IfOperStatusUp,
            loopback: adapter.IfType == IF_TYPE_SOFTWARE_LOOPBACK,
            addrs,
        });
        next = adapter.Next;
    }
    list
}

unsafe fn wide_text(text: *const u16) -> String {
    if text.is_null() {
        return String::new();
    }
    let mut length = 0;
    while unsafe { *text.add(length) } != 0 {
        length += 1;
    }
    OsString::from_wide(unsafe { std::slice::from_raw_parts(text, length) })
        .to_string_lossy()
        .into_owned()
}
