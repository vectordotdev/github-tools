//! Record open backlog directly from GitHub. Previously published observations are retained.
use super::{graphql_fetch, snapshots};
use crate::config::Config;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path};

const ISSUES: &str = "query($owner:String!,$name:String!){repository(owner:$owner,name:$name){issues(states:OPEN){totalCount}}}";
const PRS: &str = "query($owner:String!,$name:String!,$after:String){repository(owner:$owner,name:$name){pullRequests(states:OPEN,first:100,after:$after){totalCount nodes{id number isDraft} pageInfo{hasNextPage endCursor}}}}";
const CATEGORIES: &str = "query($owner:String!,$name:String!,$after:String){repository(owner:$owner,name:$name){discussionCategories(first:100,after:$after){nodes{id name isAnswerable} pageInfo{hasNextPage endCursor}}}}";
const DISCUSSIONS: &str = "query($owner:String!,$name:String!,$category:ID!,$answered:Boolean){repository(owner:$owner,name:$name){discussions(states:OPEN,categoryId:$category,answered:$answered){totalCount}}}";
const KINDS: [&str; 3] = ["issues", "prs", "discussions"];

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Point {
    date: String,
    date_basis: String,
    coverage: Option<String>,
    source_revision: Option<String>,
    total: Option<u64>,
    reason: Option<String>,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    schema_version: u8,
    repository: String,
    generated_at: String,
    series: BTreeMap<String, Vec<Point>>,
}

fn count_prs(mut page: impl FnMut(Option<&str>) -> Result<Value>) -> Result<u64> {
    let mut expected = None;
    let drafts = graphql_fetch::paginate(
        "open PR backlog",
        None,
        |after| {
            let value = page(after)?;
            let total = value["totalCount"]
                .as_u64()
                .context("Missing open PR count")?;
            ensure!(
                expected.replace(total).is_none_or(|n| n == total),
                "Open PR count changed during pagination"
            );
            Ok(value)
        },
        |node| node["isDraft"].as_bool().context("Missing PR draft status"),
    )?;
    ensure!(
        Some(drafts.len() as u64) == expected,
        "Incomplete open PR scan"
    );
    Ok(drafts.iter().filter(|draft| !**draft).count() as u64)
}

fn collect(
    kind: &str,
    config: &Config,
    fetch: &mut impl FnMut(&str, Value) -> Result<Value>,
) -> Result<u64> {
    let vars = json!({"owner":config.org,"name":config.repo});
    let mut connection = |query: &str, field: &str, after: Option<&str>| {
        let mut vars = vars.clone();
        vars["after"] = json!(after);
        graphql_fetch::connection(fetch(query, vars)?, &["repository", field])
    };
    match kind {
        "issues" => fetch(ISSUES, vars)?["repository"]["issues"]["totalCount"]
            .as_u64()
            .context("Missing open issue count"),
        "prs" => count_prs(|after| connection(PRS, "pullRequests", after)),
        "discussions" => {
            let categories = graphql_fetch::paginate(
                "discussion categories",
                None,
                |after| connection(CATEGORIES, "discussionCategories", after),
                Ok,
            )?;
            let mut total = 0;
            for category in categories {
                if graphql_fetch::string(&category, "name")?
                    .trim()
                    .eq_ignore_ascii_case("Q&A")
                {
                    let answerable = category["isAnswerable"]
                        .as_bool()
                        .context("Missing category answerability")?;
                    let mut vars = vars.clone();
                    vars["category"] = json!(graphql_fetch::string(&category, "id")?);
                    // Non-answerable Q&A discussions have no answer flag; include all open ones.
                    vars["answered"] = if answerable {
                        json!(false)
                    } else {
                        Value::Null
                    };
                    total += fetch(DISCUSSIONS, vars)?["repository"]["discussions"]["totalCount"]
                        .as_u64()
                        .context("Missing open Q&A count")?;
                }
            }
            Ok(total)
        }
        _ => anyhow::bail!("Unknown backlog series {kind}"),
    }
}

fn record(directory: &Path, repository: &str, points: Vec<(&str, Point)>) -> Result<()> {
    snapshots::update_latest(directory, |prior: Option<Snapshot>| {
        let now = Utc::now();
        let mut snapshot = prior.unwrap_or_else(|| Snapshot {
            repository: repository.into(),
            schema_version: 2,
            generated_at: now.to_rfc3339(),
            series: KINDS
                .into_iter()
                .map(|k| (k.to_owned(), Vec::new()))
                .collect(),
        });
        ensure!(
            matches!(snapshot.schema_version, 1 | 2) && snapshot.repository == repository,
            "Unexpected backlog history"
        );
        ensure!(
            snapshot.series.len() == 3 && KINDS.iter().all(|k| snapshot.series.contains_key(*k)),
            "Incomplete backlog history"
        );
        for (kind, point) in points {
            snapshots::upsert_day(
                snapshot
                    .series
                    .get_mut(kind)
                    .context("Unknown backlog series")?,
                point,
                |p| &p.date,
                |p| p.total.is_some(),
            )?;
        }
        snapshot.schema_version = 2;
        snapshot.generated_at = now
            .max(snapshot.generated_at.parse::<DateTime<Utc>>()?)
            .to_rfc3339();
        Ok(snapshot)
    })
}

