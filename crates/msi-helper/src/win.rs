//! Windows MSI CustomAction entry points and Win32 HKCU registry backend.

use std::ffi::c_void;
use std::fs;
use std::panic::catch_unwind;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_INSTALL_FAILURE, ERROR_INSTALL_USEREXIT,
    ERROR_MORE_DATA, ERROR_SUCCESS, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0,
};
use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
use windows_sys::Win32::Storage::FileSystem::GetTempPathW;
use windows_sys::Win32::System::ApplicationInstallationAndServicing::{
    MsiCloseHandle, MsiCreateRecord, MsiDatabaseOpenViewW, MsiGetActiveDatabase, MsiGetPropertyW,
    MsiProcessMessage, MsiRecordReadStream, MsiRecordSetInteger, MsiRecordSetStringW,
    MsiSetPropertyW, MsiViewClose, MsiViewExecute, MsiViewFetch, MsiViewModify, INSTALLMESSAGE,
    INSTALLMESSAGE_ACTIONDATA, INSTALLMESSAGE_ACTIONSTART, INSTALLMESSAGE_ERROR, MSIHANDLE,
    MSIMODIFY_INSERT_TEMPORARY,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegDeleteValueW, RegGetValueW, RegOpenKeyExW,
    RegQueryInfoKeyW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_READ, KEY_SET_VALUE, KEY_WRITE, REG_EXPAND_SZ,
    REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RRF_RT_REG_DWORD, RRF_SUBKEY_WOW6432KEY,
    RRF_SUBKEY_WOW6464KEY,
};
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows_sys::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_LocalAppData, SHChangeNotify, SHGetKnownFolderPath, KF_FLAG_CREATE, SHCNE_ASSOCCHANGED,
};

use crate::l10n::{
    parse_tsv, select_language, UiLanguage, ACTIVE_LANG_PROPERTY, LOG_EMPTY_PROPERTY,
    OVERRIDE_PROPERTY, RU_BINARY_NAME,
};
use crate::log::{wrap_for_listbox, SetupLog, LISTBOX_MAX_CHARS};
use crate::reg::{
    discard_rollback_point, discard_rollback_points, install_with_progress, normalize_dll_path,
    roll_back, save_rollback_point, uninstall_with_progress, InstallError, ReadValue,
    RegistryBackend, ValueKind, VCRUNTIME_MISSING_MSG,
};

const IDCANCEL: i32 = 2;
const MUTEX_NAME: &str = r"Local\LitematicPreviewRegistration";
const SETUP_LOG_FILENAME: &str = "LitematicPreview-setup.log";

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct MsiHandle(MSIHANDLE);

impl Drop for MsiHandle {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                MsiCloseHandle(self.0);
            }
        }
    }
}

struct RegKey(HKEY);

impl Drop for RegKey {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }
}

struct MutexGuard {
    handle: HANDLE,
    locked: bool,
}

impl MutexGuard {
    fn acquire() -> Result<Self, String> {
        let name = to_wide(MUTEX_NAME);
        let handle = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Err("Could not create registration mutex.".to_string());
        }
        // Give a concurrent ZIP script or MSI action a moment to finish.
        let wait = unsafe { WaitForSingleObject(handle, 5000) };
        if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
            Ok(Self {
                handle,
                locked: true,
            })
        } else {
            unsafe {
                CloseHandle(handle);
            }
            Err("Another Litematic Preview registration operation is running.".to_string())
        }
    }
}

impl Drop for MutexGuard {
    fn drop(&mut self) {
        unsafe {
            if self.locked {
                ReleaseMutex(self.handle);
            }
            if !self.handle.is_null() {
                CloseHandle(self.handle);
            }
        }
    }
}

struct WinRegistry;

