//! Read fetch rules without parsing unrelated push rules. Native Git supports
//! negative source patterns even when the linked version of libgit2 does not.
use super::{
    helpers::{command_dir, process_output_detail},
    process::spawn_git_command,
    GitService,
};
use crate::services::GitError;

pub(super) struct FetchSpecs(Vec<String>);

impl FetchSpecs {
    pub fn load(service: &GitService, remote: &str) -> Result<Self, GitError> {
        let out = spawn_git_command(
            &command_dir(&service.repo)?,
            &[
                "config",
                "--null",
                "--get-all",
                &format!("remote.{remote}.fetch"),
            ],
            "read fetch rules",
        )?;
        if out.status.code() == Some(1) {
            return Ok(Self(Vec::new()));
        }
        if !out.status.success() {
            return Err(GitError::Other(process_output_detail(&out)));
        }
        let rules = std::str::from_utf8(&out.stdout)
            .map_err(|_| GitError::Other("fetch rule is not UTF-8".into()))?;
        Ok(Self(
            rules.split_terminator('\0').map(str::to_owned).collect(),
        ))
    }

    pub fn excludes(&self, source: &str) -> bool {
        self.0
            .iter()
            .filter_map(|s| s.strip_prefix('^'))
            .any(|pattern| capture(pattern, source).is_some())
    }

    /// The original config string, the remote source, and the local destination.
    pub fn mappings(&self) -> impl Iterator<Item = (&str, &str, &str)> {
        self.0.iter().filter(|s| !s.starts_with('^')).map(|raw| {
            let rule = raw.strip_prefix('+').unwrap_or(raw);
            let (src, dst) = rule.split_once(':').unwrap_or((rule, ""));
            (raw.as_str(), src, dst)
        })
    }

    pub fn tracking_refs<'a>(&'a self, source: &'a str) -> impl Iterator<Item = String> + 'a {
        self.mappings().filter_map(move |(_, src, dst)| {
            if !dst.starts_with("refs/remotes/") || self.excludes(source) {
                return None;
            }
            capture(src, source).map(|part| dst.replace('*', part))
        })
    }

    pub fn sources<'a>(&'a self, tracking: &'a str) -> impl Iterator<Item = String> + 'a {
        self.mappings().filter_map(move |(_, src, dst)| {
            let source = src.replace('*', capture(dst, tracking)?);
            (source.starts_with("refs/heads/") && !self.excludes(&source)).then_some(source)
        })
    }
}

/// A Git refspec has either an exact name or a single '*' on each side.
fn capture<'a>(pattern: &str, name: &'a str) -> Option<&'a str> {
    match pattern.split_once('*') {
        Some((prefix, suffix)) => name.strip_prefix(prefix)?.strip_suffix(suffix),
        None => (name == pattern).then_some(""),
    }
}
