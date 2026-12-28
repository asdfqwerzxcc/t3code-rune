//! User-only permissions/ACL for HelmR state directories, keys and copied credentials.
//!
//! On Unix directories become `0700` and files `0600`. On Windows each path gets a protected
//! DACL containing a single full-control ACE for the current user (inherited ACEs removed), so
//! other local users cannot read threads, inbound messages, device keys or the auth copy.

use std::io;
use std::path::Path;

/// Creates `path` (if needed) and restricts it to the current user.
pub fn secure_dir(path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(path)?;
    restrict(path, true)
}

/// Restricts an existing file to the current user.
pub fn secure_file(path: &Path) -> io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    restrict(path, false)
}

/// Restricts `root` and every existing directory/file beneath it.
pub fn secure_tree(root: &Path) -> io::Result<()> {
    secure_dir(root)?;
    walk(root)
}

fn walk(path: &Path) -> io::Result<()> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let child = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            restrict(&child, true)?;
            walk(&child)?;
        } else if file_type.is_file() {
            restrict(&child, false)?;
        }
    }
    Ok(())
}

/// Writes a file readable only by the current user.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(windows)]
    restrict(path, false)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Copies a file (for example the isolated OmO auth copy) readable only by the current user.
pub fn copy_private(source: &Path, target: &Path) -> io::Result<()> {
    std::fs::copy(source, target)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(target, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(windows)]
    restrict(target, false)?;
    Ok(())
}

#[cfg(unix)]
fn restrict(path: &Path, dir: bool) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if dir { 0o700 } else { 0o600 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(windows)]
fn restrict(path: &Path, dir: bool) -> io::Result<()> {
    win_acl::set_user_only(path, dir)
}

#[cfg(windows)]
mod win_acl {
    use std::ffi::{OsStr, c_void};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    type Bool = i32;
    type Dword = u32;
    type Handle = *mut c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> Handle;
        fn CloseHandle(handle: Handle) -> Bool;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn OpenProcessToken(process: Handle, access: Dword, token: *mut Handle) -> Bool;
        fn GetTokenInformation(
            token: Handle,
            class: Dword,
            info: *mut c_void,
            len: Dword,
            ret_len: *mut Dword,
        ) -> Bool;
        fn GetLengthSid(sid: *mut c_void) -> Dword;
        fn InitializeAcl(acl: *mut c_void, len: Dword, revision: Dword) -> Bool;
        fn AddAccessAllowedAceEx(
            acl: *mut c_void,
            revision: Dword,
            ace_flags: Dword,
            mask: Dword,
            sid: *mut c_void,
        ) -> Bool;
        fn SetNamedSecurityInfoW(
            name: *mut u16,
            object_type: Dword,
            security_info: Dword,
            owner: *mut c_void,
            group: *mut c_void,
            dacl: *mut c_void,
            sacl: *mut c_void,
        ) -> Dword;
    }

    const TOKEN_QUERY: Dword = 0x0008;
    const TOKEN_USER_CLASS: Dword = 1;
    const SE_FILE_OBJECT: Dword = 1;
    const DACL_SECURITY_INFORMATION: Dword = 0x0000_0004;
    const PROTECTED_DACL_SECURITY_INFORMATION: Dword = 0x8000_0000;
    const ACL_REVISION: Dword = 2;
    const OBJECT_INHERIT_ACE: Dword = 0x1;
    const CONTAINER_INHERIT_ACE: Dword = 0x2;
    const FILE_ALL_ACCESS: Dword = 0x001F_01FF;

    fn last_error(op: &str) -> io::Error {
        io::Error::new(io::ErrorKind::Other, format!("{op}: {}", io::Error::last_os_error()))
    }

    fn wide(text: &OsStr) -> Vec<u16> {
        text.encode_wide().chain(std::iter::once(0)).collect()
    }

    struct UserSid {
        words: Vec<u64>,
    }

    impl UserSid {
        fn load() -> io::Result<Self> {
            unsafe {
                let mut token: Handle = std::ptr::null_mut();
                if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                    return Err(last_error("OpenProcessToken"));
                }
                let mut needed: Dword = 0;
                let _ = GetTokenInformation(
                    token,
                    TOKEN_USER_CLASS,
                    std::ptr::null_mut(),
                    0,
                    &mut needed,
                );
                if needed == 0 {
                    CloseHandle(token);
                    return Err(last_error("GetTokenInformation(size)"));
                }
                let mut buffer = vec![0u64; (needed as usize).div_ceil(8).max(1)];
                let ok = GetTokenInformation(
                    token,
                    TOKEN_USER_CLASS,
                    buffer.as_mut_ptr() as *mut c_void,
                    needed,
                    &mut needed,
                );
                if ok == 0 {
                    CloseHandle(token);
                    return Err(last_error("GetTokenInformation"));
                }
                let sid_ptr = *(buffer.as_ptr() as *const *mut c_void);
                if sid_ptr.is_null() {
                    CloseHandle(token);
                    return Err(io::Error::other("token user SID is null"));
                }
                let sid_len = GetLengthSid(sid_ptr) as usize;
                if sid_len == 0 {
                    CloseHandle(token);
                    return Err(last_error("GetLengthSid"));
                }
                let mut words = vec![0u64; sid_len.div_ceil(8)];
                std::ptr::copy_nonoverlapping(
                    sid_ptr as *const u8,
                    words.as_mut_ptr() as *mut u8,
                    sid_len,
                );
                CloseHandle(token);
                Ok(Self { words })
            }
        }

        fn ptr(&mut self) -> *mut c_void {
            self.words.as_mut_ptr() as *mut c_void
        }

        fn len(&self) -> Dword {
            unsafe { GetLengthSid(self.words.as_ptr() as *mut c_void) }
        }
    }

    pub(super) fn set_user_only(path: &Path, dir: bool) -> io::Result<()> {
        unsafe {
            let mut sid = UserSid::load()?;
            let sid_len = sid.len();
            // sizeof(ACL) = 8; sizeof(ACCESS_ALLOWED_ACE header) = 8; then the SID bytes.
            let acl_len = 8usize + 8usize + sid_len as usize;
            let mut acl = vec![0u64; acl_len.div_ceil(8).max(1)];
            if InitializeAcl(acl.as_mut_ptr() as *mut c_void, acl_len as Dword, ACL_REVISION) == 0 {
                return Err(last_error("InitializeAcl"));
            }
            let ace_flags = if dir { OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE } else { 0 };
            if AddAccessAllowedAceEx(
                acl.as_mut_ptr() as *mut c_void,
                ACL_REVISION,
                ace_flags,
                FILE_ALL_ACCESS,
                sid.ptr(),
            ) == 0
            {
                return Err(last_error("AddAccessAllowedAceEx"));
            }
            let mut path_w = wide(path.as_os_str());
            let status = SetNamedSecurityInfoW(
                path_w.as_mut_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                acl.as_mut_ptr() as *mut c_void,
                std::ptr::null_mut(),
            );
            if status != 0 {
                return Err(io::Error::from_raw_os_error(status as i32));
            }
            Ok(())
        }
    }
}
