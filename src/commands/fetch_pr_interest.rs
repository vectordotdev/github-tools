//! Saved PR engagement plus the engagement of explicitly linked closing issues.
use super::{
    graphql_fetch as gql,
    interest::{Commenters, Engagement},
    snapshots,
};
use crate::config::Config;
use anyhow::{Context, Result, ensure};
use chrono::Utc;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashMap, path::Path};

const ISSUE: &str = r#"fragment InterestIssue on Issue {
  id issueNumber: number title state repository { nameWithOwner visibility }
  reactions { totalCount }
  comments(first:100) { nodes { id author { login } } pageInfo { hasNextPage endCursor } }
}"#;
const PRS: &str = r#"query($owner:String!,$name:String!,$after:String) {
  repository(owner:$owner,name:$name) {
    pullRequests(first:25,after:$after,states:OPEN,orderBy:{field:CREATED_AT,direction:ASC}) {
      nodes { id number title state isDraft updatedAt reactions { totalCount }
        comments(first:100) { nodes { id author { login } } pageInfo { hasNextPage endCursor } }
        closingIssuesReferences(first:20) { nodes { ...InterestIssue } pageInfo { hasNextPage endCursor } }
      } pageInfo { hasNextPage endCursor }
    }
  }
}"#;
const LINKS: &str = r#"query($id:ID!,$after:String) {
  node(id:$id) { ... on PullRequest {
    closingIssuesReferences(first:20,after:$after) { nodes { ...InterestIssue } pageInfo { hasNextPage endCursor } }
  } }
}"#;
const COMMENTS: &str = r#"query($id:ID!,$after:String) {
  node(id:$id) {
    ... on Issue { comments(first:100,after:$after) { nodes { id author { login } } pageInfo { hasNextPage endCursor } } }
    ... on PullRequest { comments(first:100,after:$after) { nodes { id author { login } } pageInfo { hasNextPage endCursor } } }
  }
}"#;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct LinkedIssue {
    repository: String,
    number: u64,
    title: String,
    state: String,
    #[serde(flatten)]
    engagement: Engagement,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct InterestPr {
    number: u64,
    title: String,
    updated_at: String,
    #[serde(flatten)]
    engagement: Engagement,
    linked_issues: Vec<LinkedIssue>,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    schema_version: u8,
    repository: String,
    collected_at: String,
    open_prs: usize,
    excluded_drafts: usize,
    prs: Vec<InterestPr>,
}
fn number(node: &Value, field: &str) -> Result<u64> {
    gql::required(node, field)?
        .as_u64()
        .filter(|n| *n > 0)
        .context("Invalid record number")
}
fn title(node: &Value) -> Result<String> {
    let title = gql::string(node, "title")?;
    ensure!(!title.trim().is_empty(), "Empty title");
    Ok(title.to_owned())
}
// Reuse the embedded first page, then strictly paginate every continuation.
fn nested(
    first: Value,
    mut fetch: impl FnMut(Option<&str>) -> Result<Value>,
) -> Result<Vec<Value>> {
    let mut first = Some(first);
    gql::paginate(
        "PR interest details",
        None,
        |after| match first.take() {
            Some(page) => Ok(page),
            None => fetch(after),
        },
        Ok,
    )
}
fn engagement(
    node: &Value,
    fetch: &mut impl FnMut(&str, Value) -> Result<Value>,
) -> Result<Engagement> {
    let reactions = gql::required(gql::required(node, "reactions")?, "totalCount")?
        .as_u64()
        .context("Invalid reaction count")?;
    let comments = nested(gql::required(node, "comments")?.clone(), |after| {
        gql::connection(
            fetch(
                COMMENTS,
                json!({"id":gql::string(node,"id")?,"after":after}),
            )?,
            &["node", "comments"],
        )
    })?;
    let mut commenters = Commenters::default();
    for comment in comments {
        let author = gql::required(&comment, "author")?;
        if author.is_null() {
            commenters.add(None);
        } else {
            let login = gql::string(author, "login")?;
            ensure!(!login.trim().is_empty(), "Empty commenter login");
            commenters.add(Some(login));
        }
    }
    Ok(commenters.finish(reactions))
}
fn is_public_linked_issue(issue: &Value) -> Result<bool> {
    let repository = gql::required(issue, "repository")?;
    match gql::string(repository, "visibility")? {
        "PUBLIC" => Ok(true),
        "PRIVATE" | "INTERNAL" => Ok(false),
        _ => anyhow::bail!("Unknown linked issue repository visibility"),
    }
}
fn linked_issue(
    issue: &Value,
    fetch: &mut impl FnMut(&str, Value) -> Result<Value>,
) -> Result<LinkedIssue> {
    let repository = gql::required(issue, "repository")?;
    let state = gql::string(issue, "state")?;
    ensure!(
        matches!(state, "OPEN" | "CLOSED"),
        "Invalid linked issue state"
    );
    Ok(LinkedIssue {
        repository: gql::string(repository, "nameWithOwner")?.to_owned(),
        number: number(issue, "issueNumber")?,
        title: title(issue)?,
        state: state.to_owned(),
        engagement: engagement(issue, fetch)?,
    })
}

