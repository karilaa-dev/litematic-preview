use std::{ffi::OsString, mem::size_of, os::windows::ffi::OsStringExt, path::PathBuf};
use windows::{
    core::{Owned, GUID},
    Win32::{
        Foundation::HANDLE,
        Security::{
            GetTokenInformation, IsWellKnownSid, TokenElevation, TokenIntegrityLevel,
            WinLowLabelSid, WinMediumLabelSid, SECURITY_MAX_SID_SIZE, TOKEN_ELEVATION,
            TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
        },
        System::{
            Com::CoTaskMemFree,
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
        UI::Shell::{
            FOLDERID_LocalAppData, FOLDERID_LocalAppDataLow, SHGetKnownFolderPath, KF_FLAG_DEFAULT,
        },
    },
};

enum Integrity {
    Low,
    Medium,
}

// TokenIntegrityLevel returns both the label and the SID it points to in the
// caller's buffer. repr(C) preserves the alignment of the first field.
#[repr(C)]
struct LabelBuffer {
    label: TOKEN_MANDATORY_LABEL,
    sid_storage: [u8; SECURITY_MAX_SID_SIZE as usize],
}

fn integrity() -> Option<Integrity> {
    // SAFETY: TOKEN_QUERY is sufficient for both queries. Each output buffer
    // stays at the same address while its contained pointers are in use. The
    // Owned handle closes the real process token on every return path.
    unsafe {
        let mut handle = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle).ok()?;
        let token = Owned::new(handle);
        let mut bytes = 0;
        let mut elevation = TOKEN_ELEVATION::default();
        GetTokenInformation(
            *token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut bytes,
        )
        .ok()?;
        if elevation.TokenIsElevated != 0 {
            return None;
        }
        let mut buffer = LabelBuffer {
            label: TOKEN_MANDATORY_LABEL::default(),
            sid_storage: [0; SECURITY_MAX_SID_SIZE as usize],
        };
        GetTokenInformation(
            *token,
            TokenIntegrityLevel,
            Some((&raw mut buffer).cast()),
            size_of::<LabelBuffer>() as u32,
            &mut bytes,
        )
        .ok()?;
        let sid = buffer.label.Label.Sid;
        if IsWellKnownSid(sid, WinLowLabelSid).as_bool() {
            Some(Integrity::Low)
        } else if IsWellKnownSid(sid, WinMediumLabelSid).as_bool() {
            Some(Integrity::Medium)
        } else {
            None
        }
    }
}

fn known_folder(folder: &GUID) -> Option<PathBuf> {
    // SAFETY: on success Shell allocates a terminated UTF-16 path with the
    // COM task allocator. Copy it before releasing it.
    let dir = unsafe {
        let value = SHGetKnownFolderPath(folder, KF_FLAG_DEFAULT, None).ok()?;
        let path = OsString::from_wide(value.as_wide());
        CoTaskMemFree(Some(value.as_ptr().cast()));
        PathBuf::from(path)
    };
    (!dir.as_os_str().is_empty()).then_some(dir)
}

/// The signed-in user's `%LOCALAPPDATA%`, even when the variable is missing.
pub(super) fn local_app_data() -> Option<PathBuf> {
    known_folder(&FOLDERID_LocalAppData)
}

fn image_dir(folder: &GUID) -> Option<PathBuf> {
    Some(
        known_folder(folder)?
            .join("LitematicPreview")
            .join("images-v1"),
    )
}

pub(super) fn directories() -> (Option<PathBuf>, Option<PathBuf>) {
    match integrity() {
        Some(Integrity::Low) => (
            image_dir(&FOLDERID_LocalAppDataLow),
            image_dir(&FOLDERID_LocalAppData),
        ),
        Some(Integrity::Medium) => (image_dir(&FOLDERID_LocalAppData), None),
        None => (None, None),
    }
}
