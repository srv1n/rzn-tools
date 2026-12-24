use crate::auth::AuthDetails;
use std::{
    collections::HashMap,
    io::{ErrorKind, Write},
    path::PathBuf,
    sync::{Mutex, OnceLock},
};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("store unavailable: {0}")]
    Unavailable(String),
    #[error("persist error: {0}")]
    Persist(String),
    /// The file is there but holds no readable store. Nothing is written over it.
    #[error("{path} cannot be read ({reason}); it was left as it is: repair it, or move it away to start again")]
    Unreadable { path: String, reason: String },
}

pub trait AuthStore: Send + Sync {
    fn load(&self, provider: &str) -> Option<AuthDetails>;
    fn save(&self, provider: &str, auth: &AuthDetails) -> Result<(), StoreError>;
}

/// Auth profile key delimiter used by [`FileAuthStore`].
///
/// We treat the key before the delimiter as the connector/provider name, and the key after
/// the delimiter as the profile name.
///
/// A key without this delimiter is the default profile.
pub const AUTH_PROFILE_DELIM: &str = "::";
pub const CONFIG_DIR_NAME: &str = "rzn-tools";

static INVOCATION_AUTH: OnceLock<Mutex<HashMap<String, AuthDetails>>> = OnceLock::new();

/// Keep credentials in the sidecar process instead of the user's global auth file.
pub fn enable_invocation_scoped_auth() {
    let store = INVOCATION_AUTH.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut map) = store.lock() {
        map.clear();
    }
}

fn invocation_auth() -> Option<&'static Mutex<HashMap<String, AuthDetails>>> {
    INVOCATION_AUTH.get()
}

pub fn config_dir() -> PathBuf {
    crate::paths::config_base_dir().join(CONFIG_DIR_NAME)
}

/// A simple in-memory store, mainly for testing.
pub struct MemoryAuthStore {
    map: std::sync::Mutex<std::collections::HashMap<String, AuthDetails>>,
}

