/// High-level workflow commands that orchestrate multiple sub-commands,
/// replacing fetch_all_slow.sh, generate_all.sh, and purge_all.sh.
use crate::commands::{
    build_db, fetch_discussions, fetch_first_review, fetch_pr_contributors, fetch_issue_interest, fetch_pr_interest, fetch_issues, generate_charts,
    generate_summaries, purge, push_metrics, save_backlog_history,
};
use crate::config::{Config, Repo};
use anyhow::Result;
use chrono::{Datelike, Utc};
use reqwest::blocking::Client;
use std::path::Path;

/// Docker Hub repos configurable via env vars with sensible defaults.
fn dockerhub_nightly_repo() -> String {
    std::env::var("DOCKERHUB_NIGHTLY_REPO").unwrap_or_else(|_| "timberio/vector".to_string())
}
fn dockerhub_vector_dev_repo() -> String {
    std::env::var("DOCKERHUB_VECTOR_DEV_REPO").unwrap_or_else(|_| "timberio/vector-dev".to_string())
}

/// Fetches issues and discussions for a single repo.
pub fn fetch_all(repo_str: &str, since: Option<&str>) -> Result<()> {
    let config = Config::for_repo(&Repo::parse(repo_str)?);
    fetch_all_with_config(&config, since, false)
}

pub fn resume_weekly(repo_str: &str) -> Result<()> {
    let repo = Repo::parse(repo_str)?;
    let config = Config::for_repo(&repo);
    fetch_all_with_config(&config, None, true)
}

fn fetch_all_with_config(config: &Config, since: Option<&str>, resume: bool) -> Result<()> {
    let client = Client::new();
    let resume = resume || since.is_some();
    fetch_issues::collect_with_client(&client, config, since, resume)?;
    fetch_discussions::collect_with_client(&client, config, since, resume)?;
    save_backlog_history::run(config)?;
    fetch_issue_interest::run(config)?;
    fetch_pr_interest::run(config)?;
    fetch_first_review::run(config)?;
    fetch_pr_contributors::run(config)?;
    Ok(())
}

/// Syncs a fresh GitHub snapshot to Datadog.
pub fn sync_metrics(config: &Config, options: push_metrics::MetricsOptions<'_>) -> Result<()> {
    println!("=== Fetching {}/{} ===", config.org, config.repo);
    println!("Fetching a complete temporary snapshot; data will not be committed or pushed.");
    fetch_all_with_config(config, None, false)?;

    println!("\n=== Rebuilding local database ===");
    build_repo_db(config)?;

    println!("\n=== Publishing Datadog history and current snapshot ===");
    push_metrics::run(config, options)
}

/// Rebuilds the local SQLite database.
fn build_repo_db(config: &Config) -> Result<String> {
    let repo_prefix = format!("{}_{}", config.org, config.repo);
    let issues_dir = format!("data/{repo_prefix}/issues");
    let single_file = format!("data/{repo_prefix}_issues.json");
    let db = format!("out/db/{repo_prefix}.db");

    let input = if Path::new(&issues_dir).is_dir() {
        issues_dir.as_str()
    } else {
        single_file.as_str()
    };
    build_db::run(input, config)?;

    let discussions_dir = format!("data/{repo_prefix}/discussions");
    let discussions_file = format!("data/{repo_prefix}_discussions.json");
    let discussions_input = if Path::new(&discussions_dir).is_dir() {
        Some(discussions_dir.as_str())
    } else if Path::new(&discussions_file).exists() {
        Some(discussions_file.as_str())
    } else {
        None
    };
    if let Some(input) = discussions_input {
        let conn = rusqlite::Connection::open(&db)?;
        build_db::load_discussions_from_path(&conn, input)?;
    }

    Ok(db)
}

/// First month shown on the published dashboards (last 12 complete months).
pub fn default_chart_start() -> String {
    let now = Utc::now();
    let total_months = now.year() * 12 + now.month() as i32 - 13;
    format!("{}-{:02}", total_months / 12, total_months % 12 + 1)
}

/// Builds DB + summaries + HTML charts for a single repo.
pub fn generate_all(repo_str: &str, start: Option<&str>) -> Result<()> {
    let repo = Repo::parse(repo_str)?;
    let config = Config::for_repo(&repo);
    let db = build_repo_db(&config)?;

    generate_summaries::run(&db, &config)?;
    crate::commands::fetch_automated_review_stats::generate_summaries(&config)?;

    let default_start = default_chart_start();
    let start_arg = start.unwrap_or(&default_start);
    generate_charts::run("out/summaries", repo_str, "docs", Some(start_arg))?;
    Ok(())
}

/// Ports purge_all.sh: runs all three purge variants.
pub fn purge_all(older_than: u32, dry_run: bool, yes: bool) -> Result<()> {
    use anyhow::Context;
    let client = Client::new();
    let github_token = std::env::var("GITHUB_TOKEN").context("GITHUB_TOKEN not set")?;
    let docker_username = std::env::var("DOCKER_USERNAME").context("DOCKER_USERNAME not set")?;
    let docker_password = std::env::var("DOCKER_PASSWORD").context("DOCKER_PASSWORD not set")?;

    println!("\n=== Purge nightly (GitHub + Docker Hub) ===");
    purge::purge_github_versions(
        &client,
        &github_token,
        Path::new("out/purge/nightly_github.jsonl"),
        older_than,
        dry_run,
        yes,
        |t| t.contains("nightly"),
    )?;
    purge::purge_dockerhub_images(
        &client,
        &dockerhub_nightly_repo(),
        &docker_username,
        &docker_password,
        Path::new("out/purge/nightly_dockerhub.jsonl"),
        30,
        dry_run,
        yes,
        |t| t.starts_with("nightly"),
    )?;

    println!("\n=== Purge untagged (GitHub) ===");
    purge::purge_github_untagged_versions(
        &client,
        &github_token,
        Path::new("out/purge/untagged_github.jsonl"),
        older_than,
        dry_run,
        yes,
    )?;

    println!("\n=== Purge vector-dev (Docker Hub) ===");
    purge::purge_dockerhub_images(
        &client,
        &dockerhub_vector_dev_repo(),
        &docker_username,
        &docker_password,
        Path::new("out/purge/vector_dev_dockerhub.jsonl"),
        older_than,
        dry_run,
        yes,
        |_| true,
    )?;

    println!("\nAll purge operations completed.");
    Ok(())
}
