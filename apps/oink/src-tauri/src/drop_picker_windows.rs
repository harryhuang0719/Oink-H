//! Local selections only. Neither the WebView nor the installer drop handler
//! sees these paths. The broker revalidates them before offering a transfer.
use std::path::PathBuf;
use windows::{
    Win32::{
        Foundation::ERROR_CANCELLED,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
            CoUninitialize,
        },
        UI::{
            Input::KeyboardAndMouse::GetActiveWindow,
            Shell::{
                DragFinish, DragQueryFileW, FOS_ALLOWMULTISELECT, FOS_DONTADDTORECENT, FOS_FILEMUSTEXIST,
                FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_NODEREFERENCELINKS, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS,
                FileOpenDialog, HDROP, IFileOpenDialog, SIGDN_FILESYSPATH,
            },
        },
    },
    core::w,
};

const INVALID: &str = "Choose up to 64 local files or folders. If the paths are long, try a smaller selection.";

fn selection(count: u32, mut path_at: impl FnMut(u32) -> Option<String>) -> Result<Vec<PathBuf>, String> {
    if !(1..=64).contains(&count) {
        return Err(INVALID.into());
    }
    let mut remaining = 128 * 1024usize;
    let mut paths = Vec::with_capacity(count as usize);
    for index in 0..count {
        let path = path_at(index).ok_or(INVALID)?;
        remaining = remaining.checked_sub(path.len() + 1).ok_or(INVALID)?;
        if path.contains('\0') || !std::path::Path::new(&path).is_absolute() {
            return Err(INVALID.into());
        }
        paths.push(PathBuf::from(path));
    }
    Ok(paths)
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: balances one successful STA initialization, including S_FALSE.
        unsafe { CoUninitialize() };
    }
}

pub(crate) fn pick_files(folders: bool) -> Result<Vec<PathBuf>, String> {
    // Never forward a Shell error description: providers may include filenames.
    let unavailable = |_: windows::core::Error| "Could not open the Oink Drop picker. Please try again.";
    // SAFETY: called on Tauri's UI thread. The apartment outlives the dialog
    // and its items, and GetActiveWindow only returns this thread's window.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED)
            .ok()
            .map_err(unavailable)?;
        let _apartment = Apartment;
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).map_err(unavailable)?;
        let mut options = dialog.GetOptions().map_err(unavailable)?
            | FOS_ALLOWMULTISELECT
            | FOS_FORCEFILESYSTEM
            | FOS_NOCHANGEDIR
            | FOS_DONTADDTORECENT
            | FOS_NODEREFERENCELINKS
            | FOS_PATHMUSTEXIST;
        options |= if folders { FOS_PICKFOLDERS } else { FOS_FILEMUSTEXIST };
        dialog.SetOptions(options).map_err(unavailable)?;
        dialog.SetTitle(w!("Oink Drop")).map_err(unavailable)?;
        let owner = GetActiveWindow();
        if let Err(error) = dialog.Show((!owner.is_invalid()).then_some(owner)) {
            if error.code() == ERROR_CANCELLED.to_hresult() {
                return Ok(Vec::new());
            }
            return Err(unavailable(error).into());
        }
        let items = dialog.GetResults().map_err(|_| INVALID)?;
        selection(items.GetCount().map_err(|_| INVALID)?, |index| {
            let item = items.GetItemAt(index).ok()?;
            let raw = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let path = String::from_utf16(raw.as_wide()).ok();
            CoTaskMemFree(Some(raw.0.cast()));
            path
        })
    }
}

/// Takes ownership of the shell-provided WM_DROPFILES payload, not an OLE
/// STGMEDIUM. Never consult the clipboard, including when a path is invalid.
pub(crate) unsafe fn take_drop(drop: HDROP) -> Result<Vec<PathBuf>, String> {
    let mut buffer = Vec::new();
    // SAFETY: WM_DROPFILES transfers this handle to the receiving window.
    // The second query includes space for NUL and must return the exact size.
    unsafe {
        let paths = selection(DragQueryFileW(drop, u32::MAX, None), |index| {
            let length = DragQueryFileW(drop, index, None);
            if !(1..32768).contains(&length) {
                return None;
            }
            buffer.resize(length as usize + 1, 0);
            if DragQueryFileW(drop, index, Some(&mut buffer)) != length {
                return None;
            }
            String::from_utf16(&buffer[..length as usize]).ok()
        });
        DragFinish(drop);
        paths
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_paths_keep_order_and_invalid_items_never_stage_a_partial_selection() {
        let files = [r"C:\项目\file with spaces", r"\\server\share\folder"];
        let paths = selection(2, |i| Some(files[i as usize].into())).unwrap();
        assert_eq!(paths, files.map(PathBuf::from));
        for bad in [None, Some("relative"), Some("D:relative"), Some("C:\\bad\0file")] {
            let failure = selection(2, |i| {
                if i == 0 {
                    Some(files[0].into())
                } else {
                    bad.map(String::from)
                }
            });
            assert!(!failure.unwrap_err().contains(files[0]));
        }
    }

    #[test]
    fn rejects_oversized_selections_before_enumeration_and_budgets_utf8_with_nuls() {
        for count in [0, 65, u32::MAX] {
            assert!(selection(count, |_| panic!("invalid item count")).is_err());
        }
        let path = format!("C:\\{}x", "文".repeat(681));
        assert_eq!(path.len() + 1, 2048);
        assert!(selection(64, |_| Some(path.clone())).is_ok());
        assert!(selection(64, |_| Some(format!("{path}x"))).is_err());
    }
}
