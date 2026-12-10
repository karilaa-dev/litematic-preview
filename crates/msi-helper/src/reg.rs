//! Reversible HKCU Explorer shell registration and journal format shared with
//! `scripts/registration.ps1` (`%LOCALAPPDATA%\LitematicPreview\registration-v1.json`).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

pub const CLSID_THUMBNAIL: &str = "{42F71B69-0D5E-48DE-95A4-35EAF6068401}";
pub const CLSID_PREVIEW: &str = "{42F71B69-0D5E-48DE-95A4-35EAF6068402}";
pub const PREVHOST_APPID: &str = "{6d2b5079-2f0b-48dd-ab7f-97cec514d30b}";
pub const THUMBNAIL_HANDLER_GUID: &str = "{e357fccd-a995-4576-b01f-234630154e96}";
pub const PREVIEW_HANDLER_GUID: &str = "{8895b1c6-b41f-4c1c-a562-0d564250836f}";
pub const PREVIEW_HANDLERS_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\PreviewHandlers";
pub const CLASSES_KEY: &str = r"Software\Classes";
pub const JOURNAL_FILENAME: &str = "registration-v1.json";
pub const STATE_DIR_NAME: &str = "LitematicPreview";

pub const DEFAULT_EXTENSIONS: &[&str] = &[".litematic", ".schem"];

pub const VCRUNTIME_MISSING_MSG: &str = "Litematic Preview requires the Microsoft Visual C++ Redistributable (x64). Install it from https://aka.ms/vc14/vc_redist.x64.exe, then run this installer again.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ValueKind {
    String,
    ExpandString,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PriorValue {
    pub exists: bool,
    pub value: Option<String>,
    pub kind: ValueKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Journal {
    pub library: String,
    #[serde(default, deserialize_with = "deserialize_opt_string_or_vec")]
    pub extensions: Option<Vec<String>>,
    pub prior: Vec<PriorValue>,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    pub missing: Vec<String>,
}

/// PowerShell 5.1's `ConvertTo-Json` may emit a single-element array as a bare string
/// or an empty array as `null`. Accept null, single string, or array of strings.
fn deserialize_string_or_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    match Option::<OneOrMany>::deserialize(deserializer)? {
        None => Ok(Vec::new()),
        Some(OneOrMany::One(s)) => Ok(vec![s]),
        Some(OneOrMany::Many(v)) => Ok(v),
    }
}

fn deserialize_opt_string_or_vec<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    match Option::<OneOrMany>::deserialize(deserializer)? {
        None => Ok(None),
        Some(OneOrMany::One(s)) => Ok(Some(vec![s])),
        Some(OneOrMany::Many(v)) => Ok(Some(v)),
    }
}

pub enum ReadValue {
    Missing,
    Present { value: String, kind: ValueKind },
}

pub trait RegistryBackend {
    fn key_exists(&self, path: &str) -> bool;
    fn read_value(&self, path: &str, name: &str) -> Result<ReadValue, String>;
    fn write_value(
        &mut self,
        path: &str,
        name: &str,
        value: &str,
        kind: ValueKind,
    ) -> Result<(), String>;
    fn delete_value(&mut self, path: &str, name: &str) -> Result<(), String>;
    fn delete_key_if_empty(&mut self, path: &str) -> Result<bool, String>;
}

#[derive(Debug, Default)]
pub struct RestoreStats {
    pub restored_values: usize,
    pub deleted_values: usize,
    pub preserved_foreign: usize,
    pub removed_keys: usize,
}

