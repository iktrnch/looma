//! Stage only the Codex login cache. Each agent keeps its own session state.
use super::{block, io_fault, real_dir, strict};
use crate::domain::{Fault, Result};
use serde_json::Value;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use tempfile::{NamedTempFile, TempDir};
use tokio::{process::Command, sync::Mutex};

pub(super) static USE_AUTH: Mutex<()> = Mutex::const_new(());
const MAX_CACHE_BYTES: u64 = 1024 * 1024;

struct Cache {
    bytes: Vec<u8>,
    tokens: Vec<String>,
}

impl Cache {
    fn read(path: &Path) -> Result<Self> {
        let invalid = || {
            block(&format!(
                "Codex needs a private ChatGPT login at {}. Run codex login with CODEX_HOME set to its parent directory",
                path.display()
            ))
        };
        // An agent can modify its staged cache. Do not follow symlinks, open a
        // FIFO in blocking mode, or accept a hardlink into the host filesystem.
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| invalid())?;
        let meta = file.metadata().map_err(|_| invalid())?;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.uid() != nix::unistd::geteuid().as_raw()
            || meta.mode() & 0o077 != 0
        {
            return Err(invalid());
        }
        let mut bytes = Vec::new();
        file.take(MAX_CACHE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| invalid())?;
        if bytes.len() as u64 > MAX_CACHE_BYTES {
            return Err(invalid());
        }
        let data = strict::parse(&bytes).map_err(|_| invalid())?;
        if data["auth_mode"] != "chatgpt" || !data["OPENAI_API_KEY"].is_null() {
            return Err(invalid());
        }
        let tokens = ["access_token", "refresh_token", "id_token"]
            .into_iter()
            .map(|key| {
                data["tokens"][key]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
                    .ok_or_else(invalid)
            })
            .collect::<Result<_>>()?;
        Ok(Self { bytes, tokens })
    }
}

pub(super) struct StagedAuth {
    home: TempDir,
    dir: PathBuf,
    original: Cache,
}

impl StagedAuth {
    pub(super) fn new(dir: &Path) -> Result<Self> {
        real_dir(dir).map_err(|_| {
            block(&format!(
                "codex_auth_dir {} must be an existing canonical directory",
                dir.display()
            ))
        })?;
        let meta = dir.metadata().map_err(io_fault)?;
        if meta.uid() != nix::unistd::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
            return Err(block(&format!(
                "codex_auth_dir {} must be private and owned by the service user",
                dir.display()
            )));
        }
        let original = Cache::read(&dir.join("auth.json"))?;
        // Keep temporary credentials under the already private auth directory.
        let home = tempfile::Builder::new()
            .prefix(".twillom-codex-")
            .tempdir_in(dir)
            .map_err(io_fault)?;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(home.path().join("auth.json"))
            .and_then(|mut f| f.write_all(&original.bytes))
            .map_err(io_fault)?;
        Ok(Self {
            home,
            dir: dir.to_owned(),
            original,
        })
    }

    pub(super) fn mount(&self, cmd: &mut Command) {
        cmd.args(["--bind"])
            .arg(self.home.path())
            .arg("/codex-home");
        cmd.env("CODEX_HOME", "/codex-home");
    }

    /// Preserve a rotated login even if the turn failed after refreshing it.
    /// The caller runs this after the isolated child has exited.
    pub(super) fn finish(&self, output: Option<&mut Value>) -> Result<()> {
        let current = Cache::read(&self.home.path().join("auth.json"))?;
        if let Some(output) = output {
            redact(output, self.original.tokens.iter().chain(&current.tokens));
        }
        if current.bytes == self.original.bytes {
            return Ok(());
        }
        let path = self.dir.join("auth.json");
        if Cache::read(&path)?.bytes != self.original.bytes {
            return Err(Fault::Block(
                "Codex login changed during the run. Restart with the new login".into(),
            ));
        }
        let mut file = NamedTempFile::new_in(&self.dir).map_err(io_fault)?;
        file.write_all(&current.bytes)
            .and_then(|()| file.as_file().sync_all())
            .map_err(io_fault)?;
        file.persist(path).map_err(|err| io_fault(err.error))?;
        File::open(&self.dir)
            .and_then(|f| f.sync_all())
            .map_err(io_fault)
    }
}

fn redact<'a>(output: &mut Value, tokens: impl Iterator<Item = &'a String> + Clone) {
    match output {
        Value::String(text) => {
            for token in tokens {
                *text = text.replace(token, "[REDACTED]");
            }
        }
        Value::Object(fields) => fields
            .values_mut()
            .for_each(|value| redact(value, tokens.clone())),
        Value::Array(values) => values
            .iter_mut()
            .for_each(|value| redact(value, tokens.clone())),
        _ => {}
    }
}
