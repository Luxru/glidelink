use crate::error;
use crate::invite::{self, Invite};
use crate::layout::{device_id_from_hex, device_id_to_hex, DeviceId};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MAX_CONTROLLERS: usize = 32;
const MAX_FILE_BYTES: u64 = 128 * 1024;
pub const MAX_HOSTNAME_BYTES: usize = 253;

pub fn valid_hostname(name: &str) -> bool {
    !name.trim().is_empty()
        && name.len() <= MAX_HOSTNAME_BYTES
        && !name.chars().any(char::is_control)
}

pub fn local_hostname() -> String {
    let raw = gethostname::gethostname();
    let name = raw.to_string_lossy();
    if valid_hostname(&name) {
        name.into_owned()
    } else {
        "localhost".into()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControllerProfile {
    pub device_id: String,
    pub hostname: String,
    pub pairing_code: String,
    pub last_connected_at: u64,
}

fn version() -> u8 {
    1
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControllerHistory {
    #[serde(default = "version")]
    pub version: u8,
    #[serde(default)]
    pub selected_id: Option<String>,
    #[serde(default)]
    pub controllers: Vec<ControllerProfile>,
}

impl Default for ControllerHistory {
    fn default() -> Self {
        Self {
            version: version(),
            selected_id: None,
            controllers: Vec::new(),
        }
    }
}

impl ControllerHistory {
    pub fn preferred_code(&self) -> Option<&str> {
        self.controllers
            .iter()
            .find(|p| Some(&p.device_id) == self.selected_id.as_ref())
            .or_else(|| self.controllers.first())
            .map(|p| p.pairing_code.as_str())
    }

    fn validate(&mut self) -> Result<(), String> {
        if self.version != version() || self.controllers.len() > MAX_CONTROLLERS {
            return Err(error::code("E_CONTROLLERS_PARSE"));
        }
        let mut devices = HashSet::new();
        let mut codes = HashSet::new();
        for profile in &mut self.controllers {
            let id = device_id_from_hex(&profile.device_id)
                .filter(|id| *id != [0; 16])
                .ok_or_else(|| error::code("E_CONTROLLERS_PARSE"))?;
            profile.device_id = device_id_to_hex(&id);
            profile.pairing_code = invite::normalize_code(&profile.pairing_code);
            if !valid_hostname(&profile.hostname)
                || Invite::decode(&profile.pairing_code).is_err()
                || !devices.insert(profile.device_id.clone())
                || !codes.insert(profile.pairing_code.clone())
            {
                return Err(error::code("E_CONTROLLERS_PARSE"));
            }
        }
        if !self
            .controllers
            .iter()
            .any(|p| Some(&p.device_id) == self.selected_id.as_ref())
        {
            self.selected_id = self.controllers.first().map(|p| p.device_id.clone());
        }
        Ok(())
    }
}

/// Separate credential file; settings submitted by the session form cannot
/// replace its contents. Failed writes leave the in-memory selection unchanged.
#[derive(Clone)]
pub struct ControllerStore {
    path: Arc<PathBuf>,
    history: Arc<Mutex<Option<ControllerHistory>>>,
}

impl ControllerStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path: Arc::new(path),
            history: Arc::new(Mutex::new(None)),
        }
    }

    pub fn snapshot(&self) -> Result<ControllerHistory, String> {
        let mut slot = self.history.lock().map_err(|_| error::code("E_INTERNAL"))?;
        if slot.is_none() {
            *slot = Some(read(&self.path)?);
        }
        Ok(slot.as_ref().unwrap().clone())
    }

    fn update(
        &self,
        mutate: impl FnOnce(&mut ControllerHistory) -> Result<(), String>,
    ) -> Result<ControllerHistory, String> {
        let mut slot = self.history.lock().map_err(|_| error::code("E_INTERNAL"))?;
        let mut next = match slot.as_ref() {
            Some(book) => book.clone(),
            None => read(&self.path)?,
        };
        mutate(&mut next)?;
        next.validate()?;
        write(&self.path, &next)?;
        *slot = Some(next.clone());
        Ok(next)
    }

    pub fn remember(&self, device: DeviceId, hostname: &str, code: &str) -> Result<(), String> {
        let code = invite::normalize_code(code);
        Invite::decode(&code).map_err(|_| error::code("E_PAIRING_CODE"))?;
        if device == [0; 16] || !valid_hostname(hostname) {
            return Err(error::code("E_CONTROLLERS_PARSE"));
        }
        let id = device_id_to_hex(&device);
        self.update(|history| {
            history
                .controllers
                .retain(|p| p.device_id != id && p.pairing_code != code);
            history.controllers.insert(
                0,
                ControllerProfile {
                    device_id: id.clone(),
                    hostname: hostname.into(),
                    pairing_code: code,
                    last_connected_at: crate::net::protocol::now_ms(),
                },
            );
            history.controllers.truncate(MAX_CONTROLLERS);
            history.selected_id = Some(id);
            Ok(())
        })?;
        Ok(())
    }

    pub fn select(&self, id: &str) -> Result<ControllerProfile, String> {
        let history = self.update(|history| {
            if !history.controllers.iter().any(|p| p.device_id == id) {
                return Err(error::code("E_CONTROLLER_NOT_FOUND"));
            }
            history.selected_id = Some(id.into());
            Ok(())
        })?;
        Ok(history
            .controllers
            .into_iter()
            .find(|p| p.device_id == id)
            .unwrap())
    }
}