impl WinRegistry {
    fn open(path: &str, access: u32) -> Result<Option<RegKey>, String> {
        let wide = to_wide(path);
        let mut hkey: HKEY = null_mut();
        let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, wide.as_ptr(), 0, access, &mut hkey) };
        if rc == ERROR_SUCCESS {
            Ok(Some(RegKey(hkey)))
        } else if rc == ERROR_FILE_NOT_FOUND {
            Ok(None)
        } else {
            Err(format!(
                "RegOpenKeyExW({path}) failed with Win32 error {rc}"
            ))
        }
    }

    fn create(path: &str) -> Result<RegKey, String> {
        let wide = to_wide(path);
        let mut hkey: HKEY = null_mut();
        let rc = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                wide.as_ptr(),
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                null(),
                &mut hkey,
                null_mut(),
            )
        };
        if rc == ERROR_SUCCESS {
            Ok(RegKey(hkey))
        } else {
            Err(format!(
                "RegCreateKeyExW({path}) failed with Win32 error {rc}"
            ))
        }
    }
}

impl RegistryBackend for WinRegistry {
    fn key_exists(&self, path: &str) -> bool {
        matches!(Self::open(path, KEY_QUERY_VALUE), Ok(Some(_)))
    }

    fn read_value(&self, path: &str, name: &str) -> Result<ReadValue, String> {
        let Some(key) = Self::open(path, KEY_QUERY_VALUE)? else {
            return Ok(ReadValue::Missing);
        };
        let wide_name = (!name.is_empty()).then(|| to_wide(name));
        let name_ptr = wide_name.as_ref().map_or(null(), |v| v.as_ptr());

        let mut ty: REG_VALUE_TYPE = 0;
        let mut byte_len: u32 = 0;
        let rc = unsafe {
            RegQueryValueExW(key.0, name_ptr, null(), &mut ty, null_mut(), &mut byte_len)
        };
        if rc == ERROR_FILE_NOT_FOUND {
            return Ok(ReadValue::Missing);
        }
        if rc != ERROR_SUCCESS {
            return Err(format!(
                "RegQueryValueExW({path}\\{name}) failed with Win32 error {rc}"
            ));
        }

        let kind = match ty {
            REG_SZ => ValueKind::String,
            REG_EXPAND_SZ => ValueKind::ExpandString,
            _ => return Err(format!("Unexpected registry type in {path}")),
        };

        let mut bytes = vec![0u8; byte_len as usize];
        let mut actual_len = byte_len;
        let rc = unsafe {
            RegQueryValueExW(
                key.0,
                name_ptr,
                null(),
                &mut ty,
                bytes.as_mut_ptr(),
                &mut actual_len,
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(format!(
                "RegQueryValueExW({path}\\{name}) data read failed with Win32 error {rc}"
            ));
        }
        bytes.truncate(actual_len as usize);
        let mut units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        while units.last() == Some(&0) {
            units.pop();
        }
        let value = String::from_utf16_lossy(&units);
        Ok(ReadValue::Present { value, kind })
    }

    fn write_value(
        &mut self,
        path: &str,
        name: &str,
        value: &str,
        kind: ValueKind,
    ) -> Result<(), String> {
        let key = Self::create(path)?;
        let wide_name = (!name.is_empty()).then(|| to_wide(name));
        let name_ptr = wide_name.as_ref().map_or(null(), |v| v.as_ptr());
        let wide_val = to_wide(value);
        let reg_ty = match kind {
            ValueKind::String => REG_SZ,
            ValueKind::ExpandString => REG_EXPAND_SZ,
        };
        let byte_len = (wide_val.len() * 2) as u32;
        let rc = unsafe {
            RegSetValueExW(
                key.0,
                name_ptr,
                0,
                reg_ty,
                wide_val.as_ptr().cast::<u8>(),
                byte_len,
            )
        };
        if rc == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(format!(
                "RegSetValueExW({path}\\{name}) failed with Win32 error {rc}"
            ))
        }
    }

