//! OS credential store for VK Music session secrets.
//! Windows uses Credential Manager (`CredWriteW` / `CredReadW` / `CredDeleteW`).
//! Non-Windows platforms use a mode-0600 JSON file under XDG/HOME config dir.

use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36 Edg/134.0.0.0";

#[cfg(windows)]
const TARGET_NAME: &str = "honeyamp-vk-music/session";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum Auth {
    /// Browser cookies from vk.ru / login.vk.ru (`remixsid` + optional `p`, `l`, `remixnsid`, `remixsuid`).
    WebCookies {
        remixsid: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        p: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        l: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remixnsid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remixsuid: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_agent: Option<String>,
    },
    /// Direct VK API access token paired with its client User-Agent.
    Token {
        access_token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_agent: Option<String>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Session {
    pub auth: Auth,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_expires_at: Option<u64>,
}

impl Session {
    pub fn user_agent(&self) -> &str {
        let custom = match &self.auth {
            Auth::WebCookies { user_agent, .. } => user_agent.as_deref(),
            Auth::Token { user_agent, .. } => user_agent.as_deref(),
        };
        custom.filter(|s| !s.trim().is_empty()).unwrap_or(DEFAULT_WEB_UA)
    }

    pub fn active_token(&self, now: u64) -> Option<&str> {
        match &self.auth {
            Auth::Token { access_token, .. } => Some(access_token.as_str()),
            Auth::WebCookies { .. } => {
                let expires = self.token_expires_at?;
                if expires > now.saturating_add(60) { self.web_token.as_deref() } else { None }
            }
        }
    }

    pub fn cookie_header(&self) -> Option<String> {
        let Auth::WebCookies { remixsid, p, l, remixnsid, remixsuid, .. } = &self.auth else { return None };
        let mut parts = vec![format!("remixsid={remixsid}")];
        for (name, val) in [("p", p), ("l", l), ("remixnsid", remixnsid), ("remixsuid", remixsuid)] {
            if let Some(v) = val.as_deref().filter(|s| !s.is_empty()) {
                parts.push(format!("{name}={v}"));
            }
        }
        Some(parts.join("; "))
    }

    /// Names of present cookies only (safe for diagnostics; never contains values).
    pub fn cookie_names(&self) -> Vec<&'static str> {
        let Auth::WebCookies { remixsid, p, l, remixnsid, remixsuid, .. } = &self.auth else { return Vec::new() };
        let mut names = Vec::new();
        if !remixsid.is_empty() {
            names.push("remixsid");
        }
        if p.as_deref().is_some_and(|s| !s.is_empty()) {
            names.push("p");
        }
        if l.as_deref().is_some_and(|s| !s.is_empty()) {
            names.push("l");
        }
        if remixnsid.as_deref().is_some_and(|s| !s.is_empty()) {
            names.push("remixnsid");
        }
        if remixsuid.as_deref().is_some_and(|s| !s.is_empty()) {
            names.push("remixsuid");
        }
        names
    }

    pub fn is_web(&self) -> bool {
        matches!(self.auth, Auth::WebCookies { .. })
    }

    /// Never expose secrets in error messages or logs.
    pub fn redact(&self, text: &str) -> String {
        let mut out = text.to_owned();
        let secrets: Vec<&str> = match &self.auth {
            Auth::WebCookies { remixsid, p, l, remixnsid, remixsuid, .. } => {
                let mut v = vec![remixsid.as_str()];
                for opt in [p, l, remixnsid, remixsuid] {
                    if let Some(s) = opt.as_deref() {
                        v.push(s);
                    }
                }
                if let Some(t) = self.web_token.as_deref() {
                    v.push(t);
                }
                v
            }
            Auth::Token { access_token, .. } => vec![access_token.as_str()],
        };
        for secret in secrets {
            if !secret.is_empty() && out.contains(secret) {
                out = out.replace(secret, "[REDACTED]");
            }
        }
        out
    }

    /// Keep serialized JSON safely under Windows Credential Manager's 2560-byte blob limit.
    pub fn serialize_bounded(&self, limit: usize) -> Result<Vec<u8>, String> {
        let bytes = serde_json::to_vec(self).map_err(|_| "Failed to serialize VK session.")?;
        if bytes.len() <= limit {
            return Ok(bytes);
        }
        let mut trimmed = self.clone();
        if let Auth::WebCookies { remixnsid, remixsuid, .. } = &mut trimmed.auth {
            *remixnsid = None;
            *remixsuid = None;
        }
        let bytes = serde_json::to_vec(&trimmed).map_err(|_| "Failed to serialize VK session.")?;
        if bytes.len() <= limit {
            return Ok(bytes);
        }
        trimmed.web_token = None;
        trimmed.token_expires_at = None;
        let bytes = serde_json::to_vec(&trimmed).map_err(|_| "Failed to serialize VK session.")?;
        if bytes.len() <= limit {
            return Ok(bytes);
        }
        Err("VK session is too large for Windows Credential Manager.".into())
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

pub fn validate_secret_value(value: &str, max_len: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_len
        && value.bytes().all(|b| b.is_ascii_graphic())
        && !value.contains([';', '"', '\\'])
}

#[cfg(windows)]
mod platform {
    use super::TARGET_NAME;
    use std::ffi::c_void;
    use std::ptr;
    use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError};
    use windows_sys::Win32::Security::Credentials::{
        CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW,
        CredFree, CredReadW, CredWriteW,
    };

    pub const MAX_BLOB: usize = CRED_MAX_CREDENTIAL_BLOB_SIZE as usize;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn load() -> Result<Option<Vec<u8>>, String> {
        let target = wide(TARGET_NAME);
        let mut ptr_cred: *mut CREDENTIALW = ptr::null_mut();
        // SAFETY: `target` is NUL-terminated UTF-16 and `ptr_cred` is valid out-pointer.
        let ok = unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut ptr_cred) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_NOT_FOUND {
                return Ok(None);
            }
            return Err("Failed to read VK session from Windows Credential Manager.".into());
        }
        if ptr_cred.is_null() {
            return Ok(None);
        }
        // SAFETY: Windows allocated `ptr_cred`; we copy the blob before calling `CredFree`.
        let bytes = unsafe {
            let cred = &*ptr_cred;
            if cred.CredentialBlob.is_null() || cred.CredentialBlobSize == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(cred.CredentialBlob, cred.CredentialBlobSize as usize).to_vec()
            }
        };
        unsafe { CredFree(ptr_cred as *const c_void) };
        Ok(Some(bytes))
    }

    pub fn save(bytes: &[u8]) -> Result<(), String> {
        if bytes.len() > MAX_BLOB {
            return Err("VK session is too large for Windows Credential Manager.".into());
        }
        let mut target = wide(TARGET_NAME);
        let mut user = wide("honeyamp-vk-music");
        let cred = CREDENTIALW {
            Flags: 0,
            Type: CRED_TYPE_GENERIC,
            TargetName: target.as_mut_ptr(),
            Comment: ptr::null_mut(),
            LastWritten: windows_sys::Win32::Foundation::FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 },
            CredentialBlobSize: bytes.len() as u32,
            CredentialBlob: bytes.as_ptr() as *mut u8,
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            AttributeCount: 0,
            Attributes: ptr::null_mut(),
            TargetAlias: ptr::null_mut(),
            UserName: user.as_mut_ptr(),
        };
        // SAFETY: All pointers remain valid for the duration of `CredWriteW`.
        let ok = unsafe { CredWriteW(&cred, 0) };
        if ok == 0 {
            return Err("Failed to store VK session in Windows Credential Manager.".into());
        }
        Ok(())
    }

    pub fn delete() -> Result<(), String> {
        let target = wide(TARGET_NAME);
        // SAFETY: `target` is NUL-terminated UTF-16.
        let ok = unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err != ERROR_NOT_FOUND {
                return Err("Failed to delete VK session from Windows Credential Manager.".into());
            }
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod platform {
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;

    pub const MAX_BLOB: usize = 2560;

    fn path() -> Result<PathBuf, String> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .ok_or("Config directory unavailable.")?;
        Ok(base.join("honeyamp-vk-music").join("session.json"))
    }

    pub fn load() -> Result<Option<Vec<u8>>, String> {
        let file = path()?;
        match fs::read(file) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err("Failed to read saved VK session.".into()),
        }
    }

    pub fn save(bytes: &[u8]) -> Result<(), String> {
        let file = path()?;
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent).map_err(|_| "Failed to create config directory.")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut handle = options.open(&file).map_err(|_| "Failed to write VK session.")?;
        handle.write_all(bytes).map_err(|_| "Failed to write VK session.")?;
        Ok(())
    }

    pub fn delete() -> Result<(), String> {
        let file = path()?;
        match fs::remove_file(file) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err("Failed to delete saved VK session.".into()),
        }
    }
}

pub fn load() -> Result<Option<Session>, String> {
    let Some(bytes) = platform::load()? else { return Ok(None) };
    if bytes.is_empty() {
        return Ok(None);
    }
    serde_json::from_slice(&bytes).map(Some).map_err(|_| "Saved VK session is corrupted. Sign in again.".into())
}

pub fn save(session: &Session) -> Result<(), String> {
    let bytes = session.serialize_bounded(platform::MAX_BLOB)?;
    platform::save(&bytes)
}

pub fn delete() -> Result<(), String> {
    platform::delete()
}