impl MemoryAuthStore {
    pub fn new() -> Self {
        Self {
            map: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }
}

impl Default for MemoryAuthStore {
    fn default() -> Self {
        Self::new()
    }
}

impl AuthStore for MemoryAuthStore {
    fn load(&self, provider: &str) -> Option<AuthDetails> {
        self.map.lock().ok()?.get(provider).cloned()
    }
    fn save(&self, provider: &str, auth: &AuthDetails) -> Result<(), StoreError> {
        self.map
            .lock()
            .map_err(|e| StoreError::Persist(format!("lock poisoned: {}", e)))?
            .insert(provider.to_string(), auth.clone());
        Ok(())
    }
}

/// A simple file-backed JSON store at `~/.config/rzn-tools/auth.json` (Unix)
/// or `%APPDATA%/rzn-tools/auth.json` (Windows).
///
/// One file holds every connector's credentials, so a save holds an exclusive lock on
/// `auth.json.lock` while it reads, changes and replaces the file, and replaces it by rename: no
/// reader sees half a file, and no overlapping save drops another's key. A file that cannot be
/// read fails the save. A load has no place for that failure, so it logs it and finds nothing.
pub struct FileAuthStore {
    path: std::path::PathBuf,
}

/// How long one refresh request may take. It holds the refresh lock.
#[cfg(any(feature = "x-api", feature = "microsoft-graph"))]
pub(crate) const REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Long enough for a refresh that runs into its timeout, and one more after it.
#[cfg(any(feature = "x-api", feature = "microsoft-graph"))]
const REFRESH_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(70);

/// See [`FileAuthStore::lock_refresh`]. Dropping it, or the death of the process, lets go.
#[cfg(any(feature = "x-api", feature = "microsoft-graph"))]
pub(crate) struct RefreshLock(#[allow(dead_code)] Option<std::fs::File>);

impl FileAuthStore {
    pub fn new_default() -> Self {
        let dir = config_dir();
        let path = dir.join("auth.json");
        if invocation_auth().is_none() {
            std::fs::create_dir_all(&dir).ok();
        }
        Self { path }
    }

    /// The store in another file, for tests.
    #[cfg(all(test, any(feature = "x-api", feature = "microsoft-graph")))]
    pub(crate) fn at(path: PathBuf) -> Self {
        Self { path }
    }

    /// The key of the provider's stored profile that `matches`.
    #[cfg(any(feature = "x-api", feature = "microsoft-graph"))]
    pub(crate) fn find_key(
        &self,
        provider: &str,
        matches: impl Fn(&AuthDetails) -> bool,
    ) -> Option<String> {
        self.read_map()
            .into_iter()
            .filter(|(key, details)| Self::parse_key(key).0 == provider && matches(details))
            .map(|(key, _)| key)
            .min()
    }

    /// Puts a refreshed login's fields in one stored key and keeps its others. Answers `false`,
    /// and changes nothing, when the key no longer holds the refresh token that was `spent`:
    /// somebody signed in again, or out, in the meantime.
    #[cfg(any(feature = "x-api", feature = "microsoft-graph"))]
    pub(crate) fn save_refreshed(
        &self,
        key: &str,
        (token_field, spent): (&str, &str),
        fields: &AuthDetails,
    ) -> Result<bool, StoreError> {
        self.update(|map| {
            let stored = map.get_mut(key);
            let Some(details) =
                stored.filter(|d| d.get(token_field).map(String::as_str) == Some(spent))
            else {
                return false;
            };
            for (name, value) in fields.iter() {
                details.insert(name.clone(), value.clone());
            }
            true
        })
    }

    /// Waits until no other process or connector refreshes a login of this store. Hold the answer
    /// across the reread, the request and the save. This lock is not the one saves take, so a slow
    /// refresh stops no save, and the wait gives its thread back.
    #[cfg(any(feature = "x-api", feature = "microsoft-graph"))]
    pub(crate) async fn lock_refresh(&self) -> Result<RefreshLock, StoreError> {
        if invocation_auth().is_some() {
            return Ok(RefreshLock(None));
        }
        let file = self.open_lock(".refresh.lock")?;
        let give_up = tokio::time::Instant::now() + REFRESH_LOCK_WAIT;
        loop {
            match fs4::FileExt::try_lock(&file) {
                Ok(()) => return Ok(RefreshLock(Some(file))),
                Err(fs4::TryLockError::Error(e)) => {
                    return Err(StoreError::Persist(format!("refresh lock: {e}")))
                }
                Err(fs4::TryLockError::WouldBlock) if tokio::time::Instant::now() >= give_up => {
                    return Err(StoreError::Unavailable(
                        "another process is still refreshing a login; try again".to_string(),
                    ))
                }
                Err(fs4::TryLockError::WouldBlock) => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await
                }
            }
        }
    }

    /// Returns the path to the auth config file
    pub fn config_path(&self) -> String {
        self.path.display().to_string()
    }

    /// Build a storage key for a `(provider, profile)` pair.
    ///
    /// The default profile uses the provider name. Named profiles use the delimiter.
    pub fn key_for_profile(provider: &str, profile: &str) -> String {
        if profile == "default" {
            provider.to_string()
        } else {
            format!("{provider}{AUTH_PROFILE_DELIM}{profile}")
        }
    }

    /// Parse a storage key into `(provider, profile)`.
    ///
    /// Keys without the delimiter map to `profile = "default"`.
    pub fn parse_key(key: &str) -> (String, String) {
        if let Some((provider, profile)) = key.split_once(AUTH_PROFILE_DELIM) {
            (provider.to_string(), profile.to_string())
        } else {
            (key.to_string(), "default".to_string())
        }
    }

    /// Load auth details for a provider/profile combination.
    pub fn load_profile(&self, provider: &str, profile: &str) -> Option<AuthDetails> {
        self.load(&Self::key_for_profile(provider, profile))
    }

    /// Save auth details for a provider/profile combination.
    pub fn save_profile(
        &self,
        provider: &str,
        profile: &str,
        auth: &AuthDetails,
    ) -> Result<(), StoreError> {
        self.save(&Self::key_for_profile(provider, profile), auth)
    }

    /// Remove credentials for a specific provider profile.
    pub fn remove_profile(&self, provider: &str, profile: &str) -> Result<bool, StoreError> {
        self.remove(&Self::key_for_profile(provider, profile))
    }

    /// List configured profiles for a provider.
    pub fn list_profiles_for_provider(&self, provider: &str) -> Vec<String> {
        let map = self.read_map();
        let mut profiles = map
            .keys()
            .filter_map(|k| {
                let (p, profile) = Self::parse_key(k);
                (p == provider).then_some(profile)
            })
            .collect::<Vec<_>>();
        profiles.sort();
        profiles.dedup();
        profiles
    }

    /// Resolve an "effective" profile name for a provider when the caller did not specify one.
    ///
    /// Selection rules:
    /// 1) If default credentials exist under the plain provider key, return `"default"`.
    /// 2) Otherwise, if any `provider::profile` entries exist, return the first profile
    ///    in sorted order (deterministic).
    pub fn resolve_profile_for_provider(&self, provider: &str) -> Option<String> {
        if self.load(provider).is_some() {
            return Some("default".to_string());
        }
        self.list_profiles_for_provider(provider).into_iter().next()
    }

    /// Remove credentials for a specific provider
    pub fn remove(&self, provider: &str) -> Result<bool, StoreError> {
        self.update(|map| map.remove(provider).is_some())
    }

    /// List all configured providers
    pub fn list_providers(&self) -> Vec<String> {
        self.read_map().keys().cloned().collect()
    }

    /// Every stored key. A file that cannot be read is logged and answers none.
    fn read_map(&self) -> HashMap<String, AuthDetails> {
        if let Some(store) = invocation_auth() {
            return store.lock().map(|map| map.clone()).unwrap_or_default();
        }
        self.read_file().unwrap_or_else(|error| {
            tracing::error!(%error, "stored credentials were not loaded");
            HashMap::new()
        })
    }

    /// The file's keys: none when there is no file, an error when it cannot be read.
    fn read_file(&self) -> Result<HashMap<String, AuthDetails>, StoreError> {
        let unreadable = |reason: String| StoreError::Unreadable {
            path: self.config_path(),
            reason,
        };
        match std::fs::read_to_string(&self.path) {
            // The parser's own text can quote the file, which holds secrets; its position cannot.
            Ok(text) => serde_json::from_str(&text).map_err(|e| {
                unreadable(format!(
                    "not a valid store at line {} column {}",
                    e.line(),
                    e.column()
                ))
            }),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(HashMap::new()),
            Err(error) => Err(unreadable(error.to_string())),
        }
    }

    /// Changes the stored keys under the lock, and writes them when `change` answers `true`.
    fn update(
        &self,
        change: impl FnOnce(&mut HashMap<String, AuthDetails>) -> bool,
    ) -> Result<bool, StoreError> {
        if let Some(store) = invocation_auth() {
            let mut map = store
                .lock()
                .map_err(|e| StoreError::Persist(format!("lock poisoned: {e}")))?;
            return Ok(change(&mut map));
        }
        // Held until `lock` is dropped; the system drops it for a process that dies.
        let lock = self.open_lock(".lock")?;
        fs4::FileExt::lock(&lock).map_err(|e| StoreError::Persist(format!("lock: {e}")))?;
        let mut map = self.read_file()?;
        let changed = change(&mut map);
        if changed {
            self.replace_file(&map)?;
        }
        Ok(changed)
    }

    fn open_lock(&self, suffix: &str) -> Result<std::fs::File, StoreError> {
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.beside(suffix))
            .map_err(|e| StoreError::Persist(format!("open lock: {e}")))
    }

