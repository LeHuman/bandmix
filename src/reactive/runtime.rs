use anyhow::{anyhow, bail, Context, Result};
use ort::environment::{Environment, GlobalThreadPoolOptions};
use ort::session::{builder::SessionBuilder, Session};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const RUNTIME_OVERRIDE: &str = "BANDMIX_ONNX_RUNTIME";

struct RuntimeState {
    path: PathBuf,
    environment: Environment,
}

static RUNTIME: OnceLock<Mutex<Option<RuntimeState>>> = OnceLock::new();

/// Returns whether the app can use an already-present external ONNX Runtime.
/// Only the explicit absolute override and the executable's absolute sibling
/// are considered; the current directory and PATH are never searched.
pub(super) fn has_external_runtime() -> bool {
    external_runtime_candidates(
        std::env::var_os(RUNTIME_OVERRIDE).as_deref(),
        &current_exe(),
    )
    .next()
    .is_some()
}

pub(super) fn is_external_runtime(runtime_path: &Path) -> bool {
    external_runtime_candidates(
        std::env::var_os(RUNTIME_OVERRIDE).as_deref(),
        &current_exe(),
    )
    .any(|candidate| candidate == runtime_path)
}

pub(super) fn load_runtime(managed_runtime: Option<&Path>) -> Result<(Environment, PathBuf)> {
    let state = RUNTIME.get_or_init(|| Mutex::new(None));
    let mut state = state
        .lock()
        .map_err(|_| anyhow!("ONNX Runtime initialization lock was poisoned"))?;

    if let Some(runtime) = state.as_ref() {
        if let Some(managed) = managed_runtime {
            if managed != runtime.path {
                tracing::debug!(
                    active = %runtime.path.display(),
                    requested = %managed.display(),
                    "ONNX Runtime is already loaded and cannot be replaced"
                );
            }
        }
        return Ok((runtime.environment.clone(), runtime.path.clone()));
    }

    let candidates = runtime_candidates(managed_runtime)?;
    if candidates.is_empty() {
        bail!("no trusted ONNX Runtime library was found");
    }

    let mut failures = Vec::new();
    for path in candidates {
        match initialize_runtime(&path) {
            Ok(environment) => {
                *state = Some(RuntimeState {
                    path: path.clone(),
                    environment: environment.clone(),
                });
                return Ok((environment, path));
            }
            Err(error) => failures.push(format!("{}: {error:#}", path.display())),
        }
    }

    bail!(
        "could not load an ONNX Runtime library: {}",
        failures.join("; ")
    )
}

pub(super) fn common_session_builder(environment: &Environment) -> Result<SessionBuilder> {
    let builder = Session::builder(environment)
        .map_err(|error| anyhow!("{error}"))?
        .with_intra_threads(1)
        .map_err(|error| anyhow!("{error}"))?
        .with_inter_threads(1)
        .map_err(|error| anyhow!("{error}"))?
        .with_intra_op_spinning(false)
        .map_err(|error| anyhow!("{error}"))?
        .with_inter_op_spinning(false)
        .map_err(|error| anyhow!("{error}"))?;
    Ok(builder)
}

fn initialize_runtime(path: &Path) -> Result<Environment> {
    if !path.is_absolute() {
        bail!("ONNX Runtime path must be absolute: {}", path.display());
    }
    if !path.is_file() {
        bail!("ONNX Runtime library does not exist: {}", path.display());
    }

    let mut builder = ort::init_from(path)
        .with_context(|| format!("failed to load ONNX Runtime from {}", path.display()))?;
    let threads = GlobalThreadPoolOptions::default()
        .with_intra_threads(1)?
        .with_inter_threads(1)?
        .with_spin_control(false)?;
    builder = builder
        .with_telemetry(false)
        .with_global_thread_pool(threads);
    builder.build().context("failed to initialize ONNX Runtime")
}

fn runtime_candidates(managed_runtime: Option<&Path>) -> Result<Vec<PathBuf>> {
    if let Some(path) = managed_runtime {
        if !path.is_absolute() {
            bail!(
                "managed ONNX Runtime path must be absolute: {}",
                path.display()
            );
        }
        if !path.is_file() {
            bail!(
                "managed ONNX Runtime library does not exist: {}",
                path.display()
            );
        }
        // A managed runtime has already been verified by its lifecycle owner.
        // Prefer it over any external runtime so ORT is not initialized from a
        // different DLL/SO first.
        return Ok(vec![path.to_path_buf()]);
    }

    let executable = current_exe();
    Ok(
        external_runtime_candidates(std::env::var_os(RUNTIME_OVERRIDE).as_deref(), &executable)
            .collect(),
    )
}

fn external_runtime_candidates<'a>(
    override_path: Option<&'a std::ffi::OsStr>,
    executable: &Path,
) -> impl Iterator<Item = PathBuf> + 'a {
    let mut candidates = Vec::with_capacity(2);
    if let Some(path) = override_path.map(PathBuf::from) {
        if path.is_absolute() && path.is_file() {
            candidates.push(path);
        }
    }

    if let Some(directory) = executable.parent().filter(|_| executable.is_absolute()) {
        let sibling = directory.join(runtime_filename());
        if sibling.is_file() && !candidates.contains(&sibling) {
            candidates.push(sibling);
        }
    }
    candidates.into_iter()
}

fn current_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_default()
}

#[cfg(target_os = "windows")]
fn runtime_filename() -> &'static str {
    "onnxruntime.dll"
}

#[cfg(target_os = "linux")]
fn runtime_filename() -> &'static str {
    "libonnxruntime.so"
}

#[cfg(target_os = "macos")]
fn runtime_filename() -> &'static str {
    "libonnxruntime.dylib"
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
fn runtime_filename() -> &'static str {
    "onnxruntime"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn managed_runtime_requires_an_existing_absolute_path_and_takes_precedence() {
        let directory = tempfile::tempdir().unwrap();
        let managed = directory.path().join(runtime_filename());
        std::fs::write(&managed, b"pinned managed runtime placeholder").unwrap();
        assert_eq!(
            runtime_candidates(Some(&managed)).unwrap(),
            std::slice::from_ref(&managed)
        );
        assert!(runtime_candidates(Some(Path::new("relative-runtime"))).is_err());
        assert!(runtime_candidates(Some(&directory.path().join("missing"))).is_err());
    }

    #[test]
    fn external_runtime_discovery_uses_only_absolute_explicit_or_executable_sibling_paths() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("bandmix");
        let sibling = directory.path().join(runtime_filename());
        std::fs::write(&executable, b"executable placeholder").unwrap();
        std::fs::write(&sibling, b"runtime placeholder").unwrap();

        let explicit = directory.path().join("explicit-runtime");
        std::fs::write(&explicit, b"runtime placeholder").unwrap();
        let found = external_runtime_candidates(Some(explicit.as_os_str()), &executable)
            .collect::<Vec<_>>();
        assert_eq!(found, [explicit, sibling.clone()]);
        assert_eq!(
            external_runtime_candidates(Some(OsStr::new("relative-runtime")), &executable)
                .collect::<Vec<_>>(),
            [sibling]
        );
        assert!(
            external_runtime_candidates(None, Path::new("relative/bandmix"))
                .next()
                .is_none()
        );
    }
}
