use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    XChaCha20Poly1305, XNonce,
};
use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::Zeroizing;

pub type Key = Zeroizing<[u8; 32]>;

pub const DATABASE_INFO: &str = "vistta.db.v1";
pub const CHUNK_INFO: &str = "vistta.chunk.v1";

const NONCE_SIZE: usize = 24;
const TAG_SIZE: usize = 16;

pub fn random_key() -> Result<Key, String> {
    let mut key = Zeroizing::new([0u8; 32]);
    getrandom::getrandom(key.as_mut()).map_err(|error| error.to_string())?;
    Ok(key)
}

/// HKDF-SHA256 with the partition ID as salt. `info` separates the database key from the chunk key.
pub fn derive(master: &Key, partition: &str, info: &str) -> Key {
    let hkdf = Hkdf::<Sha256>::new(Some(partition.as_bytes()), master.as_ref());
    let mut key = Zeroizing::new([0u8; 32]);
    hkdf.expand(info.as_bytes(), key.as_mut())
        .expect("32 bytes is a valid HKDF-SHA256 output length");
    key
}

/// Output: a 24-byte random nonce, then the ciphertext and its tag. The chunk ID is the associated data.
pub fn seal_chunk(key: &Key, chunk_id: &str, plain: &[u8]) -> Result<Vec<u8>, String> {
    let mut nonce = [0u8; NONCE_SIZE];
    getrandom::getrandom(&mut nonce).map_err(|error| error.to_string())?;
    let sealed = XChaCha20Poly1305::new(key.as_ref().into())
        .encrypt(XNonce::from_slice(&nonce), Payload { msg: plain, aad: chunk_id.as_bytes() })
        .map_err(|_| "Chunk encryption failed".to_string())?;
    Ok([nonce.as_slice(), &sealed].concat())
}

pub fn open_chunk(key: &Key, chunk_id: &str, sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>, String> {
    if sealed.len() < NONCE_SIZE + TAG_SIZE {
        return Err("Chunk is too short".into());
    }
    XChaCha20Poly1305::new(key.as_ref().into())
        .decrypt(
            XNonce::from_slice(&sealed[..NONCE_SIZE]),
            Payload { msg: &sealed[NONCE_SIZE..], aad: chunk_id.as_bytes() },
        )
        .map(Zeroizing::new)
        .map_err(|_| "Chunk authentication failed".to_string())
}

pub fn hex(bytes: &[u8]) -> Zeroizing<String> {
    let mut text = Zeroizing::new(String::with_capacity(bytes.len() * 2));
    for byte in bytes {
        text.push(char::from_digit((byte >> 4) as u32, 16).unwrap_or('0'));
        text.push(char::from_digit((byte & 15) as u32, 16).unwrap_or('0'));
    }
    text
}

#[cfg(windows)]
mod keystore {
    use super::Key;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::{GetLastError, LocalFree},
        Security::Cryptography::{
            CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        },
    };
    use zeroize::{Zeroize, Zeroizing};

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 }
    }

    /// DPAPI for the current Windows user. `entropy` binds the blob to one partition.
    pub fn wrap(key: &Key, entropy: &[u8]) -> Result<Vec<u8>, String> {
        let input = blob(key.as_ref());
        let extra = blob(entropy);
        let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: null_mut() };
        let ok = unsafe {
            CryptProtectData(&input, null(), &extra, null(), null(), CRYPTPROTECT_UI_FORBIDDEN, &mut output)
        };
        if ok == 0 {
            return Err(format!("CryptProtectData failed ({})", unsafe { GetLastError() }));
        }
        let wrapped = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
        unsafe { LocalFree(output.pbData as _) };
        Ok(wrapped)
    }

    pub fn unwrap(wrapped: &[u8], entropy: &[u8]) -> Result<Key, String> {
        let input = blob(wrapped);
        let extra = blob(entropy);
        let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: null_mut() };
        let ok = unsafe {
            CryptUnprotectData(&input, null_mut(), &extra, null(), null(), CRYPTPROTECT_UI_FORBIDDEN, &mut output)
        };
        if ok == 0 {
            return Err(format!("CryptUnprotectData failed ({})", unsafe { GetLastError() }));
        }
        let plain = unsafe { std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize) };
        let result = if plain.len() == 32 {
            let mut key = Zeroizing::new([0u8; 32]);
            key.copy_from_slice(plain);
            Ok(key)
        } else {
            Err("Unwrapped key has the wrong length".to_string())
        };
        plain.zeroize();
        unsafe { LocalFree(output.pbData as _) };
        result
    }
}

/// The Android Keystore through the plugin's Kotlin class. It refuses while the device has no secure lock screen.
#[cfg(target_os = "android")]
mod keystore {
    use super::Key;
    use serde::{Deserialize, Serialize};
    use std::sync::OnceLock;
    use tauri::{plugin::PluginHandle, Wry};
    use zeroize::{Zeroize, Zeroizing};

