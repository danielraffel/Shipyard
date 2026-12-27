use std::ffi::{c_char, c_void};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

type CfRef = *const c_void;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDataCreate(alloc: CfRef, bytes: *const u8, len: isize) -> CfRef;
    fn CFStringCreateWithCString(alloc: CfRef, text: *const c_char, encoding: u32) -> CfRef;
    fn CFDictionaryCreate(
        alloc: CfRef,
        keys: *const CfRef,
        values: *const CfRef,
        len: isize,
        key_callbacks: CfRef,
        value_callbacks: CfRef,
    ) -> CfRef;
    fn CFRelease(object: CfRef);
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecGuestAttributeAudit: CfRef;
    fn SecRequirementCreateWithString(text: CfRef, flags: u32, requirement: *mut CfRef) -> i32;
    fn SecCodeCopyGuestWithAttributes(
        host: CfRef,
        attributes: CfRef,
        flags: u32,
        guest: *mut CfRef,
    ) -> i32;
    fn SecCodeCheckValidity(code: CfRef, flags: u32, requirement: CfRef) -> i32;
}

unsafe extern "C" {
    fn geteuid() -> u32;
    fn getpeereid(fd: i32, uid: *mut u32, gid: *mut u32) -> i32;
    fn getsockopt(fd: i32, level: i32, name: i32, value: *mut c_void, len: *mut u32) -> i32;
}

struct OwnedCf(CfRef);

impl Drop for OwnedCf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

/// Checks the running code identity of the peer on this connected socket.
pub fn cmux_peer_is_trusted(stream: &UnixStream) -> bool {
    const SOL_LOCAL: i32 = 0;
    const LOCAL_PEERTOKEN: i32 = 6;
    const UTF8: u32 = 0x0800_0100;
    const REQUIREMENT: &std::ffi::CStr = c"anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = \"7WLXT3NR37\" and (identifier \"com.cmuxterm.app\" or identifier \"com.cmuxterm.app.nightly\")";

    let null = std::ptr::null();
    let mut token = [0_u8; 32];
    let mut len = 32;
    let (mut uid, mut gid) = (0, 0);
    // The audit token ties the signature lookup to the peer incarnation.
    unsafe {
        if getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) != 0
            || uid != geteuid()
            || getsockopt(
                stream.as_raw_fd(),
                SOL_LOCAL,
                LOCAL_PEERTOKEN,
                token.as_mut_ptr().cast(),
                &mut len,
            ) != 0
            || len != 32
        {
            return false;
        }
        let token = OwnedCf(CFDataCreate(null, token.as_ptr(), 32));
        let text = OwnedCf(CFStringCreateWithCString(null, REQUIREMENT.as_ptr(), UTF8));
        if token.0.is_null() || text.0.is_null() {
            return false;
        }
        let attributes = OwnedCf(CFDictionaryCreate(
            null,
            &kSecGuestAttributeAudit,
            &token.0,
            1,
            null,
            null,
        ));
        let mut guest = OwnedCf(null);
        let mut requirement = OwnedCf(null);
        !attributes.0.is_null()
            && SecCodeCopyGuestWithAttributes(null, attributes.0, 0, &mut guest.0) == 0
            && !guest.0.is_null()
            && SecRequirementCreateWithString(text.0, 0, &mut requirement.0) == 0
            && !requirement.0.is_null()
            && SecCodeCheckValidity(guest.0, 0, requirement.0) == 0
    }
}