fn collect(
    config: &Config,
    mut fetch: impl FnMut(&str, Value) -> Result<Value>,
) -> Result<(Snapshot, bool)> {
    let query = format!("{PRS}\n{ISSUE}");
    let nodes = gql::paginate(
        "open PR interest",
        None,
        |after| {
            gql::connection(
                fetch(
                    &query,
                    json!({"owner":config.org,"name":config.repo,"after":after}),
                )?,
                &["repository", "pullRequests"],
            )
        },
        Ok,
    )?;
    let mut snapshot = Snapshot {
        schema_version: 1,
        repository: format!("{}/{}", config.org, config.repo),
        collected_at: String::new(),
        open_prs: nodes.len(),
        excluded_drafts: 0,
        prs: vec![],
    };
    let mut cache = HashMap::<String, LinkedIssue>::new();
    let mut has_closing_references = false;
    for node in nodes {
        ensure!(gql::string(&node, "state")? == "OPEN", "Expected open PR");
        if gql::required(&node, "isDraft")?
            .as_bool()
            .context("Invalid draft flag")?
        {
            snapshot.excluded_drafts += 1;
            continue;
        }
        let updated = gql::timestamp(&node, "updatedAt")?;
        ensure!(updated <= Utc::now(), "Future PR date");
        let linked = nested(
            gql::required(&node, "closingIssuesReferences")?.clone(),
            |after| {
                gql::connection(
                    fetch(
                        &format!("{LINKS}\n{ISSUE}"),
                        json!({"id":gql::string(&node,"id")?,"after":after}),
                    )?,
                    &["node", "closingIssuesReferences"],
                )
            },
        )?;
        has_closing_references |= !linked.is_empty();
        let mut linked_issues = vec![];
        for issue in linked {
            if !is_public_linked_issue(&issue)? {
                continue;
            }
            let id = gql::string(&issue, "id")?.to_owned();
            if !cache.contains_key(&id) {
                cache.insert(id.clone(), linked_issue(&issue, &mut fetch)?);
            }
            linked_issues.push(cache[&id].clone());
        }
        linked_issues.sort_by(|a, b| {
            a.repository
                .cmp(&b.repository)
                .then(a.number.cmp(&b.number))
        });
        snapshot.prs.push(InterestPr {
            number: number(&node, "number")?,
            title: title(&node)?,
            updated_at: updated.to_rfc3339(),
            engagement: engagement(&node, &mut fetch)?,
            linked_issues,
        });
    }
    snapshot.prs.sort_by_key(|pr| pr.number);
    Ok((snapshot, has_closing_references))
}

