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
    started_at: Option<DateTime<Utc>>,
    #[serde(default)]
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
        meta.repository == repo
            && meta.collected_at <= now
            && matches!(meta.coverage.as_str(), "full" | "incremental"),
        "Invalid collection checkpoint"
    );
    match meta.schema_version {
        // Legacy incremental metadata records completion, but does not record
        // the cutoff. A single full scan establishes continuous coverage.
        1 => Ok((meta.coverage == "full").then_some(meta.collected_at)),
        2 => {
            ensure!(
                meta.covered_through
                    .is_none_or(|at| at <= meta.collected_at),
                "Checkpoint exceeds collection time"
            );
            Ok(meta.covered_through)
        }
        version => anyhow::bail!("Unsupported collection schema {version}"),
    }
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
    if meta.schema_version == 2
        && through.is_some()
        && meta.year_blobs != year_blobs(&root(config).join(kind))?
    {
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
    fetch(effective.map(|at| at.to_rfc3339()).as_deref(), &directory)?;
    snapshots::save(
        &metadata_path(config, kind),
        &Collection {
            schema_version: 2,
            repository: format!("{}/{}", config.org, config.repo),
            collected_at: Utc::now(),
            started_at: Some(started),
            coverage: if effective.is_some() {
                "incremental"
            } else {
                "full"
            }
            .into(),
            covered_through: next_watermark(previous, effective, started),
            year_blobs: year_blobs(&directory)?,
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

fn year_blobs(directory: &Path) -> Result<BTreeMap<String, String>> {
    if !directory.exists() {
        return Ok(BTreeMap::new());
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".json"))
            .is_some_and(|n| n.len() == 4 && n.bytes().all(|c| c.is_ascii_digit()))
        {
            files.push(path);
        }
    }
    files.sort();
    let mut year_blobs = BTreeMap::new();
    if !files.is_empty() {
        let hashes = Command::new("git")
            .args(["hash-object", "--no-filters", "--"])
            .args(&files)
            .output()?;
        ensure!(hashes.status.success(), "Could not hash saved year files");
        let hashes = std::str::from_utf8(&hashes.stdout)?
            .lines()
            .collect::<Vec<_>>();
        ensure!(hashes.len() == files.len(), "Incomplete saved file hashes");
        for (path, hash) in files.iter().zip(hashes) {
            year_blobs.insert(
                path.file_name().unwrap().to_str().unwrap().to_owned(),
                hash.to_owned(),
            );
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
    fn an_incremental_legacy_export_needs_a_full_initial_baseline() {
        let mut meta = serde_json::json!({"schemaVersion":1,"repository":"o/r","coverage":"incremental","collectedAt":at(4)});
        assert_eq!(
            watermark(
                &serde_json::from_value(meta.clone()).unwrap(),
                "o/r",
                at(18)
            )
            .unwrap(),
            None
        );
        meta["coverage"] = serde_json::json!("full");
        assert_eq!(
            watermark(
                &serde_json::from_value(meta.clone()).unwrap(),
                "o/r",
                at(18)
            )
            .unwrap(),
            Some(at(4))
        );
        meta["schemaVersion"] = serde_json::json!(2);
        meta["coveredThrough"] = serde_json::json!(at(3));
        assert_eq!(
            watermark(
                &serde_json::from_value(meta.clone()).unwrap(),
                "o/r",
                at(18)
            )
            .unwrap(),
            Some(at(3))
        );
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
