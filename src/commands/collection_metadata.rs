//! Checkpoints for the detailed issue/PR and discussion collections.
use super::{fetch_issues::parse_since, snapshots};
use crate::config::Config;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Collection {
    schema_version: u8,
    repository: String,
    collected_at: DateTime<Utc>,
    coverage: String,
    // Start of the last scan that covered the interval since the prior checkpoint.
    covered_through: Option<DateTime<Utc>>,
    started_at: DateTime<Utc>,
    year_blobs: BTreeMap<String, String>,
}

fn root(config: &Config) -> PathBuf {
    Path::new("data").join(format!("{}_{}", config.org, config.repo))
}

fn metadata_path(config: &Config, kind: &str) -> PathBuf {
    root(config)
        .join("collection-metadata")
        .join(format!("{kind}.json"))
}

fn watermark(meta: &Collection, repo: &str, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>> {
    ensure!(
        meta.schema_version == 2
            && meta.repository == repo
            && meta.started_at <= meta.collected_at
            && meta.collected_at <= now
            && meta.covered_through.is_none_or(|at| at <= meta.started_at)
            && matches!(meta.coverage.as_str(), "full" | "incremental"),
        "Invalid v2 collection checkpoint"
    );
    Ok(meta.covered_through)
}

// Read the published baseline, never a timestamp left by a partial local run.
// Release archives without Git metadata safely start with a full scan.
fn published(config: &Config, kind: &str) -> Result<Option<DateTime<Utc>>> {
    let path = metadata_path(config, kind);
    let base = Command::new("git")
        .args(["merge-base", "HEAD", "refs/remotes/origin/main"])
        .output()?;
    if !base.status.success() {
        return Ok(None);
    }
    let revision = std::str::from_utf8(&base.stdout)?.trim();
    let previous = Command::new("git")
        .args(["show", &format!("{revision}:{}", path.display())])
        .output()?;
    if !previous.status.success() {
        return Ok(None);
    }
    let meta: Collection = serde_json::from_slice(&previous.stdout)?;
    let through = watermark(
        &meta,
        &format!("{}/{}", config.org, config.repo),
        Utc::now(),
    )?;
    if through.is_some() && meta.year_blobs != year_blobs(&root(config).join(kind))? {
        return Ok(None);
    }
    Ok(through)
}

fn cutoff(
    requested: Option<DateTime<Utc>>,
    checkpoint: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    checkpoint.map(|at| {
        let overlap = at - Duration::days(1);
        requested.map_or(overlap, |since| since.min(overlap))
    })
}

pub(super) fn collect(
    config: &Config,
    kind: &str,
    since: Option<&str>,
    resume: bool,
    fetch: impl FnOnce(Option<&str>, &Path) -> Result<()>,
) -> Result<()> {
    let _lock = snapshots::lock(&metadata_path(config, kind).with_extension("json.lock"))?;
    let requested = since
        .map(parse_since)
        .transpose()?
        .map(|s| s.parse::<DateTime<Utc>>())
        .transpose()?;
    let previous = if resume || requested.is_some() {
        published(config, kind)?
    } else {
        None
    };
    let effective = if resume {
        cutoff(requested, previous)
    } else {
        requested
    };
    let directory = root(config).join(kind);
    let started = Utc::now();
    match &effective {
        Some(at) => println!("Collecting {kind} updates since {at}"),
        None => println!("Collecting full {kind} history"),
    }
    let blobs = collect_year_files(
        &directory,
        effective.map(|at| at.to_rfc3339()).as_deref(),
        fetch,
    )?;
    snapshots::save(
        &metadata_path(config, kind),
        &Collection {
            schema_version: 2,
            repository: format!("{}/{}", config.org, config.repo),
            collected_at: Utc::now(),
            started_at: started,
            coverage: if effective.is_some() {
                "incremental"
            } else {
                "full"
            }
            .into(),
            covered_through: next_watermark(previous, effective, started),
            year_blobs: blobs,
        },
    )
    .context("Saving collection checkpoint")
}

fn next_watermark(
    previous: Option<DateTime<Utc>>,
    since: Option<DateTime<Utc>>,
    started: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    match since {
        None => Some(started),
        Some(cutoff) if previous.is_some_and(|at| cutoff <= at) => Some(started),
        Some(_) => previous,
    }
}

fn collect_year_files(
    directory: &Path,
    since: Option<&str>,
    fetch: impl FnOnce(Option<&str>, &Path) -> Result<()>,
) -> Result<BTreeMap<String, String>> {
    if since.is_some() {
        fetch(since, directory)?;
        return year_blobs(directory);
    }

    // Start full scans empty. Keep the published files in place until every page
    // succeeds and the replacement partitions have been written and hashed.
    fs::create_dir_all(directory)?;
    let staged = tempfile::tempdir_in(directory)?;
    fetch(None, staged.path())?;
    let blobs = year_blobs(staged.path())?;
    let previous = year_files(directory)?;
    for name in blobs.keys() {
        fs::rename(staged.path().join(name), directory.join(name))?;
    }
    for name in previous {
        if !blobs.contains_key(&name) {
            fs::remove_file(directory.join(name))?;
        }
    }
    Ok(blobs)
}

fn year_files(directory: &Path) -> Result<Vec<String>> {
    let mut files = Vec::new();
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(files),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(name) = name.to_str()
            && name
                .strip_suffix(".json")
                .is_some_and(|year| year.len() == 4 && year.bytes().all(|c| c.is_ascii_digit()))
        {
            ensure!(
                entry.file_type()?.is_file(),
                "Expected a year file at {}",
                entry.path().display()
            );
            files.push(name.to_owned());
        }
    }
    files.sort();
    Ok(files)
}