// A repository-wide empty connection can be a successful but incomplete API response.
fn recover_closing_links(
    snapshot: &mut Snapshot,
    directory: &Path,
    fetch: &mut impl FnMut(&str, Value) -> Result<Value>,
    mut panel: impl FnMut(&str, u64) -> Result<Vec<(String, u64)>>,
) -> Result<()> {
    if snapshot.prs.is_empty() {
        return Ok(());
    }
    let bytes = match std::fs::read(directory.join("latest.json")) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let previous: Snapshot =
        serde_json::from_slice(&bytes).context("Invalid saved PR interest snapshot")?;
    ensure!(
        previous.schema_version == snapshot.schema_version
            && previous.repository == snapshot.repository,
        "Saved PR interest snapshot identity mismatch"
    );
    if previous.prs.iter().all(|pr| pr.linked_issues.is_empty()) {
        return Ok(());
    }

    let (owner, name) = snapshot
        .repository
        .split_once('/')
        .context("Invalid repository")?;
    let repo = fetch(
        "query($owner:String!,$name:String!){repository(owner:$owner,name:$name){nameWithOwner visibility}}",
        json!({"owner":owner,"name":name}),
    )?;
    let repo = gql::required(&repo, "repository")?;
    let canonical = gql::string(repo, "nameWithOwner")?;
    ensure!(
        gql::string(repo, "visibility")? == "PUBLIC"
            && canonical.eq_ignore_ascii_case(&snapshot.repository),
        "Cannot independently verify missing closing links for {}",
        snapshot.repository
    );
    eprintln!(
        "GitHub returned no closing links for {canonical}. Checking the public Development panels for {} non-draft PRs.",
        snapshot.prs.len()
    );
    let query = format!(
        "query($owner:String!,$name:String!,$number:Int!){{repository(owner:$owner,name:$name){{issue(number:$number){{...InterestIssue}}}}}}\n{ISSUE}"
    );
    let mut cache = HashMap::<(String, u64), LinkedIssue>::new();
    for pr in &mut snapshot.prs {
        for key in panel(canonical, pr.number)
            .with_context(|| format!("Checking {canonical}#{}", pr.number))?
        {
            if !cache.contains_key(&key) {
                let (owner, name) = key.0.split_once('/').context("Invalid linked repository")?;
                let data = fetch(&query, json!({"owner":owner,"name":name,"number":key.1}))?;
                let issue = gql::required(gql::required(&data, "repository")?, "issue")?;
                ensure!(
                    is_public_linked_issue(issue)?,
                    "Public Development panel returned a non-public linked issue"
                );
                let issue = linked_issue(issue, fetch)?;
                ensure!(
                    issue.repository.eq_ignore_ascii_case(&key.0) && issue.number == key.1,
                    "Linked issue identity mismatch"
                );
                cache.insert(key.clone(), issue);
            }
            pr.linked_issues.push(cache[&key].clone());
        }
        pr.linked_issues
            .sort_by(|a, b| (&a.repository, a.number).cmp(&(&b.repository, b.number)));
    }
    Ok(())
}

fn run_with_fetch(
    config: &Config,
    directory: &Path,
    mut fetch: impl FnMut(&str, Value) -> Result<Value>,
    panel: impl FnMut(&str, u64) -> Result<Vec<(String, u64)>>,
) -> Result<()> {
    let (mut snapshot, has_closing_references) = collect(config, &mut fetch)?;
    if !has_closing_references {
        recover_closing_links(&mut snapshot, directory, &mut fetch, panel)?;
    }
    snapshot.collected_at = Utc::now().to_rfc3339();
    snapshots::save_latest(directory, &snapshot)?;
    println!(
        "Saved PR interest for {} non-draft PRs in {}",
        snapshot.prs.len(),
        snapshot.repository
    );
    Ok(())
}
pub fn run(config: &Config) -> Result<()> {
    let client = Client::new();
    run_with_fetch(
        config,
        &Path::new("data")
            .join(format!("{}_{}", config.org, config.repo))
            .join("pr-interest"),
        |q, v| gql::request_authenticated(&client, config, q, v),
        |repo, pr| super::public_closing_links::read(&client, repo, pr),
    )
}