    fn delete_value(&mut self, path: &str, name: &str) -> Result<(), String> {
        let Some(key) = Self::open(path, KEY_SET_VALUE)? else {
            return Ok(());
        };
        let wide_name = (!name.is_empty()).then(|| to_wide(name));
        let name_ptr = wide_name.as_ref().map_or(null(), |v| v.as_ptr());
        let rc = unsafe { RegDeleteValueW(key.0, name_ptr) };
        if rc == ERROR_SUCCESS || rc == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(format!(
                "RegDeleteValueW({path}\\{name}) failed with Win32 error {rc}"
            ))
        }
    }

    fn delete_key_if_empty(&mut self, path: &str) -> Result<bool, String> {
        let (subkeys, values) = {
            let Some(key) = Self::open(path, KEY_READ)? else {
                return Ok(false);
            };
            let mut subkeys: u32 = 0;
            let mut values: u32 = 0;
            let rc = unsafe {
                RegQueryInfoKeyW(
                    key.0,
                    null_mut(),
                    null_mut(),
                    null(),
                    &mut subkeys,
                    null_mut(),
                    null_mut(),
                    &mut values,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    null_mut(),
                )
            };
            if rc != ERROR_SUCCESS {
                return Err(format!(
                    "RegQueryInfoKeyW({path}) failed with Win32 error {rc}"
                ));
            }
            (subkeys, values)
        };
        if subkeys != 0 || values != 0 {
            return Ok(false);
        }
        let wide = to_wide(path);
        let rc = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, wide.as_ptr()) };
        if rc == ERROR_SUCCESS {
            Ok(true)
        } else if rc == ERROR_FILE_NOT_FOUND {
            Ok(false)
        } else {
            Err(format!(
                "RegDeleteKeyW({path}) failed with Win32 error {rc}"
            ))
        }
    }
}

fn local_app_data_dir() -> Result<PathBuf, String> {
    let mut ptr: *mut u16 = null_mut();
    let hr = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_LocalAppData,
            KF_FLAG_CREATE as u32,
            null_mut(),
            &mut ptr,
        )
    };
    if hr >= 0 && !ptr.is_null() {
        let mut len = 0usize;
        unsafe {
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            let path = PathBuf::from(String::from_utf16_lossy(slice));
            CoTaskMemFree(ptr.cast::<c_void>());
            if path.is_absolute() {
                return Ok(path);
            }
        }
    }
    if let Some(env_val) = std::env::var_os("LOCALAPPDATA") {
        let path = PathBuf::from(env_val);
        if path.is_absolute() {
            return Ok(path);
        }
    }
    Err("Windows did not supply a LocalAppData path for the current user profile.".to_string())
}

fn setup_log_path() -> PathBuf {
    let mut buf = [0u16; 32768];
    let len = unsafe { GetTempPathW(buf.len() as u32, buf.as_mut_ptr()) } as usize;
    if len > 0 && len < buf.len() {
        return PathBuf::from(String::from_utf16_lossy(&buf[..len])).join(SETUP_LOG_FILENAME);
    }
    std::env::temp_dir().join(SETUP_LOG_FILENAME)
}

fn system_directory() -> Option<PathBuf> {
    let mut buf = [0u16; 4096];
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len > 0 && len < buf.len() {
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])))
    } else {
        None
    }
}

fn has_vcruntime_x64(dll_path: &Path) -> bool {
    if let Some(dir) = dll_path.parent() {
        if dir.join("vcruntime140.dll").is_file() {
            return true;
        }
    }
    if let Some(sysdir) = system_directory() {
        if sysdir.join("vcruntime140.dll").is_file() {
            return true;
        }
    }
    false
}

/// The key the Visual C++ v14 x64 redistributable writes `Installed = 1` under.
/// The installer's AppSearch reads the same value from both registry views.
const VCRUNTIME_X64_KEY: &str = r"SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\x64";

