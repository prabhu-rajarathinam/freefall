//! Where keys are kept: Windows Credential Manager (generic credentials
//! named `Freefall/<KEY_NAME>`, for this user on this computer). Never a
//! file, never a log line. [`Memory`] stands in for tests and other OSes.

use std::collections::BTreeMap;

use crate::settings::{KEY_NAMES, Secret};

/// The prefix of every credential this app keeps.
pub const TARGET_PREFIX: &str = "Freefall/";

pub trait Store {
    fn get(&self, name: &str) -> Result<Option<Secret>, String>;
    fn set(&mut self, name: &str, value: &Secret) -> Result<(), String>;
    fn delete(&mut self, name: &str) -> Result<(), String>;
}

/// The credential's name in Credential Manager. Only the known key names, so
/// a typo cannot leave a stray credential behind.
pub fn target(name: &str) -> Result<String, String> {
    if KEY_NAMES.contains(&name) {
        Ok(format!("{TARGET_PREFIX}{name}"))
    } else {
        Err(format!(
            "{name} is not a key name Freefall keeps ({})",
            KEY_NAMES.join(", ")
        ))
    }
}

/// Every kept key, for the brain's environment. A key that cannot be read
/// is left out and named in the second list (the name only).
pub fn all(store: &dyn Store) -> (Vec<(String, Secret)>, Vec<String>) {
    let mut keys = Vec::new();
    let mut failed = Vec::new();
    for name in KEY_NAMES {
        match store.get(name) {
            Ok(Some(v)) if !v.is_empty() => keys.push((name.to_string(), v)),
            Ok(_) => {}
            Err(e) => failed.push(format!("{name}: {e}")),
        }
    }
    (keys, failed)
}

/// Keys in memory only.
#[derive(Default)]
pub struct Memory(BTreeMap<String, Secret>);

impl Store for Memory {
    fn get(&self, name: &str) -> Result<Option<Secret>, String> {
        Ok(self.0.get(&target(name)?).cloned())
    }
    fn set(&mut self, name: &str, value: &Secret) -> Result<(), String> {
        if value.is_empty() {
            return Err("an empty key is not kept".into());
        }
        self.0.insert(target(name)?, value.clone());
        Ok(())
    }
    fn delete(&mut self, name: &str) -> Result<(), String> {
        self.0.remove(&target(name)?);
        Ok(())
    }
}

#[cfg(windows)]
pub use win::CredentialManager;

#[cfg(windows)]
mod win {
    use super::{Store, target};
    use crate::settings::Secret;
    use windows::Win32::Foundation::ERROR_NOT_FOUND;
    use windows::Win32::Security::Credentials::{
        CRED_FLAGS, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW,
        CredWriteW,
    };
    use windows::core::{PCWSTR, PWSTR};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    /// Windows Credential Manager, this user.
    pub struct CredentialManager;

    impl Store for CredentialManager {
        fn get(&self, name: &str) -> Result<Option<Secret>, String> {
            let t = wide(&target(name)?);
            let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
            // SAFETY: `t` is NUL-terminated and outlives the call; the
            // returned block is read once and freed with CredFree.
            unsafe {
                if let Err(e) = CredReadW(PCWSTR(t.as_ptr()), CRED_TYPE_GENERIC, None, &mut cred) {
                    if e.code() == ERROR_NOT_FOUND.to_hresult() {
                        return Ok(None);
                    }
                    return Err(format!("cannot read {name} from Credential Manager: {}", e.message()));
                }
                let c = &*cred;
                let bytes = std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).to_vec();
                CredFree(cred as *const _);
                let value =
                    String::from_utf8(bytes).map_err(|_| format!("{name} in Credential Manager is not text"))?;
                Ok(Some(Secret::new(value)))
            }
        }

        fn set(&mut self, name: &str, value: &Secret) -> Result<(), String> {
            if value.is_empty() {
                return Err("an empty key is not kept".into());
            }
            let mut t = wide(&target(name)?);
            let mut user = wide("Freefall");
            let mut blob = value.expose().trim().as_bytes().to_vec();
            let cred = CREDENTIALW {
                Flags: CRED_FLAGS(0),
                Type: CRED_TYPE_GENERIC,
                TargetName: PWSTR(t.as_mut_ptr()),
                CredentialBlobSize: blob.len() as u32,
                CredentialBlob: blob.as_mut_ptr(),
                Persist: CRED_PERSIST_LOCAL_MACHINE,
                UserName: PWSTR(user.as_mut_ptr()),
                ..Default::default()
            };
            // SAFETY: every pointer in `cred` points into buffers that outlive the call.
            let result = unsafe { CredWriteW(&cred, 0) };
            blob.fill(0);
            result.map_err(|e| format!("cannot keep {name} in Credential Manager: {}", e.message()))
        }

        fn delete(&mut self, name: &str) -> Result<(), String> {
            let t = wide(&target(name)?);
            // SAFETY: `t` is NUL-terminated and outlives the call.
            match unsafe { CredDeleteW(PCWSTR(t.as_ptr()), CRED_TYPE_GENERIC, None) } {
                Ok(()) => Ok(()),
                Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => Ok(()),
                Err(e) => Err(format!("cannot remove {name} from Credential Manager: {}", e.message())),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_key_names_are_kept_and_errors_name_no_value() {
        let mut store = Memory::default();
        let key = Secret::new("sk-test-abcdef");
        store.set("ANTHROPIC_API_KEY", &key).unwrap();
        assert_eq!(store.get("ANTHROPIC_API_KEY").unwrap(), Some(key.clone()));
        let err = store.set("PATH", &key).unwrap_err();
        assert!(err.contains("not a key name") && !err.contains("sk-test"), "{err}");
        assert!(store.set("OPENAI_API_KEY", &Secret::new(" ")).is_err());
        assert_eq!(target("GROQ_API_KEY").unwrap(), "Freefall/GROQ_API_KEY");
        let (keys, failed) = all(&store);
        assert_eq!(keys.len(), 1);
        assert!(failed.is_empty());
        assert!(!format!("{keys:?}").contains("sk-test"));
        store.delete("ANTHROPIC_API_KEY").unwrap();
        assert_eq!(store.get("ANTHROPIC_API_KEY").unwrap(), None);
        store.delete("ANTHROPIC_API_KEY").unwrap();
    }
}
