//! Owner-only security for the daemon's named pipe (SPEC §2.3/§14).

use std::ffi::c_void;
use std::io;
use std::mem::{size_of, MaybeUninit};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows_sys::Win32::Foundation::{LocalFree, ERROR_INSUFFICIENT_BUFFER, HANDLE};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
    TOKEN_USER,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Security attributes whose DACL grants access only to the current user
/// (and SYSTEM). Keep it alive while pipes are created with it.
pub struct OwnerOnly {
    sd: PSECURITY_DESCRIPTOR,
    attrs: SECURITY_ATTRIBUTES,
}

impl OwnerOnly {
    pub fn new() -> std::io::Result<Self> {
        Self::for_rights("GA")
    }

    /// Comparison template for files and directories created with [`Self::new`].
    ///
    /// `CreateFile` and `CreateDirectory` map `GENERIC_ALL` (`GA`, `0x10000000`)
    /// through `MapGenericMask` and the file generic mapping, whose `GenericAll`
    /// is `FILE_ALL_ACCESS` (`FA`, `0x001F01FF`). Named pipes must keep [`Self::new`].
    /// This descriptor is not a creation template and does not add trustees or rights.
    pub(crate) fn persisted_file_dacl() -> std::io::Result<Self> {
        Self::for_rights("FA")
    }

    fn for_rights(rights: &str) -> io::Result<Self> {
        let sid = current_user_sid()?;
        let sddl: Vec<u16> = format!("D:P(A;;{rights};;;{sid})(A;;{rights};;;SY)\0")
            .encode_utf16()
            .collect();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: sddl is NUL-terminated UTF-16 and sd is a writable out pointer.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self {
            sd,
            attrs: SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            },
        })
    }

    /// For `ServerOptions::create_with_security_attributes_raw`.
    /// The caller may only read the attributes and descriptor while borrowing this owner.
    pub fn as_raw(&self) -> *mut c_void {
        &self.attrs as *const SECURITY_ATTRIBUTES as *mut c_void
    }
}

impl Drop for OwnerOnly {
    fn drop(&mut self) {
        // SAFETY: the conversion allocated sd with LocalAlloc and this object owns it.
        unsafe {
            LocalFree(self.sd as _);
        }
    }
}

/// The current process user's SID as a string ("S-1-5-21-…").
fn current_user_sid() -> std::io::Result<String> {
    let mut raw: HANDLE = std::ptr::null_mut();
    // SAFETY: the process pseudo-handle is valid and raw receives an owned token handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken succeeded. OwnedHandle closes this token exactly once.
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut len = 0;
    // SAFETY: a null output buffer and zero capacity request the required byte count.
    let probe = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            std::ptr::null_mut(),
            0,
            &mut len,
        )
    };
    if probe == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
            return Err(error);
        }
    }
    if (len as usize) < size_of::<TOKEN_USER>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid token user size",
        ));
    }
    // TOKEN_USER and its variable-length SID share one buffer. Allocate in
    // TOKEN_USER units so the header is aligned for a typed read on every target.
    let mut buffer =
        vec![MaybeUninit::<TOKEN_USER>::uninit(); (len as usize).div_ceil(size_of::<TOKEN_USER>())];
    // SAFETY: token is open and the aligned buffer has at least len writable bytes.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            len,
            &mut len,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: GetTokenInformation initialized the TOKEN_USER header on success.
    let user = unsafe { buffer[0].assume_init_ref() };
    let mut wide = std::ptr::null_mut();
    // SAFETY: the SID points into the live token information buffer. wide receives
    // a LocalAlloc-owned NUL-terminated string on success.
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut wide) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the conversion returned a NUL-terminated UTF-16 string. Copy before
    // releasing the allocation exactly once with the matching LocalFree.
    unsafe {
        let mut n = 0;
        while *wide.add(n) != 0 {
            n += 1;
        }
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(wide, n));
        LocalFree(wide.cast());
        Ok(sid)
    }
}
