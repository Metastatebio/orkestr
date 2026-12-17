use orkestr_v2_contracts::capability::registry::ReviewEvidence;
use orkestr_v2_store_sqlite::ResourceError;
use serde::{de::DeserializeOwned, Deserialize};
use std::time::Duration;

const MISMATCH: ResourceError = ResourceError::Conflict("capability_evidence_mismatch");
const TARGET: &str = "integration";

#[derive(Deserialize)]
struct PullRequest {
    merged: bool,
    merge_commit_sha: Option<String>,
    base: Target,
}

#[derive(Deserialize)]
struct Target {
    #[serde(rename = "ref")]
    branch: String,
    repo: Repository,
}

#[derive(Deserialize)]
struct Repository {
    full_name: String,
}

#[derive(Deserialize)]
struct WorkflowRun {
    head_sha: String,
    status: String,
    conclusion: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum BranchRule {
    RequiredStatusChecks {
        parameters: RequiredChecks,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct RequiredChecks {
    required_status_checks: Vec<RequiredCheck>,
}

#[derive(Deserialize)]
struct RequiredCheck {
    context: String,
    integration_id: Option<u64>,
}

#[derive(Deserialize)]
struct CheckRuns {
    total_count: usize,
    check_runs: Vec<CheckRun>,
}

#[derive(Deserialize)]
struct CheckRun {
    name: String,
    head_sha: String,
    status: String,
    conclusion: Option<String>,
    app: Option<CheckApp>,
}

#[derive(Deserialize)]
struct CheckApp {
    id: u64,
}

fn verify_objects(
    evidence: &ReviewEvidence,
    pull: &PullRequest,
    run: &WorkflowRun,
    rules: &[BranchRule],
    checks: &CheckRuns,
) -> Result<(), ResourceError> {
    let source = evidence.source_commit.as_str();
    if !pull.merged
        || pull.base.branch != TARGET
        || !pull
            .base
            .repo
            .full_name
            .eq_ignore_ascii_case(&evidence.repository)
        || pull.merge_commit_sha.as_deref() != Some(source)
        || run.head_sha != source
        || run.status != "completed"
        || run.conclusion.as_deref() != Some("success")
        || checks.total_count != checks.check_runs.len()
    {
        return Err(MISMATCH);
    }
    let mut required = rules
        .iter()
        .flat_map(|rule| match rule {
            BranchRule::RequiredStatusChecks { parameters } => {
                parameters.required_status_checks.as_slice()
            }
            BranchRule::Other => &[],
        })
        .peekable();
    if required.peek().is_none() {
        return Err(MISMATCH);
    }
    for requirement in required {
        let mut matching = checks
            .check_runs
            .iter()
            .filter(|check| {
                check.name == requirement.context
                    && check.head_sha == source
                    && requirement
                        .integration_id
                        .is_none_or(|id| check.app.as_ref().is_some_and(|app| app.id == id))
            })
            .peekable();
        if matching.peek().is_none()
            || !matching.all(|check| {
                check.status == "completed" && check.conclusion.as_deref() == Some("success")
            })
        {
            return Err(MISMATCH);
        }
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
    let (pull, run, rules, checks) = tokio::try_join!(
        get(
            &client,
            format!("{base}/pulls/{}", evidence.merged_pull_request)
        ),
        get(
            &client,
            format!("{base}/actions/runs/{}", evidence.successful_ci_run)
        ),
        get::<Vec<BranchRule>>(
            &client,
            format!("{base}/rules/branches/{TARGET}?per_page=100")
        ),
        get(
            &client,
            format!(
                "{base}/commits/{}/check-runs?filter=latest&per_page=100",
                evidence.source_commit.as_str()
            )
        ),
    )?;
    verify_objects(evidence, &pull, &run, &rules, &checks)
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
        reqwest::StatusCode::OK => {
            if response
                .headers()
                .get_all(reqwest::header::LINK)
                .iter()
                .any(|link| {
                    link.to_str()
                        .map_or(true, |value| value.contains("rel=\"next\""))
                })
            {
                return Err(MISMATCH);
            }
            response
                .json()
                .await
                .map_err(|_| ResourceError::Unavailable)
        }
        _ => Err(ResourceError::Unavailable),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json};

    #[test]
    fn merged_target_requires_every_ruleset_check_on_the_exact_sha() {
        let sha = "a".repeat(40);
        let evidence = ReviewEvidence {
            manifest_sha256: "0".repeat(64).try_into().unwrap(),
            source_commit: sha.clone().try_into().unwrap(),
            repository: "fixture/product".into(),
            merged_pull_request: 1,
            successful_ci_run: 2,
            independent_review: 3,
            coordinator_review: None,
            owner_approval: None,
        };
        let mut pull: PullRequest = from_value(json!({
            "merged": true, "merge_commit_sha": sha,
            "base": {"ref": TARGET, "repo": {"full_name":"fixture/product"}}
        }))
        .unwrap();
        let mut run: WorkflowRun = from_value(json!({
            "head_sha": sha, "status": "completed", "conclusion": "success"
        }))
        .unwrap();
        let rules: Vec<BranchRule> = from_value(json!([
            {"type":"required_status_checks","parameters":{"required_status_checks":[
                {"context":"tests","integration_id":15368},
                {"context":"hygiene","integration_id":15368}
            ]}},
            {"type":"merge_queue","parameters":{}}
        ]))
        .unwrap();
        let check = |name| {
            from_value::<CheckRun>(json!({
            "name": name, "head_sha": sha, "status": "completed", "conclusion": "success", "app":{"id":15368}
        })).unwrap()
        };
        let mut checks = CheckRuns {
            total_count: 1,
            check_runs: vec![check("optional")],
        };
        assert!(verify_objects(&evidence, &pull, &run, &rules, &checks).is_err());
        checks.check_runs.extend([check("tests"), check("hygiene")]);
        checks.total_count = 3;
        assert!(verify_objects(&evidence, &pull, &run, &[], &checks).is_err());
        assert!(verify_objects(&evidence, &pull, &run, &rules, &checks).is_ok());
        checks.check_runs[1].conclusion = Some("failure".into());
        assert!(verify_objects(&evidence, &pull, &run, &rules, &checks).is_err());
        checks.check_runs[1].conclusion = Some("success".into());
        checks.check_runs[1].head_sha = "b".repeat(40);
        assert!(verify_objects(&evidence, &pull, &run, &rules, &checks).is_err());
        checks.check_runs[1].head_sha = sha.clone();
        checks.check_runs[1].app.as_mut().unwrap().id = 123;
        assert!(verify_objects(&evidence, &pull, &run, &rules, &checks).is_err());
        checks.check_runs[1].app.as_mut().unwrap().id = 15368;
        pull.base.branch = "unprotected".into();
        assert!(verify_objects(&evidence, &pull, &run, &rules, &checks).is_err());
        pull.base.branch = TARGET.into();
        run.head_sha = "b".repeat(40);
        assert!(verify_objects(&evidence, &pull, &run, &rules, &checks).is_err());
        run.head_sha = sha;
        pull.merged = false;
        assert!(verify_objects(&evidence, &pull, &run, &rules, &checks).is_err());
    }
}
