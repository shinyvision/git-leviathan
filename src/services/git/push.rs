use git2::BranchType;
use std::time::Duration;

use super::helpers::{
    command_dir, find_branch_or, index_has_conflicts, process_output_detail, wrap_git2_error,
};
use super::process::{run_git_command, spawn_git_command_with_timeout};
use super::GitService;
use crate::services::git_error::GitError;

const NETWORK_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushTarget {
    pub local_branch: String,
    pub remote_name: String,
    pub remote_branch: String,
    /// Fingerprint of the endpoint that rejected this push.
    pub rejected_url_id: Option<String>,
}

pub enum PushOutcome {
    Pushed,
    /// Current branch has no upstream configured. UI should prompt for a
    /// remote-tracking name and call `push_and_set_upstream`.
    NeedsUpstream {
        /// Short name of the current local branch.
        branch_name: String,
        /// Remote suggested for the first upstream push.
        remote_name: String,
    },
    /// Current branch tip is behind its remote counterpart; push was rejected.
    BehindRemote(PushTarget),
}

pub(super) fn push_current_branch(service: &GitService) -> Result<PushOutcome, GitError> {
    let local_branch = current_branch_shorthand(service)?;
    let tracking_remote = config_string(service, &format!("branch.{local_branch}.remote"))?;
    let remote_name = configured_push_remote(service, &local_branch, tracking_remote.as_deref())?;
    if let Some(outcome) = push_configured_branch(service, &local_branch, &remote_name)? {
        return Ok(outcome);
    }
    let merge_ref = config_string(service, &format!("branch.{local_branch}.merge"))?;
    let Some(upstream) = merge_ref
        .as_deref()
        .and_then(|name| name.strip_prefix("refs/heads/"))
    else {
        return Ok(PushOutcome::NeedsUpstream {
            branch_name: local_branch,
            remote_name,
        });
    };
    let remote_branch = if tracking_remote.as_deref() == Some(&remote_name) {
        upstream.to_owned()
    } else {
        local_branch.clone()
    };
    run_git_push(
        service,
        PushTarget {
            rejected_url_id: None,
            local_branch,
            remote_name,
            remote_branch,
        },
        PushMode::Normal,
    )
}

/// Keep the action scoped to the current branch while honoring its configured
/// destinations, including a different push namespace or more than one ref.
fn push_configured_branch(
    service: &GitService,
    branch: &str,
    remote: &str,
) -> Result<Option<PushOutcome>, GitError> {
    let dir = command_dir(&service.repo)?;
    let explicit = config_string(service, &format!("remote.{remote}.push"))?.is_some();
    if !explicit {
        let default = config_string(service, "push.default")?;
        // Matching would push other branches. Keep the existing single-branch
        // upstream action for that policy, and the first-push dialog when no
        // default or automatic upstream is configured.
        if default
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("matching"))
            || (default.is_none()
                && config_string(service, &format!("branch.{branch}.merge"))?.is_none()
                && native_config(service, &["--type=bool", "--get", "push.autoSetupRemote"])?
                    .as_deref()
                    != Some("true"))
        {
            return Ok(None);
        }
        let policy = format!("push.default={}", default.as_deref().unwrap_or("simple"));
        let mirror = format!("remote.{remote}.mirror=false");
        require_current_branch(service, branch)?;
        let output = run_git_command(
            &dir,
            &[
                "-c",
                &policy,
                "-c",
                &mirror,
                "push",
                "--porcelain",
                "--",
                remote,
            ],
            "push",
            Some(NETWORK_TIMEOUT),
            &[("LC_ALL", "C")],
        )?;
        if !output.status.success()
            && String::from_utf8_lossy(&output.stderr).contains("has no upstream branch")
        {
            return Ok(Some(PushOutcome::NeedsUpstream {
                branch_name: branch.into(),
                remote_name: remote.into(),
            }));
        }
        return push_result(service, &output, branch, remote, true).map(Some);
    }
    // Git resolves wildcard refspecs, shorthand names, HEAD, matching
    // branches and custom namespaces against the advertised remote refs.
    // The dry run must not run a pre-push hook a second time.
    let plan = run_git_command(
        &dir,
        &[
            "push",
            "--dry-run",
            "--no-verify",
            "--porcelain",
            "--",
            remote,
        ],
        "resolve configured push destinations",
        Some(NETWORK_TIMEOUT),
        &[("LC_ALL", "C")],
    )?;
    let source = format!("refs/heads/{branch}");
    let mut advertised = Vec::new();
    for line in String::from_utf8_lossy(&plan.stdout).lines() {
        if line.starts_with("To ") {
            advertised.push(std::collections::BTreeSet::new());
            continue;
        }
        let Some((_, refs)) = line.split_once('\t') else {
            continue;
        };
        let Some((mapping, _)) = refs.split_once('\t') else {
            continue;
        };
        let Some((from, to)) = mapping.split_once(':') else {
            continue;
        };
        if (from == source || from == "HEAD") && git2::Reference::is_valid_name(to) {
            if let Some(destinations) = advertised.last_mut() {
                destinations.insert(format!("{source}:{to}"));
            }
        }
    }
    // With multiple push URLs, matching (:) may resolve differently on
    // each. Sending the union to every server would create unintended refs.
    let specs = advertised.pop().unwrap_or_default();
    if advertised.iter().any(|other| other != &specs) {
        return Err(GitError::Other(
            "configured push URLs resolve to different destination refs for this branch".into(),
        ));
    }
    if specs.is_empty() {
        if !plan.status.success() {
            return Err(GitError::Other(process_output_detail(&plan)));
        }
        return Err(GitError::Other(format!(
            "the push refspecs for '{remote}' do not include branch '{branch}'"
        )));
    }
    require_current_branch(service, branch)?;
    let mut args = vec!["push", "--porcelain", "--", remote];
    args.extend(specs.iter().map(String::as_str));
    let output = run_git_command(
        &dir,
        &args,
        "push",
        Some(NETWORK_TIMEOUT),
        &[("LC_ALL", "C")],
    )?;
    push_result(service, &output, branch, remote, specs.len() == 1).map(Some)
}