#[cfg(test)]
mod tests {
    use super::super::sorted_json;
    use super::gql::test_support::{TempDir, config, page};
    use super::*;
    use std::fs;
    fn comments(more: bool) -> Value {
        page(
            vec![
                json!({"id":"c1","author":{"login":"Alice"}}),
                json!({"id":"c2","author":null}),
            ],
            more.then_some("comments-2"),
        )
    }
    fn issue(repo: &str, n: u64) -> Value {
        json!({"id":format!("{repo}-{n}"),"issueNumber":n,"title":"Demand","state":"CLOSED","repository":{"nameWithOwner":repo,"visibility":"PUBLIC"},
            "reactions":{"totalCount":7},"comments":comments(true)})
    }
    fn pr(n: u64, draft: bool, linked: Value) -> Value {
        json!({"id":format!("pr{n}"),"number":n,"title":"Change","state":"OPEN","isDraft":draft,"updatedAt":"2026-11-01T00:00:00Z",
            "reactions":{"totalCount":2},"comments":comments(false),"closingIssuesReferences":linked})
    }
    #[test]
    fn paginates_prs_links_and_comments_and_caches_shared_cross_repo_closed_issues() {
        let mut calls = 0;
        let (result, has_closing_references)=collect(&config(),|q,v| { calls+=1; Ok(match calls {
            1=>json!({"repository":{"pullRequests":page(vec![pr(1,false,page(vec![issue("one/repo",7)],Some("links-2")))],Some("prs-2"))}}),
            2=>{ assert_eq!(v["after"],"prs-2"); json!({"repository":{"pullRequests":page(vec![pr(2,false,page(vec![issue("one/repo",7)],None)),pr(3,true,page(vec![],None))],None)}}) },
            3=>{ assert!(q.contains("node(id:$id)")); assert_eq!(v["after"],"links-2"); json!({"node":{"closingIssuesReferences":page(vec![issue("two/repo",7)],None)}}) },
            4|5=>{ assert_eq!(v["after"],"comments-2"); json!({"node":{"comments":page(vec![json!({"id":"c3","author":{"login":"ALICE"}}),json!({"id":"c4","author":{"login":"other[bot]"}})],None)}}) },
            _=>panic!("Unexpected request"),
        }) }).unwrap();
        assert_eq!(calls, 5);
        assert!(has_closing_references);
        assert_eq!(result.excluded_drafts, 1);
        assert_eq!(result.prs.len(), 2);
        assert_eq!(result.prs[0].engagement.unique_commenters, 1);
        assert_eq!(result.prs[0].linked_issues.len(), 2);
        assert_eq!(
            result.prs[0].linked_issues[0].engagement.unique_commenters,
            2
        );
        assert_eq!(
            result.prs[0].linked_issues[0]
                .engagement
                .unattributed_comments,
            1
        );
        assert_eq!(result.prs[0].linked_issues[0].engagement.reactions, 7);
        assert_eq!(
            result.prs[1].linked_issues[0].engagement.unique_commenters,
            2
        );
        assert_eq!(
            serde_json::to_value(&result.prs[0]).unwrap(),
            json!({
                "number": 1, "title": "Change", "updatedAt": "2026-11-01T00:00:00+00:00",
                "reactions": 2, "uniqueCommenters": 1, "unattributedComments": 1,
                "linkedIssues": [
                    {"repository": "one/repo", "number": 7, "title": "Demand", "state": "CLOSED",
                     "reactions": 7, "uniqueCommenters": 2, "unattributedComments": 1},
                    {"repository": "two/repo", "number": 7, "title": "Demand", "state": "CLOSED",
                     "reactions": 7, "uniqueCommenters": 2, "unattributedComments": 1}
                ]
            })
        );
        let saved = sorted_json(&result).unwrap();
        assert!(
            !saved.contains("Alice")
                && !saved.contains("other[bot]")
                && !saved.contains("comments-2")
        );
    }
    fn prior_snapshot(dir: &Path) -> Vec<u8> {
        let (mut previous, _) = collect(&config(), |_, _| {
            Ok(json!({"repository":{"pullRequests":page(
            vec![pr(1,false,page(vec![],None))],None)}}))
        })
        .unwrap();
        previous.prs[0].linked_issues.push(LinkedIssue {
            repository: "other/repo".into(),
            number: 7,
            title: "Previous".into(),
            state: "OPEN".into(),
            engagement: Engagement {
                reactions: 99,
                unique_commenters: 0,
                unattributed_comments: 0,
            },
        });
        snapshots::save_latest(dir, &previous).unwrap();
        fs::read(dir.join("latest.json")).unwrap()
    }

