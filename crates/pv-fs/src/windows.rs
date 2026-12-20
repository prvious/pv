//! Handle-based checks for private Windows state. Never change the ACL of a reparse target.
#![expect(
    clippy::disallowed_types,
    reason = "PV filesystem boundary owns Windows handles"
)]

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Prefix};
use std::ptr::{addr_of_mut, null_mut};

use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::{Builder, NamedUtf8TempFile};
use windows_sys::Win32::Foundation::{
    GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetSecurityInfo, SE_FILE_OBJECT, SE_KERNEL_OBJECT, SE_OBJECT_TYPE,
    SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION, AddAccessAllowedAceEx,
    CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
    GetSecurityDescriptorControl, GetTokenInformation, INHERITED_ACE, InitializeAcl,
    InitializeSecurityDescriptor, OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, PSID, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
    SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE, SetSecurityDescriptorDacl,
    SetSecurityDescriptorOwner, TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER, TokenOwner, TokenUser,
    UNPROTECTED_DACL_SECURITY_INFORMATION,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ALL_ACCESS,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, GetDriveTypeW, GetFileInformationByHandle, MOVEFILE_REPLACE_EXISTING,
    MOVEFILE_WRITE_THROUGH, MoveFileExW, READ_CONTROL, ReOpenFile, WRITE_DAC,
};
use windows_sys::Win32::System::SystemServices::{
    ACCESS_ALLOWED_ACE_TYPE, SECURITY_DESCRIPTOR_REVISION,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::System::WindowsProgramming::{DRIVE_FIXED, DRIVE_REMOVABLE};

use crate::{Error, Result, remove_file};

fn information(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: The file stays open and info has the required layout.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

pub fn identity(file: &File) -> io::Result<(u64, u64)> {
    let info = information(file)?;
    Ok((
        u64::from(info.dwVolumeSerialNumber),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

pub fn entry_identity(path: &Utf8Path) -> io::Result<(u64, u64)> {
    identity(&open_entry(path, 0).map_err(|error| error.source)?)
}

fn open_entry(path: &Utf8Path, rights: u32) -> Result<File> {
    OpenOptions::new()
        .access_mode(rights)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(|source| Error::new(path, source))
}

#[derive(Debug)]
pub struct Access {
    pub owned: bool,
    pub private: bool,
}

pub fn inspect(path: &Utf8Path) -> Result<Access> {
    access(&open_entry(path, READ_CONTROL)?, false).map_err(|source| Error::new(path, source))
}

/// Check the same object that will supply the bytes, without following a reparse point.
pub fn open_private_read(path: &Utf8Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|source| Error::new(path, source))?;
    if !access(&file, false)
        .map_err(|source| Error::new(path, source))?
        .private
    {
        return Err(Error::new(path, io::Error::other("file is not private")));
    }
    Ok(file)
}

pub fn make_private(path: &Utf8Path) -> Result<()> {
    if inspect(path)?.private {
        return Ok(());
    }
    // Repeat all checks on the writable handle. The directory entry may have changed.
    let file = open_entry(path, READ_CONTROL | WRITE_DAC)?;
    access(&file, true).map_err(|source| Error::new(path, source))?;
    if !access(&file, false)
        .map_err(|source| Error::new(path, source))?
        .private
    {
        return Err(Error::new(
            path,
            io::Error::other("cannot protect Windows state"),
        ));
    }
    Ok(())
}

/// An append-only log handle cannot be truncated. Reopen the same object for
/// the monitor so its offset reads never change the child writer's file pointer.
pub fn rotation_handle(log: &File) -> io::Result<File> {
    // SAFETY: The open file is a regular log and its handle outlives ReOpenFile.
    let handle = unsafe {
        ReOpenFile(
            log.as_raw_handle(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: ReOpenFile returned an independently owned synchronous file.
    Ok(unsafe { File::from_raw_handle(handle) })
}

pub fn open_private_append(path: &Utf8Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|source| Error::new(path, source))?;
    make_private(path)?;
    if !access(&file, false)
        .map_err(|source| Error::new(path, source))?
        .private
    {
        return Err(Error::new(path, io::Error::other("log is not private")));
    }
    Ok(file)
}

fn access(file: &File, repair: bool) -> io::Result<Access> {
    let info = information(file)?;
    let directory = info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (!directory && info.nNumberOfLinks != 1)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "redirected or multiply linked PV state",
        ));
    }

    let inheritance = if directory {
        CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE
    } else {
        0
    };
    let identity = Identity::current()?;
    let access = inspect_handle(file, &identity, inheritance, SE_FILE_OBJECT)?;
    if !repair || access.private {
        return Ok(access);
    }
    if !access.owned {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "PV state belongs to another account",
        ));
    }

    let acl = identity.private_acl(inheritance)?;
    // SAFETY: The DACL and handle stay live through the synchronous call.
    let status = unsafe {
        SetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            acl.as_ptr().cast(),
            null_mut(),
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(Access {
        owned: true,
        private: true,
    })
}

/// A predictable pipe name may already have been claimed by another account.
pub fn verify_private_pipe(pipe: &impl AsRawHandle) -> io::Result<()> {
    if inspect_handle(pipe, &Identity::current()?, 0, SE_KERNEL_OBJECT)?.private {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "untrusted PV pipe",
        ))
    }
}