pub(super) fn push_and_set_upstream(
    service: &GitService,
    target: &PushTarget,
) -> Result<PushOutcome, GitError> {
    require_current_branch(service, &target.local_branch)?;
    run_git_push(service, target.clone(), PushMode::SetUpstream)
}

pub(super) fn force_push_current_branch(
    service: &GitService,
    target: &PushTarget,
) -> Result<PushOutcome, GitError> {
    require_current_branch(service, &target.local_branch)?;
    run_git_push(service, target.clone(), PushMode::Force)
}

fn require_current_branch(service: &GitService, expected: &str) -> Result<(), GitError> {
    if current_branch_shorthand(service)? != expected {
        return Err(GitError::Other(format!(
            "'{expected}' is no longer the checked-out branch"
        )));
    }
    Ok(())
}

pub(super) fn push_ref_to_remote(
    service: &GitService,
    remote_name: &str,
    ref_name: &str,
) -> Result<PushOutcome, GitError> {
    let local_branch = resolve_explicit_local_branch(service, ref_name)?;
    run_git_push(
        service,
        PushTarget {
            rejected_url_id: None,
            remote_branch: local_branch.clone(),
            local_branch,
            remote_name: remote_name.to_owned(),
        },
        PushMode::Normal,
    )
}

pub(super) fn current_branch_push_remote(service: &GitService) -> Result<String, GitError> {
    let branch = current_branch_shorthand(service)?;
    configured_push_remote(
        service,
        &branch,
        config_string(service, &format!("branch.{branch}.remote"))?.as_deref(),
    )
}

pub(super) fn pull_current_branch(
    service: &GitService,
    target: Option<&PushTarget>,
) -> Result<(), GitError> {
    if super::sequencer::operation_in_progress(&service.repo) || index_has_conflicts(&service.repo)
    {
        return Err(GitError::Other(
            "finish the current repository operation before pulling".into(),
        ));
    }
    // Prefer a fast-forward and create a merge only for divergent histories.
    let mut args = vec!["pull", "--no-rebase", "--ff", "--no-edit"];
    let ref_name;
    let endpoint;
    let mut set_upstream = None;
    if let Some(target) = target {
        require_current_branch(service, &target.local_branch)?;
        endpoint = recovery_remote(service, target, false)?;
        if !has_upstream_config(service, target)? {
            if endpoint == target.remote_name {
                args.push("--set-upstream");
            } else {
                set_upstream = Some(target);
            }
        }
        ref_name = format!("refs/heads/{}", target.remote_branch);
        args.extend(["--", &endpoint, &ref_name]);
    }
    let output = spawn_git_command_with_timeout(
        &command_dir(&service.repo)?,
        &args,
        "pull",
        NETWORK_TIMEOUT,
    )?;
    if output.status.success()
        || (service.repo.state() == git2::RepositoryState::Merge
            && index_has_conflicts(&service.repo))
    {
        if let Some(target) = set_upstream {
            save_named_upstream(service, target)?;
        }
        Ok(())
    } else {
        Err(GitError::Other(format!(
            "pull failed: {}",
            process_output_detail(&output)
        )))
    }
}

