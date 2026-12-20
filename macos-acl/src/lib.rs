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
        return Ok(false);
    }
    let mut entry = std::ptr::null_mut::<c_void>();
    let has_entry = unsafe { acl_get_entry(acl, ACL_FIRST_ENTRY, &mut entry) == 0 };
    let free_result = unsafe { acl_free(acl.cast()) };
    if free_result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(has_entry && !entry.is_null())
}