    /// Writes a new file beside the old one and renames it over it. Call it under the lock.
    fn replace_file(&self, map: &HashMap<String, AuthDetails>) -> Result<(), StoreError> {
        let text = serde_json::to_string_pretty(map)
            .map_err(|e| StoreError::Persist(format!("serde: {e}")))?;
        let temp = self.beside(".tmp");
        let write = || -> std::io::Result<()> {
            // One left by a writer that died, perhaps with other permissions.
            match std::fs::remove_file(&temp) {
                Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
                _ => {}
            }
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            // Restrictive permissions on Unix (owner read/write only)
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options.open(&temp)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            drop(file);
            // A linked auth.json stays a link: the file it names is replaced.
            let target = std::fs::canonicalize(&self.path).unwrap_or_else(|_| self.path.clone());
            std::fs::rename(&temp, target)
        };
        write().map_err(|e| {
            let _ = std::fs::remove_file(&temp);
            StoreError::Persist(e.to_string())
        })
    }

    /// The path of a file in the same directory, named after the store's own.
    fn beside(&self, suffix: &str) -> PathBuf {
        let file = std::fs::canonicalize(&self.path).unwrap_or_else(|_| self.path.clone());
        let mut name = file.into_os_string();
        name.push(suffix);
        name.into()
    }
}