fn vcruntime_x64_registered() -> bool {
    let key = to_wide(VCRUNTIME_X64_KEY);
    let name = to_wide("Installed");
    [RRF_SUBKEY_WOW6464KEY, RRF_SUBKEY_WOW6432KEY]
        .into_iter()
        .any(|view| {
            let mut value: u32 = 0;
            let mut size = std::mem::size_of::<u32>() as u32;
            let rc = unsafe {
                RegGetValueW(
                    HKEY_LOCAL_MACHINE,
                    key.as_ptr(),
                    name.as_ptr(),
                    RRF_RT_REG_DWORD | view,
                    null_mut(),
                    (&mut value as *mut u32).cast::<c_void>(),
                    &mut size,
                )
            };
            rc == ERROR_SUCCESS && value == 1
        })
}

fn notify_shell() {
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED as i32, 0, null(), null());
    }
}

fn msi_get_property(install: MSIHANDLE, name: &str) -> Result<String, String> {
    let wide_name = to_wide(name);
    let mut probe = [0u16; 1];
    let mut len: u32 = 0;
    let rc = unsafe { MsiGetPropertyW(install, wide_name.as_ptr(), probe.as_mut_ptr(), &mut len) };
    if rc == ERROR_SUCCESS {
        return Ok(String::new());
    }
    if rc != ERROR_MORE_DATA {
        return Err(format!("MsiGetPropertyW({name}) failed with {rc}"));
    }
    let mut buf = vec![0u16; (len + 1) as usize];
    let mut cap = buf.len() as u32;
    let rc = unsafe { MsiGetPropertyW(install, wide_name.as_ptr(), buf.as_mut_ptr(), &mut cap) };
    if rc != ERROR_SUCCESS {
        return Err(format!("MsiGetPropertyW({name}) read failed with {rc}"));
    }
    Ok(String::from_utf16_lossy(&buf[..cap as usize]))
}

fn msi_set_property(install: MSIHANDLE, name: &str, value: &str) {
    let wname = to_wide(name);
    let wval = to_wide(value);
    unsafe {
        let _ = MsiSetPropertyW(install, wname.as_ptr(), wval.as_ptr());
    }
}

fn msi_send_record(install: MSIHANDLE, kind: INSTALLMESSAGE, fields: &[(u32, &str)]) -> i32 {
    let max_field = fields.iter().map(|(i, _)| *i).max().unwrap_or(0);
    let rec = MsiHandle(unsafe { MsiCreateRecord(max_field) });
    if rec.0 == 0 {
        return 0;
    }
    for (idx, text) in fields {
        let wide = to_wide(text);
        unsafe {
            MsiRecordSetStringW(rec.0, *idx, wide.as_ptr());
        }
    }
    unsafe { MsiProcessMessage(install, kind, rec.0) }
}

fn msi_action_start(install: MSIHANDLE, action: &str, description: &str) -> bool {
    msi_send_record(
        install,
        INSTALLMESSAGE_ACTIONSTART,
        &[(1, action), (2, description), (3, "[1]")],
    ) != IDCANCEL
}

fn msi_action_data(install: MSIHANDLE, text: &str) -> bool {
    msi_send_record(install, INSTALLMESSAGE_ACTIONDATA, &[(1, text)]) != IDCANCEL
}

fn msi_error(install: MSIHANDLE, text: &str) {
    let _ = msi_send_record(install, INSTALLMESSAGE_ERROR, &[(0, "[1]"), (1, text)]);
}

