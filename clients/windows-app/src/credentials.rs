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
        // Trim first: a key that is only spaces or newlines is no key, and
        // must never be kept as an empty value under a known name.
        let key = value.expose().trim();
        if key.is_empty() {
            return Err("an empty key is not kept".into());
        }
        self.0.insert(target(name)?, Secret::new(key));
        Ok(())
    }
    fn delete(&mut self, name: &str) -> Result<(), String> {
        self.0.remove(&target(name)?);
        Ok(())
    }
}

/// A credential blob as a key. A zero-sized or missing blob is no key
/// (CredentialBlob may be NULL when its size is 0: never slice from it), a
/// blob that is only whitespace is no key, and a blob that is not text is an
/// error that names the key, never its value.
///
/// # Safety
/// When `size` is not zero, `ptr` must point to `size` readable bytes.
pub unsafe fn blob_secret(name: &str, ptr: *const u8, size: u32) -> Result<Option<Secret>, String> {
    if size == 0 || ptr.is_null() {
        return Ok(None);
    }
    // SAFETY: per the contract; size is not zero and ptr is not null.
    let bytes = unsafe { std::slice::from_raw_parts(ptr, size as usize) };
    let text = std::str::from_utf8(bytes)
        .map_err(|_| format!("{name} in Credential Manager is not text"))?
        .trim();
    if text.is_empty() {
        return Ok(None);
    }
    Ok(Some(Secret::new(text)))
}

#[cfg(windows)]
pub use win::CredentialManager;

#[cfg(windows)]
mod win {
    use super::{Store, blob_secret, target};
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

    /// Reads one generic credential by its full target name. `Ok(None)` when
    /// it is absent or holds no key at all (empty, whitespace or no blob).
    pub(super) fn read(target: &str, name: &str) -> Result<Option<Secret>, String> {
        let t = wide(target);
        let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: `t` is NUL-terminated and outlives the call; the returned
        // block is freed with CredFree on every path after a successful read.
        unsafe {
            if let Err(e) = CredReadW(PCWSTR(t.as_ptr()), CRED_TYPE_GENERIC, None, &mut cred) {
                if e.code() == ERROR_NOT_FOUND.to_hresult() {
                    return Ok(None);
                }
                return Err(format!("cannot read {name} from Credential Manager: {}", e.message()));
            }
            if cred.is_null() {
                return Ok(None);
            }
            let c = &*cred;
            // SAFETY: CredentialBlob points at CredentialBlobSize bytes, or
            // may be NULL with size 0; `blob_secret` checks both before it
            // reads anything. The block is freed only after it was read.
            let blob = blob_secret(name, c.CredentialBlob, c.CredentialBlobSize);
            CredFree(cred as *const _);
            blob
        }
    }

    /// Keeps one generic credential under its full target name.
    pub(super) fn write(target: &str, name: &str, value: &Secret) -> Result<(), String> {
        // Trim first: whitespace-only text is refused here too, so an empty
        // blob is never handed to CredWriteW.
        let key = value.expose().trim();
        if key.is_empty() {
            return Err("an empty key is not kept".into());
        }
        let mut t = wide(target);
        let mut user = wide("Freefall");
        let mut blob = key.as_bytes().to_vec();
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
        // SAFETY: every pointer in `cred` points into buffers that outlive
        // the call; `blob` is wiped after CredWriteW returned.
        let result = unsafe { CredWriteW(&cred, 0) };
        blob.fill(0);
        result.map_err(|e| format!("cannot keep {name} in Credential Manager: {}", e.message()))
    }

    /// Removes one generic credential by its full target name; removing a
    /// missing one is fine.
    pub(super) fn delete(target: &str, name: &str) -> Result<(), String> {
        let t = wide(target);
        // SAFETY: `t` is NUL-terminated and outlives the call.
        match unsafe { CredDeleteW(PCWSTR(t.as_ptr()), CRED_TYPE_GENERIC, None) } {
            Ok(()) => Ok(()),
            Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => Ok(()),
            Err(e) => Err(format!("cannot remove {name} from Credential Manager: {}", e.message())),
        }
    }

    /// Windows Credential Manager, this user.
    pub struct CredentialManager;

    impl Store for CredentialManager {
        fn get(&self, name: &str) -> Result<Option<Secret>, String> {
            read(&target(name)?, name)
        }

        fn set(&mut self, name: &str, value: &Secret) -> Result<(), String> {
            write(&target(name)?, name, value)
        }