/// Exact entry sequence matching `scripts/registration.ps1` `Plan($Library, $Extensions)`.
pub fn plan(library: &str, extensions: &[String]) -> Vec<Entry> {
    let mut entries = Vec::with_capacity(6 + extensions.len() * 4);
    for class in [CLSID_THUMBNAIL, CLSID_PREVIEW] {
        let key = format!(r"{CLASSES_KEY}\CLSID\{class}\InprocServer32");
        entries.push(Entry {
            path: key.clone(),
            name: String::new(),
            value: library.to_string(),
        });
        entries.push(Entry {
            path: key,
            name: "ThreadingModel".to_string(),
            value: "Apartment".to_string(),
        });
    }
    entries.push(Entry {
        path: format!(r"{CLASSES_KEY}\CLSID\{CLSID_PREVIEW}"),
        name: "AppID".to_string(),
        value: PREVHOST_APPID.to_string(),
    });
    entries.push(Entry {
        path: PREVIEW_HANDLERS_KEY.to_string(),
        name: CLSID_PREVIEW.to_string(),
        value: "Litematic Preview".to_string(),
    });
    for ext in extensions {
        for scope in [ext.clone(), format!(r"SystemFileAssociations\{ext}")] {
            entries.push(Entry {
                path: format!(r"{CLASSES_KEY}\{scope}\shellex\{THUMBNAIL_HANDLER_GUID}"),
                name: String::new(),
                value: CLSID_THUMBNAIL.to_string(),
            });
            entries.push(Entry {
                path: format!(r"{CLASSES_KEY}\{scope}\shellex\{PREVIEW_HANDLER_GUID}"),
                name: String::new(),
                value: CLSID_PREVIEW.to_string(),
            });
        }
    }
    entries
}

pub fn describe_entry(entry: &Entry) -> String {
    if entry.path.contains(CLSID_THUMBNAIL) {
        if entry.name.is_empty() {
            "Thumbnail provider COM class (InprocServer32)".to_string()
        } else {
            "Thumbnail provider threading model (Apartment)".to_string()
        }
    } else if entry.path.contains(CLSID_PREVIEW) {
        if entry.name == "AppID" {
            "Preview handler Prevhost surrogate (AppID)".to_string()
        } else if entry.name.is_empty() {
            "Preview handler COM class (InprocServer32)".to_string()
        } else {
            "Preview handler threading model (Apartment)".to_string()
        }
    } else if entry.path == PREVIEW_HANDLERS_KEY {
        "Windows PreviewHandlers list entry".to_string()
    } else {
        let ext = entry
            .path
            .strip_prefix(&format!(r"{CLASSES_KEY}\"))
            .and_then(|s| s.split(r"\shellex\").next())
            .unwrap_or(&entry.path);
        let kind = if entry.path.ends_with(THUMBNAIL_HANDLER_GUID) {
            "thumbnail"
        } else {
            "preview"
        };
        format!("Shell {kind} association for {ext}")
    }
}

pub fn snapshot(
    reg: &dyn RegistryBackend,
    library: &str,
    extensions: &[String],
    entries: &[Entry],
) -> Result<Journal, String> {
    let mut prior = Vec::with_capacity(entries.len());
    let mut missing = HashSet::new();

    for entry in entries {
        let mut cursor = entry.path.as_str();
        while !cursor.is_empty() {
            if reg.key_exists(cursor) {
                break;
            }
            missing.insert(cursor.to_string());
            match cursor.rfind('\\') {
                Some(i) => cursor = &cursor[..i],
                None => break,
            }
        }
        match reg.read_value(&entry.path, &entry.name)? {
            ReadValue::Missing => prior.push(PriorValue {
                exists: false,
                value: None,
                kind: ValueKind::String,
            }),
            ReadValue::Present { value, kind } => prior.push(PriorValue {
                exists: true,
                value: Some(value),
                kind,
            }),
        }
    }

    let mut missing_vec: Vec<String> = missing.into_iter().collect();
    missing_vec.sort();

    Ok(Journal {
        library: library.to_string(),
        extensions: Some(extensions.to_vec()),
        prior,
        missing: missing_vec,
    })
}

pub fn restore(
    reg: &mut dyn RegistryBackend,
    state: &Journal,
    journal_path: &Path,
    state_dir: &Path,
) -> Result<RestoreStats, String> {
    // Journals written before .schem support omit Extensions and cover only .litematic.
    let planned_exts: Vec<String> = match &state.extensions {
        Some(exts) if !exts.is_empty() => exts.clone(),
        _ => vec![".litematic".to_string()],
    };
    let entries = plan(&state.library, &planned_exts);
    if entries.len() != state.prior.len() {
        return Err("Invalid registration journal.".to_string());
    }

    let mut stats = RestoreStats::default();
    for (entry, prior) in entries.iter().zip(state.prior.iter()).rev() {
        if !reg.key_exists(&entry.path) {
            continue;
        }
        match reg.read_value(&entry.path, &entry.name) {
            Ok(ReadValue::Present {
                value,
                kind: ValueKind::String,
            }) if value == entry.value => {
                if prior.exists {
                    let prev = prior.value.as_deref().unwrap_or("");
                    reg.write_value(&entry.path, &entry.name, prev, prior.kind)?;
                    stats.restored_values += 1;
                } else {
                    reg.delete_value(&entry.path, &entry.name)?;
                    stats.deleted_values += 1;
                }
            }
            Ok(ReadValue::Present { .. }) => {
                stats.preserved_foreign += 1;
            }
            Ok(ReadValue::Missing) | Err(_) => {}
        }
    }

    let mut missing = state.missing.clone();
    missing.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    for path in &missing {
        let in_scope = entries.iter().any(|e| {
            e.path.eq_ignore_ascii_case(path)
                || (e.path.len() > path.len()
                    && e.path.as_bytes().get(path.len()) == Some(&b'\\')
                    && e.path[..path.len()].eq_ignore_ascii_case(path))
        });
        if !in_scope {
            continue;
        }
        if reg.delete_key_if_empty(path)? {
            stats.removed_keys += 1;
        }
    }

    if journal_path.exists() {
        fs::remove_file(journal_path)
            .map_err(|e| format!("Failed to remove registration journal: {e}"))?;
    }
    if state_dir.exists() {
        if let Ok(mut rd) = fs::read_dir(state_dir) {
            if rd.next().is_none() {
                let _ = fs::remove_dir(state_dir);
            }
        }
    }

    Ok(stats)
}

pub fn read_journal(path: &Path) -> Result<Journal, String> {
    parse_journal(&read_journal_bytes(path)?)
}

fn read_journal_bytes(path: &Path) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|e| format!("Failed to read registration journal: {e}"))
}

fn parse_journal(raw: &[u8]) -> Result<Journal, String> {
    let trimmed = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw);
    serde_json::from_slice(trimmed)
        .map_err(|e| format!("Failed to parse registration journal: {e}"))
}

pub fn write_journal_atomic(
    state_dir: &Path,
    journal_path: &Path,
    state: &Journal,
) -> Result<(), String> {
    fs::create_dir_all(state_dir).map_err(|e| {
        format!(
            "Failed to create state directory {}: {e}",
            state_dir.display()
        )
    })?;
    let payload = serde_json::to_string_pretty(state)
        .map_err(|e| format!("Failed to serialize registration journal: {e}"))?;
    let tmp_name = format!("registration-{}.tmp", std::process::id());
    let tmp_path = state_dir.join(tmp_name);
    fs::write(&tmp_path, payload).map_err(|e| {
        format!(
            "Failed to write temporary journal {}: {e}",
            tmp_path.display()
        )
    })?;
    if let Err(e) = fs::rename(&tmp_path, journal_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Failed to publish registration journal: {e}"));
    }
    Ok(())
}

/// Registry values and journal as they were before one deferred MSI action.
/// Its rollback action restores them exactly, so a cancelled or failed
/// transaction keeps an earlier registration (MSI or portable ZIP) intact.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RollbackPoint {
    state: Journal,
    journal: Option<String>,
}