fn run_register(install: MSIHANDLE) -> u32 {
    let mut log = SetupLog::default();
    log.push("Action: Install Litematic Preview");

    if !msi_action_start(
        install,
        "RegisterShell",
        "Registering Windows Explorer shell handlers",
    ) {
        return ERROR_INSTALL_USEREXIT;
    }

    let raw_dll = match msi_get_property(install, "CustomActionData") {
        Ok(v) => v,
        Err(e) => {
            log.push(format!("Error: {e}"));
            let _ = log.write_to(&setup_log_path());
            msi_error(install, &e);
            return ERROR_INSTALL_FAILURE;
        }
    };
    let dll = match normalize_dll_path(&raw_dll) {
        Ok(v) => v,
        Err(e) => {
            log.push(format!("Error: {e}"));
            let _ = log.write_to(&setup_log_path());
            msi_error(install, &e);
            return ERROR_INSTALL_FAILURE;
        }
    };
    let dll_path = PathBuf::from(&dll);
    if !dll_path.is_file() {
        let msg = format!("Installed shell library not found: {dll}");
        log.push(format!("Error: {msg}"));
        let _ = log.write_to(&setup_log_path());
        msi_error(install, &msg);
        return ERROR_INSTALL_FAILURE;
    }
    log.push(format!("Library: {dll}"));

    if !msi_action_data(
        install,
        "Verifying Visual C++ x64 runtime (vcruntime140.dll)...",
    ) {
        return ERROR_INSTALL_USEREXIT;
    }
    if !has_vcruntime_x64(&dll_path) {
        log.push("Visual C++ x64 runtime: missing vcruntime140.dll");
        let _ = log.write_to(&setup_log_path());
        msi_error(install, VCRUNTIME_MISSING_MSG);
        return ERROR_INSTALL_FAILURE;
    }
    log.push("Visual C++ x64 runtime: verified (vcruntime140.dll)");

    let local_app_data = match local_app_data_dir() {
        Ok(p) => p,
        Err(e) => {
            log.push(format!("Error: {e}"));
            let _ = log.write_to(&setup_log_path());
            msi_error(install, &e);
            return ERROR_INSTALL_FAILURE;
        }
    };

    let _mutex = match MutexGuard::acquire() {
        Ok(m) => m,
        Err(e) => {
            log.push(format!("Error: {e}"));
            let _ = log.write_to(&setup_log_path());
            msi_error(install, &e);
            return ERROR_INSTALL_FAILURE;
        }
    };

    let mut reg = WinRegistry;
    if let Err(e) = save_rollback_point(&reg, &local_app_data, "register") {
        log.push(format!("Error: {e}"));
        let _ = log.write_to(&setup_log_path());
        msi_error(install, &e);
        return ERROR_INSTALL_FAILURE;
    }
    match install_with_progress(&mut reg, &local_app_data, &dll, true, |step| {
        log.push(step);
        msi_action_data(install, step)
    }) {
        Ok(()) => {}
        Err(InstallError::Cancelled) => {
            log.push("Installation cancelled by user; rolled back registry changes.");
            let _ = log.write_to(&setup_log_path());
            return ERROR_INSTALL_USEREXIT;
        }
        Err(InstallError::Message(e)) => {
            log.push(format!("Error: {e}"));
            let _ = log.write_to(&setup_log_path());
            msi_error(install, &e);
            return ERROR_INSTALL_FAILURE;
        }
    }

    let _ = msi_action_data(
        install,
        "Notifying Windows Explorer to refresh shell handlers...",
    );
    log.push("Notified Windows Explorer (SHChangeNotify).");
    notify_shell();

    log.push("Installation completed successfully.");
    let _ = log.write_to(&setup_log_path());
    ERROR_SUCCESS
}