fn year_blobs(directory: &Path) -> Result<BTreeMap<String, String>> {
    let files = year_files(directory)?;
    let mut year_blobs = BTreeMap::new();
    if !files.is_empty() {
        let hashes = Command::new("git")
            .args(["hash-object", "--no-filters", "--"])
            .args(files.iter().map(|name| directory.join(name)))
            .output()?;
        ensure!(hashes.status.success(), "Could not hash saved year files");
        let hashes = std::str::from_utf8(&hashes.stdout)?
            .lines()
            .collect::<Vec<_>>();
        ensure!(hashes.len() == files.len(), "Incomplete saved file hashes");
        for (name, hash) in files.into_iter().zip(hashes) {
            year_blobs.insert(name, hash.to_owned());
        }
    }
    Ok(year_blobs)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn at(day: u32) -> DateTime<Utc> {
        format!("2026-12-{day:02}T12:00:00Z").parse().unwrap()
    }

    #[test]
    fn full_scans_replace_rows_and_years_while_incremental_scans_keep_history() {
        for cutoff in [None, Some("2026-12-01")] {
            let dir = tempfile::tempdir().unwrap();
            let saved = dir.path();
            fs::write(saved.join("2024.json"), "[1]").unwrap();
            fs::write(saved.join("2026.json"), "[2]").unwrap();
            fs::write(saved.join("notes.json"), "keep").unwrap();

            let blobs = collect_year_files(saved, cutoff, |since, output| {
                assert_eq!(since, cutoff);
                let path = output.join("2026.json");
                let mut rows = if path.exists() {
                    serde_json::from_slice::<Vec<u32>>(&fs::read(&path)?)?
                } else {
                    Vec::new()
                };
                rows.push(3);
                fs::write(path, serde_json::to_vec(&rows)?)?;
                Ok(())
            })
            .unwrap();

            let incremental = cutoff.is_some();
            assert_eq!(
                fs::read_to_string(saved.join("2026.json")).unwrap(),
                if incremental { "[2,3]" } else { "[3]" }
            );
            assert_eq!(saved.join("2024.json").exists(), incremental);
            assert_eq!(
                fs::read_to_string(saved.join("notes.json")).unwrap(),
                "keep"
            );
            assert_eq!(blobs, year_blobs(saved).unwrap());
            assert_eq!(blobs.len(), if incremental { 2 } else { 1 });
        }
    }

    #[test]
    fn failed_full_scan_keeps_previous_files_and_successful_empty_retry_clears_them() {
        let dir = tempfile::tempdir().unwrap();
        let saved = dir.path();
        fs::write(saved.join("2020.json"), "[1]").unwrap();
        let before = year_blobs(saved).unwrap();
        let failed = collect_year_files(saved, None, |_, output| {
            fs::write(output.join("2021.json"), "[2]")?;
            anyhow::bail!("incomplete collection")
        });
        assert!(failed.is_err());
        assert_eq!(year_blobs(saved).unwrap(), before);

        assert!(
            collect_year_files(saved, None, |_, _| Ok(()))
                .unwrap()
                .is_empty()
        );
        assert!(year_files(saved).unwrap().is_empty());
    }

    #[test]
    fn only_v2_metadata_with_consistent_scan_dates_can_advance_coverage() {
        let mut meta = Collection {
            schema_version: 2,
            repository: "o/r".into(),
            started_at: at(4),
            collected_at: at(5),
            coverage: "incremental".into(),
            covered_through: Some(at(3)),
            year_blobs: BTreeMap::new(),
        };
        assert_eq!(watermark(&meta, "o/r", at(18)).unwrap(), Some(at(3)));
        meta.schema_version = 1;
        assert!(watermark(&meta, "o/r", at(18)).is_err());
        meta.schema_version = 2;
        meta.covered_through = Some(at(5));
        assert!(watermark(&meta, "o/r", at(18)).is_err());
    }
    #[test]
    fn missed_weeks_resume_each_source_with_overlap_and_preserve_wider_requests() {
        assert_eq!(cutoff(Some(at(11)), Some(at(4))), Some(at(3)));
        assert_eq!(cutoff(Some(at(11)), Some(at(2))), Some(at(1)));
        assert_eq!(cutoff(Some(at(1)), Some(at(4))), Some(at(1)));
        assert_eq!(cutoff(Some(at(11)), None), None);
        assert_eq!(
            next_watermark(Some(at(4)), Some(at(11)), at(18)),
            Some(at(4))
        );
        assert_eq!(
            next_watermark(Some(at(4)), Some(at(3)), at(18)),
            Some(at(18))
        );
        assert_eq!(next_watermark(None, None, at(18)), Some(at(18)));
    }
}
