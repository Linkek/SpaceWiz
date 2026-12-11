use super::{RegistryKey, wide};
use std::io;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, GENERIC_ALL, GENERIC_WRITE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSidToSidW, GetNamedSecurityInfoW, GetSecurityInfo, SE_FILE_OBJECT, SE_REGISTRY_KEY,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, CheckTokenMembership, DACL_SECURITY_INFORMATION, EqualSid,
    GetAce, INHERIT_ONLY_ACE, INHERITED_ACE, IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSID,
    WinBuiltinAdministratorsSid, WinLocalSystemSid, WinTerminalServerSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_DELETE_CHILD, FILE_WRITE_ATTRIBUTES,
    FILE_WRITE_EA, WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::System::Registry::{KEY_CREATE_LINK, KEY_CREATE_SUB_KEY, KEY_SET_VALUE};
use windows_sys::Win32::System::SystemInformation::{
    OSVERSIONINFOEXW, VER_PRODUCT_TYPE, VerSetConditionMask, VerifyVersionInfoW,
};
use windows_sys::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

const SECURITY_INFO: u32 = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
const OBJECT_CHANGE: u32 = DELETE | WRITE_DAC | WRITE_OWNER | GENERIC_ALL | GENERIC_WRITE;
const FILE_CHANGE: u32 = OBJECT_CHANGE | FILE_WRITE_ATTRIBUTES | FILE_WRITE_EA;
const TRUSTED_INSTALLER: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

pub(super) fn machine_launch_is_protected(key: &RegistryKey, image: &Path) -> bool {
    let mut trusted_installer = null_mut();
    // SAFETY: the SID string is terminated and the output pointer is writable.
    if unsafe { ConvertStringSidToSidW(wide(TRUSTED_INSTALLER).as_ptr(), &mut trusted_installer) }
        == 0
    {
        return false;
    }
    let _free_sid = LocalAllocation(trusted_installer);

    let mut registry = SecurityInfo::default();
    // SAFETY: key owns the open registry handle and the queried pointers are writable.
    let status = unsafe {
        GetSecurityInfo(
            key.0,
            SE_REGISTRY_KEY,
            SECURITY_INFO,
            &mut registry.owner,
            null_mut(),
            &mut registry.dacl,
            null_mut(),
            &mut registry.descriptor.0,
        )
    };
    if status != ERROR_SUCCESS
        || !registry.protected(
            OBJECT_CHANGE | KEY_SET_VALUE | KEY_CREATE_SUB_KEY | KEY_CREATE_LINK,
            trusted_installer,
            true,
        )
    {
        return false;
    }

    image.ancestors().enumerate().all(|(depth, path)| {
        let changes = match depth {
            0 => FILE_CHANGE | FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY,
            1 => FILE_CHANGE | FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY | FILE_DELETE_CHILD,
            _ => FILE_CHANGE | FILE_DELETE_CHILD,
        };
        let Some(path) = path.to_str() else {
            return false;
        };
        let mut file = SecurityInfo::default();
        // SAFETY: path is terminated and the queried pointers are writable.
        let status = unsafe {
            GetNamedSecurityInfoW(
                wide(path).as_ptr(),
                SE_FILE_OBJECT,
                SECURITY_INFO,
                &mut file.owner,
                null_mut(),
                &mut file.dacl,
                null_mut(),
                &mut file.descriptor.0,
            )
        };
        status == ERROR_SUCCESS && file.protected(changes, trusted_installer, false)
    })
}

#[derive(Default)]
struct LocalAllocation(*mut std::ffi::c_void);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: this wrapper owns memory allocated by the Windows local allocator.
            unsafe { LocalFree(self.0) };
        }
    }
}

#[derive(Default)]
struct SecurityInfo {
    owner: PSID,
    dacl: *mut ACL,
    descriptor: LocalAllocation,
}

