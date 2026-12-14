//! Passwords the user asked to have remembered. On Windows they go to the
//! Credential Manager, which encrypts them for this Windows account. Other
//! systems have no such store here yet, so nothing is remembered there.

/// Whether passwords can be remembered on this system.
pub const AVAILABLE: bool = cfg!(windows);

/// The name a host's password is filed under.
#[cfg_attr(not(windows), allow(dead_code))]
fn entry(address: &str) -> String {
    format!("DeskBridge:{}", address.trim().to_lowercase())
}

#[cfg(windows)]
mod store {
    use std::ptr;

    use windows_sys::Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW, CredWriteW,
    };

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    pub fn save(entry: &str, password: &str) -> bool {
        let (mut target, mut user) = (wide(entry), wide("DeskBridge"));
        let mut secret = password.as_bytes().to_vec();
        // SAFETY: every pointer is to a buffer that outlives the call, and
        // the sizes given are those buffers' sizes.
        unsafe {
            let mut credential: CREDENTIALW = std::mem::zeroed();
            credential.Type = CRED_TYPE_GENERIC;
            credential.TargetName = target.as_mut_ptr();
            credential.UserName = user.as_mut_ptr();
            credential.CredentialBlobSize = secret.len() as u32;
            credential.CredentialBlob = secret.as_mut_ptr();
            credential.Persist = CRED_PERSIST_LOCAL_MACHINE;
            CredWriteW(&credential, 0) != 0
        }
    }

    pub fn load(entry: &str) -> Option<String> {
        let target = wide(entry);
        let mut found: *mut CREDENTIALW = ptr::null_mut();
        // SAFETY: on success Windows hands back one credential, which is
        // read before it is freed, and freed exactly once.
        unsafe {
            if CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut found) == 0 || found.is_null() {
                return None;
            }
            let credential = &*found;
            let secret = if credential.CredentialBlob.is_null() {
                &[][..]
            } else {
                std::slice::from_raw_parts(credential.CredentialBlob, credential.CredentialBlobSize as usize)
            };
            let password = String::from_utf8(secret.to_vec()).ok();
            CredFree(found.cast());
            password.filter(|password| !password.is_empty())
        }
    }

    pub fn forget(entry: &str) {
        let target = wide(entry);
        // SAFETY: the name is a NUL-terminated string that outlives the call.
        unsafe {
            CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0);
        }
    }
}

#[cfg(not(windows))]
mod store {
    pub fn save(_entry: &str, _password: &str) -> bool {
        false
    }

    pub fn load(_entry: &str) -> Option<String> {
        None
    }

    pub fn forget(_entry: &str) {}
}

/// Remember `password` for the host at `address`. Says whether it worked.
pub fn save(address: &str, password: &str) -> bool {
    store::save(&entry(address), password)
}

/// The password remembered for the host at `address`, if there is one.
pub fn load(address: &str) -> Option<String> {
    store::load(&entry(address))
}

pub fn forget(address: &str) {
    store::forget(&entry(address));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_is_filed_under_its_address_however_it_was_typed() {
        assert_eq!(entry(" Studio.local:6000 "), "DeskBridge:studio.local:6000");
    }

    /// Writes to the real Credential Manager, so it uses a name no host
    /// has and cleans up after itself.
    #[cfg(windows)]
    #[test]
    fn a_password_can_be_remembered_and_forgotten() {
        let address = format!("deskbridge-test-{}.invalid", std::process::id());
        assert_eq!(load(&address), None);
        assert!(save(&address, "abcd-efgh-jkmn"));
        assert_eq!(load(&address).as_deref(), Some("abcd-efgh-jkmn"));
        assert!(save(&address, "another one"));
        assert_eq!(load(&address).as_deref(), Some("another one"));
        forget(&address);
        assert_eq!(load(&address), None);
    }
}