fn url_id(url: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(url.as_bytes()))
}

pub(super) fn remote_urls(
    service: &GitService,
    remote: &str,
    push: bool,
) -> Result<Vec<String>, GitError> {
    if remote == "." {
        return Ok(vec![".".into()]);
    }
    let mut args = vec!["remote", "get-url"];
    if push {
        args.extend(["--push", "--all"]);
    }
    args.extend(["--", remote]);
    let output =
        super::process::spawn_git_command(&command_dir(&service.repo)?, &args, "read remote URLs")?;
    if !output.status.success() {
        return Err(GitError::Other(process_output_detail(&output)));
    }
    Ok(std::str::from_utf8(&output.stdout)
        .map_err(|_| GitError::Other("remote URL is not UTF-8".into()))?
        .lines()
        .map(str::to_owned)
        .collect())
}

/// Use the named remote when it still routes to the rejected endpoint.
/// Otherwise address that URL directly, preserving the ordinary toolbar Pull.
fn recovery_remote(
    service: &GitService,
    target: &PushTarget,
    pushing: bool,
) -> Result<String, GitError> {
    let Some(id) = &target.rejected_url_id else {
        return Ok(target.remote_name.clone());
    };
    let urls = remote_urls(service, &target.remote_name, true)?;
    let url = urls.iter().find(|url| &url_id(url) == id).ok_or_else(|| {
        GitError::Other("the rejected push destination has changed; retry the push".into())
    })?;
    let named_matches = if pushing {
        urls.iter().all(|other| other == url)
    } else {
        remote_urls(service, &target.remote_name, false)?.first() == Some(url)
    };
    Ok(if named_matches {
        target.remote_name.clone()
    } else {
        url.clone()
    })
}

fn save_named_upstream(service: &GitService, target: &PushTarget) -> Result<(), GitError> {
    let mut config = service
        .repo
        .config()
        .map_err(|e| wrap_git2_error("open branch configuration", e))?;
    config
        .set_str(
            &format!("branch.{}.remote", target.local_branch),
            &target.remote_name,
        )
        .and_then(|_| {
            config.set_str(
                &format!("branch.{}.merge", target.local_branch),
                &format!("refs/heads/{}", target.remote_branch),
            )
        })
        .map_err(|e| wrap_git2_error("save upstream after integrating the push destination", e))
}

fn current_branch_shorthand(service: &GitService) -> Result<String, GitError> {
    service
        .repo
        .head()
        .ok()
        .filter(|head| head.is_branch())
        .and_then(|head| head.shorthand().map(|s| s.to_string()))
        .ok_or_else(|| GitError::Other("no branch is currently checked out".to_string()))
}

fn default_remote(service: &GitService) -> Result<String, GitError> {
    let remotes: Vec<String> = service
        .repo
        .remotes()
        .map_err(|e| wrap_git2_error("list remotes", e))?
        .iter()
        .flatten()
        .map(|s| s.to_string())
        .collect();

    if remotes.is_empty() {
        return Err(GitError::Other("no remotes configured".to_string()));
    }

    Ok(remotes
        .iter()
        .find(|r| r.as_str() == "origin")
        .cloned()
        .unwrap_or_else(|| remotes[0].clone()))
}

fn native_config(service: &GitService, options: &[&str]) -> Result<Option<String>, GitError> {
    let mut args = vec!["config"];
    args.extend_from_slice(options);
    let output = super::process::spawn_git_command(
        &command_dir(&service.repo)?,
        &args,
        "read push configuration",
    )?;
    match output.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8(output.stdout)
                .map_err(|e| GitError::Other(e.to_string()))?
                .trim_end_matches(['\r', '\n'])
                .to_owned(),
        )),
        Some(1) => Ok(None),
        _ => Err(GitError::Other(process_output_detail(&output))),
    }
}