    #[test]
    fn repository_wide_empty_response_rechecks_all_eligible_prs_and_refreshes_public_issues() {
        let dir = TempDir::new();
        prior_snapshot(dir.path());
        let mut checked = vec![];
        let mut hydrated = vec![];
        run_with_fetch(
            &config(),
            dir.path(),
            |query, variables| {
                if query.contains("pullRequests(") {
                    let mut prs: Vec<_> =
                        (1..=3).map(|n| pr(n, false, page(vec![], None))).collect();
                    prs.push(pr(4, true, page(vec![issue("other/repo", 9)], None)));
                    Ok(json!({"repository": {"pullRequests": page(prs, None)}}))
                } else if query.contains("issue(number:") {
                    let number = variables["number"].as_u64().unwrap();
                    hydrated.push(number);
                    assert_eq!(variables["owner"], "other");
                    assert_eq!(variables["name"], "repo");
                    let mut linked = issue("other/repo", number);
                    linked["comments"] = comments(false);
                    Ok(json!({"repository": {"issue": linked}}))
                } else {
                    assert!(query.contains("visibility"));
                    Ok(json!({"repository": {"nameWithOwner": "example/project", "visibility": "PUBLIC"}}))
                }
            },
            |repo, number| {
                assert_eq!(repo, "example/project");
                checked.push(number);
                // The old PR lost its link. Two newer PRs share a new issue.
                if number == 1 {
                    Ok(vec![])
                } else {
                    Ok(vec![("other/repo".into(), 8)])
                }
            },
        )
        .unwrap();
        assert_eq!(checked, [1, 2, 3]);
        assert_eq!(hydrated, [8]);
        let snapshot: Snapshot =
            serde_json::from_slice(&fs::read(dir.path().join("latest.json")).unwrap()).unwrap();
        assert!(snapshot.prs[0].linked_issues.is_empty());
        for pr in &snapshot.prs[1..] {
            assert_eq!(pr.linked_issues[0].number, 8);
            assert_eq!(pr.linked_issues[0].engagement.reactions, 7);
        }
        assert_eq!(snapshot.excluded_drafts, 1);
    }

    #[test]
    fn private_only_graphql_links_clear_previous_public_links_without_panel_recovery() {
        let dir = TempDir::new();
        prior_snapshot(dir.path());
        let mut fetched_continuation = false;
        run_with_fetch(
            &config(),
            dir.path(),
            |query, variables| {
                if query.contains("pullRequests(") {
                    let links = page(
                        vec![json!({"id": "internal", "repository": {"visibility": "INTERNAL"}})],
                        Some("links-2"),
                    );
                    let prs = page(vec![pr(1, false, links)], None);
                    Ok(json!({"repository": {"pullRequests": prs}}))
                } else if query.contains("closingIssuesReferences(") {
                    assert_eq!(variables["after"], "links-2");
                    fetched_continuation = true;
                    let links = page(
                        vec![json!({"id": "private", "repository": {"visibility": "PRIVATE"}})],
                        None,
                    );
                    Ok(json!({"node": {"closingIssuesReferences": links}}))
                } else {
                    Ok(json!({"repository": {"nameWithOwner": "example/project", "visibility": "PUBLIC"}}))
                }
            },
            |_, _| anyhow::bail!("A missing Development panel should not block this snapshot"),
        )
        .unwrap();
        assert!(fetched_continuation);
        let bytes = fs::read(dir.path().join("latest.json")).unwrap();
        let saved: Snapshot = serde_json::from_slice(&bytes).unwrap();
        assert!(saved.prs[0].linked_issues.is_empty());
    }

    #[test]
    fn confirmed_removal_of_the_last_link_does_not_trigger_future_panel_scans() {
        let dir = TempDir::new();
        prior_snapshot(dir.path());
        for expect_verification in [true, false] {
            let mut checked = false;
            run_with_fetch(
                &config(),
                dir.path(),
                |query, _| {
                    if query.contains("pullRequests(") {
                        let prs = page(vec![pr(1, false, page(vec![], None))], None);
                        Ok(json!({"repository": {"pullRequests": prs}}))
                    } else {
                        assert!(expect_verification && query.contains("visibility"));
                        Ok(json!({"repository": {"nameWithOwner": "example/project", "visibility": "PUBLIC"}}))
                    }
                },
                |_, number| {
                    assert_eq!(number, 1);
                    checked = true;
                    Ok(vec![])
                },
            )
            .unwrap();
            assert_eq!(checked, expect_verification);
            let bytes = fs::read(dir.path().join("latest.json")).unwrap();
            let saved: Snapshot = serde_json::from_slice(&bytes).unwrap();
            assert!(saved.prs[0].linked_issues.is_empty());
        }
    }

