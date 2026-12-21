use super::{
    CheckoutIdentity, CliFailure, LoadedConfig, Path, ResolvedPrContext, ShipCommandArgs, Value,
    Write, acquire_for_protected_stdio, fields, git_required, origin_branch_exists,
    origin_branch_sha, read_pr_context, should_auto_create_base, write_json_envelope,
};
use crate::pr::{PrSizeStatus, SizeComparison};

pub(super) struct SizePreflight {
    context: Option<ResolvedPrContext>,
    comparison: SizeComparison,
    prospective: bool,
}

impl SizePreflight {
    pub(super) fn prospective_start(&self) -> Option<&str> {
        self.prospective
            .then_some(self.comparison.base_sha.as_str())
    }

    pub(super) fn base<'a>(&'a self, args: &'a ShipCommandArgs) -> &'a str {
        self.context
            .as_ref()
            .map_or(&args.base, |info| &info.base_branch)
    }

    pub(super) fn verify(
        &self,
        config: &LoadedConfig,
        args: &ShipCommandArgs,
        cwd: &Path,
        checkout: CheckoutIdentity<'_>,
    ) -> Result<Option<ResolvedPrContext>, CliFailure> {
        let current = read_pr_context(config, args, cwd, checkout)?;
        if current != self.context
            || git_required(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])? != checkout.branch
        {
            return Err(CliFailure::new(
                2,
                "unverified-size: PR identity changed during preparation",
            ));
        }
        if origin_branch_sha(cwd, self.base(args)).ok().as_deref()
            != Some(&self.comparison.base_sha)
        {
            return Err(CliFailure::new(
                2,
                "unverified-size: remote base differs from the measured commit",
            ));
        }
        self.comparison
            .verify(cwd)
            .map_err(|error| CliFailure::new(2, error.to_string()))?;
        Ok(current)
    }
}

pub(super) fn check<W: Write>(
    args: &ShipCommandArgs,
    config: &LoadedConfig,
    cwd: &Path,
    checkout: CheckoutIdentity<'_>,
    json_mode: bool,
    stdout: &mut W,
) -> Result<SizePreflight, CliFailure> {
    let context = read_pr_context(config, args, cwd, checkout)?;
    let base = context
        .as_ref()
        .map_or(args.base.as_str(), |info| info.base_branch.as_str());
    // Base creation starts at origin/main. Only an authoritative absence allows
    // that prospective comparison; a failed lookup must not skip the size gate.
    let measurement_base = if context.is_none()
        && should_auto_create_base(base, args.auto_create_base)
        && origin_branch_exists(cwd, base) == Some(false)
    {
        "main"
    } else {
        base
    };
    crate::pr::refresh_base(cwd, measurement_base)
        .map_err(|error| CliFailure::new(2, error.to_string()))?;
    let mut comparison = SizeComparison::capture(cwd, measurement_base, checkout.head)
        .map_err(|error| CliFailure::new(2, error.to_string()))?;
    base.clone_into(&mut comparison.intended_base);
    let prospective = measurement_base != base;
    let result = crate::pr::pre_gate_size_check_at(config, cwd, &comparison)
        .map_err(|error| CliFailure::new(2, format!("unverified-size: {error}")))?;
    comparison
        .verify(cwd)
        .map_err(|error| CliFailure::new(2, error.to_string()))?;
    if git_required(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])? != checkout.branch {
        return Err(CliFailure::new(
            2,
            "unverified-size: checkout branch changed during size verification",
        ));
    }
    let (count, detail, limits) = match result {
        PrSizeStatus::Pass { .. } => {
            return Ok(SizePreflight {
                context,
                comparison,
                prospective,
            });
        }
        PrSizeStatus::NeedsSplit {
            count,
            refusal_threshold,
        } => (
            count,
            format!(
                "PR has {count} counted changed lines, above the configured refusal threshold of {refusal_threshold}"
            ),
            fields([("refusal_threshold", Value::from(refusal_threshold as u64))]),
        ),
        PrSizeStatus::TooManyFiles {
            count,
            files,
            file_limit,
        } => (
            count,
            format!("PR changes {files} files, above the reviewer's limit of {file_limit}"),
            fields([
                ("changed_files", Value::from(files as u64)),
                ("file_limit", Value::from(file_limit as u64)),
            ]),
        ),
    };
    if json_mode {
        let _lease =
            acquire_for_protected_stdio().map_err(|error| CliFailure::new(1, error.to_string()))?;
        let mut output = fields([
            ("status", Value::from("needs-split")),
            ("changed_lines", Value::from(count as u64)),
        ]);
        output.extend(limits);
        write_json_envelope(stdout, "ship", output)
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
        stdout
            .flush()
            .map_err(|error| CliFailure::new(1, error.to_string()))?;
    }
    Err(CliFailure::new(
        2,
        format!("needs-split: {detail}. Split it before running gates or claiming work."),
    ))
}
