//! API keys in Windows Credential Manager (generic credentials, per user).

use anyhow::{Result, bail};
use windows::Win32::Security::Credentials::{
    CRED_FLAGS, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW,
    CredWriteW,
};
use windows::core::{HSTRING, PWSTR};

/// Which key.
#[derive(Clone, Copy)]
pub enum Key {
    Llm,
    Stt,
}

impl Key {
    fn target(self) -> &'static str {
        match self {
            Key::Llm => "winpilot:llm-api-key",
            Key::Stt => "winpilot:stt-api-key",
        }
    }
}

pub fn get(key: Key) -> Option<String> {
    unsafe {
        let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
        CredReadW(&HSTRING::from(key.target()), CRED_TYPE_GENERIC, None, &mut cred).ok()?;
        let c = &*cred;
        let bytes = std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize);
        let value = String::from_utf8(bytes.to_vec()).ok();
        CredFree(cred as *const _);
        value.filter(|v| !v.is_empty())
    }
}

pub fn set(key: Key, value: &str) -> Result<()> {
    if value.is_empty() {
        bail!("empty key");
    }
    let mut target: Vec<u16> = key.target().encode_utf16().chain([0]).collect();
    let mut user: Vec<u16> = "winpilot".encode_utf16().chain([0]).collect();
    let mut blob = value.as_bytes().to_vec();
    let cred = CREDENTIALW {
        Flags: CRED_FLAGS(0),
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(target.as_mut_ptr()),
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        UserName: PWSTR(user.as_mut_ptr()),
        ..Default::default()
    };
    unsafe { CredWriteW(&cred, 0)? };
    Ok(())
}

#[allow(dead_code)]
pub fn delete(key: Key) {
    unsafe {
        let _ = CredDeleteW(&HSTRING::from(key.target()), CRED_TYPE_GENERIC, None);
    }
}