fn config_string(service: &GitService, key: &str) -> Result<Option<String>, GitError> {
    native_config(service, &["--get", key])
}

fn has_upstream_config(service: &GitService, target: &PushTarget) -> Result<bool, GitError> {
    Ok(config_string(service, &format!("branch.{}.merge", target.local_branch))?.is_some())
}

fn configured_push_remote(
    service: &GitService,
    branch_name: &str,
    upstream_remote: Option<&str>,
) -> Result<String, GitError> {
    if let Some(remote) = config_string(service, &format!("branch.{branch_name}.pushRemote"))? {
        return Ok(remote);
    }
    if let Some(remote) = config_string(service, "remote.pushDefault")? {
        return Ok(remote);
    }
    if let Some(remote) = upstream_remote {
        return Ok(remote.to_string());
    }
    default_remote(service)
}

fn ensure_remote_exists(service: &GitService, remote_name: &str) -> Result<(), GitError> {
    if remote_name.trim().is_empty() {
        return Err(GitError::Other("remote name cannot be empty".to_string()));
    }
    service
        .repo
        .find_remote(remote_name)
        .map(|_| ())
        .map_err(|e| wrap_git2_error(&format!("find remote '{remote_name}'"), e))
}

fn resolve_explicit_local_branch(service: &GitService, ref_name: &str) -> Result<String, GitError> {
    let ref_name = ref_name.trim();
    if ref_name.is_empty() {
        return Err(GitError::EmptyBranchName);
    }
    if ref_name.contains(':') {
        return Err(GitError::Other(
            "explicit push ref must be a local branch name, not a refspec".to_string(),
        ));
    }

    let branch_name = ref_name.strip_prefix("refs/heads/").unwrap_or(ref_name);
    if branch_name.is_empty() {
        return Err(GitError::EmptyBranchName);
    }
    if branch_name.starts_with("refs/") || branch_name == "HEAD" {
        return Err(GitError::Other(
            "explicit push ref must name a local branch under refs/heads".to_string(),
        ));
    }

    find_branch_or(&service.repo, branch_name, BranchType::Local)?;
    Ok(branch_name.to_string())
}

#[derive(Clone, Copy)]
enum PushMode {
    Normal,
    SetUpstream,
    Force,
}

fn run_git_push(
    service: &GitService,
    target: PushTarget,
    mode: PushMode,
) -> Result<PushOutcome, GitError> {
    // "." is Git's special name for an upstream in the current repository.
    if target.remote_name != "." {
        ensure_remote_exists(service, &target.remote_name)?;
    }
    if !git2::Branch::name_is_valid(&target.remote_branch).unwrap_or(false) {
        return Err(GitError::Other(format!(
            "invalid remote branch name '{}'",
            target.remote_branch
        )));
    }
    let refspec = format!(
        "refs/heads/{}:refs/heads/{}",
        target.local_branch, target.remote_branch
    );
    let endpoint = if matches!(mode, PushMode::Force) {
        recovery_remote(service, &target, true)?
    } else {
        target.remote_name.clone()
    };
    let mut set_upstream = false;
    let mut args = vec!["push", "--porcelain"];
    match mode {
        PushMode::Normal => (),
        PushMode::Force => {
            args.push("--force");
            if !has_upstream_config(service, &target)? {
                if endpoint == target.remote_name {
                    args.push("--set-upstream");
                } else {
                    set_upstream = true;
                }
            }
        }
        PushMode::SetUpstream => args.push("--set-upstream"),
    }
    args.extend(["--", &endpoint, &refspec]);
    // Git translates even the rejection reason in --porcelain output.
    let output = run_git_command(
        &command_dir(&service.repo)?,
        &args,
        "push",
        Some(NETWORK_TIMEOUT),
        &[("LC_ALL", "C")],
    )?;
    if output.status.success() && set_upstream {
        save_named_upstream(service, &target)?;
    }
    push_result(
        service,
        &output,
        &target.local_branch,
        &target.remote_name,
        !matches!(mode, PushMode::Force),
    )
}