fn inspect_handle(
    file: &impl AsRawHandle,
    identity: &Identity,
    inheritance: u32,
    object_type: SE_OBJECT_TYPE,
) -> io::Result<Access> {
    let user = identity.user();
    let mut descriptor = null_mut();
    let mut owner = null_mut();
    let mut acl = null_mut();
    // SAFETY: Both output pointers refer into the descriptor allocated by GetSecurityInfo.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            object_type,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }

    let mut entry = null_mut();
    // SAFETY: The descriptor owns the SID, ACL and entries until LocalFree. Check the
    // ACE type before reading the larger ACCESS_ALLOWED_ACE and its inline SID.
    let (owned, private) = unsafe {
        let private = !acl.is_null()
            && (*acl).AceCount == 1
            && GetAce(acl, 0, &mut entry) != 0
            && u32::from((*entry.cast::<ACE_HEADER>()).AceType) == ACCESS_ALLOWED_ACE_TYPE
            && {
                let ace = entry.cast::<ACCESS_ALLOWED_ACE>();
                let flags = u32::from((*ace).Header.AceFlags);
                flags & !INHERITED_ACE == inheritance
                    && (*ace).Mask == FILE_ALL_ACCESS
                    && EqualSid(addr_of_mut!((*ace).SidStart).cast(), user) != 0
            };
        // SQLite and the standard library use the token's default owner. An elevated
        // account may default to a group. A group SID alone never proves ownership.
        let owned = !owner.is_null()
            && (EqualSid(owner, user) != 0
                || (object_type == SE_FILE_OBJECT
                    && private
                    && EqualSid(owner, identity.default_owner()) != 0));
        LocalFree(descriptor);
        (owned, owned && private)
    };
    Ok(Access { owned, private })
}

/// The file was flushed before publication. Request write-through on the move itself,
/// since opening the parent as a regular file for a second flush fails on Windows.
pub(super) fn publish(file: NamedUtf8TempFile, path: &Utf8Path) -> Result<()> {
    if path.as_str().contains('\0') {
        return Err(Error::new(
            path,
            io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"),
        ));
    }
    let (_, temporary) = file.keep().map_err(|error| Error::new(path, error.error))?;
    let from: Vec<_> = temporary.as_str().encode_utf16().chain([0]).collect();
    let to: Vec<_> = path.as_str().encode_utf16().chain([0]).collect();
    // SAFETY: Both paths are NUL-terminated and remain live for this synchronous call.
    if unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        let _ = remove_file(&temporary);
        return Err(Error::new(path, error));
    }
    Ok(())
}

/// The junction library returns an absolute DOS path. Validate its components before
/// using the version as input to any cleanup or rollback operation.
pub fn release_target(link: &Utf8Path) -> Result<Utf8PathBuf> {
    validate_target(link, link)
}

fn validate_target(link: &Utf8Path, junction_path: &Utf8Path) -> Result<Utf8PathBuf> {
    let target = junction::get_target(junction_path).map_err(|source| Error::new(link, source))?;
    let invalid = || {
        Error::new(
            link,
            io::Error::new(io::ErrorKind::InvalidData, "invalid release junction"),
        )
    };
    let target = Utf8PathBuf::from_path_buf(target).map_err(|_| invalid())?;
    let root = link.parent().ok_or_else(invalid)?.join("releases");
    let relative = target.strip_prefix(&root).map_err(|_| invalid())?;
    if relative.components().count() == 0
        || !relative
            .components()
            .all(|part| matches!(part, camino::Utf8Component::Normal(_)))
    {
        return Err(invalid());
    }
    if !crate::symlink_metadata(&root)?.is_dir() {
        return Err(invalid());
    }
    let mut child = root;
    for component in relative.components() {
        child.push(component);
        let entry = crate::symlink_metadata(&child)?;
        if !entry.is_dir() || entry.is_symlink() {
            return Err(invalid());
        }
    }
    Ok(relative.to_owned())
}