impl AuthStore for FileAuthStore {
    fn load(&self, provider: &str) -> Option<AuthDetails> {
        let map = self.read_map();
        map.get(provider).cloned()
    }

    fn save(&self, provider: &str, auth: &AuthDetails) -> Result<(), StoreError> {
        self.update(|map| {
            map.insert(provider.to_string(), auth.clone());
            true
        })
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of the test's own, removed with it.
    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let name = format!("rzn-auth-store-{}-{n}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn store(&self) -> FileAuthStore {
            FileAuthStore {
                path: self.0.join("auth.json"),
            }
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn token(value: &str) -> AuthDetails {
        AuthDetails::from_iter([("token".to_string(), value.to_string())])
    }

    #[test]
    fn profile_key_roundtrip() {
        let (p, prof) = FileAuthStore::parse_key("reddit");
        assert_eq!(p, "reddit");
        assert_eq!(prof, "default");

        let key = FileAuthStore::key_for_profile("reddit", "default");
        assert_eq!(key, "reddit");

        let key = FileAuthStore::key_for_profile("reddit", "work");
        assert_eq!(key, "reddit::work");

        let (p, prof) = FileAuthStore::parse_key(&key);
        assert_eq!(p, "reddit");
        assert_eq!(prof, "work");
    }

    #[test]
    fn resolves_default_profile() {
        let dir = Dir::new();
        let store = dir.store();

        let auth = AuthDetails::from_iter([("token".to_string(), "x".to_string())]);
        store.save("reddit", &auth).unwrap();

        assert_eq!(
            store.resolve_profile_for_provider("reddit").as_deref(),
            Some("default")
        );
    }

    #[test]
    fn overlapping_saves_keep_every_key() {
        let dir = Dir::new();
        std::thread::scope(|scope| {
            for name in ["one", "two"] {
                let store = dir.store();
                scope.spawn(move || {
                    for n in 0..100 {
                        store.save(name, &token(&n.to_string())).unwrap();
                        // A reader never sees half a file.
                        assert!(store.read_file().unwrap().contains_key(name));
                    }
                });
            }
        });
        for name in ["one", "two"] {
            assert_eq!(dir.store().load(name), Some(token("99")), "{name}");
        }
    }

    #[test]
    fn a_file_that_cannot_be_read_is_never_written_over() {
        let dir = Dir::new();
        let store = dir.store();
        for broken in [
            "",
            "{\"reddit\": {\"token\": \"s3cret",
            "[]",
            "{\"reddit\": \"s3cret\"}",
        ] {
            std::fs::write(&store.path, broken).unwrap();
            let error = store.save("slack", &token("x")).unwrap_err();
            assert!(matches!(error, StoreError::Unreadable { .. }), "{error}");
            assert!(!error.to_string().contains("s3cret"), "{error}");
            assert!(store.remove("reddit").is_err());
            assert!(store.load("reddit").is_none());
            assert_eq!(std::fs::read_to_string(&store.path).unwrap(), broken);
        }
    }

    #[test]
    fn a_missing_file_is_an_empty_store_and_a_save_creates_it() {
        let dir = Dir::new();
        let store = dir.store();
        assert!(store.list_providers().is_empty());
        assert!(!store.remove("reddit").unwrap());
        assert!(!store.path.exists());
        // Left by a writer that died before its rename.
        std::fs::write(store.beside(".tmp"), "half").unwrap();
        store.save("reddit", &token("x")).unwrap();
        assert_eq!(store.load("reddit"), Some(token("x")));
        assert!(!store.beside(".tmp").exists());
        assert!(store.remove("reddit").unwrap());
        assert!(store.list_providers().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_saved_file_is_private_and_a_link_to_it_stays_a_link() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Dir::new();
        let store = dir.store();
        let real = dir.0.join("real.json");
        std::fs::write(&real, "{}").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&real, &store.path).unwrap();
        store.save("reddit", &token("x")).unwrap();
        assert!(std::fs::symlink_metadata(&store.path).unwrap().is_symlink());
        assert!(std::fs::read_to_string(&real).unwrap().contains("reddit"));
        let mode = std::fs::metadata(&real).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
