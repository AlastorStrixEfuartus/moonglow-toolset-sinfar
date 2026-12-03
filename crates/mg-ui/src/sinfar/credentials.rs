//! The optional Sinfar login in the current Windows user's Credential Manager.
#![allow(unsafe_code)] // Windows owns the buffer returned by CredReadW.

use super::Login;
use std::{io, ptr, slice};
use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
use windows_sys::Win32::Security::Credentials::{
    CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW,
    CredDeleteW, CredFree, CredReadW, CredWriteW,
};
use zeroize::{Zeroize, Zeroizing};

pub(super) const SUPPORTED: bool = true;
pub(super) const SINFAR: Vault = Vault("Moonglow-Sinfar:nwn.sinfar.net");

pub(super) struct Vault<'a>(&'a str);

impl Vault<'_> {
    fn target(&self) -> Vec<u16> {
        self.0.encode_utf16().chain([0]).collect()
    }

    pub(super) fn contains(&self) -> io::Result<bool> {
        Ok(self.entry()?.is_some())
    }

    pub(super) fn write(&self, name: &str, password: &str) -> io::Result<()> {
        // Keep both fields in the protected blob.
        let mut blob = Zeroizing::new(Vec::new());
        serde_json::to_writer(&mut *blob, &(name, password))?;
        let size = u32::try_from(blob.len()).unwrap_or(u32::MAX);
        if size > CRED_MAX_CREDENTIAL_BLOB_SIZE {
            return Err(io::Error::other("Sinfar login exceeds the Windows credential size limit"));
        }
        let mut target = self.target();
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: target.as_mut_ptr(),
            CredentialBlobSize: size,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..Default::default()
        };
        // SAFETY: Both pointers in the credential are backed by live buffers
        // through the call. The target ends with a NUL and the blob is size bytes.
        if unsafe { CredWriteW(&credential, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn read(&self) -> io::Result<Option<Login>> {
        let Some(mut entry) = self.entry()? else { return Ok(None) };
        let (name, password) = serde_json::from_slice::<(String, String)>(entry.blob())
            .map_err(|_| io::Error::other("Saved Sinfar login has an invalid format"))?;
        Ok(Some((name, Zeroizing::new(password))))
    }

    pub(super) fn forget(&self) -> io::Result<()> {
        let target = self.target();
        // SAFETY: target holds a live, NUL-terminated UTF-16 string.
        if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_NOT_FOUND as i32) {
                return Err(error);
            }
        }
        Ok(())
    }

    fn entry(&self) -> io::Result<Option<Entry>> {
        let target = self.target();
        let mut entry = ptr::null_mut();
        // SAFETY: target is live and NUL-terminated, and entry is a writable out-pointer.
        if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut entry) } == 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
                Ok(None)
            } else {
                Err(error)
            };
        }
        Ok(Some(Entry(entry)))
    }
}

struct Entry(*mut CREDENTIALW);

impl Entry {
    fn blob(&mut self) -> &mut [u8] {
        // SAFETY: The successful CredReadW call returned a single allocation with
        // the struct and its blob. The allocation belongs exclusively to this Entry.
        unsafe {
            let entry = &*self.0;
            if entry.CredentialBlobSize == 0 {
                return &mut [];
            }
            slice::from_raw_parts_mut(entry.CredentialBlob, entry.CredentialBlobSize as usize)
        }
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.blob().zeroize();
        // SAFETY: This is the original pointer from CredReadW, freed once.
        unsafe { CredFree(self.0.cast()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sinfar_vault_restores_replaces_and_forgets_the_login() {
        let target = format!("Moonglow-Sinfar:test:{}:{}", std::process::id(), fastrand::u64(..));
        let vault = Vault(&target);
        struct Cleanup<'a>(Vault<'a>);
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                let _ = self.0.forget();
            }
        }
        let _cleanup = Cleanup(Vault(&target));
        assert!(!vault.contains().unwrap());
        vault.write("Český Builder", "A&β").unwrap();
        assert!(vault.contains().unwrap());
        // A new Vault instance has no in-memory state.
        let (name, password) = Vault(&target).read().unwrap().unwrap();
        assert_eq!(name, "Český Builder");
        assert!(password.as_str() == "A&β");
        vault.write("Second", "new").unwrap();
        let (name, password) = vault.read().unwrap().unwrap();
        assert_eq!(name, "Second");
        assert!(password.as_str() == "new");
        vault.forget().unwrap();
        assert!(vault.read().unwrap().is_none());
        vault.forget().unwrap();
    }
}