    static HANDLE: OnceLock<PluginHandle<Wry>> = OnceLock::new();

    #[derive(Serialize)]
    struct Args<'a> {
        data: &'a str,
        entropy: &'a str,
    }

    #[derive(Deserialize)]
    struct Data {
        data: String,
    }

    #[derive(Deserialize)]
    struct Available {
        available: bool,
    }

    pub fn set_handle(handle: PluginHandle<Wry>) {
        let _ = HANDLE.set(handle);
    }

    fn run<T: serde::de::DeserializeOwned>(command: &str, payload: impl Serialize) -> Result<T, String> {
        HANDLE
            .get()
            .ok_or_else(|| "The Android keystore is not registered".to_string())?
            .run_mobile_plugin(command, payload)
            .map_err(|error| error.to_string())
    }

    pub struct NetworkTrust {
        pub cleartext: bool,
        pub certificates: Vec<Vec<u8>>,
    }

    /// What the app's network security configuration accepts for a host, which the webview also follows.
    pub fn network_trust(host: &str) -> Result<NetworkTrust, String> {
        #[derive(Deserialize)]
        struct Trust {
            cleartext: bool,
            certificates: Vec<String>,
        }
        let trust: Trust = run("trust", serde_json::json!({ "host": host }))?;
        let certificates = trust.certificates.iter().map(|text| super::unhex(text)).collect::<Result<_, _>>()?;
        Ok(NetworkTrust { cleartext: trust.cleartext, certificates })
    }

    pub fn available() -> bool {
        run::<Available>("available", serde_json::json!({})).map(|result| result.available).unwrap_or(false)
    }

    pub fn wrap(key: &Key, entropy: &[u8]) -> Result<Vec<u8>, String> {
        let data = super::hex(key.as_ref());
        let entropy = super::hex(entropy);
        let result: Data = run("wrap", Args { data: &data, entropy: &entropy })?;
        super::unhex(&result.data)
    }

    pub fn unwrap(wrapped: &[u8], entropy: &[u8]) -> Result<Key, String> {
        let data = super::hex(wrapped);
        let entropy = super::hex(entropy);
        let mut result: Data = run("unwrap", Args { data: &data, entropy: &entropy })?;
        let plain = super::unhex(&result.data).map(Zeroizing::new);
        result.data.zeroize();
        let plain = plain?;
        if plain.len() != 32 {
            return Err("Unwrapped key has the wrong length".to_string());
        }
        let mut key = Zeroizing::new([0u8; 32]);
        key.copy_from_slice(&plain);
        Ok(key)
    }
}

#[cfg(windows)]
pub fn keystore_available() -> bool {
    true
}

#[cfg(target_os = "android")]
pub use keystore::{available as keystore_available, network_trust, set_handle as set_android_handle};

