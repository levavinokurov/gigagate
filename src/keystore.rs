//! Encrypted storage for the GigaChat authorization keys.
//!
//! The keys are kept in a DPAPI-protected file under `%LOCALAPPDATA%\gigagate\keys.dat`.
//! DPAPI ties the encryption to the current Windows user: the file cannot be read from another
//! account or machine, and it is not plain text (unlike a value in the user environment variables).
//!
//! Up to `MAX_KEYS` (10) keys are kept: slots 1..=10. The environment variables `GIGACHAT_AUTH_KEY`
//! / `GIGACHAT_AUTH_KEY_2` … `GIGACHAT_AUTH_KEY_10` are still accepted as a fallback for the first
//! run. The terminal panel moves them into the encrypted store and removes the plain-text copies.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

/// How many keys the store and the server support.
pub const MAX_KEYS: usize = 10;

/// The environment variable (and JSON field) of a key slot: 1 → GIGACHAT_AUTH_KEY,
/// 2 → GIGACHAT_AUTH_KEY_2, … 10 → GIGACHAT_AUTH_KEY_10.
pub fn env_name(slot: usize) -> String {
    if slot <= 1 {
        "GIGACHAT_AUTH_KEY".to_string()
    } else {
        format!("GIGACHAT_AUTH_KEY_{slot}")
    }
}

const MAGIC: &[u8] = b"GCOK1\0";

/// Keys by slot: `keys[i]` is slot `i + 1`. Always `MAX_KEYS` long, so the panel can index freely.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Keys {
    pub keys: Vec<Option<String>>,
}

impl Default for Keys {
    fn default() -> Self {
        Self {
            keys: vec![None; MAX_KEYS],
        }
    }
}

impl Keys {
    pub fn any(&self) -> bool {
        self.keys.iter().any(|k| k.is_some())
    }

    /// The key of a slot (1-based); `None` when the slot is empty or out of range.
    pub fn get(&self, slot: usize) -> Option<&str> {
        slot.checked_sub(1)
            .and_then(|i| self.keys.get(i))
            .and_then(|k| k.as_deref())
    }

    /// Sets (or clears, with `None`) the key of a slot (1-based).
    pub fn set(&mut self, slot: usize, key: Option<String>) {
        if let Some(cell) = slot.checked_sub(1).and_then(|i| self.keys.get_mut(i)) {
            *cell = key;
        }
    }

    pub fn count(&self) -> usize {
        self.keys.iter().filter(|k| k.is_some()).count()
    }
}

/// `%LOCALAPPDATA%\gigagate\keys.dat` (or `%APPDATA%` if LOCALAPPDATA is not set).
pub fn path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").or_else(|| std::env::var_os("APPDATA"))?;
    Some(PathBuf::from(base).join("gigagate").join("keys.dat"))
}

/// Reads and decrypts the store. `None` means there is no readable store (missing, or it cannot be decrypted).
pub fn load() -> Option<Keys> {
    load_at(&path()?)
}

/// Encrypts and writes the store.
pub fn save(keys: &Keys) -> io::Result<()> {
    let path = path().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "нет LOCALAPPDATA"))?;
    save_at(&path, keys)
}

fn load_at(path: &Path) -> Option<Keys> {
    let bytes = std::fs::read(path).ok()?;
    let body = bytes.strip_prefix(MAGIC)?;
    let plain = dpapi::unprotect(body)?;
    let v: Value = serde_json::from_slice(&plain).ok()?;
    let mut keys = Keys::default();
    for slot in 1..=MAX_KEYS {
        let name = env_name(slot);
        if let Some(k) = v[&name].as_str().filter(|s| !s.is_empty()) {
            keys.set(slot, Some(k.to_string()));
        }
    }
    Some(keys)
}