fn run_unregister(install: MSIHANDLE, action_name: &str, heading: &str, description: &str) -> u32 {
    let mut log = SetupLog::default();
    log.push(heading);

    let _ = msi_action_start(install, action_name, description);

    let expected_dll = msi_get_property(install, "CustomActionData").ok();
    if let Some(ref p) = expected_dll {
        if !p.trim().is_empty() {
            log.push(format!("Library: {}", p.trim()));
        }
    }

    let local_app_data = match local_app_data_dir() {
        Ok(p) => p,
        Err(e) => {
            log.push(format!("Warning: {e}"));
            let _ = log.write_to(&setup_log_path());
            return ERROR_SUCCESS;
        }
    };

    // Missing, foreign, and unparseable journals succeed below; contention
    // and registry failures fail the action so Windows Installer rolls back.
    let _mutex = match MutexGuard::acquire() {
        Ok(m) => m,
        Err(e) => {
            log.push(format!("Error: {e}"));
            let _ = msi_action_data(install, &e);
            let _ = log.write_to(&setup_log_path());
            return ERROR_INSTALL_FAILURE;
        }
    };

    let mut reg = WinRegistry;
    if let Err(e) = save_rollback_point(&reg, &local_app_data, "unregister") {
        log.push(format!("Warning: {e}"));
    }
    match uninstall_with_progress(&mut reg, &local_app_data, expected_dll.as_deref(), |step| {
        log.push(step);
        let _ = msi_action_data(install, step);
    }) {
        Ok(_) => {
            let _ = msi_action_data(
                install,
                "Notifying Windows Explorer to refresh shell handlers...",
            );
            log.push("Notified Windows Explorer (SHChangeNotify).");
            notify_shell();
            log.push("Cleanup completed.");
        }
        Err(e) => {
            log.push(format!("Error: {e}"));
            let _ = msi_action_data(install, &e);
            let _ = log.write_to(&setup_log_path());
            return ERROR_INSTALL_FAILURE;
        }
    }

    let _ = log.write_to(&setup_log_path());
    ERROR_SUCCESS
}

/// Rollback custom actions restore the state their deferred action saved.
fn run_rollback(install: MSIHANDLE, action: &str, action_name: &str, description: &str) -> u32 {
    let _ = msi_action_start(install, action_name, description);
    let mut log = SetupLog::default();
    log.push(format!("Action: {description}"));
    let restored = local_app_data_dir().and_then(|dir| {
        let _mutex = MutexGuard::acquire()?;
        roll_back(&mut WinRegistry, &dir, action)
    });
    match restored {
        Ok(true) => {
            notify_shell();
            log.push("Restored the previous Explorer registration.");
        }
        Ok(false) => log.push("No registry changes to roll back."),
        Err(e) => log.push(format!("Warning: {e}")),
    }
    let _ = log.write_to(&setup_log_path());
    ERROR_SUCCESS
}

fn run_load_install_log(install: MSIHANDLE) -> u32 {
    if msi_get_property(install, "INSTALL_LOG_LOADED")
        .map(|v| v == "1")
        .unwrap_or(false)
    {
        return ERROR_SUCCESS;
    }

    let empty_msg = msi_get_property(install, LOG_EMPTY_PROPERTY)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "No setup log entries were recorded for this session.".to_string());
    let log_path = setup_log_path();
    let content = fs::read_to_string(&log_path).unwrap_or_else(|_| format!("{empty_msg}\n"));
    let mut rows = wrap_for_listbox(&content, LISTBOX_MAX_CHARS);
    if rows.is_empty() {
        rows.push(empty_msg);
    }

    let db = MsiHandle(unsafe { MsiGetActiveDatabase(install) });
    if db.0 == 0 {
        return ERROR_SUCCESS;
    }

    let query = to_wide("SELECT `Property`, `Order`, `Value`, `Text` FROM `ListBox`");
    let mut view_raw: MSIHANDLE = 0;
    let rc = unsafe { MsiDatabaseOpenViewW(db.0, query.as_ptr(), &mut view_raw) };
    if rc != ERROR_SUCCESS || view_raw == 0 {
        return ERROR_SUCCESS;
    }
    let view = MsiHandle(view_raw);
    if unsafe { MsiViewExecute(view.0, 0) } != ERROR_SUCCESS {
        return ERROR_SUCCESS;
    }

    let prop = to_wide("INSTALL_LOG_LINE");
    for (idx, line) in rows.iter().enumerate() {
        let rec = MsiHandle(unsafe { MsiCreateRecord(4) });
        if rec.0 == 0 {
            continue;
        }
        let order = (idx + 1) as i32;
        let val = to_wide(&order.to_string());
        let text = to_wide(line);
        unsafe {
            MsiRecordSetStringW(rec.0, 1, prop.as_ptr());
            MsiRecordSetInteger(rec.0, 2, order);
            MsiRecordSetStringW(rec.0, 3, val.as_ptr());
            MsiRecordSetStringW(rec.0, 4, text.as_ptr());
            let _ = MsiViewModify(view.0, MSIMODIFY_INSERT_TEMPORARY, rec.0);
        }
    }
    unsafe {
        let _ = MsiViewClose(view.0);
    }

    msi_set_property(install, "INSTALL_LOG_LOADED", "1");
    ERROR_SUCCESS
}