/// The macOS Keychain or the Linux Secret Service holds one random wrapping key for the app. Each partition key is
/// sealed with XChaCha20-Poly1305: a 24-byte nonce, then the ciphertext and its tag, with `entropy` as the
/// associated data.
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod keystore {
    use super::{Key, NONCE_SIZE, TAG_SIZE};
    use chacha20poly1305::{
        aead::{Aead, KeyInit, Payload},
        XChaCha20Poly1305, XNonce,
    };
    use keyring::{Entry, Error};
    use std::sync::OnceLock;
    use zeroize::Zeroizing;

    const ACCOUNT: &str = "wrapping-key.v1";
    static SERVICE: OnceLock<String> = OnceLock::new();

    /// The app identifier names the keystore entry, so apps with different identifiers do not share it.
    pub fn set_service(identifier: &str) {
        let _ = SERVICE.set(format!("{identifier}.device-engine"));
    }

    fn entry() -> Result<Entry, Error> {
        Entry::new(SERVICE.get().map(String::as_str).unwrap_or("vistta.device-engine"), ACCOUNT)
    }

    fn to_key(secret: Vec<u8>) -> Result<Key, String> {
        let secret = Zeroizing::new(secret);
        if secret.len() != 32 {
            return Err("The keystore wrapping key has the wrong length".to_string());
        }
        let mut key = Zeroizing::new([0u8; 32]);
        key.copy_from_slice(&secret);
        Ok(key)
    }

    fn wrapping_key(create: bool) -> Result<Key, String> {
        let entry = entry().map_err(|error| error.to_string())?;
        match entry.get_secret() {
            Ok(secret) => to_key(secret),
            Err(Error::NoEntry) if create => {
                let key = super::random_key()?;
                entry.set_secret(key.as_ref()).map_err(|error| error.to_string())?;
                // Another process can store its key first; read back the stored one.
                to_key(entry.get_secret().map_err(|error| error.to_string())?)
            }
            Err(Error::NoEntry) => Err("The keystore wrapping key is missing".to_string()),
            Err(error) => Err(error.to_string()),
        }
    }

    pub fn available() -> bool {
        entry().is_ok_and(|entry| matches!(entry.get_secret(), Ok(_) | Err(Error::NoEntry)))
    }

    pub fn wrap(key: &Key, entropy: &[u8]) -> Result<Vec<u8>, String> {
        let wrapping = wrapping_key(true)?;
        let mut nonce = [0u8; NONCE_SIZE];
        getrandom::getrandom(&mut nonce).map_err(|error| error.to_string())?;
        let sealed = XChaCha20Poly1305::new(wrapping.as_ref().into())
            .encrypt(XNonce::from_slice(&nonce), Payload { msg: key.as_ref(), aad: entropy })
            .map_err(|_| "Key wrapping failed".to_string())?;
        Ok([nonce.as_slice(), &sealed].concat())
    }

    pub fn unwrap(wrapped: &[u8], entropy: &[u8]) -> Result<Key, String> {
        if wrapped.len() < NONCE_SIZE + TAG_SIZE {
            return Err("Wrapped key is too short".into());
        }
        let wrapping = wrapping_key(false)?;
        let plain = XChaCha20Poly1305::new(wrapping.as_ref().into())
            .decrypt(XNonce::from_slice(&wrapped[..NONCE_SIZE]), Payload { msg: &wrapped[NONCE_SIZE..], aad: entropy })
            .map(Zeroizing::new)
            .map_err(|_| "Wrapped key authentication failed".to_string())?;
        to_key(plain.to_vec())
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use keystore::{available as keystore_available, set_service as set_keystore_service};

#[cfg(not(any(windows, target_os = "android", target_os = "macos", target_os = "linux")))]
mod keystore {
    use super::Key;

    pub fn wrap(_key: &Key, _entropy: &[u8]) -> Result<Vec<u8>, String> {
        Err(super::UNAVAILABLE.into())
    }

    pub fn unwrap(_wrapped: &[u8], _entropy: &[u8]) -> Result<Key, String> {
        Err(super::UNAVAILABLE.into())
    }
}

#[cfg(not(any(windows, target_os = "android", target_os = "macos", target_os = "linux")))]
const UNAVAILABLE: &str = "No supported OS keystore on this platform";

#[cfg(not(any(windows, target_os = "android", target_os = "macos", target_os = "linux")))]
pub fn keystore_available() -> bool {
    false
}

pub use keystore::{unwrap, wrap};

/// The inverse of `hex`. Accepts upper and lower case.
pub fn unhex(text: &str) -> Result<Vec<u8>, String> {
    if text.len() % 2 != 0 {
        return Err("Hex text has an odd length".into());
    }
    text.as_bytes()
        .chunks(2)
        .map(|pair| {
            let high = (pair[0] as char).to_digit(16);
            let low = (pair[1] as char).to_digit(16);
            match (high, low) {
                (Some(high), Some(low)) => Ok((high * 16 + low) as u8),
                _ => Err("Hex text has an invalid digit".to_string()),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_separate_keys_per_partition_and_purpose() {
        let master = random_key().unwrap();
        let database = derive(&master, "a", DATABASE_INFO);
        assert_eq!(*database, *derive(&master, "a", DATABASE_INFO));
        assert_ne!(*database, *derive(&master, "a", CHUNK_INFO));
        assert_ne!(*database, *derive(&master, "b", DATABASE_INFO));
    }

    #[test]
    fn chunks_are_bound_to_their_id() {
        let key = random_key().unwrap();
        let sealed = seal_chunk(&key, "file:1:0", b"chunk content").unwrap();
        assert!(!sealed.windows(5).any(|window| window == b"chunk"));
        assert_eq!(open_chunk(&key, "file:1:0", &sealed).unwrap().as_slice(), b"chunk content");
        assert!(open_chunk(&key, "file:1:1", &sealed).is_err());
        assert!(open_chunk(&random_key().unwrap(), "file:1:0", &sealed).is_err());
        let mut tampered = sealed.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(open_chunk(&key, "file:1:0", &tampered).is_err());
        assert!(open_chunk(&key, "file:1:0", &sealed[..20]).is_err());
    }

    #[test]
    fn formats_lowercase_hex() {
        assert_eq!(hex(&[0, 15, 16, 255]).as_str(), "000f10ff");
    }

    #[test]
    fn parses_hex() {
        assert_eq!(unhex("000f10FF").unwrap(), vec![0, 15, 16, 255]);
        assert!(unhex("abc").is_err());
        assert!(unhex("zz").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn keystore_wrap_is_bound_to_the_partition() {
        let key = random_key().unwrap();
        let wrapped = wrap(&key, b"partition-a").unwrap();
        assert!(!wrapped.windows(32).any(|window| window == key.as_ref()));
        assert_eq!(*unwrap(&wrapped, b"partition-a").unwrap(), *key);
        assert!(unwrap(&wrapped, b"partition-b").is_err());
    }
}
