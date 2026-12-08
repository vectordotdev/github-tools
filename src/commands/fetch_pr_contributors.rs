//! Aggregate PR backlog by effective repository access. Never persist the roster.
use super::{
    github_actor::{self, Actor},
    graphql_fetch, snapshots,
};
use crate::config::Config;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashSet, path::Path};

const ACCESS: &str = r#"query($owner:String!,$name:String!,$after:String){repository(owner:$owner,name:$name){
  collaborators(first:100,after:$after,affiliation:ALL){edges{permission node{id login}} pageInfo{hasNextPage endCursor}}
}}"#;
const PRS: &str = r#"query($owner:String!,$name:String!,$after:String){repository(owner:$owner,name:$name){
  pullRequests(first:100,after:$after,states:OPEN){nodes{id number isDraft author{__typename login}} pageInfo{hasNextPage endCursor}}
}}"#;

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Counts {
    team: usize,
    community: usize,
    bots: usize,
    unknown: usize,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Point {
    date: String,
    #[serde(default)]
    classified_at: Option<String>,
    source_revision: Option<String>,
    counts: Option<Counts>,
    reason: Option<String>,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    schema_version: u8,
    repository: String,
    classified_at: String,
    points: Vec<Point>,
}
fn variables(config: &Config, after: Option<&str>) -> Value {
    json!({"owner": config.org, "name": config.repo, "after": after})
}
fn access(
    config: &Config,
    fetch: &mut impl FnMut(&str, Value) -> Result<Value>,
) -> Result<HashSet<String>> {
    let nodes = graphql_fetch::paginate(
        "repository access",
        None,
        |after| {
            let connection = graphql_fetch::connection(
                fetch(ACCESS, variables(config, after))?,
                &["repository", "collaborators"],
            )?;
            let edges = connection["edges"]
                .as_array()
                .context("Missing collaborator edges")?;
            let nodes = edges.iter().map(|edge| json!({"id": edge["node"]["id"], "login": edge["node"]["login"], "permission": edge["permission"]})).collect::<Vec<_>>();
            Ok(json!({"nodes": nodes, "pageInfo": connection["pageInfo"]}))
        },
        Ok,
    )?;
    let mut team = HashSet::new();
    for node in nodes {
        let login = graphql_fetch::string(&node, "login")?.to_lowercase();
        ensure!(!login.is_empty(), "Empty collaborator login");
        let permission = graphql_fetch::string(&node, "permission")?;
        ensure!(
            ["READ", "TRIAGE", "WRITE", "MAINTAIN", "ADMIN"].contains(&permission),
            "Unknown repository permission"
        );
        if ["WRITE", "MAINTAIN", "ADMIN"].contains(&permission) {
            team.insert(login);
        }
    }
    Ok(team)
}
fn count(authors: &[Value], team: &HashSet<String>) -> Result<Counts> {
    let mut counts = Counts::default();
    for author in authors {
        match github_actor::actor(author)? {
            Actor::Bot => counts.bots += 1,
            Actor::Unknown => counts.unknown += 1,
            Actor::Human(login) if team.contains(&login) => counts.team += 1,
            Actor::Human(_) => counts.community += 1,
        }
    }
    Ok(counts)
}

fn collect(config: &Config, mut fetch: impl FnMut(&str, Value) -> Result<Value>) -> Result<Counts> {
    // A permission/pagination failure aborts before any output is replaced.
    let team = access(config, &mut fetch)?;
    let prs = graphql_fetch::paginate(
        "open PR contributors",
        None,
        |after| {
            graphql_fetch::connection(
                fetch(PRS, variables(config, after))?,
                &["repository", "pullRequests"],
            )
        },
        Ok,
    )?;
    let mut authors = Vec::new();
    for pr in prs {
        if !pr["isDraft"].as_bool().context("Invalid draft status")? {
            authors.push(graphql_fetch::required(&pr, "author")?.clone());
        }
    }
    count(&authors, &team)
}

fn record(directory: &Path, repository: &str, at: DateTime<Utc>, counts: Counts) -> Result<()> {
    let date = at.to_rfc3339();
    snapshots::update_latest(directory, |prior: Option<Snapshot>| {
        let mut snapshot = prior.unwrap_or_else(|| Snapshot {
            schema_version: 2,
            repository: repository.to_owned(),
            classified_at: date.clone(),
            points: Vec::new(),
        });
        ensure!(
            snapshot.repository == repository && matches!(snapshot.schema_version, 1 | 2),
            "Unexpected contributor history"
        );
        if snapshot.schema_version == 1 {
            // Every point in the legacy export used this one permission check.
            for point in &mut snapshot.points {
                point.classified_at = Some(snapshot.classified_at.clone());
            }
        }
        snapshots::upsert_day(
            &mut snapshot.points,
            Point {
                date: date.clone(),
                classified_at: Some(date),
                source_revision: None,
                counts: Some(counts),
                reason: None,
            },
            |p| &p.date,
            |p| p.counts.is_some(),
        )?;
        snapshot.classified_at = at.max(snapshot.classified_at.parse()?).to_rfc3339();
        snapshot.schema_version = 2;
        Ok(snapshot)
    })
}

pub fn run(config: &Config) -> Result<()> {
    let client = Client::new();
    let counts = collect(config, |q, v| {
        graphql_fetch::request_authenticated(&client, config, q, v)
    })?;
    let directory = Path::new("data")
        .join(format!("{}_{}", config.org, config.repo))
        .join("pr-contributors");
    record(
        &directory,
        &format!("{}/{}", config.org, config.repo),
        Utc::now(),
        counts,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::sorted_json;
    use graphql_fetch::test_support::{config, page};
    fn human(login: &str) -> Value {
        json!({"__typename":"User","login":login})
    }
    #[test]
    fn counts_effective_access_case_insensitively_without_mixing_bots_or_unknowns() {
        let team = HashSet::from(["maintainer".to_owned()]);
        assert_eq!(
            count(
                &[
                    human("Maintainer"),
                    human("visitor"),
                    json!({"__typename":"Bot","login":"app"}),
                    human("dependabot"),
                    Value::Null
                ],
                &team
            )
            .unwrap(),
            Counts {
                team: 1,
                community: 1,
                bots: 2,
                unknown: 1
            }
        );
    }
    #[test]
    fn follows_access_and_pr_pages() {
        let mut calls = 0;
        let result=collect(&config(),|q,v| {
            calls+=1;
            if q.contains("collaborators") {
                let (login,permission,next)=if v["after"].is_null(){("writer","WRITE",Some("next"))}else{("reader","READ",None)};
                Ok(json!({"repository":{"collaborators":{"edges":[{"node":{"id":login,"login":login},"permission":permission}],"pageInfo":{"hasNextPage":next.is_some(),"endCursor":next}}}}))
            } else {
                let (number,author,next)=if v["after"].is_null(){(1,human("writer"),Some("next"))}else{(2,human("reader"),None)};
                Ok(json!({"repository":{"pullRequests":page(vec![json!({"id":number.to_string(),"number":number,"author":author,"isDraft":false})],next)}}))
            }
        }).unwrap();
        assert_eq!(calls, 4);
        assert_eq!(
            result,
            Counts {
                team: 1,
                community: 1,
                ..Counts::default()
            }
        );
        let output = sorted_json(&result).unwrap();
        assert!(!output.contains("writer"));
        assert!(!output.contains("reader"));
    }
    #[test]
    fn rejects_partial_or_unknown_permissions_instead_of_assuming_community() {
        assert!(
            access(&config(), &mut |_, _| Ok(
                json!({"repository":{"collaborators":null}})
            ))
            .is_err()
        );
        assert!(access(&config(),&mut |_,_|Ok(json!({"repository":{"collaborators":{"edges":[{"node":{"id":"1","login":"person"},"permission":"NEW_ROLE"}],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}))).is_err());
    }

    #[test]
    fn later_permissions_do_not_reclassify_a_previous_date() {
        use graphql_fetch::test_support::TempDir;
        let dir = TempDir::new();
        let path = dir.path().join("latest.json");
        let at = "2020-12-04T10:00:00Z";
        let previous = json!({"schemaVersion":1,"repository":"o/r","classifiedAt":at,"points":[
            {"date":"2020-11-27T12:00:00Z","reason":null,"sourceRevision":"a".repeat(40),"counts":{"team":2,"community":0,"bots":0,"unknown":0}},
            {"date":at,"reason":null,"sourceRevision":null,"counts":{"team":2,"community":0,"bots":0,"unknown":0}}]});
        std::fs::write(&path, previous.to_string()).unwrap();
        for (date, team) in [("2020-12-18T10:00:00Z", 5), ("2020-12-18T11:00:00Z", 4)] {
            record(
                dir.path(),
                "o/r",
                date.parse().unwrap(),
                Counts {
                    team,
                    ..Counts::default()
                },
            )
            .unwrap();
        }
        let updated: Snapshot = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(updated.points.len(), 3);
        assert_eq!(updated.points[0].classified_at.as_deref(), Some(at));
        assert_eq!(updated.points[1].counts.as_ref().unwrap().team, 2);
        assert_eq!(updated.points[2].counts.as_ref().unwrap().team, 4);
    }
}