pub fn run(config: &Config) -> Result<()> {
    let repo = format!("{}/{}", config.org, config.repo);
    let directory = Path::new("data")
        .join(format!("{}_{}", config.org, config.repo))
        .join("backlog-history");
    let client = Client::new();
    let mut failures = Vec::new();
    let points = KINDS
        .into_iter()
        .map(|kind| {
            let result = collect(kind, config, &mut |q, v| {
                graphql_fetch::request_authenticated(&client, config, q, v)
            });
            if let Err(error) = &result {
                failures.push(format!("{kind}: {error:#}"));
            }
            let total = result.ok();
            (
                kind,
                Point {
                    date: Utc::now().to_rfc3339(),
                    date_basis: "observed".into(),
                    coverage: Some("full".into()),
                    source_revision: None,
                    total,
                    reason: total
                        .is_none()
                        .then(|| "GitHub collection unavailable".into()),
                },
            )
        })
        .collect();
    record(&directory, &repo, points)?;
    ensure!(
        failures.is_empty(),
        "Backlog collection incomplete: {}",
        failures.join(", ")
    );
    println!("{repo}: saved observed backlog counts");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use graphql_fetch::test_support::{TempDir, config, page};
    #[test]
    fn direct_counts_exclude_drafts_and_handle_answerable_and_non_answerable_qa() {
        let counts = KINDS.map(|kind| collect(kind, &config(), &mut |q, v| {
            Ok(if q == ISSUES { json!({"repository":{"issues":{"totalCount":0}}}) }
            else if q == PRS {
                let next = v["after"].is_null();
                let mut p = page(vec![json!({"id":next.to_string(),"number":if next {1} else {2},"isDraft":next})], next.then_some("next"));
                p["totalCount"] = json!(2);
                json!({"repository":{"pullRequests":p}})
            } else if q == CATEGORIES {
                json!({"repository":{"discussionCategories":page(vec![json!({"id":"qa","name":"Q&A","isAnswerable":true}),json!({"id":"other","name":"General","isAnswerable":false})],None)}})
            } else { assert_eq!(v["answered"], false); assert_eq!(v["category"],"qa"); json!({"repository":{"discussions":{"totalCount":3}}}) })
        }).unwrap());
        assert_eq!(counts, [0, 1, 3]);
        let count = collect("discussions", &config(), &mut |query, vars| Ok(if query == CATEGORIES {
            json!({"repository":{"discussionCategories":page(vec![json!({"id":"old","name":"q&a","isAnswerable":false})],None)}})
        } else {
            assert!(vars["answered"].is_null()); json!({"repository":{"discussions":{"totalCount":2}}})
        })).unwrap();
        assert_eq!(count, 2);
    }
    fn point(day: &str, total: Option<u64>) -> Point {
        Point {
            date: format!("2020-12-{day}:00:00Z"),
            date_basis: "observed".into(),
            coverage: Some("full".into()),
            source_revision: None,
            total,
            reason: total.is_none().then(|| "Unavailable".into()),
        }
    }
    #[test]
    fn gap_and_retries_preserve_published_history_and_successful_series() {
        let dir = TempDir::new();
        let path = dir.path().join("latest.json");
        let old = json!({"date":"2020-12-04T12:00:00Z","dateBasis":"saved","coverage":null,"sourceRevision":"a".repeat(40),"total":7,"reason":null});
        std::fs::write(&path, json!({"schemaVersion":1,"repository":"o/r","generatedAt":"2020-12-04T12:00:01Z","series":{"issues":[old],"prs":[],"discussions":[]}}).to_string()).unwrap();
        for (hour, issue, pr) in [
            ("18T10", Some(0), None),
            ("18T11", None, Some(5)),
            ("18T09", Some(2), Some(1)),
        ] {
            record(
                dir.path(),
                "o/r",
                vec![("issues", point(hour, issue)), ("prs", point(hour, pr))],
            )
            .unwrap();
        }
        let data: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(data["series"]["issues"][0], old);
        assert_eq!(data["series"]["issues"].as_array().unwrap().len(), 2);
        assert_eq!(data["series"]["issues"][1]["total"], 0);
        assert_eq!(data["series"]["prs"][0]["total"], 5);
    }
}