fn rollback_path(local_app_data: &Path, action: &str) -> PathBuf {
    local_app_data
        .join(STATE_DIR_NAME)
        .join(format!("rollback-{action}.json"))
}

fn all_entries() -> (Vec<String>, Vec<Entry>) {
    let extensions: Vec<String> = DEFAULT_EXTENSIONS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    // Only paths and names matter for a snapshot; they do not depend on the library.
    let entries = plan("", &extensions);
    (extensions, entries)
}

fn remove_dir_if_empty(dir: &Path) {
    if fs::read_dir(dir).is_ok_and(|mut rd| rd.next().is_none()) {
        let _ = fs::remove_dir(dir);
    }
}

/// Records the current state before `action` changes anything. Upgrades run
/// the old product's unregistration and the new registration in one
/// transaction, so each action keeps its own file.
pub fn save_rollback_point(
    reg: &dyn RegistryBackend,
    local_app_data: &Path,
    action: &str,
) -> Result<(), String> {
    let (state_dir, journal_path) = journal_paths(local_app_data);
    let (extensions, entries) = all_entries();
    let point = RollbackPoint {
        state: snapshot(reg, "", &extensions, &entries)?,
        journal: match fs::read_to_string(&journal_path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("Failed to read registration journal: {e}")),
        },
    };
    let path = rollback_path(local_app_data, action);
    fs::create_dir_all(&state_dir).map_err(|e| format!("Failed to create state directory: {e}"))?;
    let tmp = path.with_extension("tmp");
    let payload = serde_json::to_string(&point)
        .map_err(|e| format!("Failed to serialize rollback data: {e}"))?;
    fs::write(&tmp, payload)
        .and_then(|()| fs::rename(&tmp, &path))
        .map_err(|e| format!("Failed to save rollback data: {e}"))
}

