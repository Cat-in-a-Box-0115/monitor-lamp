use std::fs::{self, File};
use std::io::{self, Write};
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use windows_sys::Win32::Foundation::{LocalFree, GENERIC_WRITE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, GetSecurityInfo, SDDL_REVISION_1,
    SetSecurityInfo, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    EqualSid, GetAclInformation, GetSecurityDescriptorControl, GetSecurityDescriptorDacl,
    GetSecurityDescriptorOwner, InitializeSecurityDescriptor, SetSecurityDescriptorControl,
    SetSecurityDescriptorDacl, AclSizeInformation, ACL, ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, DuplicateEncryptionInfoFile, FileDispositionInfo, FileRenameInfo,
    FreeEncryptionCertificateHashList, GetFinalPathNameByHandleW, MoveFileExW, QueryUsersOnEncryptedFile,
    ReOpenFile, ReplaceFileW, SetFileInformationByHandle, CREATE_NEW, DELETE, ENCRYPTION_CERTIFICATE_HASH_LIST,
    FILE_ATTRIBUTE_ENCRYPTED, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_RENAME_INFO,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, READ_CONTROL, VOLUME_NAME_DOS, WRITE_DAC,
};

const PRIVATE_DACL: windows_sys::core::PCWSTR = windows_sys::w!("D:P(A;;FA;;;OW)");

struct EfsStage {
    path: PathBuf,
    rename: Option<File>,
}

// Keep a failed stage for the next retry if Windows is still blocking deletion.
static PENDING_EFS_STAGE: Mutex<Option<EfsStage>> = Mutex::new(None);

impl EfsStage {
    fn read_guard(&self) -> io::Result<File> {
        fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(&self.path)
    }

    fn open_writer(&mut self, guard: File) -> io::Result<(File, &File)> {
        let (file, rename) = open_migration_handles(guard)?;
        // The read guard shares writes for the EFS query. Verify again once the
        // writer excludes other writes, before treating the stage as ours to delete.
        if !empty_encrypted_file(&file)? {
            return Err(io::Error::other("Invalid encrypted settings stage"));
        }
        Ok((file, self.rename.insert(rename)))
    }

