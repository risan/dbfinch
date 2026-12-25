//! Passwords in Windows Credential Manager, keyed by connection id.

use crate::config::{APP_ID, LEGACY_APP_IDS};

fn target(app_id: &str, connection_id: &str) -> String {
    format!("{app_id}:{connection_id}")
}

#[cfg(windows)]
mod imp {
    use windows::Win32::Foundation::{ERROR_NOT_FOUND, FILETIME};
    use windows::Win32::Security::Credentials::{
        CRED_FLAGS, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW,
        CredWriteW,
    };
    use windows::core::{HSTRING, PWSTR};

    /// Windows can report success and still lose a change while something else
    /// uses the vault. So this makes the change until `kept` finds it there.
    fn insist(change: impl Fn() -> Result<(), String>, kept: impl Fn() -> Result<bool, String>) -> Result<(), String> {
        for wait in [0, 5, 20, 50, 100, 200] {
            std::thread::sleep(std::time::Duration::from_millis(wait));
            change()?;

            if kept()? {
                return Ok(());
            }
        }

        Err("Credential Manager did not keep the change. Try again.".into())
    }

    pub fn save(target: &str, user: &str, password: &str) -> Result<(), String> {
        insist(
            || write(target, user, password),
            || Ok(load(target)?.as_deref() == Some(password)),
        )
    }

    pub fn delete(target: &str) -> Result<(), String> {
        insist(|| remove(target), || Ok(load(target)?.is_none()))
    }

    fn write(target: &str, user: &str, password: &str) -> Result<(), String> {
        let mut target_w: Vec<u16> = target.encode_utf16().chain(Some(0)).collect();
        let mut user_w: Vec<u16> = user.encode_utf16().chain(Some(0)).collect();
        let mut blob: Vec<u8> = password.encode_utf16().flat_map(u16::to_le_bytes).collect();

        let credential = CREDENTIALW {
            Flags: CRED_FLAGS(0),
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(target_w.as_mut_ptr()),
            Comment: PWSTR::null(),
            LastWritten: FILETIME::default(),
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            AttributeCount: 0,
            Attributes: std::ptr::null_mut(),
            TargetAlias: PWSTR::null(),
            UserName: PWSTR(user_w.as_mut_ptr()),
        };

        // SAFETY: every pointer in `credential` points into a live local buffer.
        let result = unsafe { CredWriteW(&credential, 0) };
        blob.iter_mut().for_each(|b| *b = 0);
        result.map_err(|e| format!("Could not save the password in Credential Manager: {e}"))
    }

    pub fn load(target: &str) -> Result<Option<String>, String> {
        let mut found: *mut CREDENTIALW = std::ptr::null_mut();

        // SAFETY: `found` receives a buffer owned by Windows, freed below.
        let read = unsafe { CredReadW(&HSTRING::from(target), CRED_TYPE_GENERIC, None, &mut found) };

        if let Err(error) = read {
            if error.code() == ERROR_NOT_FOUND.to_hresult() {
                return Ok(None);
            }

            return Err(format!("Could not read the password from Credential Manager: {error}"));
        }

        // SAFETY: CredReadW succeeded, so `found` points to a valid CREDENTIALW.
        let password = unsafe {
            let credential = &*found;
            let size = credential.CredentialBlobSize as usize;
            let bytes = if size == 0 {
                &[]
            } else {
                std::slice::from_raw_parts(credential.CredentialBlob, size)
            };
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            let text = String::from_utf16_lossy(&units);
            CredFree(found as *const _);
            text
        };

        Ok(Some(password))
    }

