//! A game checks Aurora's ActiveProcess PID with PROCESS_QUERY_INFORMATION.
//! An elevated parent can create an ordinary user process without that right.
//! Only repair our own process for its own user, and only after a failed check.

use std::io;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    BuildTrusteeWithSidW, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetSecurityInfo, SE_KERNEL_OBJECT, SetEntriesInAclW, SetSecurityInfo,
};
use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_INFORMATION};

fn query() -> io::Result<()> {
    // SAFETY: the returned process handle is ours and is closed once.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_INFORMATION, 0, std::process::id());
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        CloseHandle(handle);
    }
    Ok(())
}

fn check(code: u32) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

struct Local(HANDLE);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: only used for allocations returned by the two ACL APIs below.
        unsafe {
            LocalFree(self.0);
        }
    }
}

pub(super) fn ensure_queryable() -> io::Result<()> {
    match query() {
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {}
        other => return other,
    }
    // SAFETY: aligned storage for TOKEN_USER and its variable-length SID.
    // The token data, descriptor and ACL stay alive until SetSecurityInfo returns.
    unsafe {
        let process = GetCurrentProcess();
        let mut token = null_mut();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut data = [0usize; 64];
        let mut len = 0;
        let success = GetTokenInformation(
            token,
            TokenUser,
            data.as_mut_ptr().cast(),
            std::mem::size_of_val(&data) as u32,
            &mut len,
        );
        let error = io::Error::last_os_error();
        CloseHandle(token);
        if success == 0 {
            return Err(error);
        }
        let sid = (*data.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let mut grant = EXPLICIT_ACCESS_W {
            grfAccessPermissions: PROCESS_QUERY_INFORMATION,
            grfAccessMode: GRANT_ACCESS,
            ..Default::default()
        };
        BuildTrusteeWithSidW(&mut grant.Trustee, sid);
        let mut original = null_mut();
        let mut descriptor = null_mut();
        check(GetSecurityInfo(
            process,
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut original,
            null_mut(),
            &mut descriptor,
        ))?;
        let _descriptor = Local(descriptor);
        // A null DACL already grants access. Never replace it with a restricted one.
        if original.is_null() {
            return query();
        }
        let mut updated = null_mut();
        check(SetEntriesInAclW(1, &grant, original, &mut updated))?;
        let _updated = Local(updated.cast());
        check(SetSecurityInfo(
            process,
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            updated,
            null_mut(),
        ))?;
    }
    query()
}
