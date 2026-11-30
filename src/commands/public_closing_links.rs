//! Recover public closing references from GitHub's own PR Development panel.
use anyhow::{Context, Result, ensure};
use reqwest::{Url, blocking::Client};
use scraper::{Html, Selector};
use std::{collections::BTreeSet, sync::LazyLock, time::Duration};

static FORMS: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("development-menu > form.js-issue-sidebar-form").unwrap());
static FRAGMENTS: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("include-fragment[src]").unwrap());
static ANCHORS: LazyLock<Selector> = LazyLock::new(|| Selector::parse("a[href]").unwrap());

pub(super) fn read(client: &Client, repository: &str, pr: u64) -> Result<Vec<(String, u64)>> {
    let url = format!("https://github.com/{repository}/pull/{pr}");
    let response = client
        .get(&url)
        .header("User-Agent", "github-tools")
        .header("Accept", "text/html")
        .timeout(Duration::from_secs(40))
        .send()?
        .error_for_status()?;
    ensure!(
        response.url().as_str() == url,
        "Unexpected redirect for {url}"
    );
    parse(repository, pr, &response.text()?)
        .with_context(|| format!("Invalid Development panel at {url}"))
}

fn parse(repository: &str, pr: u64, page: &str) -> Result<Vec<(String, u64)>> {
    let document = Html::parse_document(page);
    let mut forms = document.select(&FORMS);
    let form = forms.next().context("Missing Development form")?;
    ensure!(forms.next().is_none(), "Ambiguous Development form");
    let form_action = form
        .attr("action")
        .context("Missing Development form action")?;
    let action = form_action
        .split_once('?')
        .context("Invalid Development form action")?;
    ensure!(
        action.0 == format!("/{repository}/issues/closing_references")
            && action
                .1
                .split('&')
                .any(|field| field == "source_type=PULL_REQUEST"),
        "Unexpected Development form"
    );

    // GitHub includes this marker for both states, even when there are no issue anchors.
    let prefix = format!("/{repository}/pull/{pr}/partials/links?has_github_issues=");
    let mut fragments = form.select(&FRAGMENTS);
    let marker = fragments
        .next()
        .and_then(|e| e.attr("src"))
        .and_then(|src| src.strip_prefix(&prefix))
        .context("Missing PR-specific link marker")?;
    ensure!(
        fragments.next().is_none() && matches!(marker, "true" | "false"),
        "Ambiguous link marker"
    );

    let mut links = BTreeSet::new();
    for anchor in form.select(&ANCHORS) {
        if anchor.ancestors().any(|node| {
            node.value()
                .as_element()
                .is_some_and(|e| e.name() == "include-fragment")
        }) {
            continue; // Optional integrations and their loading UI live inside the fragment.
        }
        ensure!(
            anchor.attr("data-hovercard-type") == Some("issue"),
            "Unexpected Development link"
        );
        let url = Url::parse(anchor.attr("href").context("Missing issue link")?)?;
        ensure!(
            url.origin().ascii_serialization() == "https://github.com"
                && url.query().is_none()
                && url.fragment().is_none()
                && url.username().is_empty()
                && url.password().is_none(),
            "Unexpected issue URL"
        );
        let parts: Vec<_> = url.path_segments().context("Missing issue path")?.collect();
        let [owner, name, "issues", number] = parts.as_slice() else {
            anyhow::bail!("Invalid issue path")
        };
        ensure!(
            !owner.is_empty() && !name.is_empty(),
            "Missing linked repository"
        );
        let number: u64 = number.parse()?;
        ensure!(
            number > 0 && links.insert((format!("{owner}/{name}"), number)),
            "Invalid or duplicate linked issue"
        );
    }
    ensure!(
        (marker == "false") == links.is_empty(),
        "Link marker disagrees with issue list"
    );
    Ok(links.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn panel(links: &str, marker: &str) -> String {
        format!(
            r#"<a href="https://github.com/o/r/issues/999">mentioned</a>
            <development-menu><form class="js-issue-sidebar-form" action="/o/r/issues/closing_references?source_id=123&amp;source_type=PULL_REQUEST">
            {links}<include-fragment src="/o/r/pull/7/partials/links?has_github_issues={marker}"><a href="">Reload</a></include-fragment>
            </form></development-menu>"#
        )
    }
    const ISSUE: &str = r#"<a href="https://github.com/other/r/issues/23" data-hovercard-type="issue">Linked issue</a>"#;
    #[test]
    fn reads_only_explicit_panel_links_and_accepts_a_confirmed_empty_panel() {
        assert_eq!(
            parse("o/r", 7, &panel(ISSUE, "true")).unwrap(),
            [("other/r".to_owned(), 23)]
        );
        assert!(parse("o/r", 7, &panel("", "false")).unwrap().is_empty());
    }
    #[test]
    fn rejects_missing_ambiguous_or_inconsistent_panels() {
        for html in [
            String::new(),
            panel("", "true"),
            panel(ISSUE, "false"),
            panel(ISSUE, "true").replace("pull/7", "pull/8"),
            panel(&ISSUE.repeat(2), "true"),
            panel(&ISSUE.replace("github.com", "example.com"), "true"),
            panel(&ISSUE.replace("/issues/", "/pull/"), "true"),
            panel("", "false").repeat(2),
        ] {
            assert!(parse("o/r", 7, &html).is_err(), "{html}");
        }
    }
}
