use super::{ProviderConfig, invalid, reference};
use crate::models::ModelError;
use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use zeroize::{Zeroize, Zeroizing};

pub struct SecretValue(String);

impl SecretValue {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl Drop for SecretValue {
    fn drop(&mut self) {
        // Wipe the heap buffer before it is freed; Debug/Display already redact.
        self.0.zeroize();
        #[cfg(test)]
        assert!(self.0.is_empty());
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretSource {
    EnvVar,
    CredentialsFile,
    Keyless,
}

pub trait CredentialsStore: Send + Sync {
    /// Environment first, then the named file entry. Only keyless routes return None.
    fn resolve(
        &self,
        provider: &ProviderConfig,
    ) -> Result<(Option<SecretValue>, SecretSource), ModelError>;
    /// Path of the backing env file, when the store has one. Lets callers that
    /// hold only \`&dyn CredentialsStore\` persist rotated credentials later.
    fn env_file_path(&self) -> Option<PathBuf> {
        None
    }

    fn store(&self, name: &str, value: &SecretValue) -> Result<(), ModelError>;
    fn remove(&self, name: &str) -> Result<(), ModelError>;
}

pub struct EnvFileStore {
    pub path: PathBuf,
}

impl EnvFileStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl fmt::Display for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

pub(super) fn io_error(e: io::Error) -> ModelError {
    ModelError::Unavailable(format!(
        "Configuration file operation failed ({})",
        e.kind()
    ))
}

#[cfg(windows)]
fn owner_acl(path: &Path, create: bool) -> io::Result<()> {
    let script = r#"
    $ErrorActionPreference = 'Stop'
    $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User
    $acl = Get-Acl -LiteralPath $env:DESKDIVE_ACL_PATH
    if ($env:DESKDIVE_ACL_CREATE -eq 'true') {
        $acl.SetAccessRuleProtection($true,$false)
        $acl.SetOwner($sid)
        $acl.SetAccessRule([Security.AccessControl.FileSystemAccessRule]::new($sid,'FullControl','Allow'))
        Set-Acl -LiteralPath $env:DESKDIVE_ACL_PATH -AclObject $acl
        $acl = Get-Acl -LiteralPath $env:DESKDIVE_ACL_PATH
    }
    if (!$acl.AreAccessRulesProtected -or $acl.GetOwner([Security.Principal.SecurityIdentifier]) -ne $sid) {exit 1}
    foreach ($rule in $acl.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier])) {
        if ($rule.IdentityReference -ne $sid) {exit 1}
    }
    "#;
    // Windows PowerShell 5.1 must not inherit a PowerShell 7 PSModulePath, or it
    // autoloads the 7.x Microsoft.PowerShell.Security module and Get-Acl fails.
    let status = std::process::Command::new("powershell.exe")
        .env_remove("PSModulePath")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("DESKDIVE_ACL_PATH", path)
        .env("DESKDIVE_ACL_CREATE", create.to_string())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::ErrorKind::PermissionDenied.into())
    }
}

pub(super) fn sibling(path: &Path, suffix: impl AsRef<std::ffi::OsStr>) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    PathBuf::from(name)
}

pub(super) fn lock(path: &Path) -> io::Result<File> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(sibling(path, "lock"))?;
    lock.lock()?;
    Ok(lock)
}

