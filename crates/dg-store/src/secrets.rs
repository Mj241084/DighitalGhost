//! Secret storage: DPAPI on Windows behind a platform-neutral trait (§4.3).

use dg_types::{DgError, Result};
use rusqlite::{Connection, params};
use zeroize::Zeroizing;

/// Abstraction over secret encryption/decryption (§4.3).
pub trait SecretStore: Send + Sync {
    /// Encrypts and stores a secret.
    fn put(&self, conn: &Connection, id: &str, plaintext: &str) -> Result<()>;
    /// Decrypts a stored secret into zeroizing memory.
    fn get(&self, conn: &Connection, id: &str) -> Result<Zeroizing<String>>;
    /// Deletes a stored secret.
    fn delete(&self, conn: &Connection, id: &str) -> Result<()>;
}

fn now_ms() -> i64 {
    dg_types::now_ms()
}

/// Windows DPAPI secret store using `CryptProtectData` / `CryptUnprotectData`.
#[cfg(windows)]
pub struct DpapiSecretStore;

#[cfg(windows)]
impl DpapiSecretStore {
    /// Encrypts plaintext with the current user's DPAPI key.
    pub fn encrypt(plaintext: &[u8]) -> Result<Vec<u8>> {
        use windows::Win32::Foundation::LocalFree;
        use windows::Win32::Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
        };

        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: plaintext.len() as u32,
            pbData: plaintext.as_ptr() as *mut u8,
        };
        let mut out_blob = CRYPT_INTEGER_BLOB::default();

        // SAFETY: `in_blob` points to valid slice memory for the duration of the call;
        // `out_blob` is allocated by DPAPI and freed with `LocalFree`.
        unsafe {
            CryptProtectData(
                &in_blob,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
            .map_err(|e| DgError::Secret(format!("CryptProtectData failed: {e}")))?;

            let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
            let encrypted = slice.to_vec();
            let _ = LocalFree(windows::Win32::Foundation::HLOCAL(out_blob.pbData as _));
            Ok(encrypted)
        }
    }

    /// Decrypts DPAPI ciphertext into zeroizing memory.
    pub fn decrypt(ciphertext: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
        use windows::Win32::Foundation::LocalFree;
        use windows::Win32::Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
        };

        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: ciphertext.len() as u32,
            pbData: ciphertext.as_ptr() as *mut u8,
        };
        let mut out_blob = CRYPT_INTEGER_BLOB::default();

        // SAFETY: `in_blob` points to valid slice memory; `out_blob` is allocated by DPAPI,
        // copied into a `Zeroizing<Vec<u8>>`, zeroed, and freed with `LocalFree`.
        unsafe {
            CryptUnprotectData(
                &in_blob,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
            .map_err(|e| DgError::Secret(format!("CryptUnprotectData failed: {e}")))?;

            let slice = std::slice::from_raw_parts_mut(out_blob.pbData, out_blob.cbData as usize);
            let decrypted = Zeroizing::new(slice.to_vec());
            zeroize::Zeroize::zeroize(slice);
            let _ = LocalFree(windows::Win32::Foundation::HLOCAL(out_blob.pbData as _));
            Ok(decrypted)
        }
    }
}

#[cfg(windows)]
impl SecretStore for DpapiSecretStore {
    fn put(&self, conn: &Connection, id: &str, plaintext: &str) -> Result<()> {
        let ct = Self::encrypt(plaintext.as_bytes())?;
        conn.execute(
            "INSERT INTO secrets(id, ciphertext, created_at) VALUES(?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET ciphertext = excluded.ciphertext",
            params![id, ct, now_ms()],
        )
        .map_err(|e| DgError::Storage(e.to_string()))?;
        Ok(())
    }

    fn get(&self, conn: &Connection, id: &str) -> Result<Zeroizing<String>> {
        let ct: Vec<u8> = conn
            .query_row(
                "SELECT ciphertext FROM secrets WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .map_err(|e| DgError::Storage(e.to_string()))?;
        let raw = Self::decrypt(&ct)?;
        let s = String::from_utf8(raw.to_vec())
            .map_err(|e| DgError::Secret(format!("invalid utf-8 in secret: {e}")))?;
        Ok(Zeroizing::new(s))
    }

    fn delete(&self, conn: &Connection, id: &str) -> Result<()> {
        conn.execute("DELETE FROM secrets WHERE id = ?1", params![id])
            .map_err(|e| DgError::Storage(e.to_string()))?;
        Ok(())
    }
}

/// Fallback store for non-Windows builds (XOR-free, base64 only, never used on Windows).
#[cfg(not(windows))]
pub struct PlainSecretStore;

#[cfg(not(windows))]
impl SecretStore for PlainSecretStore {
    fn put(&self, conn: &Connection, id: &str, plaintext: &str) -> Result<()> {
        conn.execute(
            "INSERT INTO secrets(id, ciphertext, created_at) VALUES(?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET ciphertext = excluded.ciphertext",
            params![id, plaintext.as_bytes(), now_ms()],
        )
        .map_err(|e| DgError::Storage(e.to_string()))?;
        Ok(())
    }

    fn get(&self, conn: &Connection, id: &str) -> Result<Zeroizing<String>> {
        let ct: Vec<u8> = conn
            .query_row(
                "SELECT ciphertext FROM secrets WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .map_err(|e| DgError::Storage(e.to_string()))?;
        Ok(Zeroizing::new(String::from_utf8_lossy(&ct).into_owned()))
    }

    fn delete(&self, conn: &Connection, id: &str) -> Result<()> {
        conn.execute("DELETE FROM secrets WHERE id = ?1", params![id])
            .map_err(|e| DgError::Storage(e.to_string()))?;
        Ok(())
    }
}

/// Returns the platform secret store.
#[must_use]
pub fn platform_secret_store() -> std::sync::Arc<dyn SecretStore> {
    #[cfg(windows)]
    {
        std::sync::Arc::new(DpapiSecretStore)
    }
    #[cfg(not(windows))]
    {
        std::sync::Arc::new(PlainSecretStore)
    }
}