    fn discard(&self, private_dacl: *const ACL) -> io::Result<()> {
        if let Some(rename) = &self.rename {
            return delete_by_handle(rename);
        }
        // Before acquiring the rename handle we have only the path returned by
        // EFS. Check the empty private file on the same handle used to delete it.
        let file = match fs::OpenOptions::new().access_mode(DELETE | READ_CONTROL | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(&self.path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        if !empty_encrypted_file(&file)? { return Ok(()); }
        let (descriptor, actual) = Descriptor::from_file(&file)?;
        if descriptor.has_protected_dacl(actual, private_dacl)? {
            delete_by_handle(&file)?;
        }
        Ok(())
    }
}

struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    fn from_sddl(sddl: windows_sys::core::PCWSTR) -> io::Result<Self> {
        let mut descriptor = Self(null_mut());
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl, SDDL_REVISION_1, &mut descriptor.0, null_mut(),
            )
        })?;
        Ok(descriptor)
    }

    fn read(path: &Path) -> io::Result<(Self, *mut ACL)> {
        let mut descriptor = Self(null_mut());
        let mut dacl = null_mut();
        let path = wide_path(path)?;
        let error = unsafe {
            GetNamedSecurityInfoW(path.as_ptr(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION,
                null_mut(), null_mut(), &mut dacl, null_mut(), &mut descriptor.0)
        };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        Ok((descriptor, dacl))
    }

    fn from_file(file: &File) -> io::Result<(Self, *mut ACL)> {
        let mut descriptor = Self(null_mut());
        let mut dacl = null_mut();
        status(unsafe {
            GetSecurityInfo(file.as_raw_handle(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION | OWNER_SECURITY_INFORMATION,
                null_mut(), null_mut(), &mut dacl, null_mut(), &mut descriptor.0)
        })?;
        Ok((descriptor, dacl))
    }

    fn dacl(&self) -> io::Result<*mut ACL> {
        let mut present = 0;
        let mut dacl = null_mut();
        let mut defaulted = 0;
        check(unsafe { GetSecurityDescriptorDacl(self.0, &mut present, &mut dacl, &mut defaulted) })?;
        Ok(dacl)
    }

    fn has_protected_dacl(&self, actual: *const ACL, expected: *const ACL) -> io::Result<bool> {
        let mut control = 0;
        let mut revision = 0;
        check(unsafe { GetSecurityDescriptorControl(self.0, &mut control, &mut revision) })?;
        Ok(control & SE_DACL_PROTECTED != 0 && !actual.is_null()
            && acl_entries(actual)? == acl_entries(expected)?)
    }

    fn owner(&self) -> io::Result<PSID> {
        let mut owner = null_mut();
        let mut defaulted = 0;
        check(unsafe { GetSecurityDescriptorOwner(self.0, &mut owner, &mut defaulted) })?;
        if owner.is_null() { return Err(io::Error::other("Settings security descriptor has no owner")); }
        Ok(owner)
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        if !self.0.is_null() { unsafe { LocalFree(self.0) }; }
    }
}

pub(super) struct Destination {
    existing: Option<(Descriptor, *mut ACL)>,
    encrypted: bool,
    legacy_efs_path: Option<Vec<u16>>,
}

impl Destination {
    pub(super) fn from_source(source: &File) -> io::Result<Self> {
        let metadata = source.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other("Legacy settings must be a regular file"));
        }
        let existing = Descriptor::from_file(source)?;
        if existing.1.is_null() {
            return Err(io::Error::other("Legacy settings have a null DACL"));
        }
        let encrypted = metadata.file_attributes() & FILE_ATTRIBUTE_ENCRYPTED != 0;
        Ok(Self {
            existing: Some(existing),
            encrypted,
            legacy_efs_path: encrypted.then(|| final_path(source)).transpose()?,
        })
    }

    pub(super) fn inspect(path: &Path, dir: &Path) -> io::Result<Self> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                let attributes = metadata.file_attributes();
                if !metadata.is_file() || attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    return Err(io::Error::other("Settings must be a regular file"));
                }
                Ok(Self { existing: Some(Descriptor::read(path)?), encrypted: attributes & FILE_ATTRIBUTE_ENCRYPTED != 0,
                    legacy_efs_path: None })
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self {
                existing: None, encrypted: fs::metadata(dir)?.file_attributes() & FILE_ATTRIBUTE_ENCRYPTED != 0,
                legacy_efs_path: None,
            }),
            Err(e) => Err(e),
        }
    }

    pub(super) fn stage(&self, path: &Path) -> io::Result<File> {
        if self.existing.is_some() {
            // A previous failed save may have kept a backup for this name.
            match fs::symlink_metadata(path.with_extension("bak")) {
                Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        let existing_dacl = self.existing.as_ref().map(|(_, acl)| *acl).filter(|acl| !acl.is_null());
        let file = match existing_dacl {
            Some(dacl) => self.stage_with_dacl(path, dacl)?,
            None => {
                // A protected DACL grants access to the file owner for a new settings file.
                let private = Descriptor::from_sddl(PRIVATE_DACL)?;
                self.stage_file(path, private.0, 0)?
            }
        };
        if self.encrypted {
            let encrypted = file.metadata().map(|m| m.file_attributes() & FILE_ATTRIBUTE_ENCRYPTED != 0);
            if !matches!(encrypted, Ok(true)) {
                drop(file);
                let _ = fs::remove_file(path);
                return Err(encrypted.err().unwrap_or_else(|| io::Error::other("Could not encrypt staged settings")));
            }
        }
        Ok(file)
    }

    fn stage_with_dacl(&self, path: &Path, dacl: *const ACL) -> io::Result<File> {
        const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
        let mut descriptor: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
        let security: PSECURITY_DESCRIPTOR = (&mut descriptor as *mut SECURITY_DESCRIPTOR).cast();
        // Keep the destination's access rules and prevent broader directory
        // permissions from being inherited while the staged file is in use.
        unsafe {
            check(InitializeSecurityDescriptor(security, SECURITY_DESCRIPTOR_REVISION))?;
            check(SetSecurityDescriptorDacl(security, 1, dacl, 0))?;
            check(SetSecurityDescriptorControl(security, SE_DACL_PROTECTED, SE_DACL_PROTECTED))?;
        }
        self.stage_file(path, security, 0)
    }

    fn stage_file(&self, path: &Path, descriptor: PSECURITY_DESCRIPTOR, extra_access: u32) -> io::Result<File> {
        let attributes = if self.encrypted { FILE_ATTRIBUTE_ENCRYPTED } else { FILE_ATTRIBUTE_NORMAL };
        let security = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let wide = wide_path(path)?;
        let handle = unsafe {
            CreateFileW(wide.as_ptr(), GENERIC_WRITE | FILE_READ_ATTRIBUTES | extra_access,
                0, &security, CREATE_NEW, attributes, null_mut())
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    pub(super) fn migrate(&self, dir: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let (legacy, legacy_dacl) = self.existing.as_ref()
            .ok_or_else(|| io::Error::other("Missing legacy settings security descriptor"))?;
        let legacy_dacl = *legacy_dacl;
        let Some(source) = &self.legacy_efs_path else {
            return self.migrate_plain(dir, path, bytes, legacy, legacy_dacl);
        };
        let expected_readers = reader_certificates(source)?;
        let private = Descriptor::from_sddl(PRIVATE_DACL)?;
        let private_dacl = private.dacl()?;
        let security = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: private.0,
            bInheritHandle: 0,
        };
        let mut pending = PENDING_EFS_STAGE.lock().map_err(|_| io::Error::other("EFS staging lock is poisoned"))?;
        if let Some(previous) = pending.as_ref() {
            previous.discard(private_dacl)?;
            *pending = None;
        }
        let stage = pending.insert(loop {
            let stage = super::next_stage_path(dir);
            let wide = wide_path(&stage)?;
            let created = status(unsafe {
                DuplicateEncryptionInfoFile(source.as_ptr(), wide.as_ptr(), CREATE_NEW, FILE_ATTRIBUTE_NORMAL, &security)
            });
            match created {
                Ok(()) => break EfsStage { path: stage, rename: None },
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        });

        let result = (|| {
            // The path-based EFS query needs a readable file. Keep the read guard
            // open without delete sharing until the writer pins the same object.
            let guard = stage.read_guard()?;
            if !empty_encrypted_file(&guard)? {
                return Err(io::Error::other("Invalid encrypted settings stage"));
            }
            verify_security(&guard, private_dacl, None)?;
            if reader_certificates(&final_path(&guard)?)? != expected_readers {
                return Err(io::Error::other("Staged settings have different EFS readers"));
            }
            let (mut file, rename) = stage.open_writer(guard)?;
            // Acquire the write and rename rights while the stage is private. The
            // legacy DACL may allow the importing user to read but forbid writes.
            set_dacl(&file, legacy_dacl)?;
            verify_security(&file, legacy_dacl, Some(legacy))?;
            file.write_all(bytes)?;
            file.sync_all()?;
            // Keep writer exclusion in effect until the rename completes.
            publish_by_handle(rename, path)
        })();
        if result.is_ok() || stage.discard(private_dacl).is_ok() {
            *pending = None;
        }
        result
    }

    fn migrate_plain(&self, dir: &Path, path: &Path, bytes: &[u8], legacy: &Descriptor, dacl: *const ACL) -> io::Result<()> {
        let private = Descriptor::from_sddl(PRIVATE_DACL)?;
        let mut file = loop {
            let temp = super::next_stage_path(dir);
            match self.stage_file(&temp, private.0, READ_CONTROL | WRITE_DAC | DELETE) {
                Ok(file) => break file,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        // Keep the write and delete rights from the private stage through publication.
        let result = (|| {
            if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_ENCRYPTED != 0 {
                return Err(io::Error::other("Staged plain settings inherited EFS encryption"));
            }
            set_dacl(&file, dacl)?;
            verify_security(&file, dacl, Some(legacy))?;
            file.write_all(bytes)?;
            file.sync_all()?;
            publish_by_handle(&file, path)
        })();
        if result.is_err() {
            let _ = delete_by_handle(&file);
        }
        result
    }

    pub(super) fn replace(&self, staged: &Path, path: &Path) -> io::Result<()> {
        if self.existing.is_none() {
            return publish_new(staged, path);
        }
        let target = wide_path(path)?;
        let replacement = wide_path(staged)?;

        // Even with flags set strictly, ReplaceFileW has partial failure modes.
        // A backup keeps the original available if Windows cannot move the replacement.
        let backup = staged.with_extension("bak");
        let backup_name = wide_path(&backup)?;
        let result = check(unsafe {
            ReplaceFileW(target.as_ptr(), replacement.as_ptr(), backup_name.as_ptr(), 0, null(), null())
        });
        if result.is_ok() {
            let _ = fs::remove_file(&backup);
        } else if fs::symlink_metadata(&backup).is_ok() {
            if let Err(restore) = check(unsafe { MoveFileExW(backup_name.as_ptr(), target.as_ptr(), 0) }) {
                return Err(io::Error::other(format!("{}; original settings are at {} ({restore})",
                    result.unwrap_err(), backup.display())));
            }
        }
        result
    }
}

fn empty_encrypted_file(file: &File) -> io::Result<bool> {
    let metadata = file.metadata()?;
    Ok(metadata.is_file() && metadata.len() == 0
        && metadata.file_attributes() & (FILE_ATTRIBUTE_ENCRYPTED | FILE_ATTRIBUTE_REPARSE_POINT) == FILE_ATTRIBUTE_ENCRYPTED)
}

fn delete_by_handle(file: &File) -> io::Result<()> {
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    check(unsafe {
        SetFileInformationByHandle(file.as_raw_handle(), FileDispositionInfo,
            (&disposition as *const FILE_DISPOSITION_INFO).cast(), size_of::<FILE_DISPOSITION_INFO>() as u32)
    })
}

fn acl_entries(dacl: *const ACL) -> io::Result<Vec<u8>> {
    if dacl.is_null() {
        return Err(io::Error::other("Staged settings need a DACL"));
    }
    let mut info: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
    check(unsafe {
        GetAclInformation(dacl, (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32, AclSizeInformation)
    })?;
    let header = size_of::<ACL>();
    let used = info.AclBytesInUse as usize;
    if used < header || used > unsafe { (*dacl).AclSize as usize } {
        return Err(io::Error::other("Invalid settings DACL size"));
    }
    // The ACL header can describe spare capacity. Compare the actual ACEs in order.
    Ok(unsafe { std::slice::from_raw_parts(dacl.cast::<u8>().add(header), used - header) }.to_vec())
}

fn verify_security(file: &File, expected: *const ACL, legacy: Option<&Descriptor>) -> io::Result<()> {
    let (descriptor, actual) = Descriptor::from_file(file)?;
    if !descriptor.has_protected_dacl(actual, expected)? {
        return Err(io::Error::other("Staged settings have different access rules"));
    }
    if let Some(legacy) = legacy {
        // Even identical ACEs can grant different rights when the owner changes.
        if unsafe { EqualSid(descriptor.owner()?, legacy.owner()?) } == 0 {
            return Err(io::Error::other("Staged settings have a different owner from the legacy file"));
        }
    }
    Ok(())
}

fn set_dacl(file: &File, dacl: *const ACL) -> io::Result<()> {
    status(unsafe {
        SetSecurityInfo(file.as_raw_handle(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(), null_mut(), dacl, null())
    })
}

fn open_migration_handles(guard: File) -> io::Result<(File, File)> {
    let handle = unsafe {
        ReOpenFile(guard.as_raw_handle(), GENERIC_WRITE | FILE_READ_ATTRIBUTES | READ_CONTROL | WRITE_DAC,
            FILE_SHARE_READ | FILE_SHARE_DELETE, 0)
    };
    if handle == INVALID_HANDLE_VALUE { return Err(io::Error::last_os_error()); }
    let writer = unsafe { File::from_raw_handle(handle) };
    // The read guard blocks DELETE. Release it only after obtaining the pinned
    // writer, then acquire DELETE on that same object for rename and cleanup.
    drop(guard);
    let handle = unsafe { ReOpenFile(writer.as_raw_handle(), DELETE, FILE_SHARE_READ | FILE_SHARE_WRITE, 0) };
    if handle == INVALID_HANDLE_VALUE { return Err(io::Error::last_os_error()); }
    Ok((writer, unsafe { File::from_raw_handle(handle) }))
}

fn publish_by_handle(file: &File, path: &Path) -> io::Result<()> {
    let name = wide_path(path)?;
    let name_bytes = name.len() * size_of::<u16>();
    let size = size_of::<FILE_RENAME_INFO>().max(offset_of!(FILE_RENAME_INFO, FileName) + name_bytes);
    let size_u32 = u32::try_from(size).map_err(|_| io::Error::other("Settings path too long"))?;
    // FILE_RENAME_INFO contains a variable-length inline name. Allocate aligned
    // storage and leave ReplaceIfExists and RootDirectory zeroed.
    let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
    let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    check(unsafe {
        (*info).FileNameLength = (name_bytes - size_of::<u16>()) as u32;
        let buffer = std::ptr::addr_of_mut!((*info).FileName).cast::<u16>();
        std::ptr::copy_nonoverlapping(name.as_ptr(), buffer, name.len());
        SetFileInformationByHandle(file.as_raw_handle(), FileRenameInfo, info.cast(), size_u32)
    })
}

fn reader_certificates(path: &[u16]) -> io::Result<Vec<Vec<u8>>> {
    struct CertificateList(*mut ENCRYPTION_CERTIFICATE_HASH_LIST);
    impl Drop for CertificateList {
        fn drop(&mut self) {
            if !self.0.is_null() { unsafe { FreeEncryptionCertificateHashList(self.0) }; }
        }
    }
    let mut list = CertificateList(null_mut());
    status(unsafe { QueryUsersOnEncryptedFile(path.as_ptr(), &mut list.0) })?;
    let invalid = || io::Error::other("Invalid EFS reader certificate list");
    let readers = unsafe { list.0.as_ref() }.ok_or_else(invalid)?;
    if readers.nCert_Hash == 0 || readers.pUsers.is_null() { return Err(invalid()); }
    let entries = unsafe { std::slice::from_raw_parts(readers.pUsers, readers.nCert_Hash as usize) };
    let mut certificates = Vec::with_capacity(entries.len());
    for &entry in entries {
        let reader = unsafe { entry.as_ref() }.ok_or_else(invalid)?;
        let hash = unsafe { reader.pHash.as_ref() }.ok_or_else(invalid)?;
        if hash.cbData == 0 || hash.pbData.is_null() { return Err(invalid()); }
        certificates.push(unsafe { std::slice::from_raw_parts(hash.pbData, hash.cbData as usize) }.to_vec());
    }
    certificates.sort_unstable();
    certificates.dedup();
    Ok(certificates)
}

pub(super) fn open_source(path: &Path) -> io::Result<File> {
    // Keep the bytes and protection metadata tied to the same stable file.
    fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(path)
}

fn final_path(file: &File) -> io::Result<Vec<u16>> {
    // Resolve the path from the still-open source, including any directory junctions.
    let mut path = vec![0; 260];
    loop {
        let length = unsafe {
            GetFinalPathNameByHandleW(file.as_raw_handle(), path.as_mut_ptr(), path.len() as u32,
                FILE_NAME_NORMALIZED | VOLUME_NAME_DOS)
        } as usize;
        if length == 0 { return Err(io::Error::last_os_error()); }
        if length < path.len() {
            path.truncate(length + 1);
            return Ok(path);
        }
        path.resize(length + 1, 0);
    }
}

pub(super) fn publish_new(staged: &Path, path: &Path) -> io::Result<()> {
    let staged = wide_path(staged)?;
    let path = wide_path(path)?;
    check(unsafe { MoveFileExW(staged.as_ptr(), path.as_ptr(), 0) })
}

fn check(result: i32) -> io::Result<()> {
    if result == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn status(error: u32) -> io::Result<()> {
    if error == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(error as i32)) }
}

fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    let mut absolute = std::path::absolute(path)?;
    if absolute.as_os_str().encode_wide().count() >= 248 {
        let parent = absolute.parent().ok_or_else(|| io::Error::other("Settings path has no directory"))?;
        let file = absolute.file_name().ok_or_else(|| io::Error::other("Settings path has no file name"))?;
        absolute = fs::canonicalize(parent)?.join(file);
    }
    let mut path: Vec<u16> = absolute.as_os_str().encode_wide().collect();
    if path.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Settings path contains a NUL"));
    }
    path.push(0);
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{next_stage_path, save_to, tests::tmp, Settings};
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    use windows_sys::Win32::Security::Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW;
    use windows_sys::Win32::Storage::FileSystem::{DecryptFileW, EncryptFileW};

    fn plain_tmp(name: &str) -> PathBuf {
        let dir = tmp(name);
        // Clear inherited encryption on the empty fixture directory before creating files.
        if fs::metadata(&dir).unwrap().file_attributes() & FILE_ATTRIBUTE_ENCRYPTED != 0 {
            let path = wide_path(&dir).unwrap();
            check(unsafe { DecryptFileW(path.as_ptr(), 0) }).unwrap();
        }
        dir
    }

    fn dacl(path: &Path) -> Vec<u16> {
        let (descriptor, _) = Descriptor::read(path).unwrap();
        let mut sddl = null_mut();
        let mut size = 0;
        check(unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor.0, SDDL_REVISION_1, DACL_SECURITY_INFORMATION, &mut sddl, &mut size,
            )
        }).unwrap();
        let text = unsafe { std::slice::from_raw_parts(sddl, size as usize).to_vec() };
        unsafe { LocalFree(sddl.cast()) };
        text
    }

    #[test]
    fn migration_keeps_the_legacy_files_restrictive_dacl() {
        let dir = plain_tmp("windows-migration-acl");
        let legacy = dir.join("legacy.json");
        let target = dir.join("Detent").join("settings.json");
        let protection = Destination::inspect(&legacy, &dir).unwrap();
        let descriptor = Descriptor::from_sddl(windows_sys::w!("D:P(D;;FR;;;AN)(A;;FA;;;OW)")).unwrap();
        let mut file = protection.stage_file(&legacy, descriptor.0, 0).unwrap();
        assert_eq!(file.metadata().unwrap().file_attributes() & FILE_ATTRIBUTE_ENCRYPTED, 0);
        let bytes = br#"{"token":"original"}"#;
        file.write_all(bytes).unwrap();
        drop(file);

        assert!(crate::settings::migrate_from(&legacy, &target).unwrap());
        assert_eq!(dacl(&target), dacl(&legacy));
        let (source_security, source_dacl) = Descriptor::from_file(&File::open(&legacy).unwrap()).unwrap();
        verify_security(&File::open(&target).unwrap(), source_dacl, Some(&source_security)).unwrap();
        assert_eq!(fs::read(&target).unwrap(), bytes);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires a readable, unencrypted legacy JSON fixture owned by another Windows account"]
    fn migration_rejects_an_unencrypted_legacy_file_with_a_different_owner() {
        let legacy = PathBuf::from(std::env::var_os("DETENT_PLAIN_TEST_SOURCE").unwrap());
        let source = open_source(&legacy).unwrap();
        assert_eq!(source.metadata().unwrap().file_attributes() & FILE_ATTRIBUTE_ENCRYPTED, 0);
        let (source_security, source_dacl) = Descriptor::from_file(&source).unwrap();
        assert!(!source_dacl.is_null());
        let bytes = fs::read(&legacy).unwrap();

        let dir = plain_tmp("windows-migration-owner");
        let probe = dir.join("probe");
        drop(File::create(&probe).unwrap());
        assert_eq!(fs::metadata(&probe).unwrap().file_attributes() & FILE_ATTRIBUTE_ENCRYPTED, 0);
        let (probe_security, _) = Descriptor::from_file(&File::open(&probe).unwrap()).unwrap();
        assert_eq!(unsafe { EqualSid(probe_security.owner().unwrap(), source_security.owner().unwrap()) }, 0);
        fs::remove_file(probe).unwrap();
        drop(source);

        let target = dir.join("settings.json");
        let error = crate::settings::migrate_from(&legacy, &target).unwrap_err();
        assert!(error.to_string().contains("different owner"));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        assert_eq!(fs::read(&legacy).unwrap(), bytes);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires an EFS-enabled NTFS temp directory"]
    fn migration_rejects_an_encrypted_stage_for_a_plain_source() {
        let dir = plain_tmp("windows-migration-inherited-efs");
        let legacy = dir.join("legacy.json");
        let target_dir = dir.join("Detent");
        fs::create_dir(&target_dir).unwrap();
        let wide = wide_path(&target_dir).unwrap();
        check(unsafe { EncryptFileW(wide.as_ptr()) }).unwrap();
        assert_ne!(fs::metadata(&target_dir).unwrap().file_attributes() & FILE_ATTRIBUTE_ENCRYPTED, 0);

        let protection = Destination::inspect(&legacy, &dir).unwrap();
        let descriptor = Descriptor::from_sddl(windows_sys::w!("D:P(A;;FA;;;OW)(A;;FR;;;BU)")).unwrap();
        let mut file = protection.stage_file(&legacy, descriptor.0, 0).unwrap();
        assert_eq!(file.metadata().unwrap().file_attributes() & FILE_ATTRIBUTE_ENCRYPTED, 0);
        file.write_all(b"{}").unwrap();
        drop(file);

        let target = target_dir.join("settings.json");
        let error = crate::settings::migrate_from(&legacy, &target).unwrap_err();
        assert!(error.to_string().contains("inherited EFS encryption"), "{error}");
        assert_eq!(fs::read_dir(&target_dir).unwrap().count(), 0);
        assert_eq!(fs::read(&legacy).unwrap(), b"{}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn migration_rejects_an_unencrypted_legacy_file_with_a_null_dacl() {
        let dir = plain_tmp("windows-migration-null-dacl");
        let legacy = dir.join("legacy.json");
        let target_dir = dir.join("Detent");
        let target = target_dir.join("settings.json");
        let protection = Destination::inspect(&legacy, &dir).unwrap();
        let mut file = protection.stage_with_dacl(&legacy, null()).unwrap();
        let bytes = b"{}";
        file.write_all(bytes).unwrap();
        assert_eq!(file.metadata().unwrap().file_attributes() & FILE_ATTRIBUTE_ENCRYPTED, 0);
        drop(file);
        assert!(Descriptor::read(&legacy).unwrap().1.is_null());

        let error = crate::settings::migrate_from(&legacy, &target).unwrap_err();
        assert!(error.to_string().contains("null DACL"));
        assert!(!target_dir.exists());
        assert!(Descriptor::read(&legacy).unwrap().1.is_null());
        assert_eq!(fs::read(&legacy).unwrap(), bytes);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn migration_handles_can_write_and_publish_under_a_read_only_dacl() {
        let dir = tmp("windows-migration-read-only");
        let stage = dir.join("stage.tmp");
        let target = dir.join("settings.json");
        let protection = Destination::inspect(&stage, &dir).unwrap();
        drop(protection.stage(&stage).unwrap());
        let guard = fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&stage).unwrap();
        let (mut file, rename) = open_migration_handles(guard).unwrap();

        let read_only = Descriptor::from_sddl(windows_sys::w!("D:P(A;;FRSD;;;OW)")).unwrap();
        let acl = read_only.dacl().unwrap();
        set_dacl(&file, acl).unwrap();
        verify_security(&file, acl, None).unwrap();
        file.write_all(b"{}").unwrap();
        file.sync_all().unwrap();
        publish_by_handle(&rename, &target).unwrap();
        drop(file);
        drop(rename);

        let published = File::open(&target).unwrap();
        verify_security(&published, acl, None).unwrap();
        drop(published);
        assert_eq!(fs::read(&target).unwrap(), b"{}");
        assert_eq!(fs::OpenOptions::new().write(true).open(&target).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert!(!stage.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires an EFS-enabled NTFS temp directory"]
    fn migration_rejects_a_stage_written_after_the_read_guard_check() {
        let dir = tmp("windows-efs-stage-write");
        let private = Descriptor::from_sddl(PRIVATE_DACL).unwrap();
        let encrypted = Destination { existing: None, encrypted: true, legacy_efs_path: None };
        let mut stage = EfsStage { path: next_stage_path(&dir), rename: None };
        drop(encrypted.stage(&stage.path).unwrap());
        let guard = stage.read_guard().unwrap();
        assert!(empty_encrypted_file(&guard).unwrap());
        {
            let mut other = fs::OpenOptions::new().write(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).open(&stage.path).unwrap();
            other.write_all(b"sentinel").unwrap();
        }

        assert!(stage.open_writer(guard).unwrap_err().to_string().contains("Invalid encrypted settings stage"));
        stage.discard(private.dacl().unwrap()).unwrap();
        assert_eq!(fs::read(&stage.path).unwrap(), b"sentinel");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires an EFS-enabled NTFS temp directory"]
    fn discards_efs_stage_even_when_the_read_guard_cannot_open() {
        let dir = tmp("windows-efs-stage-cleanup");
        let private = Descriptor::from_sddl(PRIVATE_DACL).unwrap();
        let acl = private.dacl().unwrap();
        let encrypted = Destination { existing: None, encrypted: true, legacy_efs_path: None };

        for share in [FILE_SHARE_DELETE, 0] {
            let stage = EfsStage { path: next_stage_path(&dir), rename: None };
            drop(encrypted.stage(&stage.path).unwrap());
            let blocker = fs::OpenOptions::new().read(true).share_mode(share).open(&stage.path).unwrap();
            assert_eq!(stage.read_guard().unwrap_err().raw_os_error(), Some(ERROR_SHARING_VIOLATION as i32));
            assert_eq!(stage.discard(acl).is_ok(), share == FILE_SHARE_DELETE);
            drop(blocker);
            stage.discard(acl).unwrap();
            assert!(!stage.path.exists());
        }

        let stage = EfsStage { path: next_stage_path(&dir), rename: None };
        drop(encrypted.stage(&stage.path).unwrap());
        let mut file = fs::OpenOptions::new().write(true).share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
            .open(&stage.path).unwrap();
        assert_eq!(stage.discard(acl).unwrap_err().raw_os_error(), Some(ERROR_SHARING_VIOLATION as i32));
        file.write_all(b"sentinel").unwrap();
        drop(file);
        stage.discard(acl).unwrap();
        assert_eq!(fs::read(&stage.path).unwrap(), b"sentinel");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires a legacy JSON fixture encrypted for at least two EFS users"]
    fn migration_preserves_efs_readers() {
        let legacy = std::path::PathBuf::from(std::env::var_os("DETENT_EFS_TEST_SOURCE").unwrap());
        let readers = reader_certificates(&wide_path(&legacy).unwrap()).unwrap();
        assert!(readers.len() >= 2);
        // An explicit destination lets a second Windows account decrypt the same fixture.
        let (target, cleanup) = if let Some(path) = std::env::var_os("DETENT_EFS_TEST_DEST") {
            let path = std::path::PathBuf::from(path);
            assert!(path.is_absolute() && path.parent().is_some_and(Path::is_dir),
                "Use an absolute path in an existing disposable directory accessible to both accounts");
            (path, None)
        } else {
            let dir = tmp("windows-migration-efs");
            (dir.join("settings.json"), Some(dir))
        };
        let null_dacl = std::env::var_os("DETENT_EFS_TEST_NULL_DACL").is_some();
        if null_dacl {
            let (_, acl) = Descriptor::read(&legacy).unwrap();
            assert!(acl.is_null(), "Use a legacy EFS fixture with a null DACL");
        }
        let migration = crate::settings::migrate_from(&legacy, &target);
        if null_dacl {
            assert!(migration.unwrap_err().to_string().contains("null DACL"));
            assert!(!target.exists());
            assert_eq!(reader_certificates(&wide_path(&legacy).unwrap()).unwrap(), readers);
        } else if std::env::var_os("DETENT_EFS_TEST_OWNER_MISMATCH").is_some() {
            assert!(migration.unwrap_err().to_string().contains("different owner"));
            assert!(!target.exists());
        } else {
            assert!(migration.unwrap());
            assert_eq!(reader_certificates(&wide_path(&target).unwrap()).unwrap(), readers);
            assert!(fs::read(&target).unwrap() == fs::read(&legacy).unwrap());
            if cleanup.is_none() {
                eprintln!("Retained the migrated EFS fixture at {} for the second account", target.display());
            }
        }
        if let Some(dir) = cleanup {
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn stages_bytes_under_the_original_restrictive_acl_and_preserves_it_on_replace() {
        let dir = tmp("windows-settings-acl");
        let path = dir.join("settings.json");
        let first = Destination::inspect(&path, &dir).unwrap();
        let descriptor = Descriptor::from_sddl(windows_sys::w!("D:P(D;;FR;;;AN)(A;;FA;;;OW)")).unwrap();
        let mut file = first.stage_file(&path, descriptor.0, 0).unwrap();
        file.write_all(b"{}").unwrap();
        drop(file);
        let original_dacl = dacl(&path);

        let stage = dir.join("test.tmp");
        drop(Destination::inspect(&path, &dir).unwrap().stage(&stage).unwrap());
        assert_eq!(dacl(&stage), original_dacl);
        fs::remove_file(stage).unwrap();

        let changed = Settings { token: "test-token".into(), ..Settings::default() };
        save_to(&path, &changed).unwrap();
        assert_eq!(dacl(&path), original_dacl);
        assert_eq!(crate::settings::read_existing(&path).unwrap().token, changed.token);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }
}
