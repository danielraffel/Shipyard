use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::{
    PrError, PrSizePolicy, excluded_size_path_with_policy, generated_paths::Declarations,
    numstat_count, size_rule,
};

#[cfg(test)]
mod tests;

/// Count substantive changed lines for a branch against its base.
pub fn changed_line_count(cwd: &Path, base: &str) -> Result<usize, PrError> {
    changed_line_count_with_policy(cwd, base, &PrSizePolicy::default())
}

/// Count changed lines using a supplied policy.
pub fn changed_line_count_with_policy(
    cwd: &Path,
    base: &str,
    policy: &PrSizePolicy,
) -> Result<usize, PrError> {
    measure(cwd, base, policy, &Declarations::default()).map(|count| count.lines)
}

/// One immutable comparison shared by policy, inventory and generated proofs.
pub(crate) struct Comparison {
    pub(crate) base: String,
    pub(crate) intended_base: String,
    pub(crate) base_sha: String,
    pub(crate) head: String,
    pub(crate) merge_base: String,
}

impl Comparison {
    pub(crate) fn capture(cwd: &Path, base: &str, head: &str) -> Result<Self, PrError> {
        let base_sha = resolve_commit(cwd, &format!("refs/remotes/origin/{base}"))?;
        let head = resolve_commit(cwd, head)?;
        let merge_base = git_value(cwd, &["merge-base", &base_sha, &head])?;
        Ok(Self {
            base: base.to_owned(),
            intended_base: base.to_owned(),
            base_sha,
            head,
            merge_base,
        })
    }

    pub(crate) fn diff(&self) -> String {
        format!("{}..{}", self.merge_base, self.head)
    }

    pub(crate) fn verify(&self, cwd: &Path) -> Result<(), PrError> {
        if resolve_commit(cwd, "HEAD")? != self.head
            || resolve_commit(cwd, &format!("refs/remotes/origin/{}", self.base))? != self.base_sha
        {
            return Err(PrError::new(
                "unverified-size: head or base changed during size verification",
            ));
        }
        Ok(())
    }
}

fn git_value(cwd: &Path, args: &[&str]) -> Result<String, PrError> {
    let output = crate::supervised::git_supervised()
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|error| PrError::new(format!("unverified-size: {error}")))?;
    if !output.status.success() {
        return Err(PrError::new(format!(
            "unverified-size: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

pub(super) fn resolve_commit(cwd: &Path, rev: &str) -> Result<String, PrError> {
    git_value(
        cwd,
        &["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
    )
}

#[derive(Default)]
pub(super) struct SizeCount {
    pub(super) lines: usize,
    generated_lines: usize,
    generated_paths: usize,
    counted_generated_exclusions: Vec<String>,
    proof_checks: BTreeSet<String>,
    generated_diagnostic: Option<String>,
    /// Refused or skipped declarations; the others still apply.
    generated_notes: Vec<String>,
}

impl SizeCount {
    fn generated_summary(&self) -> Option<String> {
        (self.generated_paths > 0).then(|| {
            let proofs = self
                .proof_checks
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "Excluded {} lines in {} base-declared generated paths (proof: {proofs})",
                self.generated_lines, self.generated_paths
            )
        })
    }

    pub(super) fn report(&self) {
        if let Some(reason) = &self.generated_diagnostic {
            eprintln!("warning: [review] generated_paths disabled: {reason}");
        }
        for note in &self.generated_notes {
            eprintln!("note: [review] generated_paths: {note}");
        }
        if let Some(summary) = self.generated_summary() {
            eprintln!("{summary}");
        }
        for path in &self.counted_generated_exclusions {
            eprintln!(
                "Counted {} (generated directory exclusion)",
                path.escape_debug()
            );
        }
    }
}

pub(super) fn measure(
    cwd: &Path,
    base: &str,
    policy: &PrSizePolicy,
    declarations: &Declarations,
) -> Result<SizeCount, PrError> {
    let comparison = Comparison::capture(cwd, base, "HEAD")?;
    let count = measure_at(cwd, &comparison, policy, declarations)?;
    comparison.verify(cwd)?;
    Ok(count)
}

pub(super) fn measure_at(
    cwd: &Path,
    comparison: &Comparison,
    policy: &PrSizePolicy,
    declarations: &Declarations,
) -> Result<SizeCount, PrError> {
    let spec = comparison.diff();
    let output = crate::supervised::git_supervised()
        .args(["diff", "--numstat", "--no-renames", "-z", &spec, "--"])
        .current_dir(cwd)
        .output()
        .map_err(|error| PrError::new(format!("git diff --numstat failed: {error}")))?;
    if !output.status.success() {
        return Err(PrError::new(format!(
            "git diff --numstat failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let mut count = SizeCount {
        generated_notes: declarations.refused.clone(),
        ..SizeCount::default()
    };
    let generated = match declarations.eligible(cwd, comparison, &spec) {
        Ok((paths, notes)) => {
            count.generated_notes.extend(notes);
            paths
        }
        Err(reason) => {
            count.generated_diagnostic = Some(reason);
            BTreeMap::new()
        }
    };
    let records = output.stdout.split_inclusive(|byte| *byte == 0);
    for record in records {
        let record = record
            .strip_suffix(&[0])
            .ok_or_else(|| PrError::new("git diff --numstat did not terminate its record"))?;
        let mut fields = record.splitn(3, |byte| *byte == b'\t');
        let malformed = || PrError::new("unreadable git diff --numstat record");
        let added = fields.next().ok_or_else(malformed)?;
        let deleted = fields.next().ok_or_else(malformed)?;
        let path = fields.next().ok_or_else(malformed)?;
        let path = String::from_utf8_lossy(path);
        if excluded_size_path_with_policy(
            cwd,
            &comparison.base_sha,
            &comparison.head,
            &path,
            policy,
        ) {
            continue;
        }
        let added = numstat_count(&String::from_utf8_lossy(added), &path)?;
        let deleted = numstat_count(&String::from_utf8_lossy(deleted), &path)?;
        let lines = added.saturating_add(deleted);
        if let Some(proof) = generated.get(path.as_ref()) {
            count.generated_lines = count.generated_lines.saturating_add(lines);
            count.generated_paths += 1;
            count.proof_checks.insert(proof.escape_debug().to_string());
        } else {
            count.lines = count.lines.saturating_add(lines);
            if declarations.excludes(&path) {
                count.counted_generated_exclusions.push(path.into_owned());
            }
        }
    }
    Ok(count)
}

pub(super) fn size_guidance(count: &SizeCount, policy: &PrSizePolicy) -> String {
    let generated = count
        .generated_summary()
        .map_or_else(String::new, |summary| format!("\n\n{summary}."));
    format!(
        "\n\n## PR size\n\nCounted changed lines **{}**.{generated}\n\n{}",
        count.lines,
        size_rule(policy)
    )
}