        fn delete(&mut self, name: &str) -> Result<(), String> {
            delete(&target(name)?, name)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::credentials::TARGET_PREFIX;
        use crate::settings::KEY_NAMES;

        #[test]
        #[ignore = "writes a real credential to Windows Credential Manager for a moment; run with --ignored"]
        fn credential_manager_round_trip_under_a_test_name() {
            let target = format!("{TARGET_PREFIX}review-smoke-test-{}", std::process::id());
            let name = "smoke test";
            let _ = delete(&target, name);
            assert_eq!(read(&target, name).unwrap(), None, "starts absent");
            // Leading and trailing whitespace is trimmed; the key round-trips.
            write(&target, name, &Secret::new("  sk-smoke-1234 \n")).unwrap();
            assert_eq!(
                read(&target, name).unwrap(),
                Some(Secret::new("sk-smoke-1234")),
                "written and read back"
            );
            // Whitespace-only text is refused before CredWriteW: no credential.
            let blank = format!("{TARGET_PREFIX}review-smoke-blank-{}", std::process::id());
            assert!(write(&blank, "blank", &Secret::new(" \t\n ")).is_err());
            assert_eq!(read(&blank, "blank").unwrap(), None);
            // The real Store rejects a whitespace-only key for a known name
            // without touching the user's saved key.
            let mut manager = CredentialManager;
            assert!(manager.set(KEY_NAMES[0], &Secret::new(" \t ")).is_err());
            delete(&target, name).unwrap();
            assert_eq!(read(&target, name).unwrap(), None, "deleted");
            delete(&target, name).unwrap();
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
        for blank in ["", " ", "\t", " \r\n "] {
            let err = store.set("OPENAI_API_KEY", &Secret::new(blank)).unwrap_err();
            assert_eq!(err, "an empty key is not kept", "{blank:?}");
            assert_eq!(store.get("OPENAI_API_KEY").unwrap(), None, "{blank:?}");
        }
        // Trimmed on the way in: surrounding spaces are not kept as part of a key.
        store.set("OPENAI_API_KEY", &Secret::new("  sk-trim-me  ")).unwrap();
        assert_eq!(store.get("OPENAI_API_KEY").unwrap(), Some(Secret::new("sk-trim-me")));
        store.delete("OPENAI_API_KEY").unwrap();
        assert_eq!(target("GROQ_API_KEY").unwrap(), "Freefall/GROQ_API_KEY");
        let (keys, failed) = all(&store);
        assert_eq!(keys.len(), 1);
        assert!(failed.is_empty());
        assert!(!format!("{keys:?}").contains("sk-test"));
        store.delete("ANTHROPIC_API_KEY").unwrap();
        assert_eq!(store.get("ANTHROPIC_API_KEY").unwrap(), None);
        store.delete("ANTHROPIC_API_KEY").unwrap();
    }

    #[test]
    fn a_missing_or_empty_credential_blob_is_no_key() {
        // CredentialBlob can be NULL when its size is 0: no slice is made.
        assert_eq!(
            unsafe { blob_secret("OPENAI_API_KEY", std::ptr::null(), 0) }.unwrap(),
            None
        );
        assert_eq!(
            unsafe { blob_secret("OPENAI_API_KEY", std::ptr::null(), 16) }.unwrap(),
            None,
            "a null pointer is never read, whatever the size says"
        );
        let spaces = b" \t\r\n ";
        assert_eq!(
            unsafe { blob_secret("OPENAI_API_KEY", spaces.as_ptr(), 0) }.unwrap(),
            None,
            "zero size is no key"
        );
        assert_eq!(
            unsafe { blob_secret("OPENAI_API_KEY", spaces.as_ptr(), spaces.len() as u32) }.unwrap(),
            None,
            "whitespace-only is no key"
        );
        let key = b"  sk-test-abcdef  ";
        assert_eq!(
            unsafe { blob_secret("OPENAI_API_KEY", key.as_ptr(), key.len() as u32) }.unwrap(),
            Some(Secret::new("sk-test-abcdef"))
        );
        let bad = [0xffu8, 0xfe, 0x00];
        let err = unsafe { blob_secret("OPENAI_API_KEY", bad.as_ptr(), bad.len() as u32) }.unwrap_err();
        assert!(err.contains("not text") && err.contains("OPENAI_API_KEY"), "{err}");
    }
}
