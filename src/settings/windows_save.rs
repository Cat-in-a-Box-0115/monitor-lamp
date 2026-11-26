use std::fs::{self, File};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{LocalFree, GENERIC_WRITE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, GetSecurityInfo, SDDL_REVISION_1,
    SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    InitializeSecurityDescriptor, SetSecurityDescriptorControl, SetSecurityDescriptorDacl, ACL,
    DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR,
    SE_DACL_PROTECTED,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, DuplicateEncryptionInfoFile, GetFinalPathNameByHandleW, MoveFileExW, ReplaceFileW,
    CREATE_NEW, FILE_ATTRIBUTE_ENCRYPTED, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, VOLUME_NAME_DOS,
};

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
        let mut descriptor = Descriptor(null_mut());
        let mut dacl = null_mut();
        let error = unsafe {
            GetSecurityInfo(source.as_raw_handle(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION,
                null_mut(), null_mut(), &mut dacl, null_mut(), &mut descriptor.0)
        };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        let encrypted = metadata.file_attributes() & FILE_ATTRIBUTE_ENCRYPTED != 0;
        Ok(Self {
            existing: Some((descriptor, dacl)),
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
                let private = Descriptor::from_sddl(windows_sys::w!("D:P(A;;FA;;;OW)"))?;
                self.stage_file(path, private.0)?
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
        self.stage_file(path, security)
    }

    fn stage_file(&self, path: &Path, descriptor: PSECURITY_DESCRIPTOR) -> io::Result<File> {
        let attributes = if self.encrypted { FILE_ATTRIBUTE_ENCRYPTED } else { FILE_ATTRIBUTE_NORMAL };
        let security = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let wide = wide_path(path)?;
        if let Some(source) = &self.legacy_efs_path {
            let status = unsafe {
                DuplicateEncryptionInfoFile(source.as_ptr(), wide.as_ptr(), CREATE_NEW, FILE_ATTRIBUTE_NORMAL, &security)
            };
            if status != 0 {
                return Err(io::Error::from_raw_os_error(status as i32));
            }
            // EFS creates the stage with the source's keys and the supplied DACL before we write any bytes.
            let result = fs::OpenOptions::new().access_mode(GENERIC_WRITE | FILE_READ_ATTRIBUTES).share_mode(0).open(path);
            if result.is_err() {
                let _ = fs::remove_file(path);
            }
            return result;
        }
        let handle = unsafe {
            CreateFileW(wide.as_ptr(), GENERIC_WRITE | FILE_READ_ATTRIBUTES, 0, &security, CREATE_NEW, attributes, null_mut())
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_handle(handle) })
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
    use crate::settings::{save_to, tests::tmp, Settings};
    use std::io::Write;
    use windows_sys::Win32::Security::Authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW;
    use windows_sys::Win32::Storage::FileSystem::{
        FreeEncryptionCertificateHashList, QueryUsersOnEncryptedFile, ENCRYPTION_CERTIFICATE_HASH_LIST,
    };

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
        let dir = tmp("windows-migration-acl");
        let legacy = dir.join("legacy.json");
        let target = dir.join("Detent").join("settings.json");
        let protection = Destination::inspect(&legacy, &dir).unwrap();
        let descriptor = Descriptor::from_sddl(windows_sys::w!("D:P(D;;FR;;;AN)(A;;FA;;;OW)")).unwrap();
        let mut file = protection.stage_file(&legacy, descriptor.0).unwrap();
        let bytes = br#"{"token":"original"}"#;
        file.write_all(bytes).unwrap();
        drop(file);

        assert!(crate::settings::migrate_from(&legacy, &target).unwrap());
        assert_eq!(dacl(&target), dacl(&legacy));
        assert_eq!(fs::read(&target).unwrap(), bytes);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires a legacy JSON fixture encrypted for at least two EFS users"]
    fn migration_preserves_efs_readers() {
        fn reader_certificates(path: &Path) -> Vec<Vec<u8>> {
            struct CertificateList(*mut ENCRYPTION_CERTIFICATE_HASH_LIST);
            impl Drop for CertificateList {
                fn drop(&mut self) {
                    if !self.0.is_null() { unsafe { FreeEncryptionCertificateHashList(self.0) }; }
                }
            }
            let path = wide_path(path).unwrap();
            let mut readers = CertificateList(null_mut());
            let status = unsafe { QueryUsersOnEncryptedFile(path.as_ptr(), &mut readers.0) };
            assert_eq!(status, 0);
            assert!(!readers.0.is_null());
            let readers = unsafe { &*readers.0 };
            assert!(readers.nCert_Hash > 0 && !readers.pUsers.is_null());
            let entries = unsafe { std::slice::from_raw_parts(readers.pUsers, readers.nCert_Hash as usize) };
            let mut certificates: Vec<_> = entries.iter().map(|&entry| unsafe {
                let hash = &*(*entry).pHash;
                std::slice::from_raw_parts(hash.pbData, hash.cbData as usize).to_vec()
            }).collect();
            certificates.sort_unstable();
            certificates.dedup();
            certificates
        }

        let legacy = std::path::PathBuf::from(std::env::var_os("DETENT_EFS_TEST_SOURCE").unwrap());
        let readers = reader_certificates(&legacy);
        assert!(readers.len() >= 2);
        let dir = tmp("windows-migration-efs");
        let target = dir.join("settings.json");
        assert!(crate::settings::migrate_from(&legacy, &target).unwrap());
        assert_eq!(reader_certificates(&target), readers);
        assert!(fs::read(&target).unwrap() == fs::read(&legacy).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stages_bytes_under_the_original_restrictive_acl_and_preserves_it_on_replace() {
        let dir = tmp("windows-settings-acl");
        let path = dir.join("settings.json");
        let first = Destination::inspect(&path, &dir).unwrap();
        let descriptor = Descriptor::from_sddl(windows_sys::w!("D:P(D;;FR;;;AN)(A;;FA;;;OW)")).unwrap();
        let mut file = first.stage_file(&path, descriptor.0).unwrap();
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