pub(super) fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.write(true).create_new(true).open(path)?;
    let result = (|| {
        #[cfg(windows)]
        owner_acl(path, true)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    drop(file);
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

pub(super) fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temp = sibling(path, format!("{}.tmp", uuid::Uuid::new_v4()));
    write_new(&temp, bytes)?;
    fs::rename(&temp, path).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

fn entry(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    let (key, value) = line
        .strip_prefix("export ")
        .unwrap_or(line)
        .split_once('=')?;
    let value = value.trim();
    let value = match value.chars().next() {
        Some(quote @ ('"' | '\'')) => value[1..].strip_suffix(quote)?,
        _ => value,
    };
    Some((key.trim(), value))
}

impl EnvFileStore {
    fn read(&self) -> io::Result<Zeroizing<String>> {
        let mut file = match File::open(&self.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(Zeroizing::new(String::new()));
            }
            result => result?,
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let meta = file.metadata()?;
            let uid = std::process::Command::new("/usr/bin/id")
                .arg("-u")
                .output()?;
            if !uid.status.success()
                || String::from_utf8_lossy(&uid.stdout).trim() != meta.uid().to_string()
                || !meta.is_file()
                || meta.permissions().mode() & 0o777 != 0o600
            {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        #[cfg(windows)]
        owner_acl(&self.path, false)?;
        let mut source = Zeroizing::new(String::new());
        file.read_to_string(&mut source)?;
        Ok(source)
    }

    pub fn names(&self) -> Result<Vec<String>, ModelError> {
        let source = self.read().map_err(io_error)?;
        let mut names: Vec<_> = source
            .lines()
            .filter_map(entry)
            .filter(|(key, value)| reference(key, false).is_ok() && !value.is_empty())
            .map(|(key, _)| key.to_owned())
            .collect();
        names.sort_unstable();
        names.dedup();
        Ok(names)
    }

    pub fn lookup(&self, name: &str) -> Result<Option<SecretValue>, ModelError> {
        reference(name, false)?;
        let source = self.read().map_err(io_error)?;
        Ok(source
            .lines()
            .filter_map(entry)
            .find(|(key, value)| *key == name && !value.trim().is_empty())
            .map(|(_, value)| SecretValue::new(value)))
    }

    fn update(&self, name: &str, value: Option<&SecretValue>) -> Result<(), ModelError> {
        reference(name, false)?;
        if let Some(value) = value
            && (value.expose().trim().is_empty() || value.expose().contains(['\r', '\n', '\0']))
        {
            return Err(invalid("Expected a nonempty single-line credential"));
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(io_error)?;
        }
        let _guard = lock(&self.path).map_err(io_error)?;
        let source = self.read().map_err(io_error)?;
        let extra = value.map_or(0, |v| name.len() + v.expose().len() + "\n=''\n".len());
        let mut updated = Zeroizing::new(String::with_capacity(source.len() + extra));
        for line in source.split_inclusive('\n') {
            if entry(line).is_none_or(|(key, _)| key != name) {
                updated.push_str(line);
            }
        }
        if let Some(value) = value {
            if !updated.is_empty() && !updated.ends_with('\n') {
                updated.push('\n');
            }
            updated.push_str(name);
            updated.push_str("='");
            updated.push_str(value.expose());
            updated.push_str("'\n");
        }
        if source != updated {
            replace(&self.path, updated.as_bytes()).map_err(io_error)?;
        }
        Ok(())
    }
}

impl CredentialsStore for EnvFileStore {
    fn env_file_path(&self) -> Option<PathBuf> {
        Some(self.path.clone())
    }


    fn resolve(
        &self,
        provider: &ProviderConfig,
    ) -> Result<(Option<SecretValue>, SecretSource), ModelError> {
        provider.validate_references()?;
        let profile = provider.profile();
        let variable = if crate::models::EnginePresetId::from_kind(provider.kind.trim())
            .is_known_local_engine()
        {
            provider.api_key_env.as_deref()
        } else {
            profile.credential_env()
        };
        let Some(name) = provider.credential_name.as_deref().or(variable) else {
            return Ok((None, SecretSource::Keyless));
        };
        if let Ok(value) = std::env::var(variable.unwrap_or(name))
            && !value.trim().is_empty()
        {
            return Ok((Some(SecretValue::new(value)), SecretSource::EnvVar));
        }
        let value = self.lookup(name)?.ok_or_else(|| ModelError::MissingEnv {
            variable: variable.unwrap_or(name).into(),
            profile: name.into(),
        })?;
        Ok((Some(value), SecretSource::CredentialsFile))
    }
    fn store(&self, name: &str, value: &SecretValue) -> Result<(), ModelError> {
        self.update(name, Some(value))
    }
    fn remove(&self, name: &str) -> Result<(), ModelError> {
        self.update(name, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_redacts_and_clears_before_deallocation() {
        let secret = SecretValue::new("private value");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert_eq!(format!("{secret}"), "[REDACTED]");
        assert!(!secret.expose().is_empty());
        // Drop zeroizes the buffer; the cfg(test) assertion in Drop proves
        // the value is cleared before deallocation without printing it.
        drop(secret);
    }

    #[test]
    fn credentials_rewrite_preserves_unrelated_lines() {
        let root = tempfile::tempdir().unwrap();
        let store = EnvFileStore::new(root.path().join("env"));
        write_new(&store.path, b"# first\nexport one='old'\ntwo=keep").unwrap();
        store.store("one", &SecretValue::new("new")).unwrap();
        let source: Zeroizing<String> = store.read().unwrap();
        assert_eq!(source.as_str(), "# first\ntwo=keep\none='new'\n");
        assert_eq!(store.lookup("one").unwrap().unwrap().expose(), "new");
        store.remove("one").unwrap();
        assert!(store.lookup("one").unwrap().is_none());
    }
}
