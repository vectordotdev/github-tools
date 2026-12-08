//! Canonical, atomic writes for complete repository snapshots.
use super::sorted_json;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::{collections::BTreeMap, fs, io::ErrorKind, path::Path};

/// Serialize completely before replacing a snapshot in the same directory.
pub(super) fn save(path: &Path, value: &impl Serialize) -> Result<()> {
    fs::create_dir_all(path.parent().context("Missing output directory")?)?;
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, sorted_json(value)?)?;
    fs::rename(temporary, path)?;
    Ok(())
}

pub(super) fn save_latest(directory: &Path, value: &impl Serialize) -> Result<()> {
    save(&directory.join("latest.json"), value)
}

pub(super) fn lock(path: &Path) -> Result<fs::File> {
    fs::create_dir_all(path.parent().context("Missing lock directory")?)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    lock.lock()?;
    Ok(lock)
}

/// Serialize concurrent read/modify/write operations on one aggregate.
pub(super) fn update_latest<T: DeserializeOwned + Serialize>(
    directory: &Path,
    update: impl FnOnce(Option<T>) -> Result<T>,
) -> Result<()> {
    let _lock = lock(&directory.join("latest.json.lock"))?;
    let path = directory.join("latest.json");
    let prior = match fs::read(&path) {
        Ok(bytes) => Some(
            serde_json::from_slice(&bytes)
                .with_context(|| format!("Invalid {}", path.display()))?,
        ),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    save(&path, &update(prior)?)
}

/// Keep real UTC observation days. A failed or delayed retry cannot erase a
/// successful observation from that day.
pub(super) fn upsert_day<T>(
    points: &mut Vec<T>,
    new: T,
    date: impl Fn(&T) -> &str,
    complete: impl Fn(&T) -> bool,
) -> Result<()> {
    let time =
        |p: &T| -> Result<_> { Ok(DateTime::parse_from_rfc3339(date(p))?.with_timezone(&Utc)) };
    let mut days = BTreeMap::new();
    for old in points.drain(..) {
        let at = time(&old)?;
        ensure!(
            days.insert(at.date_naive(), (at, old)).is_none(),
            "Duplicate UTC observation day"
        );
    }
    let at = time(&new)?;
    if days.get(&at.date_naive()).is_none_or(|(before, old)| {
        if complete(&new) == complete(old) {
            at >= *before
        } else {
            complete(&new)
        }
    }) {
        days.insert(at.date_naive(), (at, new));
    }
    points.extend(days.into_values().map(|(_, point)| point));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::graphql_fetch::test_support::TempDir;
    use serde::Serializer;
    use serde_json::json;

    #[test]
    fn creates_directories_and_replaces_latest_with_canonical_json() {
        let temporary = TempDir::new();
        let directory = temporary.path().join("snapshot");
        save_latest(&directory, &json!({"z": 1, "a": {"z": 2, "a": 3}})).unwrap();
        assert_eq!(
            fs::read_to_string(directory.join("latest.json")).unwrap(),
            "{\n  \"a\": {\n    \"a\": 3,\n    \"z\": 2\n  },\n  \"z\": 1\n}"
        );
        save_latest(&directory, &json!({"new": true})).unwrap();
        assert_eq!(
            fs::read_to_string(directory.join("latest.json")).unwrap(),
            "{\n  \"new\": true\n}"
        );
        assert!(!directory.join("latest.json.tmp").exists());
    }

    #[test]
    fn serialization_failure_preserves_the_previous_snapshot() {
        struct Invalid;
        impl Serialize for Invalid {
            fn serialize<S: Serializer>(&self, _: S) -> std::result::Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("fixture serialization failure"))
            }
        }
        let temporary = TempDir::new();
        let path = temporary.path().join("metadata.json");
        fs::write(&path, "previous complete snapshot").unwrap();
        assert!(save(&path, &Invalid).is_err());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "previous complete snapshot"
        );
        assert!(!path.with_extension("json.tmp").exists());
    }
}
