use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use tracing::warn;

const STATE_VERSION: u32 = 1;
/// Telegram can restart update IDs at a random value after a week without updates, so an older
/// offset could silently discard new messages.
const MAX_OFFSET_AGE_SECONDS: i64 = 6 * 24 * 60 * 60;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u32,
    bot_id: Option<String>,
    offset: i64,
    updated_at: i64,
}

/// Polling offset persisted by atomically replacing one JSON file.
#[derive(Debug, Clone)]
pub struct OffsetStore {
    path: PathBuf,
    bot_id: Option<String>,
}

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
        .unwrap_or(0)
}

impl OffsetStore {
    /// `bot_id` is the public numeric bot ID, which keeps one bot from using another's offset.
    pub fn new(path: PathBuf, bot_id: Option<String>) -> Self {
        Self { path, bot_id }
    }

    pub fn load(&self) -> Result<Option<i64>> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                ensure!(
                    self.directory().is_dir(),
                    "directory of telegram.state_file does not exist"
                );
                return Ok(None);
            }
            Err(error) => return Err(error).context("failed to read telegram.state_file"),
        };
        let state: State = serde_json::from_slice(&bytes)
            .ok()
            .context("telegram.state_file is not a valid relaykit state file")?;
        ensure!(
            state.version == STATE_VERSION,
            "telegram.state_file has an unsupported version"
        );
        ensure!(
            state.bot_id == self.bot_id,
            "telegram.state_file belongs to a different bot"
        );
        if unix_now().saturating_sub(state.updated_at) > MAX_OFFSET_AGE_SECONDS {
            warn!("ignoring the offset in telegram.state_file because it is older than 6 days");
            return Ok(None);
        }
        Ok(Some(state.offset))
    }

    pub fn save(&self, offset: i64) -> Result<()> {
        let state = State {
            version: STATE_VERSION,
            bot_id: self.bot_id.clone(),
            offset,
            updated_at: unix_now(),
        };
        let mut bytes = serde_json::to_vec(&state).context("failed to serialize offset state")?;
        bytes.push(b'\n');

        let mut temporary = self.path.clone().into_os_string();
        temporary.push(".tmp");
        let temporary = PathBuf::from(temporary);
        let mut file =
            File::create(&temporary).context("failed to create temporary offset state")?;
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .context("failed to write offset state")?;
        fs::rename(&temporary, &self.path).context("failed to replace telegram.state_file")
    }

    fn directory(&self) -> &Path {
        match self.path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn round_trips_and_rejects_foreign_or_damaged_state() {
        let dir = TempDir::new();
        let path = dir.path().join("state.json");
        let store = OffsetStore::new(path.clone(), Some("123".to_owned()));
        assert_eq!(store.load().unwrap(), None);
        store.save(41).unwrap();
        store.save(42).unwrap();
        assert_eq!(store.load().unwrap(), Some(42));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        let other = OffsetStore::new(path.clone(), Some("456".to_owned()));
        assert!(
            other
                .load()
                .unwrap_err()
                .to_string()
                .contains("different bot")
        );

        fs::write(&path, r#"{"synthetic-secret"#).unwrap();
        let error = format!("{:#}", store.load().unwrap_err());
        assert!(error.contains("not a valid"), "{error}");
        assert!(!error.contains("synthetic-secret"), "{error}");

        let missing = OffsetStore::new(dir.path().join("missing/state.json"), None);
        assert!(missing.load().is_err());
    }

    #[test]
    fn ignores_an_offset_older_than_the_sequential_id_guarantee() {
        let dir = TempDir::new();
        let path = dir.path().join("state.json");
        let updated_at = unix_now() - MAX_OFFSET_AGE_SECONDS - 60;
        fs::write(
            &path,
            format!(r#"{{"version":1,"bot_id":null,"offset":9,"updated_at":{updated_at}}}"#),
        )
        .unwrap();
        assert_eq!(OffsetStore::new(path, None).load().unwrap(), None);
    }
}
