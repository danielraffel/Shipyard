#![cfg(target_os = "macos")]

use std::ffi::CString;
use std::io;
use std::os::raw::{c_char, c_int, c_uint, c_void};
use std::path::Path;

type Acl = *mut c_void;
type AclEntry = *mut c_void;

const ACL_TYPE_EXTENDED: c_uint = 0x0000_0100;
const ACL_FIRST_ENTRY: c_int = 0;

unsafe extern "C" {
    fn acl_get_link_np(path: *const c_char, acl_type: c_uint) -> Acl;
    fn acl_get_entry(acl: Acl, entry_id: c_int, entry: *mut AclEntry) -> c_int;
    fn acl_free(obj: *mut c_void) -> c_int;
}

/// Returns whether `path` has at least one entry in its extended macOS ACL.
pub fn has_extended_acl(path: &Path) -> io::Result<bool> {
    let path = CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let acl = unsafe { acl_get_link_np(path.as_ptr(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        // NULL with ENOENT means the path has no extended ACL. Any other error
        // (permission, I/O) is unknown, and the caller refuses unknown paths.
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::NotFound {
            Ok(false)
        } else {
            Err(error)
        };
    }
    let mut entry = std::ptr::null_mut::<c_void>();
    let has_entry = unsafe { acl_get_entry(acl, ACL_FIRST_ENTRY, &mut entry) == 0 };
    let free_result = unsafe { acl_free(acl.cast()) };
    if free_result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(has_entry && !entry.is_null())
}

#[cfg(test)]
mod tests {
    use super::has_extended_acl;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn plain_file_has_no_acl_and_an_unreadable_lookup_is_an_error() {
        let root = std::env::temp_dir().join(format!("macos-acl-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("plain");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(has_extended_acl(&file).unwrap(), false);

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

    unsafe extern "C" {
        fn geteuid() -> u32;
    }
}