pub fn activate_release(link: &Utf8Path, relative: &Utf8Path) -> Result<()> {
    let parent = link
        .parent()
        .ok_or_else(|| Error::new(link, io::Error::other("missing release directory")))?;
    if crate::path_entry_exists(link)? && release_target(link)? == relative {
        return Ok(());
    }
    let stage = Builder::new()
        .tempdir_in(parent)
        .map_err(|source| Error::new(link, source))?;
    let temporary = stage.path().join("current");
    let target = parent.join("releases").join(relative);
    junction::create(&target, &temporary).map_err(|source| Error::new(link, source))?;
    if validate_target(link, &temporary)? != relative {
        return Err(Error::new(
            link,
            io::Error::other("unexpected release target"),
        ));
    }
    crate::rename(&temporary, link)
}

// Both token queries return a SID pointer into their output buffer. Keep the
// aligned allocations stable when the wrapper moves.
type SidBuffer = [usize;
    (size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<usize>())];
type AclBuffer =
    [u32; (size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() + SECURITY_MAX_SID_SIZE as usize)
        .div_ceil(4)];

pub fn current_user_sid() -> io::Result<String> {
    sid_text(&Identity::current()?)
}

pub fn token_user_sid(token: &OwnedHandle) -> io::Result<String> {
    sid_text(&Identity::from_token(token)?)
}

fn sid_text(identity: &Identity) -> io::Result<String> {
    let mut pointer = null_mut();
    // SAFETY: The token owns a valid SID. On success Windows returns a
    // null-terminated SID string allocated with LocalAlloc.
    unsafe {
        if ConvertSidToStringSidW(identity.user(), &mut pointer) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut length = 0;
        while *pointer.add(length) != 0 {
            length += 1;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(pointer, length));
        LocalFree(pointer.cast());
        Ok(text)
    }
}

struct Identity {
    account: Box<SidBuffer>,
    owner: Box<SidBuffer>,
}

impl Identity {
    fn current() -> io::Result<Self> {
        let mut token = null_mut();
        // SAFETY: The pseudo-handle denotes this process and token receives an owned handle.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: OpenProcessToken succeeded and this is the only owner.
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        Self::from_token(&token)
    }