    #[test]
    fn failed_panel_or_nonpublic_repository_preserves_prior_snapshot() {
        for visibility in ["PUBLIC", "PRIVATE", "INTERNAL"] {
            let dir = TempDir::new();
            let old = prior_snapshot(dir.path());
            let result = run_with_fetch(
                &config(),
                dir.path(),
                |q, _| {
                    if q.contains("pullRequests(") {
                        Ok(
                            json!({"repository":{"pullRequests":page(vec![pr(1,false,page(vec![],None))],None)}}),
                        )
                    } else {
                        Ok(
                            json!({"repository":{"nameWithOwner":"example/project","visibility":visibility}}),
                        )
                    }
                },
                |_, _| {
                    assert_eq!(visibility, "PUBLIC");
                    anyhow::bail!("Missing Development panel")
                },
            );
            assert!(result.is_err());
            assert_eq!(fs::read(dir.path().join("latest.json")).unwrap(), old);
        }
    }

    #[test]
    fn empty_commenter_logins_remain_errors() {
        for login in ["", " "] {
            let mut node = pr(1, false, page(vec![], None));
            node["comments"]["nodes"][0]["author"]["login"] = json!(login);
            assert!(
                collect(&config(), |_, _| Ok(json!({
                    "repository": {"pullRequests": page(vec![node.clone()], None)}
                })))
                .is_err()
            );
        }
    }

    #[test]
    fn omits_non_public_links_before_reading_their_details() {
        let dir = TempDir::new();
        let mut public = issue("public/repo", 7);
        public["comments"] = comments(false);
        let links = page(
            vec![
                json!({"id": "private", "repository": {"visibility": "PRIVATE"}}),
                public,
                json!({"id": "internal", "repository": {"visibility": "INTERNAL"}}),
            ],
            None,
        );
        run_with_fetch(
            &config(),
            dir.path(),
            |query, _| {
                assert!(query.contains("pullRequests("));
                Ok(json!({"repository": {
                    "pullRequests": page(vec![pr(1, false, links.clone())], None)
                }}))
            },
            |_, _| panic!("Unexpected panel lookup"),
        )
        .unwrap();
        let path = dir.path().join("latest.json");
        let saved: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(
            saved["prs"][0]["linkedIssues"],
            json!([{
                "repository": "public/repo", "number": 7, "title": "Demand",
                "state": "CLOSED", "reactions": 7, "uniqueCommenters": 1,
                "unattributedComments": 1
            }])
        );
    }

    #[test]
    fn failed_or_invalid_nested_pages_leave_previous_snapshot_intact() {
        for bad in [
            json!(null),
            page(
                vec![{
                    let mut issue = issue("other/repo", 7);
                    issue["repository"]["visibility"] = Value::Null;
                    issue
                }],
                None,
            ),
            page(vec![issue("one/repo", 7), issue("one/repo", 7)], None),
        ] {
            let dir = TempDir::new();
            let path = dir.path().join("latest.json");
            fs::write(&path, "previous").unwrap();
            assert!(
                run_with_fetch(
                    &config(),
                    dir.path(),
                    |_, _| {
                        let prs = page(vec![pr(1, false, bad.clone())], None);
                        Ok(json!({"repository": {"pullRequests": prs}}))
                    },
                    |_, _| panic!("Unexpected panel lookup"),
                )
                .is_err()
            );
            assert_eq!(fs::read_to_string(path).unwrap(), "previous");
        }
        let dir = TempDir::new();
        let path = dir.path().join("latest.json");
        fs::write(&path, "previous").unwrap();
        let mut calls = 0;
        let result = run_with_fetch(
            &config(),
            dir.path(),
            |_, _| {
                calls += 1;
                if calls > 1 {
                    anyhow::bail!("offline");
                }
                let links = page(vec![issue("one/repo", 7)], None);
                let prs = page(vec![pr(1, false, links)], None);
                Ok(json!({"repository": {"pullRequests": prs}}))
            },
            |_, _| panic!("Unexpected panel lookup"),
        );
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "previous");
    }
}
