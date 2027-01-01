//! Only the main-window command may present this panel. Keep the URLs native:
//! the caller stages the resulting paths on a worker, not in the WebView.
use std::path::PathBuf;

use objc2::MainThreadMarker;
use objc2_app_kit::{NSModalResponseCancel, NSModalResponseOK, NSOpenPanel};
use objc2_foundation::{NSArray, NSString, NSURL};

pub(crate) fn pick_files(folders: bool) -> Result<Vec<PathBuf>, String> {
    let mtm = MainThreadMarker::new().ok_or("Oink Drop requires the main thread")?;
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setTitle(Some(&NSString::from_str("Oink Drop")));
    panel.setCanChooseDirectories(folders);
    panel.setCanChooseFiles(!folders);
    panel.setAllowsMultipleSelection(true);
    panel.setCanCreateDirectories(false);
    panel.setResolvesAliases(false);
    let response = panel.runModal();
    if response == NSModalResponseCancel {
        return Ok(Vec::new());
    }
    if response != NSModalResponseOK {
        return Err("Oink Drop could not open the selection".into());
    }
    selected_paths(&panel.URLs())
}

fn selected_paths(urls: &NSArray<NSURL>) -> Result<Vec<PathBuf>, String> {
    // Never silently send a subset if one of the URLs cannot be resolved.
    urls.iter()
        .map(|url| {
            const INVALID: &str = "Choose local files or folders for Oink Drop";
            if !url.isFileURL()
                || url
                    .host()
                    .is_some_and(|host| !host.is_empty() && !host.to_string().eq_ignore_ascii_case("localhost"))
            {
                return Err(INVALID.to_string());
            }
            url.filePathURL()
                .and_then(|file| file.to_file_path())
                .filter(|path| path.is_absolute())
                .ok_or_else(|| INVALID.to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chooser_preserves_file_names_and_rejects_a_mixed_selection() {
        objc2::rc::autoreleasepool(|_| {
            let file = NSURL::URLWithString(&NSString::from_str("file:///sample/-a%20%23.txt")).unwrap();
            let folder = NSURL::URLWithString(&NSString::from_str("file:///sample/folder/")).unwrap();
            let link = NSURL::URLWithString(&NSString::from_str("https://example.invalid/other")).unwrap();
            let chosen = selected_paths(&NSArray::from_slice(&[&*file, &*folder])).unwrap();
            assert_eq!(
                chosen,
                [PathBuf::from("/sample/-a #.txt"), PathBuf::from("/sample/folder")]
            );
            assert!(selected_paths(&NSArray::from_slice(&[&*file, &*link])).is_err());
        });
    }
}
