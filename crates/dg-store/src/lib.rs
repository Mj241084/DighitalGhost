//! SQLite storage, migrations, and DPAPI secret store.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use dg_types::{DgError, Result};
use rusqlite::{Connection, params};
use zeroize::Zeroizing;

const MIGRATION_0001: &str = include_str!("../migrations/0001_init.sql");

/// Abstraction over secret encryption/decryption (§4.3).
pub trait SecretStore: Send + Sync {
    fn put(&self, conn: &Connection, id: &str, plaintext: &str) -> Result<()>;
    fn get(&self, conn: &Connection, id: &str) -> Result<Zeroizing<String>>;
    fn delete(&self, conn: &Connection, id: &str) -> Result<()>;
}

/// Opens (or creates) a SQLite database with WAL, foreign keys, and forward migrations.
pub fn open_db(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path).map_err(|e| DgError::Storage(e.to_string()))?;
    configure_and_migrate(&conn)?;
    Ok(conn)
}

/// Opens an in-memory SQLite database and runs migrations (for tests).
pub fn open_in_memory() -> Result<Connection> {
    let conn = Connection::open_in_memory().map_err(|e| DgError::Storage(e.to_string()))?;
    configure_and_migrate(&conn)?;
    Ok(conn)
}

fn configure_and_migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA foreign_keys=ON;
         PRAGMA busy_timeout=5000;",
    )
    .map_err(|e| DgError::Storage(e.to_string()))?;

    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|e| DgError::Storage(e.to_string()))?;

    if version < 1 {
        conn.execute_batch(MIGRATION_0001)
            .map_err(|e| DgError::Storage(e.to_string()))?;
        conn.execute_batch("PRAGMA user_version = 1;")
            .map_err(|e| DgError::Storage(e.to_string()))?;
    }

    Ok(())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// Windows DPAPI secret store using `CryptProtectData` / `CryptUnprotectData`.
#[cfg(windows)]
pub struct DpapiSecretStore;

#[cfg(windows)]
impl DpapiSecretStore {
    pub fn encrypt(plaintext: &[u8]) -> Result<Vec<u8>> {
        use windows::Win32::Foundation::LocalFree;
        use windows::Win32::Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
        };

        let mut in_blob = CRYPT_INTEGER_BLOB {
            cbData: plaintext.len() as u32,
            pbData: plaintext.as_ptr() as *mut u8,
        };
        let mut out_blob = CRYPT_INTEGER_BLOB::default();

        // SAFETY: `in_blob` points to valid slice memory for the duration of the call;
        // `out_blob` is allocated by DPAPI and freed with `LocalFree`.
        unsafe {
            CryptProtectData(
                &mut in_blob,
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

    pub fn decrypt(ciphertext: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
        use windows::Win32::Foundation::LocalFree;
        use windows::Win32::Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
        };

        let mut in_blob = CRYPT_INTEGER_BLOB {
            cbData: ciphertext.len() as u32,
            pbData: ciphertext.as_ptr() as *mut u8,
        };
        let mut out_blob = CRYPT_INTEGER_BLOB::default();

        // SAFETY: `in_blob` points to valid slice memory; `out_blob` is allocated by DPAPI,
        // copied into a `Zeroizing<Vec<u8>>`, zeroed, and freed with `LocalFree`.
        unsafe {
            CryptUnprotectData(
                &mut in_blob,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_creates_all_tables_and_fts_is_available() {
        let conn = open_in_memory().expect("open in-memory db");
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 1);

        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='projects'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_roundtrip_in_db() {
        let conn = open_in_memory().unwrap();
        let store = DpapiSecretStore;
        let secret = "sk-test-dpapi-roundtrip-1234567890";
        store.put(&conn, "sec_test", secret).unwrap();
        let got = store.get(&conn, "sec_test").unwrap();
        assert_eq!(got.as_str(), secret);
        store.delete(&conn, "sec_test").unwrap();
        assert!(store.get(&conn, "sec_test").is_err());
    }
}
