//! Explorer's Oink Drop verb is independent of Paste as File and has no
//! clipboard state handler. A packaged session refreshes the same HKCU keys on
//! upgrades; the installer's full-uninstall commit owns their removal.
const CLASS: &str = "{C0AF4368-0FB9-4088-8878-B2DE91E1C399}";
const VERB: &str = r"Software\Classes\AllFilesystemObjects\shell\OinkDrop";

fn register<E>(ui: &str, dll: &str, mut set: impl FnMut(&str, &str, &str) -> Result<(), E>) -> Result<(), E> {
    let server = format!(r"Software\Classes\CLSID\{CLASS}\InprocServer32");
    set(&server, "", dll)?;
    set(&server, "ThreadingModel", "Apartment")?;
    set(&format!(r"{VERB}\command"), "DelegateExecute", CLASS)?;
    set(VERB, "NeverDefault", "1")?;
    set(VERB, "MultiSelectModel", "Player")?;
    set(VERB, "Icon", &format!(r#""{ui}",0"#))?;
    set(VERB, "", "Oink Drop…")
}

#[cfg(windows)]
pub(super) fn apply(ui: &std::path::Path) -> std::io::Result<()> {
    use std::io;
    use windows::{
        Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW},
        core::HSTRING,
    };
    let dll = ui.with_file_name("OinkPasteMenu.dll");
    if !dll.is_file() || !ui.with_file_name("oink-agent.exe").is_file() {
        return Err(io::ErrorKind::NotFound.into());
    }
    let ui = ui.to_str().ok_or(io::ErrorKind::InvalidData)?;
    let dll = dll.to_str().ok_or(io::ErrorKind::InvalidData)?;
    register(ui, dll, |key, name, value| {
        let value = HSTRING::from(value);
        // SAFETY: each UTF-16 allocation outlives the synchronous call, and
        // cbData includes its trailing NUL. This process runs as the user.
        let error = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(key),
                &HSTRING::from(name),
                REG_SZ.0,
                Some(value.as_ptr().cast()),
                ((value.len() + 1) * 2) as u32,
            )
        };
        if error.is_err() {
            return Err(io::Error::from_raw_os_error(error.0 as i32));
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn upgrade_rebinds_multi_selection_without_overwriting_paste_or_background_verbs() {
        let mut entries = BTreeMap::new();
        let mut upgrade = |root: &str| {
            register(
                &format!(r"{root}\oink.exe"),
                &format!(r"{root}\OinkPasteMenu.dll"),
                |key, name, value| {
                    entries.insert((key.to_owned(), name.to_owned()), value.to_owned());
                    Ok::<(), ()>(())
                },
            )
            .unwrap();
        };
        upgrade(r"C:\old");
        upgrade(r"D:\Program Files\Oink");
        let command = format!(r"{VERB}\command");
        let class = &entries[&(command.clone(), "DelegateExecute".into())];
        let server = format!(r"Software\Classes\CLSID\{class}\InprocServer32");
        assert_eq!(
            entries[&(server.clone(), String::new())],
            r"D:\Program Files\Oink\OinkPasteMenu.dll"
        );
        assert_eq!(entries[&(VERB.into(), "MultiSelectModel".into())], "Player");
        assert!(!entries.contains_key(&(command.clone(), String::new())));
        assert!(entries.keys().all(|(k, _)| k == VERB || k == &command || k == &server));
        assert!(entries.values().all(|value| !value.contains(r"C:\old")));
    }
}
