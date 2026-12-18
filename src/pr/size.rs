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
    let spec = format!("origin/{base}...HEAD");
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
    let generated = match declarations.eligible(cwd, base, &spec) {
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
        if excluded_size_path_with_policy(cwd, &format!("origin/{base}"), &path, policy) {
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
