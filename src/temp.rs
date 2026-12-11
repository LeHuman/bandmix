use std::env;
use std::fs;
use std::path::PathBuf;

#[cfg(all(test, windows))]
static TRIAL_ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

#[cfg(all(test, windows))]
pub(crate) fn set_trial_root(root: PathBuf) {
    assert!(root.is_absolute());
    TRIAL_ROOT
        .set(root)
        .expect("one live trial profile per process");
}

pub(crate) fn trial_root() -> Option<&'static std::path::Path> {
    #[cfg(all(test, windows))]
    return TRIAL_ROOT.get().map(PathBuf::as_path);
    #[cfg(not(all(test, windows)))]
    None
}

/// Provides a centralized way to manage temporary directories for the application.
/// This ensures consistent naming and automatic directory creation.
pub fn get_temp_dir(relative_path: &str) -> PathBuf {
    let root = trial_root()
        .map(|path| path.join("temp"))
        .unwrap_or_else(env::temp_dir);
    let path = root.join(relative_path);

    // Ensure the directory exists. We ignore errors here to avoid panicking
    // during simple path resolution, but we log them if they occur.
    if let Err(e) = fs::create_dir_all(&path) {
        tracing::warn!("Failed to create temporary directory {:?}: {}", path, e);
    }

    path
}

/// Common temporary directory paths used across the application.
pub mod paths {
    pub const FRAMES: &str = "bandmix_frames";
    pub const LOGS: &str = "bandmix_logs";
}
