//! Handle-based checks for private Windows state. Never change the ACL of a reparse target.
#![expect(
    clippy::disallowed_types,
    reason = "PV filesystem boundary owns Windows handles"
)]

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{addr_of_mut, null_mut};

use camino::{Utf8Path, Utf8PathBuf};
use camino_tempfile::{Builder, NamedUtf8TempFile};
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{
    GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION, AddAccessAllowedAceEx,
    CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetTokenInformation,
    INHERITED_ACE, InitializeAcl, OBJECT_INHERIT_ACE, OWNER_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ALL_ACCESS, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    GetFileInformationByHandle, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    READ_CONTROL, WRITE_DAC,
};
use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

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

    let mut token = null_mut();
    // SAFETY: The pseudo-handle denotes this process and token receives an owned handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken succeeded and this is the only owner.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    // TOKEN_USER contains a pointer into its own variable-length, pointer-aligned buffer.
    let mut buffer = [0usize;
        (size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<usize>())];
    let mut length = 0;
    // SAFETY: The buffer is aligned for TOKEN_USER and is kept alive through the SID comparisons.
    let user = unsafe {
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &mut length,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid
    };
    let mut descriptor = null_mut();
    let mut owner = null_mut();
    let mut acl = null_mut();
    // SAFETY: Both output pointers refer into the descriptor allocated by GetSecurityInfo.
    let status = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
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

    let inheritance = if directory {
        CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE
    } else {
        0
    };
    let mut entry = null_mut();
    // SAFETY: The descriptor owns the SID, ACL and entries until LocalFree. Check the
    // ACE type before reading the larger ACCESS_ALLOWED_ACE and its inline SID.
    let (owned, private) = unsafe {
        let owned = !owner.is_null() && EqualSid(owner, user) != 0;
        let private = owned
            && !acl.is_null()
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
        LocalFree(descriptor);
        (owned, private)
    };
    if !repair || private {
        return Ok(Access { owned, private });
    }
    if !owned {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "PV state belongs to another account",
        ));
    }

    let mut storage = [0u32;
        (size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() + SECURITY_MAX_SID_SIZE as usize)
            .div_ceil(4)];
    let dacl = storage.as_mut_ptr().cast();
    // SAFETY: DWORD-aligned storage fits the ACL and one full-sized SID. The token buffer
    // and file remain live until Windows copies the protected DACL.
    let status = unsafe {
        if InitializeAcl(dacl, size_of_val(&storage) as u32, ACL_REVISION) == 0
            || AddAccessAllowedAceEx(dacl, ACL_REVISION, inheritance, FILE_ALL_ACCESS, user) == 0
        {
            return Err(io::Error::last_os_error());
        }
        SetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            dacl,
            null_mut(),
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(Access {
        owned,
        private: true,
    })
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