#[no_mangle]
pub extern "system" fn RegisterShell(install: MSIHANDLE) -> u32 {
    catch_unwind(|| run_register(install)).unwrap_or(ERROR_INSTALL_FAILURE)
}

#[no_mangle]
pub extern "system" fn RollbackRegisterShell(install: MSIHANDLE) -> u32 {
    catch_unwind(|| {
        run_rollback(
            install,
            "register",
            "RollbackRegisterShell",
            "Roll back Litematic Preview registration",
        )
    })
    .unwrap_or(ERROR_SUCCESS)
}

#[no_mangle]
pub extern "system" fn RollbackUnregisterShell(install: MSIHANDLE) -> u32 {
    catch_unwind(|| {
        run_rollback(
            install,
            "unregister",
            "RollbackUnregisterShell",
            "Restore Litematic Preview registration",
        )
    })
    .unwrap_or(ERROR_SUCCESS)
}

/// Runs in the deferred script before the matching rollback action is scheduled,
/// so a snapshot left by an earlier transaction (for example one whose commit
/// actions were skipped) is never replayed by this one.
fn run_discard(action: &str) -> u32 {
    catch_unwind(|| {
        if let Ok(dir) = local_app_data_dir() {
            if let Ok(_mutex) = MutexGuard::acquire() {
                discard_rollback_point(&dir, action);
            }
        }
        ERROR_SUCCESS
    })
    .unwrap_or(ERROR_SUCCESS)
}

#[no_mangle]
pub extern "system" fn DiscardRegisterRollback(_install: MSIHANDLE) -> u32 {
    run_discard("register")
}

#[no_mangle]
pub extern "system" fn DiscardUnregisterRollback(_install: MSIHANDLE) -> u32 {
    run_discard("unregister")
}

/// Runs after the transaction commits; rollback data is no longer needed.
#[no_mangle]
pub extern "system" fn CommitShell(_install: MSIHANDLE) -> u32 {
    catch_unwind(|| {
        if let Ok(dir) = local_app_data_dir() {
            if let Ok(_mutex) = MutexGuard::acquire() {
                discard_rollback_points(&dir);
            }
        }
        ERROR_SUCCESS
    })
    .unwrap_or(ERROR_SUCCESS)
}

#[no_mangle]
pub extern "system" fn UnregisterShell(install: MSIHANDLE) -> u32 {
    catch_unwind(|| {
        run_unregister(
            install,
            "UnregisterShell",
            "Action: Uninstall Litematic Preview",
            "Unregistering Windows Explorer shell handlers",
        )
    })
    .unwrap_or(ERROR_SUCCESS)
}

/// Immediate action behind the Visual C++ runtime setup step: looks again after
/// the user installs the redistributable, so the wizard can move on without
/// restarting. Sets `VCRUNTIME_X64_INSTALLED` the way AppSearch would, which the
/// execute sequence's launch condition then sees.
#[no_mangle]
pub extern "system" fn DetectVcRuntime(install: MSIHANDLE) -> u32 {
    catch_unwind(|| {
        if vcruntime_x64_registered() {
            msi_set_property(install, "VCRUNTIME_X64_INSTALLED", "#1");
        }
        ERROR_SUCCESS
    })
    .unwrap_or(ERROR_SUCCESS)
}