/// Restores the state saved for `action`, if any. Returns whether it did.
pub fn roll_back(
    reg: &mut dyn RegistryBackend,
    local_app_data: &Path,
    action: &str,
) -> Result<bool, String> {
    let path = rollback_path(local_app_data, action);
    let point: RollbackPoint = match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| format!("Failed to parse rollback data: {e}"))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("Failed to read rollback data: {e}")),
    };
    let (state_dir, journal_path) = journal_paths(local_app_data);
    let (_, entries) = all_entries();
    if entries.len() != point.state.prior.len() {
        return Err("Invalid rollback data.".to_string());
    }
    for (entry, prior) in entries.iter().zip(&point.state.prior).rev() {
        if prior.exists {
            let value = prior.value.as_deref().unwrap_or("");
            reg.write_value(&entry.path, &entry.name, value, prior.kind)?;
        } else if matches!(
            reg.read_value(&entry.path, &entry.name),
            Ok(ReadValue::Present { .. })
        ) {
            reg.delete_value(&entry.path, &entry.name)?;
        }
    }
    let mut missing = point.state.missing.clone();
    missing.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    for key in &missing {
        reg.delete_key_if_empty(key)?;
    }
    match &point.journal {
        Some(text) => fs::write(&journal_path, text)
            .map_err(|e| format!("Failed to restore registration journal: {e}"))?,
        None if journal_path.exists() => fs::remove_file(&journal_path)
            .map_err(|e| format!("Failed to remove registration journal: {e}"))?,
        None => {}
    }
    let _ = fs::remove_file(&path);
    remove_dir_if_empty(&state_dir);
    Ok(true)
}

/// Drops all rollback data once the transaction has committed.
pub fn discard_rollback_point(local_app_data: &Path, action: &str) {
    let _ = fs::remove_file(rollback_path(local_app_data, action));
    remove_dir_if_empty(&local_app_data.join(STATE_DIR_NAME));
}

pub fn discard_rollback_points(local_app_data: &Path) {
    for action in ["register", "unregister"] {
        discard_rollback_point(local_app_data, action);
    }
}

pub fn journal_paths(local_app_data: &Path) -> (PathBuf, PathBuf) {
    let state_dir = local_app_data.join(STATE_DIR_NAME);
    let journal = state_dir.join(JOURNAL_FILENAME);
    (state_dir, journal)
}

pub fn normalize_dll_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_matches('"');
    let stripped = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    if stripped.is_empty() {
        return Err("Missing litematic_shell.dll path.".to_string());
    }
    let name = stripped.rsplit(['\\', '/']).next().unwrap_or("");
    if !name.eq_ignore_ascii_case("litematic_shell.dll") {
        return Err("Expected litematic_shell.dll.".to_string());
    }
    Ok(stripped.to_string())
}

