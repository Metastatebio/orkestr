use orkestr_v2_contracts::capability::registry::ReviewEvidence;
use orkestr_v2_store_sqlite::ResourceError;
use serde::{de::DeserializeOwned, Deserialize};
use std::time::Duration;

const MISMATCH: ResourceError = ResourceError::Conflict("capability_evidence_mismatch");

#[derive(Deserialize)]
struct PullRequest {
    merged: bool,
    merge_commit_sha: Option<String>,
    head: Commit,
}

#[derive(Deserialize)]
struct Commit {
    sha: String,
}

#[derive(Deserialize)]
struct WorkflowRun {
    head_sha: String,
    status: String,
    conclusion: Option<String>,
}

fn verify_objects(
    evidence: &ReviewEvidence,
    pull: &PullRequest,
    run: &WorkflowRun,
) -> Result<(), ResourceError> {
    let source = evidence.source_commit.as_str();
    if !pull.merged
        || pull.merge_commit_sha.as_deref() != Some(source)
        || (run.head_sha != pull.head.sha && run.head_sha != source)
        || run.status != "completed"
        || run.conclusion.as_deref() != Some("success")
    {
        return Err(MISMATCH);
    }
    Ok(())
}

pub(super) async fn verify_review_source(evidence: &ReviewEvidence) -> Result<(), ResourceError> {
    let valid_segment = |part: &str| {
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    };
    let (owner, repository) = evidence.repository.split_once('/').ok_or(MISMATCH)?;
    if !valid_segment(owner) || !valid_segment(repository) {
        return Err(MISMATCH);
    }
    let base = format!("https://api.github.com/repos/{owner}/{repository}");
    let client = reqwest::Client::builder()
        .user_agent("orkestr-capability-registry")
        .redirect(reqwest::redirect::Policy::none())
        .https_only(true)
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| ResourceError::Unavailable)?;
    let (pull, run) = tokio::try_join!(
        get(
            &client,
            format!("{base}/pulls/{}", evidence.merged_pull_request)
        ),
        get(
            &client,
            format!("{base}/actions/runs/{}", evidence.successful_ci_run)
        ),
    )?;
    verify_objects(evidence, &pull, &run)
}

async fn get<T: DeserializeOwned>(
    client: &reqwest::Client,
    url: String,
) -> Result<T, ResourceError> {
    let response = client
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .map_err(|_| ResourceError::Unavailable)?;
    match response.status() {
        reqwest::StatusCode::NOT_FOUND => Err(MISMATCH),
        reqwest::StatusCode::OK => response
            .json()
            .await
            .map_err(|_| ResourceError::Unavailable),
        _ => Err(ResourceError::Unavailable),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_open_pull_wrong_commit_and_unrelated_or_failed_ci() {
        let merge = "a".repeat(40);
        let head = "b".repeat(40);
        let evidence = ReviewEvidence {
            manifest_sha256: "0".repeat(64).try_into().unwrap(),
            source_commit: merge.clone().try_into().unwrap(),
            repository: "fixture/product".into(),
            merged_pull_request: 1,
            successful_ci_run: 2,
            independent_review: 3,
            coordinator_review: None,
            owner_approval: None,
        };
        let mut pull = PullRequest {
            merged: true,
            merge_commit_sha: Some(merge.clone()),
            head: Commit { sha: head.clone() },
        };
        let mut run = WorkflowRun {
            head_sha: head,
            status: "completed".into(),
            conclusion: Some("success".into()),
        };
        assert!(verify_objects(&evidence, &pull, &run).is_ok());
        pull.merged = false;
        assert!(verify_objects(&evidence, &pull, &run).is_err());
        pull.merged = true;
        pull.merge_commit_sha = Some(run.head_sha.clone());
        assert!(verify_objects(&evidence, &pull, &run).is_err());
        pull.merge_commit_sha = Some(merge);
        run.head_sha = "c".repeat(40);
        assert!(verify_objects(&evidence, &pull, &run).is_err());
        run.head_sha = pull.head.sha.clone();
        run.conclusion = Some("failure".into());
        assert!(verify_objects(&evidence, &pull, &run).is_err());
    }
}