const MAX_L10N_STREAM_BYTES: usize = 1024 * 1024;

fn read_binary_stream(install: MSIHANDLE, name: &str) -> Option<Vec<u8>> {
    let db = MsiHandle(unsafe { MsiGetActiveDatabase(install) });
    if db.0 == 0 {
        return None;
    }

    let query = to_wide("SELECT `Data` FROM `Binary` WHERE `Name` = ?");
    let mut view_raw: MSIHANDLE = 0;
    if unsafe { MsiDatabaseOpenViewW(db.0, query.as_ptr(), &mut view_raw) } != ERROR_SUCCESS
        || view_raw == 0
    {
        return None;
    }
    let view = MsiHandle(view_raw);

    let params = MsiHandle(unsafe { MsiCreateRecord(1) });
    if params.0 == 0 {
        return None;
    }
    let wide_name = to_wide(name);
    if unsafe { MsiRecordSetStringW(params.0, 1, wide_name.as_ptr()) } != ERROR_SUCCESS {
        return None;
    }
    if unsafe { MsiViewExecute(view.0, params.0) } != ERROR_SUCCESS {
        return None;
    }

    let mut rec_raw: MSIHANDLE = 0;
    if unsafe { MsiViewFetch(view.0, &mut rec_raw) } != ERROR_SUCCESS || rec_raw == 0 {
        unsafe {
            let _ = MsiViewClose(view.0);
        }
        return None;
    }
    let rec = MsiHandle(rec_raw);

    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let mut n = chunk.len() as u32;
        let rc = unsafe { MsiRecordReadStream(rec.0, 1, chunk.as_mut_ptr(), &mut n) };
        if rc != ERROR_SUCCESS {
            unsafe {
                let _ = MsiViewClose(view.0);
            }
            return None;
        }
        if n == 0 {
            break;
        }
        let read = n as usize;
        if out.len().saturating_add(read) > MAX_L10N_STREAM_BYTES {
            unsafe {
                let _ = MsiViewClose(view.0);
            }
            return None;
        }
        out.extend_from_slice(&chunk[..read]);
    }
    unsafe {
        let _ = MsiViewClose(view.0);
    }
    Some(out)
}

fn run_select_ui_language(install: MSIHANDLE) -> u32 {
    let override_prop = msi_get_property(install, OVERRIDE_PROPERTY).ok();
    let user_ui_lang = unsafe { GetUserDefaultUILanguage() };
    let selected = select_language(override_prop.as_deref(), user_ui_lang);

    if selected == UiLanguage::English {
        msi_set_property(install, ACTIVE_LANG_PROPERTY, UiLanguage::English.code());
        return ERROR_SUCCESS;
    }

    let Some(bytes) = read_binary_stream(install, RU_BINARY_NAME) else {
        return ERROR_SUCCESS;
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return ERROR_SUCCESS;
    };
    let Ok(entries) = parse_tsv(text) else {
        return ERROR_SUCCESS;
    };
    if entries.is_empty() {
        return ERROR_SUCCESS;
    }

    for (key, value) in entries {
        msi_set_property(install, &key, &value);
    }
    msi_set_property(install, ACTIVE_LANG_PROPERTY, UiLanguage::Russian.code());
    ERROR_SUCCESS
}

/// Immediate action scheduled first in `InstallUISequence`: switches all `LP_*`
/// wizard properties to Russian when `LITEMATIC_LANG=ru` or the user's Windows
/// display language is Russian, leaving English defaults otherwise.
#[no_mangle]
pub extern "system" fn SelectUiLanguage(install: MSIHANDLE) -> u32 {
    catch_unwind(|| run_select_ui_language(install)).unwrap_or(ERROR_SUCCESS)
}

#[no_mangle]
pub extern "system" fn LoadInstallLog(install: MSIHANDLE) -> u32 {
    catch_unwind(|| run_load_install_log(install)).unwrap_or(ERROR_SUCCESS)
}
