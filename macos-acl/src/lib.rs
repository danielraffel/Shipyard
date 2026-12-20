#![cfg(target_os = "macos")]

use std::ffi::CString;
use std::io;
use std::os::fd::AsRawFd;
use std::os::raw::{c_char, c_int, c_uint, c_void};
use std::path::Path;

type Acl = *mut c_void;
type AclEntry = *mut c_void;

const ACL_TYPE_EXTENDED: c_uint = 0x0000_0100;
const ACL_FIRST_ENTRY: c_int = 0;

unsafe extern "C" {
    fn acl_get_link_np(path: *const c_char, acl_type: c_uint) -> Acl;
    fn acl_get_fd_np(fd: c_int, acl_type: c_uint) -> Acl;
    fn acl_get_entry(acl: Acl, entry_id: c_int, entry: *mut AclEntry) -> c_int;
    fn acl_free(obj: *mut c_void) -> c_int;
}

/// Returns whether `path` has at least one entry in its extended macOS ACL.
pub fn has_extended_acl(path: &Path) -> io::Result<bool> {
    if let Ok(file) = std::fs::File::open(path) {
        let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) };
        if acl.is_null() {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::NotFound {
                Ok(false)
            } else {
                Err(error)
            };
        }
        return check_entry_and_free(acl, |acl, entry| unsafe {
            acl_get_entry(acl, ACL_FIRST_ENTRY, entry)
        });
    }
    std::fs::symlink_metadata(path)?;
    let c_path = CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let acl = unsafe { acl_get_link_np(c_path.as_ptr(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        // A concurrent removal can make acl_get_link_np report ENOENT. A
        // pathname lookup cannot establish whether the original object was
        // restored, so absence is ambiguous and must fail closed.
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::NotFound {
            return acl_not_found_result(path);
        }
        return Err(error);
    }
    check_entry_and_free(acl, |acl, entry| unsafe {
        acl_get_entry(acl, ACL_FIRST_ENTRY, entry)
    })
}

fn acl_not_found_result(_path: &Path) -> io::Result<bool> {
    Err(io::Error::new(
        io::ErrorKind::Other,
        "ACL lookup could not establish object continuity",
    ))
}

fn check_entry_and_free(
    acl: Acl,
    get_entry: impl FnOnce(Acl, *mut AclEntry) -> c_int,
) -> io::Result<bool> {
    let mut entry = std::ptr::null_mut::<c_void>();
    let result = get_entry(acl, &mut entry);
    // Capture errno before acl_free can overwrite it. On macOS, a nonzero
    // acl_get_entry result is an error; absence of an ACL is handled above.
    let entry_error = (result != 0).then(io::Error::last_os_error);
    let free_result = unsafe { acl_free(acl.cast()) };
    if let Some(error) = entry_error {
        return Err(error);
    }
    if free_result != 0 {
        return Err(io::Error::last_os_error());
    }
    if entry.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ACL entry is null",
        ));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::{Acl, acl_not_found_result, check_entry_and_free, has_extended_acl};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn entry_lookup_error_is_not_an_empty_acl() {
        unsafe extern "C" {
            fn acl_init(count: i32) -> Acl;
        }
        let acl = unsafe { acl_init(1) };
        assert!(!acl.is_null());
        let result = check_entry_and_free(acl, |_, _| -1);
        assert!(result.is_err(), "entry lookup errors must refuse the path");
    }

    #[test]
    fn plain_file_has_no_acl_and_an_unreadable_lookup_is_an_error() {
        let root = fresh_private_tempdir();
        let file = root.join("plain");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(has_extended_acl(&file).unwrap(), false);
        assert!(has_extended_acl(&root.join("missing")).is_err());

        let locked = root.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        let inside = locked.join("inside");
        std::fs::write(&inside, b"x").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = has_extended_acl(&inside);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        // Root can search a mode-000 directory, so the lookup succeeds there.
        if unsafe { geteuid() } != 0 {
            assert!(
                result.is_err(),
                "a lookup that could not search the directory must not read as no ACL"
            );
        }
    }

    #[test]
    fn replacement_during_acl_lookup_is_not_reported_as_acl_free() {
        let root = fresh_private_tempdir();
        let path = root.join("target");
        std::fs::write(&path, b"original").unwrap();
        let original = root.join("original");
        let replacement = root.join("replacement");
        std::fs::write(&replacement, b"replacement").unwrap();
        std::fs::rename(&path, &original).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&original, &path).unwrap();
        assert!(acl_not_found_result(&path).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn extended_acl_is_detected_and_removed() {
        use std::process::Command;

        let root = fresh_private_tempdir();
        let file = root.join("acl");
        std::fs::write(&file, b"x").unwrap();
        assert!(
            Command::new("/bin/chmod")
                .args(["+a", "everyone allow read"])
                .arg(&file)
                .status()
                .unwrap()
                .success()
        );
        assert!(has_extended_acl(&file).unwrap());
        assert!(
            Command::new("/bin/chmod")
                .args(["-N"])
                .arg(&file)
                .status()
                .unwrap()
                .success()
        );
        assert!(!has_extended_acl(&file).unwrap());
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn fresh_private_tempdir() -> std::path::PathBuf {
        use std::os::unix::fs::DirBuilderExt;
        use std::time::{SystemTime, UNIX_EPOCH};

        let base = std::env::temp_dir();
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before epoch")
            .as_nanos();
        for attempt in 0..128 {
            let candidate = base.join(format!(
                "shipyard-macos-acl-{}-{nonce}-{attempt}",
                std::process::id()
            ));
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(&candidate) {
                Ok(()) => return candidate,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create private temporary directory: {error}"),
            }
        }
        panic!("could not allocate a unique private temporary directory")
    }

    unsafe extern "C" {
        fn geteuid() -> u32;
    }
}