pub fn paths_match_ignore_case(a: &str, b: &str) -> bool {
    let norm = |s: &str| {
        s.trim()
            .trim_matches('"')
            .strip_prefix(r"\\?\")
            .unwrap_or(s.trim().trim_matches('"'))
            .replace('/', "\\")
    };
    norm(a).eq_ignore_ascii_case(&norm(b))
}

#[derive(Debug)]
pub enum InstallError {
    Cancelled,
    Message(String),
}

/// Performs reversible install with optional replacement of an earlier journal
/// (e.g. a prior portable ZIP install) and automatic rollback on failure or cancel.
pub fn install_with_progress<F>(
    reg: &mut dyn RegistryBackend,
    local_app_data: &Path,
    dll_path: &str,
    replace: bool,
    mut on_step: F,
) -> Result<(), InstallError>
where
    F: FnMut(&str) -> bool,
{
    let dll = normalize_dll_path(dll_path).map_err(InstallError::Message)?;
    let (state_dir, journal_path) = journal_paths(local_app_data);

    if journal_path.exists() {
        if replace {
            if !on_step("Replacing earlier Litematic Preview registration...") {
                return Err(InstallError::Cancelled);
            }
            let prior_journal = read_journal(&journal_path).map_err(InstallError::Message)?;
            restore(reg, &prior_journal, &journal_path, &state_dir)
                .map_err(InstallError::Message)?;
        } else {
            return Err(InstallError::Message(
                "An installation journal exists. Uninstall the existing build first.".to_string(),
            ));
        }
    }

    let extensions: Vec<String> = DEFAULT_EXTENSIONS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let entries = plan(&dll, &extensions);

    if !on_step("Snapshotting prior Explorer registrations...") {
        return Err(InstallError::Cancelled);
    }
    let state = snapshot(reg, &dll, &extensions, &entries).map_err(InstallError::Message)?;

    // Journal publication precedes the first registry write so uninstall/rollback
    // can recover even after an interrupted install.
    write_journal_atomic(&state_dir, &journal_path, &state).map_err(InstallError::Message)?;

    for entry in &entries {
        let label = format!("Registering: {}", describe_entry(entry));
        if !on_step(&label) {
            let _ = restore(reg, &state, &journal_path, &state_dir);
            return Err(InstallError::Cancelled);
        }
        if let Err(err) = reg.write_value(&entry.path, &entry.name, &entry.value, ValueKind::String)
        {
            let _ = restore(reg, &state, &journal_path, &state_dir);
            return Err(InstallError::Message(err));
        }
    }

    Ok(())
}

/// Restores a prior installation from `registration-v1.json`.
/// If `expected_dll` is `Some`, only restores when the active journal belongs to that DLL.
/// A journal that cannot be parsed is left in place and reported as `Ok(None)`,
/// so it never blocks removing the product; read and restore failures are errors.
pub fn uninstall_with_progress<F>(
    reg: &mut dyn RegistryBackend,
    local_app_data: &Path,
    expected_dll: Option<&str>,
    mut on_step: F,
) -> Result<Option<RestoreStats>, String>
where
    F: FnMut(&str),
{
    let (state_dir, journal_path) = journal_paths(local_app_data);
    if !journal_path.exists() {
        on_step("No registration journal found; nothing to restore.");
        return Ok(None);
    }
    let state = match parse_journal(&read_journal_bytes(&journal_path)?) {
        Ok(state) => state,
        Err(e) => {
            on_step(&format!("{e}; leaving the journal in place."));
            return Ok(None);
        }
    };
    if let Some(expected) = expected_dll {
        if !expected.trim().is_empty() && !paths_match_ignore_case(&state.library, expected) {
            on_step("Active registration belongs to a different installation; leaving intact.");
            return Ok(None);
        }
    }
    on_step("Restoring prior Windows Explorer registrations...");
    let stats = restore(reg, &state, &journal_path, &state_dir)?;
    on_step(&format!(
        "Removed {} values, restored {} prior values, pruned {} empty keys.",
        stats.deleted_values, stats.restored_values, stats.removed_keys
    ));
    if stats.preserved_foreign > 0 {
        on_step(&format!(
            "Preserved {} handler entries claimed by another app.",
            stats.preserved_foreign
        ));
    }
    Ok(Some(stats))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use tempfile::TempDir;

    #[derive(Default)]
    struct MemReg {
        keys: BTreeMap<String, BTreeMap<String, (String, ValueKind)>>,
        fail_after_writes: Option<usize>,
        writes: usize,
    }

    impl MemReg {
        fn ensure_key(&mut self, path: &str) {
            let mut cur = String::new();
            for part in path.split('\\') {
                if !cur.is_empty() {
                    cur.push('\\');
                }
                cur.push_str(part);
                self.keys.entry(cur.clone()).or_default();
            }
        }

        fn set(&mut self, path: &str, name: &str, value: &str, kind: ValueKind) {
            self.ensure_key(path);
            self.keys
                .get_mut(path)
                .unwrap()
                .insert(name.to_string(), (value.to_string(), kind));
        }

        fn get(&self, path: &str, name: &str) -> Option<&str> {
            self.keys
                .get(path)
                .and_then(|vals| vals.get(name))
                .map(|(v, _)| v.as_str())
        }
    }

    impl RegistryBackend for MemReg {
        fn key_exists(&self, path: &str) -> bool {
            self.keys.contains_key(path)
        }

        fn read_value(&self, path: &str, name: &str) -> Result<ReadValue, String> {
            Ok(match self.keys.get(path).and_then(|m| m.get(name)) {
                Some((v, k)) => ReadValue::Present {
                    value: v.clone(),
                    kind: *k,
                },
                None => ReadValue::Missing,
            })
        }

        fn write_value(
            &mut self,
            path: &str,
            name: &str,
            value: &str,
            kind: ValueKind,
        ) -> Result<(), String> {
            if let Some(limit) = self.fail_after_writes {
                if self.writes >= limit {
                    return Err("simulated registry write failure".to_string());
                }
            }
            self.writes += 1;
            self.set(path, name, value, kind);
            Ok(())
        }

        fn delete_value(&mut self, path: &str, name: &str) -> Result<(), String> {
            if let Some(m) = self.keys.get_mut(path) {
                m.remove(name);
            }
            Ok(())
        }

        fn delete_key_if_empty(&mut self, path: &str) -> Result<bool, String> {
            let Some(vals) = self.keys.get(path) else {
                return Ok(false);
            };
            if !vals.is_empty() {
                return Ok(false);
            }
            let prefix = format!(r"{path}\");
            let has_child = self.keys.keys().any(|k| k.starts_with(&prefix));
            if has_child {
                return Ok(false);
            }
            self.keys.remove(path);
            Ok(true)
        }
    }

    #[test]
    fn install_and_uninstall_preserve_file_open_and_foreign_handlers() {
        let tmp = TempDir::new().unwrap();
        let mut reg = MemReg::default();
        let dll = r"C:\Users\Test\AppData\Local\Programs\Litematic Preview\litematic_shell.dll";

        // Pre-existing file-open association + prior preview handler on .litematic.
        reg.set(
            r"Software\Classes\.litematic",
            "",
            "Fixture.Open",
            ValueKind::String,
        );
        let preview_key = format!(r"{CLASSES_KEY}\.litematic\shellex\{PREVIEW_HANDLER_GUID}");
        let thumb_key = format!(r"{CLASSES_KEY}\.litematic\shellex\{THUMBNAIL_HANDLER_GUID}");
        reg.set(&preview_key, "", "PriorPreview", ValueKind::String);

        install_with_progress(&mut reg, tmp.path(), dll, true, |_| true).unwrap();

        assert_eq!(
            reg.get(r"Software\Classes\.litematic", ""),
            Some("Fixture.Open")
        );
        assert_eq!(reg.get(&preview_key, ""), Some(CLSID_PREVIEW));
        assert_eq!(reg.get(&thumb_key, ""), Some(CLSID_THUMBNAIL));

        // Simulate another app claiming the .litematic thumbnail handler after install.
        reg.set(&thumb_key, "", "LaterThumbnail", ValueKind::String);

        let stats = uninstall_with_progress(&mut reg, tmp.path(), Some(dll), |_| {})
            .unwrap()
            .unwrap();
        assert_eq!(stats.restored_values, 1);
        assert_eq!(stats.preserved_foreign, 1);
        assert_eq!(
            reg.get(r"Software\Classes\.litematic", ""),
            Some("Fixture.Open")
        );
        assert_eq!(reg.get(&preview_key, ""), Some("PriorPreview"));
        assert_eq!(reg.get(&thumb_key, ""), Some("LaterThumbnail"));
        assert!(!reg.key_exists(r"Software\Classes\.schem"));
        assert!(!tmp.path().join(STATE_DIR_NAME).exists());
    }

    #[test]
    fn msi_replace_takes_over_powershell_written_zip_journal() {
        let tmp = TempDir::new().unwrap();
        let mut reg = MemReg::default();
        let zip_dll = r"C:\Tools\LitematicZip\litematic_shell.dll";
        let msi_dll = r"C:\Users\Test\AppData\Local\Programs\Litematic Preview\litematic_shell.dll";

        // Simulate a legacy PS5.1 journal (BOM + single-element Extensions string + omitted .schem).
        let preview_key = format!(r"{CLASSES_KEY}\.litematic\shellex\{PREVIEW_HANDLER_GUID}");
        reg.set(&preview_key, "", "VeryOldPreview", ValueKind::String);

        let zip_exts = vec![".litematic".to_string()];
        let zip_entries = plan(zip_dll, &zip_exts);
        let zip_state = snapshot(&reg, zip_dll, &zip_exts, &zip_entries).unwrap();
        for e in &zip_entries {
            reg.set(&e.path, &e.name, &e.value, ValueKind::String);
        }
        let (state_dir, journal_path) = journal_paths(tmp.path());
        fs::create_dir_all(&state_dir).unwrap();
        // Write with UTF-8 BOM and Extensions as a single JSON string like PS 5.1 can emit.
        let mut val = serde_json::to_value(&zip_state).unwrap();
        val["Extensions"] = serde_json::Value::String(".litematic".to_string());
        fs::write(
            &journal_path,
            format!("\u{feff}{}", serde_json::to_string_pretty(&val).unwrap()),
        )
        .unwrap();

        // MSI takes over with replace = true.
        install_with_progress(&mut reg, tmp.path(), msi_dll, true, |_| true).unwrap();
        assert_eq!(
            reg.get(
                &format!(r"{CLASSES_KEY}\CLSID\{CLSID_PREVIEW}\InprocServer32"),
                ""
            ),
            Some(msi_dll)
        );
        assert_eq!(
            reg.get(
                &format!(r"{CLASSES_KEY}\.schem\shellex\{THUMBNAIL_HANDLER_GUID}"),
                ""
            ),
            Some(CLSID_THUMBNAIL)
        );

        // Uninstalling MSI restores the pre-ZIP handler cleanly.
        uninstall_with_progress(&mut reg, tmp.path(), Some(msi_dll), |_| {}).unwrap();
        assert_eq!(reg.get(&preview_key, ""), Some("VeryOldPreview"));
        assert!(!reg.key_exists(r"Software\Classes\.schem"));
    }

    #[test]
    fn rolls_back_completely_on_mid_install_failure() {
        let tmp = TempDir::new().unwrap();
        let mut reg = MemReg {
            fail_after_writes: Some(5),
            ..Default::default()
        };
        let dll = r"C:\Users\Test\AppData\Local\Programs\Litematic Preview\litematic_shell.dll";

        let err = install_with_progress(&mut reg, tmp.path(), dll, true, |_| true);
        assert!(matches!(err, Err(InstallError::Message(_))));
        assert!(reg.keys.is_empty(), "leftover keys: {:?}", reg.keys);
        assert!(!tmp.path().join(STATE_DIR_NAME).exists());
    }

    fn journal_text(tmp: &TempDir) -> Option<String> {
        fs::read_to_string(journal_paths(tmp.path()).1).ok()
    }

    #[test]
    fn rollback_point_restores_a_replaced_zip_install_and_journal() {
        let tmp = TempDir::new().unwrap();
        let mut reg = MemReg::default();
        let preview_key = format!(r"{CLASSES_KEY}\.litematic\shellex\{PREVIEW_HANDLER_GUID}");
        reg.set(&preview_key, "", "PriorPreview", ValueKind::String);
        let zip_dll = r"C:\Tools\Zip\litematic_shell.dll";
        let msi_dll = r"C:\Users\Test\AppData\Local\Programs\Litematic Preview\litematic_shell.dll";
        install_with_progress(&mut reg, tmp.path(), zip_dll, false, |_| true).unwrap();
        let (keys, journal) = (reg.keys.clone(), journal_text(&tmp));

        // Setup is cancelled after the MSI has taken over the ZIP registration.
        save_rollback_point(&reg, tmp.path(), "register").unwrap();
        install_with_progress(&mut reg, tmp.path(), msi_dll, true, |_| true).unwrap();
        assert!(roll_back(&mut reg, tmp.path(), "register").unwrap());
        assert_eq!(reg.keys, keys);
        assert_eq!(journal_text(&tmp), journal);
        assert!(!rollback_path(tmp.path(), "register").exists());
        assert!(!roll_back(&mut reg, tmp.path(), "register").unwrap());
    }

    #[test]
    fn rollback_point_restores_registration_after_cancelled_uninstall() {
        let tmp = TempDir::new().unwrap();
        let mut reg = MemReg::default();
        let dll = r"C:\Users\Test\AppData\Local\Programs\Litematic Preview\litematic_shell.dll";
        install_with_progress(&mut reg, tmp.path(), dll, true, |_| true).unwrap();
        let (keys, journal) = (reg.keys.clone(), journal_text(&tmp));

        save_rollback_point(&reg, tmp.path(), "unregister").unwrap();
        uninstall_with_progress(&mut reg, tmp.path(), Some(dll), |_| {}).unwrap();
        assert!(reg.keys.is_empty());
        assert!(roll_back(&mut reg, tmp.path(), "unregister").unwrap());
        assert_eq!(reg.keys, keys);
        assert_eq!(journal_text(&tmp), journal);

        // A committed uninstall leaves no state directory behind.
        save_rollback_point(&reg, tmp.path(), "unregister").unwrap();
        uninstall_with_progress(&mut reg, tmp.path(), Some(dll), |_| {}).unwrap();
        discard_rollback_points(tmp.path());
        assert!(!tmp.path().join(STATE_DIR_NAME).exists());
    }

    #[test]
    fn discarding_a_stale_rollback_point_keeps_the_other_action() {
        let tmp = TempDir::new().unwrap();
        let mut reg = MemReg::default();
        save_rollback_point(&reg, tmp.path(), "register").unwrap();
        save_rollback_point(&reg, tmp.path(), "unregister").unwrap();

        // A value the snapshot recorded as missing, written after the snapshot.
        let server = format!(r"{CLASSES_KEY}\CLSID\{CLSID_THUMBNAIL}\InprocServer32");
        reg.set(&server, "", "User.Changed", ValueKind::String);
        discard_rollback_point(tmp.path(), "register");
        assert!(!roll_back(&mut reg, tmp.path(), "register").unwrap());
        assert_eq!(reg.get(&server, ""), Some("User.Changed"));
        assert!(rollback_path(tmp.path(), "unregister").exists());
    }

    #[test]
    fn rollback_does_not_remove_unrelated_zip_journal() {
        let tmp = TempDir::new().unwrap();
        let mut reg = MemReg::default();
        let zip_dll = r"C:\Tools\Zip\litematic_shell.dll";
        let msi_dll = r"C:\Users\Test\AppData\Local\Programs\Litematic Preview\litematic_shell.dll";

        install_with_progress(&mut reg, tmp.path(), zip_dll, false, |_| true).unwrap();
        let res = uninstall_with_progress(&mut reg, tmp.path(), Some(msi_dll), |_| {}).unwrap();
        assert!(res.is_none());
        assert!(tmp
            .path()
            .join(STATE_DIR_NAME)
            .join("registration-v1.json")
            .exists());
        assert_eq!(
            reg.get(
                &format!(r"{CLASSES_KEY}\CLSID\{CLSID_THUMBNAIL}\InprocServer32"),
                ""
            ),
            Some(zip_dll)
        );
    }

    #[test]
    fn corrupt_journal_never_blocks_uninstall() {
        let tmp = TempDir::new().unwrap();
        let mut reg = MemReg::default();
        let (state_dir, journal) = journal_paths(tmp.path());
        fs::create_dir_all(&state_dir).unwrap();
        fs::write(&journal, b"{not json").unwrap();
        let mut steps = Vec::new();
        let res = uninstall_with_progress(&mut reg, tmp.path(), None, |s| steps.push(s.to_owned()));
        assert!(res.unwrap().is_none());
        assert!(journal.exists());
        assert!(steps
            .iter()
            .any(|s| s.contains("leaving the journal in place")));
        // A UTF-8 byte order mark from an older script is still accepted.
        let dll = r"C:\Tools\litematic_shell.dll";
        fs::remove_file(&journal).unwrap();
        install_with_progress(&mut reg, tmp.path(), dll, false, |_| true).unwrap();
        let mut bom = b"\xef\xbb\xbf".to_vec();
        bom.extend(fs::read(&journal).unwrap());
        fs::write(&journal, bom).unwrap();
        assert!(
            uninstall_with_progress(&mut reg, tmp.path(), Some(dll), |_| {})
                .unwrap()
                .is_some()
        );
    }
}