    fn remove(target: &str) -> Result<(), String> {
        // SAFETY: plain call with a valid wide string.
        match unsafe { CredDeleteW(&HSTRING::from(target), CRED_TYPE_GENERIC, None) } {
            Ok(()) => Ok(()),
            Err(error) if error.code() == ERROR_NOT_FOUND.to_hresult() => Ok(()),
            Err(error) => Err(format!("Could not delete the password: {error}")),
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn save(_: &str, _: &str, _: &str) -> Result<(), String> {
        Err("Credential Manager is only on Windows.".into())
    }

    pub fn load(_: &str) -> Result<Option<String>, String> {
        Ok(None)
    }

    pub fn delete(_: &str) -> Result<(), String> {
        Ok(())
    }
}

pub fn save_password(connection_id: &str, user: &str, password: &str) -> Result<(), String> {
    imp::save(&target(APP_ID, connection_id), user, password)
}

pub fn load_password(connection_id: &str) -> Result<Option<String>, String> {
    for app_id in [APP_ID].into_iter().chain(LEGACY_APP_IDS) {
        if let Some(password) = imp::load(&target(app_id, connection_id))? {
            return Ok(Some(password));
        }
    }

    Ok(None)
}

pub fn delete_password(connection_id: &str) -> Result<(), String> {
    // One that fails must not keep the others.
    let ids = LEGACY_APP_IDS.into_iter().chain([APP_ID]);
    let results: Vec<_> = ids.map(|id| imp::delete(&target(id, connection_id))).collect();
    results.into_iter().collect()
}

/// Copy a legacy password before deleting its old target.
pub fn migrate_password(connection_id: &str, user: &str) -> Result<(), String> {
    let destination = target(APP_ID, connection_id);
    for app_id in LEGACY_APP_IDS {
        let legacy = target(app_id, connection_id);
        let Some(password) = imp::load(&legacy)? else {
            continue;
        };

        match imp::load(&destination)? {
            None => imp::save(&destination, user, &password)?,
            Some(existing) if existing != password => continue,
            Some(_) => {}
        }

        imp::delete(&legacy)?;

        // Windows can lose it even now, and this is the last copy.
        if imp::load(&destination)?.is_none() {
            imp::save(&destination, user, &password)?;
        }
    }

    Ok(())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// Windows can lose a change while another program makes one, even after it
    /// could be read back. So a check that was disturbed starts again.
    fn in_the_vault(check: fn(&str)) {
        let path = std::env::temp_dir().join("dbfinch-vault-tests.lock");
        let turn = std::fs::File::create(path).unwrap();
        turn.lock().unwrap();

        for last in [false, false, false, true] {
            let id = format!("unit-test-{}", crate::config::new_id());
            let result = std::panic::catch_unwind(|| check(&id));
            // Also what a failed check left.
            let _ = delete_password(&id);

            match result {
                Ok(()) => return,
                Err(panic) if last => std::panic::resume_unwind(panic),
                Err(_) => {}
            }
        }
    }

    #[test]
    fn round_trips_a_password() {
        in_the_vault(|id| {
            save_password(id, "someone", "pä$$ w0rd").unwrap();
            assert_eq!(load_password(id).unwrap().as_deref(), Some("pä$$ w0rd"));
            delete_password(id).unwrap();
            assert_eq!(load_password(id).unwrap(), None);
            delete_password(id).unwrap();
        });
    }

    #[test]
    fn migrates_legacy_password_and_preserves_a_conflict() {
        in_the_vault(|id| {
            let legacy = target("jb-db-browser", id);
            imp::save(&legacy, "someone", "legacy").unwrap();
            assert_eq!(load_password(id).unwrap().as_deref(), Some("legacy"));

            migrate_password(id, "someone").unwrap();
            migrate_password(id, "someone").unwrap();
            assert_eq!(imp::load(&legacy).unwrap(), None);
            assert_eq!(imp::load(&target(APP_ID, id)).unwrap().as_deref(), Some("legacy"));

            imp::save(&legacy, "someone", "older").unwrap();
            migrate_password(id, "someone").unwrap();
            assert_eq!(imp::load(&legacy).unwrap().as_deref(), Some("older"));
            assert_eq!(load_password(id).unwrap().as_deref(), Some("legacy"));
            delete_password(id).unwrap();
            assert_eq!(load_password(id).unwrap(), None);
        });
    }

    #[test]
    fn prefers_sqldesk_password_and_keeps_a_conflicting_older_password() {
        in_the_vault(|id| {
            let sqldesk = target("sqldesk", id);
            let jb_browser = target("jb-db-browser", id);
            imp::save(&sqldesk, "someone", "recent").unwrap();
            imp::save(&jb_browser, "someone", "older").unwrap();
            assert_eq!(load_password(id).unwrap().as_deref(), Some("recent"));

            migrate_password(id, "someone").unwrap();
            assert_eq!(imp::load(&target(APP_ID, id)).unwrap().as_deref(), Some("recent"));
            assert_eq!(imp::load(&sqldesk).unwrap(), None);
            assert_eq!(imp::load(&jb_browser).unwrap().as_deref(), Some("older"));

            delete_password(id).unwrap();
            assert_eq!(load_password(id).unwrap(), None);
        });
    }
}