fn save_at(path: &Path, keys: &Keys) -> io::Result<()> {
    let mut map = serde_json::Map::new();
    for slot in 1..=MAX_KEYS {
        if let Some(k) = keys.get(slot).filter(|k| !k.is_empty()) {
            map.insert(env_name(slot), json!(k));
        }
    }
    let plain = Value::Object(map).to_string();
    let encrypted = dpapi::protect(plain.as_bytes())
        .ok_or_else(|| io::Error::other("DPAPI не смог зашифровать ключи (это Windows API)"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut out = Vec::with_capacity(MAGIC.len() + encrypted.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&encrypted);
    // Write a temporary file first so a crash cannot leave a half-written store.
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, &out)?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(_) => {
            // Some Windows setups do not let rename replace an existing file.
            std::fs::write(path, &out)?;
            let _ = std::fs::remove_file(&tmp);
            Ok(())
        }
    }
}

// ---------- DPAPI ----------

#[cfg(windows)]
mod dpapi {
    use std::ffi::c_void;
    use std::ptr;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            p_data_in: *const DataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            p_data_in: *const DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;
    // Extra binding: another program of the same user cannot decrypt the blob without this value.
    const ENTROPY: &[u8] = b"gigagate/keys/v1";

    fn blob(data: &[u8]) -> DataBlob {
        DataBlob {
            cb_data: data.len() as u32,
            pb_data: data.as_ptr() as *mut u8,
        }
    }

    unsafe fn take(out: DataBlob) -> Option<Vec<u8>> {
        if out.pb_data.is_null() {
            return None;
        }
        let data = std::slice::from_raw_parts(out.pb_data, out.cb_data as usize).to_vec();
        unsafe {
            LocalFree(out.pb_data as *mut c_void);
        }
        (out.cb_data > 0).then_some(data)
    }

    pub fn protect(data: &[u8]) -> Option<Vec<u8>> {
        let input = blob(data);
        let entropy = blob(ENTROPY);
        let mut out = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        let ok = unsafe {
            CryptProtectData(
                &input,
                ptr::null(),
                &entropy,
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            None
        } else {
            unsafe { take(out) }
        }
    }

    pub fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
        let input = blob(data);
        let entropy = blob(ENTROPY);
        let mut out = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                ptr::null_mut(),
                &entropy,
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            None
        } else {
            unsafe { take(out) }
        }
    }
}

#[cfg(not(windows))]
mod dpapi {
    // The project targets Windows (GigaChat's certificate, autostart, DPAPI). On other systems the
    // server still works with environment variables.
    pub fn protect(_data: &[u8]) -> Option<Vec<u8>> {
        None
    }
    pub fn unprotect(_data: &[u8]) -> Option<Vec<u8>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn dpapi_roundtrip() {
        let data = b"GIGACHAT_AUTH_KEY test value";
        let enc = dpapi::protect(data).expect("protect");
        assert_ne!(enc, data);
        assert_eq!(dpapi::unprotect(&enc).expect("unprotect"), data);
    }

    #[cfg(windows)]
    #[test]
    fn store_roundtrip() {
        let path = std::env::temp_dir().join(format!("gco-keys-{}.dat", std::process::id()));
        let mut keys = Keys::default();
        keys.set(1, Some("one".into()));
        keys.set(2, Some("two".into()));
        keys.set(5, Some("five".into()));
        keys.set(MAX_KEYS, Some("ten".into()));
        assert_eq!(keys.count(), 4);
        save_at(&path, &keys).expect("save");
        let got = load_at(&path).expect("load");
        assert_eq!(got, keys);
        assert_eq!(got.get(1), Some("one"));
        assert_eq!(got.get(3), None);
        assert_eq!(got.get(MAX_KEYS), Some("ten"));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("tmp"));
    }

    #[test]
    fn env_names_match_slots() {
        assert_eq!(env_name(1), "GIGACHAT_AUTH_KEY");
        assert_eq!(env_name(2), "GIGACHAT_AUTH_KEY_2");
        assert_eq!(env_name(10), "GIGACHAT_AUTH_KEY_10");
        let mut keys = Keys::default();
        keys.set(0, Some("x".into()));
        keys.set(11, Some("y".into()));
        assert!(!keys.any());
        assert_eq!(keys.get(0), None);
        assert_eq!(keys.get(11), None);
    }
}
