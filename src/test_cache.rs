use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::changed_surface::executable_reuse::{isolated_python, plain_relative_path};
use crate::dependency::sha256_hex;

pub(crate) mod backtest;
pub(crate) mod inputs;
pub(crate) mod store;
pub(crate) mod trust;

pub(crate) const CONFIG_PATH: &str = ".shipyard/test.toml";
const CONFIG_SCHEMA: &str = "shipyard-test-config/v1";
const KEY_SCHEMA: &str = "shipyard-test-key/v1";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TestConfig {
    schema: String,
    pub units: Vec<TestUnit>,
    #[serde(default)]
    pub derivation_paths: Vec<String>,
    #[serde(default)]
    pub platform_probe: Vec<String>,
    /// Rollout state per unit class. A class that is not declared is `shadow`.
    #[serde(default)]
    pub classes: BTreeMap<String, ClassConfig>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    /// Report what a plan would skip; skip nothing.
    #[default]
    Shadow,
    /// Skipping is requested. This build still withholds it.
    Enforce,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClassConfig {
    pub mode: Mode,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TestUnit {
    pub id: String,
    runner: RunnerKind,
    #[serde(default)]
    inputs: Vec<String>,
    #[serde(default)]
    build_inputs: Vec<String>,
    #[serde(default)]
    executables: Vec<String>,
    #[serde(default)]
    spawns: Vec<String>,
    #[serde(default)]
    environment: Vec<String>,
    #[serde(default)]
    platform: BTreeMap<String, String>,
    pub cacheable: bool,
    pub cacheable_reason: Option<String>,
    /// The rollout class this unit belongs to (`classes.<name>`).
    pub class: Option<String>,
    /// Never skipped whatever a store holds (timing, performance, GPU, network).
    #[serde(default)]
    pub never_skip: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum RunnerKind {
    Ctest,
    Command,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    schema: String,
    units: Vec<Invocation>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Invocation {
    id: String,
    argv: Vec<String>,
    working_directory: String,
    timeout_seconds: Option<u64>,
    #[serde(default)]
    fixtures: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    #[serde(rename = "scheduling")]
    _scheduling: Option<Value>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CommandKey {
    unit_id: String,
    runner: RunnerKind,
    argv: Vec<String>,
    environment: BTreeMap<String, Option<String>>,
    working_directory: String,
    timeout_seconds: Option<u64>,
    fixtures: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct InputRoot {
    digest: String,
    files: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlatformKey {
    os: String,
    os_build: String,
    arch: String,
    toolchain: String,
    runner_image_digest: Option<String>,
    device: Option<String>,
    simulator: Option<String>,
    gpu: Option<String>,
    properties: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ActionKey {
    key_schema: String,
    command: CommandKey,
    input_root: InputRoot,
    platform: PlatformKey,
}

#[derive(Debug, Serialize)]
pub(crate) struct Difference {
    component: String,
    before: Option<Value>,
    after: Option<Value>,
}

impl ActionKey {
    pub(crate) fn digest(&self) -> String {
        crate::content_digest::json(self)
            .expect("serialize action key")
            .1
    }

    pub(crate) fn differences(&self, before: &Self) -> Vec<Difference> {
        let mut old = serde_json::to_value(before).expect("serialize previous key");
        let mut new = serde_json::to_value(self).expect("serialize current key");
        if before.input_root.files != self.input_root.files {
            for value in [&mut old, &mut new] {
                value["input_root"] = value["input_root"]["files"].take();
            }
        }
        let mut differences = Vec::new();
        diff("", Some(&old), Some(&new), &mut differences);
        differences
    }
}

fn diff(prefix: &str, before: Option<&Value>, after: Option<&Value>, out: &mut Vec<Difference>) {
    if before == after {
        return;
    }
    if let (Some(Value::Object(old)), Some(Value::Object(new))) = (before, after) {
        for field in old.keys().chain(new.keys()).collect::<BTreeSet<_>>() {
            let name = match prefix {
                "" => field.clone(),
                "input_root" if field.contains('/') => format!("{prefix}: {field}"),
                _ => format!("{prefix}.{field}"),
            };
            diff(&name, old.get(field), new.get(field), out);
        }
    } else {
        out.push(Difference {
            component: prefix.to_owned(),
            before: before.cloned(),
            after: after.cloned(),
        });
    }
}

impl TestConfig {
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, String> {
        let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
        let config: Self =
            toml::from_str(text).map_err(|error| format!("invalid test.toml: {error}"))?;
        validate_units(
            &config.schema,
            config.units.iter().map(|unit| unit.id.as_str()),
        )?;
        for unit in &config.units {
            if !unit.cacheable
                && unit
                    .cacheable_reason
                    .as_deref()
                    .is_none_or(|reason| reason.trim().is_empty())
            {
                return Err(format!("unit {:?} needs cacheable_reason", unit.id));
            }
            if unit
                .class
                .as_ref()
                .is_some_and(|class| !config.classes.contains_key(class))
            {
                return Err(format!("unit {:?} names an undeclared class", unit.id));
            }
            if unit
                .environment
                .iter()
                .any(|name| name.is_empty() || name.contains(['=', '\0']))
            {
                return Err(format!(
                    "unit {:?} has an invalid environment name",
                    unit.id
                ));
            }
        }
        let mut paths = BTreeSet::new();
        for path in &config.derivation_paths {
            if !plain_relative_path(path) || !paths.insert(path.as_str()) || path == CONFIG_PATH {
                return Err(format!("invalid derivation_paths entry {path:?}"));
            }
        }
        if (config.units.iter().any(|unit| unit.cacheable) || !config.platform_probe.is_empty())
            && (!isolated_python(&config.platform_probe)
                || !config
                    .platform_probe
                    .get(2)
                    .is_some_and(|path| paths.contains(path.as_str())))
        {
            return Err(
                "platform_probe must run Python with -I and a script in derivation_paths".into(),
            );
        }
        Ok(config)
    }
}

impl Manifest {
    pub(crate) fn invocation(bytes: &[u8], id: &str) -> Result<Invocation, String> {
        let manifest: Self = serde_json::from_slice(bytes)
            .map_err(|error| format!("invalid unit manifest: {error}"))?;
        validate_units(
            &manifest.schema,
            manifest.units.iter().map(|unit| unit.id.as_str()),
        )?;
        manifest
            .units
            .into_iter()
            .find(|unit| unit.id == id)
            .ok_or_else(|| format!("unit {id:?} is missing from the manifest"))
    }
}

fn validate_units<'a>(schema: &str, ids: impl Iterator<Item = &'a str>) -> Result<(), String> {
    if schema != CONFIG_SCHEMA {
        return Err(format!("unsupported test declaration schema {schema:?}"));
    }
    let mut seen = BTreeSet::new();
    for id in ids {
        if id.trim().is_empty() || !seen.insert(id) {
            return Err(format!("empty or duplicate unit id {id:?}"));
        }
    }
    Ok(())
}

impl PlatformKey {
    pub(crate) fn from_probe(bytes: &[u8], unit: &TestUnit) -> Result<Self, String> {
        let platform: Self = serde_json::from_slice(bytes)
            .map_err(|error| format!("invalid platform probe output: {error}"))?;
        if [
            &platform.os,
            &platform.os_build,
            &platform.arch,
            &platform.toolchain,
        ]
        .into_iter()
        .any(|value| value.trim().is_empty())
            || platform.runner_image_digest.as_ref().is_some_and(|digest| {
                digest.len() != 64
                    || !digest
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            })
        {
            return Err("invalid platform probe identity".into());
        }
        let value = serde_json::to_value(&platform).expect("serialize platform");
        for (field, expected) in &unit.platform {
            let actual = if let Some(property) = field.strip_prefix("properties.") {
                platform.properties.get(property).map(String::as_str)
            } else {
                value.get(field).and_then(Value::as_str)
            };
            if actual != Some(expected) {
                return Err(format!("platform requirement {field:?} was not met"));
            }
        }
        Ok(platform)
    }
}

pub(crate) fn key_for_unit(
    root: &Path,
    build: &Path,
    unit: &TestUnit,
    invocation: Invocation,
    platform: PlatformKey,
    tracked: &[&str],
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<ActionKey, String> {
    let command = invocation.command_key(root, build, unit, env)?;
    let files = inputs::capture(root, build, unit, tracked)?;
    let digest = crate::content_digest::json(&files)
        .expect("serialize input root")
        .1;
    Ok(ActionKey {
        key_schema: KEY_SCHEMA.to_owned(),
        command,
        input_root: InputRoot { digest, files },
        platform,
    })
}

impl Invocation {
    fn command_key(
        self,
        root: &Path,
        build: &Path,
        unit: &TestUnit,
        env: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> Result<CommandKey, String> {
        if self.argv.first().is_none_or(String::is_empty) {
            return Err("unit argv needs a program".into());
        }
        let argv = self
            .argv
            .iter()
            .map(|arg| normalize_arg(arg, root, build))
            .collect::<Result<_, _>>()?;
        let directory = Path::new(&self.working_directory);
        let directory = root
            .join(directory)
            .canonicalize()
            .map_err(|error| format!("working directory: {error}"))?;
        let working_directory = if !directory.is_dir() {
            return Err("working directory is not a directory".into());
        } else if let Ok(relative) = directory.strip_prefix(build) {
            logical_directory("build", relative)?
        } else if let Ok(relative) = directory.strip_prefix(root) {
            logical_directory("source", relative)?
        } else {
            return Err("working directory is outside the source and build roots".into());
        };
        let environment = unit
            .environment
            .iter()
            .map(|name| {
                let digest = env(name)
                    .map(|value| {
                        value
                            .into_string()
                            .map(|value| sha256_hex(value.as_bytes()))
                            .map_err(|_| format!("environment {name:?} is not UTF-8"))
                    })
                    .transpose()?;
                Ok((name.clone(), digest))
            })
            .collect::<Result<_, String>>()?;
        Ok(CommandKey {
            unit_id: self.id,
            runner: unit.runner,
            argv,
            environment,
            working_directory,
            timeout_seconds: self.timeout_seconds,
            fixtures: self.fixtures,
        })
    }
}

fn logical_directory(root: &str, relative: &Path) -> Result<String, String> {
    let relative = relative.to_str().ok_or("working directory is not UTF-8")?;
    Ok(format!("{root}/{}", relative.replace('\\', "/")))
}

fn normalize_arg(arg: &str, root: &Path, build: &Path) -> Result<String, String> {
    if arg.contains("${SOURCE}") || arg.contains("${BUILD}") {
        return Err("argv contains a reserved root marker".into());
    }
    let (prefix, value) = arg
        .split_once('=')
        .filter(|(flag, _)| flag.starts_with('-'))
        .map_or(("", arg), |(flag, value)| (&arg[..=flag.len()], value));
    for (path, marker) in [(build, "${BUILD}"), (root, "${SOURCE}")] {
        let path = path.to_str().ok_or("checkout or build root is not UTF-8")?;
        if let Some(tail) = value.strip_prefix(path)
            && (tail.is_empty() || tail.starts_with(['/', '\\']))
        {
            return Ok(format!("{prefix}{marker}{tail}"));
        }
    }
    Ok(arg.to_owned())
}

#[cfg(test)]
mod tests;