fn read(path: &Path) -> Result<ControllerHistory, String> {
    match fs::metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(ControllerHistory::default()),
        Err(e) => return Err(error::detail("E_CONTROLLERS_READ", e)),
        Ok(metadata) if metadata.len() > MAX_FILE_BYTES => {
            return Err(error::code("E_CONTROLLERS_PARSE"))
        }
        Ok(_) => {}
    }
    let bytes = fs::read(path).map_err(|e| error::detail("E_CONTROLLERS_READ", e))?;
    let mut history: ControllerHistory =
        serde_json::from_slice(&bytes).map_err(|_| error::code("E_CONTROLLERS_PARSE"))?;
    history.validate()?;
    Ok(history)
}

fn write(path: &Path, history: &ControllerHistory) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| error::code("E_CONTROLLERS_WRITE"))?;
    fs::create_dir_all(parent).map_err(|e| error::detail("E_CONTROLLERS_WRITE", e))?;
    // NamedTempFile creates an owner-only file on Unix before writing secrets.
    // Atomic replacement preserves the existing file on serialization/I/O errors.
    let mut temporary = tempfile::Builder::new()
        .prefix(".controllers-")
        .tempfile_in(parent)
        .map_err(|e| error::detail("E_CONTROLLERS_WRITE", e))?;
    let bytes =
        serde_json::to_vec_pretty(history).map_err(|_| error::code("E_CONTROLLERS_WRITE"))?;
    temporary
        .write_all(&bytes)
        .and_then(|_| temporary.as_file().sync_all())
        .map_err(|e| error::detail("E_CONTROLLERS_WRITE", e))?;
    temporary
        .persist(path)
        .map_err(|e| error::detail("E_CONTROLLERS_WRITE", e.error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    fn code(port: u16) -> String {
        Invite::generate(Ipv4Addr::new(192, 168, 1, 20), port).encode()
    }

    #[test]
    fn saves_hostnames_codes_and_selection_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("controllers.json");
        let store = ControllerStore::new(path.clone());
        assert!(store.snapshot().unwrap().controllers.is_empty());
        assert!(!path.exists());
        let first = code(45890);
        let second = code(45891);
        store.remember([1; 16], "DESKTOP-TEST", &first).unwrap();
        store.remember([2; 16], "Mac-mini", &second).unwrap();
        store.select(&device_id_to_hex(&[1; 16])).unwrap();
        let book = ControllerStore::new(path.clone()).snapshot().unwrap();
        assert_eq!(book.controllers.len(), 2);
        assert_eq!(book.preferred_code(), Some(first.as_str()));
        assert_eq!(book.controllers[0].hostname, "Mac-mini");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn reconnect_updates_same_device_and_invalid_input_leaves_file_intact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("controllers.json");
        let store = ControllerStore::new(path.clone());
        store.remember([1; 16], "OLD-NAME", &code(45890)).unwrap();
        let updated = code(45891);
        store.remember([1; 16], "NEW-NAME", &updated).unwrap();
        assert_eq!(store.snapshot().unwrap().controllers.len(), 1);
        assert_eq!(
            store.snapshot().unwrap().preferred_code(),
            Some(updated.as_str())
        );
        let original = fs::read(&path).unwrap();
        assert!(store.select("missing").is_err());
        assert!(store.remember([2; 16], "bad\nname", &updated).is_err());
        assert!(store.remember([2; 16], "hostname", "invalid").is_err());
        assert_eq!(fs::read(path).unwrap(), original);
    }

    #[test]
    fn corrupt_or_unknown_version_files_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("controllers.json");
        for bytes in ["{broken", "{\"version\":99}"] {
            fs::write(&path, bytes).unwrap();
            let store = ControllerStore::new(path.clone());
            assert!(store.snapshot().is_err());
            assert!(store.remember([1; 16], "hostname", &code(45890)).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), bytes);
        }
    }
}
