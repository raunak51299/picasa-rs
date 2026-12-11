//! Move files to the Windows Recycle Bin through the shell.

use std::path::Path;

use anyhow::{Result, bail};

/// Flags for the shell delete: recycle when possible, and let the shell
/// ask before permanently deleting anything that cannot be recycled
/// (network/removable drives, files too large for the bin).
///
/// `FOF_NOCONFIRMATION` must NOT be set: it answers "Yes to All" to every
/// dialog, and on modern Windows it suppresses the `FOF_WANTNUKEWARNING`
/// prompt despite the documentation saying the warning partially overrides
/// it — un-recyclable files would be destroyed permanently without asking.
/// Without it, ordinary recycles stay silent (the OS-level delete
/// confirmation is off by default) while permanent deletions still prompt.
#[cfg(windows)]
fn delete_flags() -> u16 {
    use windows_sys::Win32::UI::Shell::{
        FOF_ALLOWUNDO, FOF_NOERRORUI, FOF_SILENT, FOF_WANTNUKEWARNING,
    };
    (FOF_ALLOWUNDO | FOF_SILENT | FOF_NOERRORUI | FOF_WANTNUKEWARNING) as u16
}

/// Send `path` to the Recycle Bin. The shell handles the move so the file can
/// still be restored from Explorer; the operation is silent because the viewer
/// already asked for confirmation.
pub fn move_to_recycle_bin(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::{FO_DELETE, SHFILEOPSTRUCTW, SHFileOperationW};

        let from = wide_path(path)?;
        let mut operation = SHFILEOPSTRUCTW {
            wFunc: FO_DELETE,
            pFrom: from.as_ptr(),
            fFlags: delete_flags(),
            ..Default::default()
        };

        // SAFETY: `from` is a live, double-NUL-terminated UTF-16 buffer and the
        // struct points only at it for the duration of the call.
        let code = unsafe { SHFileOperationW(&mut operation) };
        if code != 0 {
            bail!("the shell could not move the file to the Recycle Bin (code {code})");
        }
        if operation.fAnyOperationsAborted != 0 {
            bail!("moving the file to the Recycle Bin was cancelled");
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        let _ = path;
        bail!("the Recycle Bin is only available on Windows")
    }
}

#[cfg(windows)]
fn wide_path(path: &Path) -> Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        bail!("the path contains an interior NUL character");
    }
    wide.push(0);
    wide.push(0);
    Ok(wide)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[cfg(windows)]
    #[test]
    fn shell_paths_are_double_nul_terminated() {
        let encoded = wide_path(&PathBuf::from(r"C:\Photos\holiday.jpg")).unwrap();
        assert_eq!(&encoded[encoded.len() - 2..], &[0, 0]);
        assert_eq!(encoded.iter().filter(|unit| **unit == 0).count(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn delete_flags_never_auto_confirm_permanent_deletion() {
        use windows_sys::Win32::UI::Shell::{
            FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_WANTNUKEWARNING,
        };
        let flags = delete_flags();
        // Files that cannot be recycled (network/removable/oversized) must
        // prompt via the nuke warning instead of vanishing permanently.
        // FOF_NOCONFIRMATION answers Yes toAll and suppresses that warning
        // on modern Windows, so it must never be set here.
        assert_eq!(flags & FOF_NOCONFIRMATION as u16, 0);
        assert_ne!(flags & FOF_ALLOWUNDO as u16, 0);
        assert_ne!(flags & FOF_WANTNUKEWARNING as u16, 0);
    }

    #[test]
    fn missing_files_report_a_shell_error() {
        let path =
            std::env::temp_dir().join(format!("picasa-rs-missing-{}.jpg", std::process::id()));
        let error = move_to_recycle_bin(&path).unwrap_err();
        assert!(
            format!("{error:#}").contains("Recycle Bin")
                || format!("{error:#}").contains("cancelled"),
            "unexpected error: {error:#}"
        );
    }
}