    fn from_token(token: &OwnedHandle) -> io::Result<Self> {
        let query = |kind| {
            let mut buffer = Box::new(SidBuffer::default());
            let mut length = 0;
            // SAFETY: Both query types fit the buffer, including the maximum-length SID.
            if unsafe {
                GetTokenInformation(
                    token.as_raw_handle(),
                    kind,
                    buffer.as_mut_ptr().cast(),
                    size_of::<SidBuffer>() as u32,
                    &mut length,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(buffer)
        };
        Ok(Self {
            account: query(TokenUser)?,
            owner: query(TokenOwner)?,
        })
    }

    fn user(&self) -> PSID {
        // SAFETY: account was filled by a successful TokenUser query.
        unsafe { (*self.account.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    fn default_owner(&self) -> PSID {
        // SAFETY: owner was filled by a successful TokenOwner query.
        unsafe { (*self.owner.as_ptr().cast::<TOKEN_OWNER>()).Owner }
    }

    fn private_acl(&self, flags: u32) -> io::Result<AclBuffer> {
        let mut storage = AclBuffer::default();
        let acl = storage.as_mut_ptr().cast();
        // SAFETY: DWORD-aligned storage fits the ACL and one maximum-length SID.
        unsafe {
            if InitializeAcl(acl, size_of_val(&storage) as u32, ACL_REVISION) == 0
                || AddAccessAllowedAceEx(acl, ACL_REVISION, flags, FILE_ALL_ACCESS, self.user())
                    == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(storage)
    }
}

fn create_private<T>(
    path: &Utf8Path,
    flags: u32,
    create: impl FnOnce(*const u16, *const SECURITY_ATTRIBUTES) -> io::Result<T>,
) -> io::Result<T> {
    if path.as_str().contains('\0') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"));
    }
    let name: Vec<_> = path.as_str().encode_utf16().chain([0]).collect();
    with_private_security(flags, |attributes| create(name.as_ptr(), attributes))
}

pub fn with_private_security<T>(
    flags: u32,
    create: impl FnOnce(&mut SECURITY_ATTRIBUTES) -> io::Result<T>,
) -> io::Result<T> {
    let identity = Identity::current()?;
    let acl = identity.private_acl(flags)?;
    let mut descriptor = SECURITY_DESCRIPTOR::default();
    let pointer = addr_of_mut!(descriptor).cast();
    // SAFETY: This absolute descriptor borrows the account SID and ACL. All three
    // allocations stay live until the creation call returns.
    unsafe {
        if InitializeSecurityDescriptor(pointer, SECURITY_DESCRIPTOR_REVISION) == 0
            || SetSecurityDescriptorOwner(pointer, identity.user(), 0) == 0
            || SetSecurityDescriptorDacl(pointer, 1, acl.as_ptr().cast(), 0) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    descriptor.Control |= SE_DACL_PROTECTED;
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: addr_of_mut!(descriptor).cast(),
        bInheritHandle: 0,
    };
    create(&mut attributes)
}

pub fn create_private_file(path: &Utf8Path) -> io::Result<File> {
    create_private(path, 0, |name, attributes| {
        // SAFETY: create_private provides the terminated path and live descriptor.
        let handle = unsafe {
            CreateFileW(
                name,
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateFileW returned an owned handle, transferred once.
        Ok(unsafe { File::from_raw_handle(handle) })
    })
}

pub fn ensure_private_dir(path: &Utf8Path) -> Result<()> {
    if !crate::path_entry_exists(path)? {
        if let Some(parent) = path.parent() {
            crate::create_dir_all(parent)?;
        }
        let result = create_private(
            path,
            CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE,
            |name, attributes| {
                // SAFETY: create_private provides the terminated path and live descriptor.
                if unsafe { CreateDirectoryW(name, attributes) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            },
        );
        if let Err(error) = result
            && error.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(Error::new(path, error));
        }
    }
    if !crate::symlink_metadata(path)?.is_dir() {
        return Err(Error::new(
            path,
            io::Error::from(io::ErrorKind::NotADirectory),
        ));
    }
    make_private(path)
}

#[expect(
    clippy::disallowed_methods,
    reason = "remove only the junction, never its contents"
)]
pub fn remove_release_pointer(link: &Utf8Path) -> Result<()> {
    if crate::path_entry_exists(link)? {
        // The release may have been removed during repair. Inspect the junction itself.
        junction::get_target(link).map_err(|source| Error::new(link, source))?;
        std::fs::remove_dir(link).map_err(|source| Error::new(link, source))?;
    }
    Ok(())
}

/// Copy an existing project file's DACL to its unpublished replacement before
/// writing any secrets. Protected ACLs must remain protected from inheritance.
pub(super) fn copy_access(path: &Utf8Path, replacement: &Utf8Path) -> Result<()> {
    let original = open_entry(path, READ_CONTROL)?;
    let staged = open_entry(replacement, READ_CONTROL | WRITE_DAC)?;
    let mut descriptor = null_mut();
    let mut acl = null_mut();
    // SAFETY: GetSecurityInfo returns a descriptor that owns the DACL. The descriptor
    // stays allocated until after the synchronous SetSecurityInfo call.
    let status = unsafe {
        let status = GetSecurityInfo(
            original.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        );
        if status != 0 {
            return Err(Error::new(
                path,
                io::Error::from_raw_os_error(status as i32),
            ));
        }
        let mut control = 0;
        let mut revision = 0;
        if GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) == 0 {
            let error = io::Error::last_os_error();
            LocalFree(descriptor);
            return Err(Error::new(path, error));
        }
        let protected = if control & SE_DACL_PROTECTED != 0 {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            UNPROTECTED_DACL_SECURITY_INFORMATION
        };
        let status = SetSecurityInfo(
            staged.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | protected,
            null_mut(),
            null_mut(),
            acl,
            null_mut(),
        );
        LocalFree(descriptor);
        status
    };
    if status != 0 {
        return Err(Error::new(
            replacement,
            io::Error::from_raw_os_error(status as i32),
        ));
    }
    Ok(())
}

/// Check a resolved path so a local junction cannot disguise a remote checkout.
pub fn on_local_drive(path: &Utf8Path) -> bool {
    let Some(Component::Prefix(prefix)) = path.as_std_path().components().next() else {
        return false;
    };
    let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = prefix.kind() else {
        return false;
    };
    let root = [drive as u16, b':' as u16, b'\\' as u16, 0];
    // SAFETY: root is a NUL-terminated UTF-16 drive root.
    let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
    matches!(kind, DRIVE_FIXED | DRIVE_REMOVABLE)
}