fn push_result(
    service: &GitService,
    output: &std::process::Output,
    branch: &str,
    remote: &str,
    offer_force: bool,
) -> Result<PushOutcome, GitError> {
    if output.status.success() {
        return Ok(PushOutcome::Pushed);
    }
    if offer_force {
        let source = format!("refs/heads/{branch}:refs/heads/");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut endpoint = None;
        for line in stdout.lines() {
            if let Some(url) = line.strip_prefix("To ") {
                endpoint = Some(url);
                continue;
            }
            let Some((refs, reason)) = line
                .strip_prefix("!\t")
                .and_then(|row| row.split_once('\t'))
            else {
                continue;
            };
            if matches!(
                reason,
                "[rejected] (non-fast-forward)" | "[rejected] (fetch first)"
            ) {
                if let Some(destination) = refs.strip_prefix(&source) {
                    let urls = remote_urls(service, remote, true)?;
                    let url = match urls.as_slice() {
                        [single] => single,
                        _ => urls
                            .iter()
                            .find(|url| Some(url.as_str()) == endpoint)
                            .ok_or_else(|| {
                                GitError::Other(
                                    "push rejected; Git did not identify a unique push destination"
                                        .into(),
                                )
                            })?,
                    };
                    return Ok(PushOutcome::BehindRemote(PushTarget {
                        rejected_url_id: Some(url_id(url)),
                        local_branch: branch.into(),
                        remote_name: remote.into(),
                        remote_branch: destination.into(),
                    }));
                }
            }
        }
    }
    Err(GitError::Other(format!(
        "push failed: {}",
        process_output_detail(output)
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::test_support::{
        add_remote, checkout_branch_for_setup, commit_all, create_branch, fetch_remote,
        init_bare_test_repo, init_test_repo, push_refspec, write_file,
    };
    use git2::{BranchType, Oid, Repository};

    fn ensure_main_checked_out(repo: &Repository) {
        if repo.find_branch("main", BranchType::Local).is_err() {
            create_branch(repo, "main");
        }
        checkout_branch_for_setup(repo, "main");
    }

    fn add_file_remote(repo: &Repository, name: &str, remote_path: &str) {
        add_remote(repo, name, &format!("file://{remote_path}"));
    }

    fn bare_branch_target(repo_path: &str, branch_name: &str) -> Oid {
        Repository::open_bare(repo_path)
            .expect("failed to open bare remote")
            .find_reference(&format!("refs/heads/{branch_name}"))
            .expect("remote branch should exist")
            .target()
            .expect("remote branch should point at an oid")
    }

    fn setup_tracked_main_with_remotes(
        prefix: &str,
    ) -> (
        crate::services::test_support::TempRepo,
        crate::services::test_support::TempRepo,
        crate::services::test_support::TempRepo,
        Oid,
        Oid,
    ) {
        let (temp_repo, repo) = init_test_repo(prefix);
        let (upstream_temp, _upstream_repo) = init_bare_test_repo(&format!("{prefix}_upstream"));
        let (fork_temp, _fork_repo) = init_bare_test_repo(&format!("{prefix}_fork"));

        ensure_main_checked_out(&repo);
        add_file_remote(&repo, "upstream", upstream_temp.path_str());
        add_file_remote(&repo, "fork", fork_temp.path_str());

        let base_oid = repo
            .head()
            .expect("repo should have head")
            .target()
            .expect("head should point at oid");
        push_refspec(&repo, "upstream", "refs/heads/main:refs/heads/main");
        push_refspec(&repo, "fork", "refs/heads/main:refs/heads/main");
        fetch_remote(&repo, "upstream");
        repo.find_branch("main", BranchType::Local)
            .expect("main branch should exist")
            .set_upstream(Some("upstream/main"))
            .expect("failed to set upstream");

        write_file(&temp_repo.path, "tracked.txt", "local ahead\n");
        let pushed_oid = commit_all(&repo, "local ahead");

        (temp_repo, upstream_temp, fork_temp, base_oid, pushed_oid)
    }

    #[test]
    fn push_default_selects_the_branch_and_refuses_unsafe_defaults() {
        let (temp, repo) = init_test_repo("push_default_destination");
        ensure_main_checked_out(&repo);
        let (remote, bare) = init_bare_test_repo("push_default_destination_remote");
        add_file_remote(&repo, "origin", remote.path_str());
        push_refspec(&repo, "origin", "refs/heads/main:refs/heads/main");
        fetch_remote(&repo, "origin");
        let base = bare_branch_target(remote.path_str(), "main");
        create_branch(&repo, "feature");
        checkout_branch_for_setup(&repo, "feature");
        repo.find_branch("feature", BranchType::Local)
            .unwrap()
            .set_upstream(Some("origin/main"))
            .unwrap();
        write_file(&temp.path, "tracked.txt", "feature change");
        let tip = commit_all(&repo, "feature only");
        let service = GitService::open(temp.path_str()).unwrap();
        for policy in ["simple", "nothing"] {
            repo.config()
                .unwrap()
                .set_str("push.default", policy)
                .unwrap();
            assert!(push_current_branch(&service).is_err());
            assert_eq!(bare_branch_target(remote.path_str(), "main"), base);
            assert!(bare.find_reference("refs/heads/feature").is_err());
        }
        repo.config()
            .unwrap()
            .set_str("push.default", "current")
            .unwrap();
        assert!(matches!(
            push_current_branch(&service).unwrap(),
            PushOutcome::Pushed
        ));
        assert_eq!(bare_branch_target(remote.path_str(), "feature"), tip);
        assert_eq!(bare_branch_target(remote.path_str(), "main"), base);
    }

    #[test]
    fn push_uses_configured_destination_only_for_current_branch() {
        let (temp, repo) = init_test_repo("push_configured_refspec");
        ensure_main_checked_out(&repo);
        let (remote, bare) = init_bare_test_repo("configured_refspec_remote");
        add_file_remote(&repo, "origin", remote.path_str());
        push_refspec(&repo, "origin", "refs/heads/main:refs/heads/main");
        let base = repo.head().unwrap().target().unwrap();
        create_branch(&repo, "other");
        repo.config()
            .unwrap()
            .set_str("remote.origin.push", "refs/heads/*:refs/heads/review/*")
            .unwrap();
        write_file(&temp.path, "tracked.txt", "ahead");
        let tip = commit_all(&repo, "next");
        #[cfg(unix)]
        crate::services::test_support::install_logging_hook(&repo, "pre-push", "ok", 0);
        let mut service = GitService::open(temp.path_str()).unwrap();
        assert!(matches!(
            service.push_current_branch().unwrap(),
            PushOutcome::Pushed
        ));
        assert_eq!(bare_branch_target(remote.path_str(), "review/main"), tip);
        assert_eq!(bare_branch_target(remote.path_str(), "main"), base);
        assert!(bare.find_reference("refs/heads/review/other").is_err());
        #[cfg(unix)]
        assert_eq!(
            crate::services::test_support::read_hook_log(&repo)
                .lines()
                .filter(|l| l.starts_with("pre-push "))
                .count(),
            1
        );
    }

    #[test]
    fn custom_upstream_survives_missing_tracking_ref_and_matching_push_configuration() {
        let (temp, repo) = init_test_repo("push_named_upstream");
        ensure_main_checked_out(&repo);
        let (remote, bare) = init_bare_test_repo("push_named_remote");
        add_file_remote(&repo, "fork", remote.path_str());
        let base = repo.head().unwrap().target().unwrap();
        create_branch(&repo, "other");
        push_refspec(&repo, "fork", "refs/heads/other:refs/heads/other");
        let target = PushTarget {
            rejected_url_id: None,
            local_branch: "main".into(),
            remote_name: "fork".into(),
            remote_branch: "review/topic".into(),
        };
        let service = GitService::open(temp.path_str()).unwrap();
        push_and_set_upstream(&service, &target).unwrap();
        repo.find_reference("refs/remotes/fork/review/topic")
            .unwrap()
            .delete()
            .unwrap();
        repo.config()
            .unwrap()
            .set_str("push.default", "matching")
            .unwrap();
        checkout_branch_for_setup(&repo, "other");
        write_file(&temp.path, "other.txt", "do not push\n");
        commit_all(&repo, "other");
        assert!(force_push_current_branch(&service, &target).is_err());
        checkout_branch_for_setup(&repo, "main");
        write_file(&temp.path, "tracked.txt", "new\n");
        let latest = commit_all(&repo, "new");
        assert!(matches!(
            push_current_branch(&service).unwrap(),
            PushOutcome::Pushed
        ));
        assert_eq!(
            bare_branch_target(remote.path_str(), "review/topic"),
            latest
        );
        assert_eq!(bare_branch_target(remote.path_str(), "other"), base);
        assert!(bare.find_reference("refs/heads/main").is_err());
        // The remote has a commit which the local branch no longer contains.
        repo.reset(
            &repo.find_object(base, None).unwrap(),
            git2::ResetType::Hard,
            None,
        )
        .unwrap();
        let PushOutcome::BehindRemote(rejected) = push_current_branch(&service).unwrap() else {
            panic!("expected a rejected push")
        };
        assert_eq!(
            rejected,
            PushTarget {
                rejected_url_id: Some(url_id(&remote_urls(&service, "fork", true).unwrap()[0])),
                ..target.clone()
            }
        );
        force_push_current_branch(&service, &target).unwrap();
        assert_eq!(bare_branch_target(remote.path_str(), "review/topic"), base);
        assert_eq!(bare_branch_target(remote.path_str(), "other"), base);
    }

    #[test]
    fn rejected_push_recovery_pulls_from_the_writer_and_checks_for_config_changes() {
        let (temp, repo) = init_test_repo("push_recovery_urls");
        crate::services::test_support::configure_test_signature(&repo);
        ensure_main_checked_out(&repo);
        let (reader, _) = init_bare_test_repo("recovery_reader");
        let (writer, _) = init_bare_test_repo("recovery_writer");
        add_file_remote(&repo, "origin", reader.path_str());
        push_refspec(&repo, "origin", "refs/heads/main:refs/heads/main");
        repo.remote_set_pushurl("origin", Some(writer.path_str()))
            .unwrap();
        create_branch(&repo, "publisher");
        checkout_branch_for_setup(&repo, "publisher");
        write_file(&temp.path, "writer", "writer only");
        let remote_tip = commit_all(&repo, "writer");
        let publish = super::super::process::spawn_git_command(
            temp.path_str(),
            &[
                "push",
                writer.path_str(),
                "refs/heads/publisher:refs/heads/main",
            ],
            "publish independent tip",
        )
        .unwrap();
        assert!(publish.status.success());
        assert_eq!(bare_branch_target(writer.path_str(), "main"), remote_tip);

        checkout_branch_for_setup(&repo, "main");
        write_file(&temp.path, "local", "local only");
        let before = commit_all(&repo, "local");
        let service = GitService::open(temp.path_str()).unwrap();
        let request = PushTarget {
            local_branch: "main".into(),
            remote_branch: "main".into(),
            remote_name: "origin".into(),
            rejected_url_id: None,
        };
        let PushOutcome::BehindRemote(target) = push_and_set_upstream(&service, &request).unwrap()
        else {
            panic!("expected rejection");
        };
        repo.remote_set_pushurl("origin", Some(reader.path_str()))
            .unwrap();
        assert!(pull_current_branch(&service, Some(&target)).is_err());
        assert_eq!(repo.head().unwrap().target(), Some(before));
        repo.remote_set_pushurl("origin", Some(writer.path_str()))
            .unwrap();
        pull_current_branch(&service, Some(&target)).unwrap();
        assert_eq!(
            repo.head()
                .unwrap()
                .peel_to_commit()
                .unwrap()
                .parent_id(1)
                .unwrap(),
            remote_tip
        );
        assert_eq!(
            repo.config()
                .unwrap()
                .get_string("branch.main.remote")
                .unwrap(),
            "origin"
        );
        assert!(matches!(
            push_current_branch(&service).unwrap(),
            PushOutcome::Pushed
        ));
    }

    #[test]
    fn pull_reports_its_own_conflict_and_rejects_an_already_unmerged_index() {
        let (temp, repo) = init_test_repo("pull_rejection_target");
        crate::services::test_support::configure_test_signature(&repo);
        ensure_main_checked_out(&repo);
        let (remote, _) = init_bare_test_repo("pull_rejection_remote");
        add_file_remote(&repo, "fork", remote.path_str());
        create_branch(&repo, "remote-side");
        checkout_branch_for_setup(&repo, "remote-side");
        write_file(&temp.path, "tracked.txt", "remote\n");
        commit_all(&repo, "remote");
        push_refspec(
            &repo,
            "fork",
            "refs/heads/remote-side:refs/heads/review/topic",
        );
        checkout_branch_for_setup(&repo, "main");
        write_file(&temp.path, "tracked.txt", "local\n");
        commit_all(&repo, "local");
        repo.config()
            .unwrap()
            .set_bool("pull.rebase", true)
            .unwrap();
        let service = GitService::open(temp.path_str()).unwrap();
        let target = PushTarget {
            rejected_url_id: None,
            local_branch: "main".into(),
            remote_name: "fork".into(),
            remote_branch: "review/topic".into(),
        };
        let PushOutcome::BehindRemote(rejected) = push_and_set_upstream(&service, &target).unwrap()
        else {
            panic!("expected a rejected push")
        };
        assert_eq!(
            rejected,
            PushTarget {
                rejected_url_id: Some(url_id(&remote_urls(&service, "fork", true).unwrap()[0])),
                ..target.clone()
            }
        );
        pull_current_branch(&service, Some(&target)).unwrap();
        assert_eq!(
            repo.config()
                .unwrap()
                .get_string("branch.main.merge")
                .unwrap(),
            "refs/heads/review/topic"
        );
        assert_eq!(service.repo.state(), git2::RepositoryState::Merge);
        assert!(index_has_conflicts(&service.repo));
        assert!(pull_current_branch(&service, Some(&target)).is_err());
    }

    #[test]
    fn push_ref_to_remote_pushes_local_branch_without_setting_upstream() {
        let (temp_repo, repo) = init_test_repo("push_explicit_branch");
        let (fork_temp, _fork_repo) = init_bare_test_repo("push_explicit_branch_fork");

        ensure_main_checked_out(&repo);
        add_file_remote(&repo, "fork", fork_temp.path_str());
        write_file(&temp_repo.path, "tracked.txt", "explicit push\n");
        let pushed_oid = commit_all(&repo, "explicit push");

        let service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        let outcome =
            push_ref_to_remote(&service, "fork", "main").expect("explicit push should succeed");

        assert!(matches!(outcome, PushOutcome::Pushed));
        assert_eq!(bare_branch_target(fork_temp.path_str(), "main"), pushed_oid);
        let repo = Repository::open(temp_repo.path_str()).expect("failed to reopen repo");
        let branch = repo
            .find_branch("main", BranchType::Local)
            .expect("main branch should exist");
        assert!(
            branch.upstream().is_err(),
            "explicit push must not set upstream"
        );
    }

    #[test]
    fn push_current_branch_honors_branch_push_remote() {
        let (temp_repo, upstream_temp, fork_temp, upstream_base_oid, pushed_oid) =
            setup_tracked_main_with_remotes("push_branch_push_remote");
        let repo = Repository::open(temp_repo.path_str()).expect("failed to reopen repo");
        repo.config()
            .expect("failed to open config")
            .set_str("branch.main.pushRemote", "fork")
            .expect("failed to set pushRemote");

        let service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        let outcome = push_current_branch(&service).expect("push should succeed");

        assert!(matches!(outcome, PushOutcome::Pushed));
        assert_eq!(bare_branch_target(fork_temp.path_str(), "main"), pushed_oid);
        assert_eq!(
            bare_branch_target(upstream_temp.path_str(), "main"),
            upstream_base_oid
        );
    }

    #[test]
    fn push_current_branch_honors_remote_push_default() {
        let (temp_repo, upstream_temp, fork_temp, upstream_base_oid, pushed_oid) =
            setup_tracked_main_with_remotes("push_remote_push_default");
        let repo = Repository::open(temp_repo.path_str()).expect("failed to reopen repo");
        repo.config()
            .expect("failed to open config")
            .set_str("remote.pushDefault", "fork")
            .expect("failed to set remote.pushDefault");

        let service = GitService::open(temp_repo.path_str()).expect("failed to open service");
        let outcome = push_current_branch(&service).expect("push should succeed");

        assert!(matches!(outcome, PushOutcome::Pushed));
        assert_eq!(bare_branch_target(fork_temp.path_str(), "main"), pushed_oid);
        assert_eq!(
            bare_branch_target(upstream_temp.path_str(), "main"),
            upstream_base_oid
        );
    }
}
