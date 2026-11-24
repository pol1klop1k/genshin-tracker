//! Хранение cookie HoYoLAB под DPAPI: расшифровать файл может только тот же
//! пользователь Windows на том же компьютере.

use std::path::Path;

use anyhow::{bail, Context, Result};
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB};

use crate::hoyolab::Credentials;

fn protect(data: &[u8]) -> Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptProtectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out).context("CryptProtectData")?;
        let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(out.pbData as _)));
        Ok(bytes)
    }
}

fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out).context("CryptUnprotectData")?;
        let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(out.pbData as _)));
        Ok(bytes)
    }
}

pub fn save(path: &Path, creds: &Credentials) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, protect(creds.to_storage().as_bytes())?).with_context(|| format!("запись {}", path.display()))
}

/// `Ok(None)` — cookie ещё не сохранялись.
pub fn load(path: &Path) -> Result<Option<Credentials>> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = unprotect(&std::fs::read(path)?).context("не удалось расшифровать сохранённые cookie")?;
    let text = String::from_utf8(raw).context("сохранённые cookie повреждены")?;
    match Credentials::parse(&text) {
        Some(c) => Ok(Some(c)),
        None => bail!("сохранённые cookie повреждены"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_through_dpapi() {
        let creds = Credentials::parse("ltuid_v2=42; ltoken_v2=v2_token; ltmid_v2=mid").unwrap();
        let path = std::env::temp_dir().join(format!("gt-secret-test-{}.bin", std::process::id()));
        save(&path, &creds).unwrap();
        let raw = std::fs::read(&path).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("v2_token"), "на диске не должно быть открытого токена");
        let back = load(&path).unwrap().unwrap();
        std::fs::remove_file(&path).ok();
        assert_eq!(back, creds);
    }
}
