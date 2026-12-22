//! Choosing a file or a folder to send. On macOS each app shows the open
//! panel itself, which takes both.

use std::path::PathBuf;

#[cfg(unix)]
use crate::i18n::tr;

/// Neither program has a dialog that takes both, so it asks which first
#[cfg(unix)]
pub fn pick(prompt: &str) -> Option<PathBuf> {
    let run = |program: &str, args: &[&str]| {
        let out = std::process::Command::new(program)
            .args(args)
            .output()
            .ok()?;
        let said = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Some((out.status.code(), said))
    };
    let (file, folder, cancel) = (tr("File"), tr("Folder"), tr("Cancel"));
    let title = format!("--title={prompt}");
    let ok = format!("--ok-label={file}");
    let extra = format!("--extra-button={folder}");
    let no = format!("--cancel-label={cancel}");
    let text = format!("--text={prompt}");
    let ask = ["--question", "--title=retail", &text, &ok, &extra, &no];
    let (code, path) = if let Some((code, said)) = run("zenity", &ask) {
        let mut args = vec!["--file-selection", title.as_str()];
        if said == folder {
            args.push("--directory");
        } else if code != Some(0) {
            return None;
        }
        run("zenity", &args)?
    } else {
        let ask = [
            "--yesnocancel",
            prompt,
            "--yes-label",
            file,
            "--no-label",
            folder,
        ];
        let kind = match run("kdialog", &ask)?.0 {
            Some(0) => "--getopenfilename",
            Some(1) => "--getexistingdirectory",
            _ => return None,
        };
        run("kdialog", &[kind, ".", "--title", prompt])?
    };
    (code == Some(0) && !path.is_empty()).then(|| PathBuf::from(path))
}

/// The folder tree with the files in it
#[cfg(windows)]
pub fn pick(prompt: &str) -> Option<PathBuf> {
    win::choose(prompt)
}

#[cfg(windows)]
mod win {
    use super::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// The folder tree with the files in it: the file dialog cannot choose a
    /// folder. On a thread of its own, which COM is set up for here.
    pub fn choose(prompt: &str) -> Option<PathBuf> {
        use windows_sys::Win32::System::Com::CoTaskMemFree;
        use windows_sys::Win32::System::Ole::{OleInitialize, OleUninitialize};
        use windows_sys::Win32::UI::Shell::{
            BIF_BROWSEINCLUDEFILES, BIF_EDITBOX, BIF_NEWDIALOGSTYLE, BIF_NONEWFOLDERBUTTON,
            BROWSEINFOW, SHBrowseForFolderW, SHGetPathFromIDListEx,
        };
        let title = wide(prompt);
        let mut buf = vec![0u16; 4096];
        // SAFETY: zero is a valid BROWSEINFOW to fill in; the buffers outlive
        // the calls, and the list is freed once
        let ok = unsafe {
            if OleInitialize(std::ptr::null()) < 0 {
                return None;
            }
            let mut info: BROWSEINFOW = std::mem::zeroed();
            info.lpszTitle = title.as_ptr();
            info.ulFlags =
                BIF_NEWDIALOGSTYLE | BIF_EDITBOX | BIF_BROWSEINCLUDEFILES | BIF_NONEWFOLDERBUTTON;
            let list = SHBrowseForFolderW(&info);
            let ok = !list.is_null()
                && SHGetPathFromIDListEx(list, buf.as_mut_ptr(), buf.len() as u32, 0) != 0;
            CoTaskMemFree(list.cast());
            OleUninitialize();
            ok
        };
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        (ok && len > 0).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..len])))
    }
}
