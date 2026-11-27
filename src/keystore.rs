//! Encrypted storage for the GigaChat authorization keys.
//!
//! The keys are kept in a DPAPI-protected file under `%LOCALAPPDATA%\gigachat-openai\keys.dat`.
//! DPAPI ties the encryption to the current Windows user: the file cannot be read from another
//! account or machine, and it is not plain text (unlike a value in the user environment variables).
//!
//! The environment variables `GIGACHAT_AUTH_KEY` / `GIGACHAT_AUTH_KEY_2` are still accepted as a
//! fallback for the first run. The terminal panel moves them into the encrypted store and removes
//! the plain-text copies.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

pub const KEY1: &str = "GIGACHAT_AUTH_KEY";
pub const KEY2: &str = "GIGACHAT_AUTH_KEY_2";

const MAGIC: &[u8] = b"GCOK1\0";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Keys {
    pub key1: Option<String>,
    pub key2: Option<String>,
}

impl Keys {
    pub fn any(&self) -> bool {
        self.key1.is_some() || self.key2.is_some()
    }
}

/// `%LOCALAPPDATA%\gigachat-openai\keys.dat` (or `%APPDATA%` if LOCALAPPDATA is not set).
pub fn path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").or_else(|| std::env::var_os("APPDATA"))?;
    Some(PathBuf::from(base).join("gigachat-openai").join("keys.dat"))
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
    Some(Keys {
        key1: v[KEY1].as_str().filter(|s| !s.is_empty()).map(String::from),
        key2: v[KEY2].as_str().filter(|s| !s.is_empty()).map(String::from),
    })
}

fn save_at(path: &Path, keys: &Keys) -> io::Result<()> {
    let mut map = serde_json::Map::new();
    if let Some(k) = &keys.key1 {
        if !k.is_empty() {
            map.insert(KEY1.to_string(), json!(k));
        }
    }
    if let Some(k) = &keys.key2 {
        if !k.is_empty() {
            map.insert(KEY2.to_string(), json!(k));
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
    const ENTROPY: &[u8] = b"gigachat-openai/keys/v1";

    fn blob(data: &[u8]) -> DataBlob {
        DataBlob {
            cb_data: data.len() as u32,
            pb_data: data.as_ptr() as *mut u8,
        }
    }

    unsafe fn take(out: DataBlob) -> Option<Vec<u8>> {
        if out.pb_data.is_null() || out.cb_data == 0 {
            return None;
        }
        let data = std::slice::from_raw_parts(out.pb_data, out.cb_data as usize).to_vec();
        unsafe {
            LocalFree(out.pb_data as *mut c_void);
        }
        Some(data)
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
        let keys = Keys {
            key1: Some("one".into()),
            key2: Some("two".into()),
        };
        save_at(&path, &keys).expect("save");
        let got = load_at(&path).expect("load");
        assert_eq!(got, keys);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("tmp"));
    }
}