impl SecurityInfo {
    fn protected(&self, changes: u32, trusted_installer: PSID, registry: bool) -> bool {
        if self.dacl.is_null() || !privileged(self.owner, trusted_installer) {
            return false;
        }
        // SAFETY: GetSecurityInfo returned the ACL inside the owned security descriptor.
        let count = u32::from(unsafe { (*self.dacl).AceCount });
        (0..count).all(|index| {
            let mut ace = null_mut();
            // SAFETY: the ACL is live, index is in range and ace is writable output storage.
            if unsafe { GetAce(self.dacl, index, &mut ace) } == 0 || ace.is_null() {
                return false;
            }
            // SAFETY: every Windows ACE begins with ACE_HEADER.
            let header = unsafe { &*ace.cast::<ACE_HEADER>() };
            if u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0 {
                return true;
            }
            // Basic ACCESS_ALLOWED_ACE_TYPE and ACCESS_DENIED_ACE_TYPE. Restrict elevation
            // if the object uses a different ACE form we don't know how to evaluate.
            match header.AceType {
                0 if usize::from(header.AceSize) >= size_of::<ACCESS_ALLOWED_ACE>() => {
                    // SAFETY: the ACE type and size match ACCESS_ALLOWED_ACE.
                    let allow = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
                    let sid = (&raw const allow.SidStart).cast_mut().cast();
                    allow.Mask & changes == 0
                        || privileged(sid, trusted_installer)
                        || (registry
                            && u32::from(header.AceFlags) & INHERITED_ACE != 0
                            && dormant_terminal_server_ace(sid))
                }
                1 => true,
                _ => false,
            }
        })
    }
}

fn privileged(sid: PSID, trusted_installer: PSID) -> bool {
    // SAFETY: both SIDs are valid for the duration of this call.
    !sid.is_null()
        && unsafe {
            IsWellKnownSid(sid, WinLocalSystemSid) != 0
                || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
                || EqualSid(sid, trusted_installer) != 0
        }
}

fn dormant_terminal_server_ace(sid: PSID) -> bool {
    // This inherited Windows registry ACE applies to Terminal Services server sign-ins.
    // Preserve the restriction on Windows Server, multi-session Windows and matching tokens.
    const VER_EQUAL: u8 = 1;
    const VER_NT_WORKSTATION: u8 = 1;
    let mut version = OSVERSIONINFOEXW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOEXW>() as u32,
        wProductType: VER_NT_WORKSTATION,
        ..Default::default()
    };
    let mut member = 0;
    // SAFETY: the SID is part of the live ACE and both output buffers are writable.
    unsafe {
        IsWellKnownSid(sid, WinTerminalServerSid) != 0
            && CheckTokenMembership(null_mut(), sid, &mut member) != 0
            && member == 0
            && VerifyVersionInfoW(
                &mut version,
                VER_PRODUCT_TYPE,
                VerSetConditionMask(0, VER_PRODUCT_TYPE, VER_EQUAL),
            ) != 0
    }
}

pub(super) fn launch_with_uac(
    image: &Path,
    directory: &Path,
    tail: &str,
) -> io::Result<Option<OwnedHandle>> {
    let image = wide(
        image
            .to_str()
            .ok_or_else(|| io::Error::other(super::STALE))?,
    );
    let directory = wide(
        directory
            .to_str()
            .ok_or_else(|| io::Error::other(super::STALE))?,
    );
    let tail = wide(tail);
    let verb = wide("runas");
    // SAFETY: the worker enters and exits COM on this same thread.
    let apartment = unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };
    if apartment < 0 {
        return Err(io::Error::other(format!(
            "Could not initialize the Windows Shell (0x{apartment:08x})."
        )));
    }
    let mut execute = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: verb.as_ptr(),
        lpFile: image.as_ptr(),
        lpParameters: tail.as_ptr(),
        lpDirectory: directory.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    // SAFETY: file, directory, verb and argument strings stay valid for the call.
    let result = if unsafe { ShellExecuteExW(&mut execute) } == 0 {
        Err(io::Error::last_os_error())
    } else if execute.hProcess.is_null() {
        Ok(None)
    } else {
        // SAFETY: SEE_MASK_NOCLOSEPROCESS transfers the returned process handle to this caller.
        Ok(Some(unsafe {
            OwnedHandle::from_raw_handle(execute.hProcess)
        }))
    };
    // SAFETY: CoInitializeEx succeeded once on this thread.
    unsafe { CoUninitialize() };
    result
}
