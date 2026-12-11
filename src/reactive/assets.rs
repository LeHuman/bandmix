use anyhow::{bail, ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MODEL_NAME: &str = "basic-pitch-v0.4.0.onnx";
const MODEL: Asset = Asset {
    url: "https://raw.githubusercontent.com/spotify/basic-pitch/v0.4.0/basic_pitch/saved_models/icassp_2022/nmp.onnx",
    size: 230_444,
    sha256: "2c3c1d144bfa61ad236e92e169c13535c880469a12a047d4e73451f2c059a0ec",
};

struct Asset {
    url: &'static str,
    size: usize,
    sha256: &'static str,
}

struct Runtime {
    archive: Asset,
    member: &'static str,
    filename: &'static str,
    size: usize,
    sha256: &'static str,
}

const RUNTIME: Option<Runtime> = if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
    Some(Runtime {
        archive: Asset {
            url: "https://files.pythonhosted.org/packages/37/de/6cab7e39917cc87728d2f00abe97c81fe86b29f9e1f758627864c28f0c21/onnxruntime-1.31.0-cp311-cp311-win_amd64.whl",
            size: 14_885_750,
            sha256: "317608967b03807ed4661113b08293fac02a1db6496a6863a07d9f19232936ad",
        },
        member: "onnxruntime/capi/onnxruntime.dll",
        filename: "onnxruntime.dll",
        size: 19_288_888,
        sha256: "7f6af4d294cf33d84dd66211d2d7a385e45108ac34716f1717dfbbd40e932952",
    })
} else if cfg!(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_env = "gnu"
)) {
    Some(Runtime {
        archive: Asset {
            url: "https://files.pythonhosted.org/packages/a6/72/6c57163b63b5343853d7f0619c4f424a6e53ee762d7263667ff004bfede1/onnxruntime-1.31.0-cp311-cp311-manylinux_2_28_x86_64.whl",
            size: 23_753_636,
            sha256: "d4092b78fc5bab77ce6522393098cdb2535423045ecdcff15cc0d022162d6b66",
        },
        member: "onnxruntime/capi/libonnxruntime.so.1.31.0",
        filename: "libonnxruntime.so.1.31.0",
        size: 29_352_200,
        sha256: "21901b1b02233484b80888c16f4f5473742f796bf5528d5d0c4073dbe9802001",
    })
} else {
    None
};

pub(super) fn root() -> Result<PathBuf> {
    if let Some(root) = crate::temp::trial_root() {
        return Ok(root.join("cache").join("reactive-v1"));
    }
    directories::ProjectDirs::from("", "LeHuman", "bandmix")
        .map(|dirs| dirs.cache_dir().join("reactive-v1"))
        .filter(|path| path.is_absolute())
        .context("No absolute application cache path")
}

pub(super) fn model_is_cached(root: &Path) -> bool {
    root.join(MODEL_NAME).symlink_metadata().is_ok()
}

pub(super) fn acquire(root: &Path) -> Result<File> {
    fs::create_dir_all(root)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join("assets.lock"))?;
    lock.try_lock()
        .context("Another Bandmix instance is using visualizer assets")?;
    Ok(lock)
}

pub(super) fn remove_model(root: &Path) -> Result<()> {
    if !root.exists() {
        return Ok(());
    }
    let _lock = acquire(root)?;
    match fs::remove_file(root.join(MODEL_NAME)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn model(root: &Path, active: impl Fn() -> bool + Sync) -> Result<Vec<u8>> {
    let _lock = acquire(root)?;
    let path = root.join(MODEL_NAME);
    if let Ok(bytes) = read_checked(&path, MODEL.size, MODEL.sha256) {
        return Ok(bytes);
    }
    let bytes = download(&MODEL, &active)?;
    install(root, &path, &bytes, &active)?;
    Ok(bytes)
}

pub(super) fn runtime(root: &Path, active: impl Fn() -> bool + Sync) -> Result<Option<PathBuf>> {
    let Some(runtime) = &RUNTIME else {
        return Ok(None);
    };
    let _lock = acquire(root)?;
    let path = root.join(runtime.filename);
    if verify_file_streaming(&path, runtime.size, runtime.sha256).is_ok() {
        return Ok(Some(path));
    }
    let archive = download(&runtime.archive, &active)?;
    let mut archive = zip::ZipArchive::new(Cursor::new(archive))?;
    for name in ["LICENSE", "ThirdPartyNotices.txt"] {
        let member = archive.by_name(&format!("onnxruntime/{name}"))?;
        let mut text = Vec::new();
        member.take(500_001).read_to_end(&mut text)?;
        if text.len() > 500_000 {
            bail!("Unexpected runtime notice length");
        }
        install(
            root,
            &root.join(format!("onnxruntime-{name}")),
            &text,
            &active,
        )?;
    }
    let member = archive.by_name(runtime.member)?;
    let mut bytes = Vec::new();
    member
        .take(runtime.size as u64 + 1)
        .read_to_end(&mut bytes)?;
    verify(&bytes, runtime.size, runtime.sha256)?;
    install(root, &path, &bytes, &active)?;
    Ok(Some(path))
}

pub(super) struct HttpsClient(wreq::Client);

pub(super) fn https_client(timeout: Duration) -> Result<HttpsClient> {
    wreq::Client::builder()
        .https_only(true)
        // wreq defaults to `Policy::none`, unlike reqwest. Hugging Face redirects
        // pinned model files to its CDN, so asset downloads must follow redirects.
        .redirect(wreq::redirect::Policy::limited(10))
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout)
        .build()
        .map(HttpsClient)
        .map_err(Into::into)
}

impl HttpsClient {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn download_verified_to_file(
        &self,
        url: &str,
        root: &Path,
        dest: &Path,
        temp_prefix: &str,
        expected_size: usize,
        expected_hash: &str,
        deadline: Option<Instant>,
        active: &(impl Fn() -> bool + Sync),
    ) -> Result<()> {
        if !active() {
            bail!("Visualizer download cancelled");
        }
        let client = self.0.clone();
        let url = url.to_owned();
        let temp = tempfile::Builder::new()
            .prefix(temp_prefix)
            .tempfile_in(root)?;
        let mut temp = crate::http_client::client::run_blocking_http(async move {
            use futures_util::StreamExt;

            let mut temp = temp;
            let response = client.get(url.as_str()).send().await?.error_for_status()?;
            if let Some(len) = response.content_length() {
                ensure!(
                    len == expected_size as u64,
                    "Unexpected Content-Length {len} (expected {expected_size})"
                );
            }
            let mut sink = VerifiedSink::new(expected_size, expected_hash, deadline, active);
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                sink.push(&chunk, |bytes| temp.write_all(bytes))?;
            }
            sink.finish()?;
            Ok(temp)
        })?;
        temp.flush()?;
        temp.as_file().sync_all()?;
        if !active() {
            bail!("Visualizer download cancelled");
        }
        temp.persist(dest).map_err(|error| error.error)?;
        Ok(())
    }
}

fn download(asset: &Asset, active: &(impl Fn() -> bool + Sync)) -> Result<Vec<u8>> {
    if !active() {
        bail!("Visualizer download cancelled");
    }
    let client = https_client(Duration::from_secs(300))?;
    let url = asset.url;
    let expected_size = asset.size;
    let expected_hash = asset.sha256;
    crate::http_client::client::run_blocking_http(async move {
        use futures_util::StreamExt;

        let mut bytes = Vec::with_capacity(expected_size);
        let response = client.0.get(url).send().await?.error_for_status()?;
        let mut sink = VerifiedSink::new(expected_size, expected_hash, None, active);
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            sink.push(&chunk, |slice| {
                bytes.extend_from_slice(slice);
                Ok(())
            })?;
        }
        sink.finish()?;
        Ok(bytes)
    })
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn stream_verified_to_file(
    mut reader: impl Read,
    root: &Path,
    dest: &Path,
    temp_prefix: &str,
    expected_size: usize,
    expected_hash: &str,
    deadline: Option<Instant>,
    active: &(impl Fn() -> bool + Sync),
) -> Result<()> {
    let mut temp = tempfile::Builder::new()
        .prefix(temp_prefix)
        .tempfile_in(root)?;
    stream_verified(
        &mut reader,
        expected_size,
        expected_hash,
        deadline,
        active,
        |chunk| temp.write_all(chunk),
    )?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    if !active() {
        bail!("Visualizer download cancelled");
    }
    temp.persist(dest).map_err(|error| error.error)?;
    Ok(())
}

pub(super) fn verify_file_streaming(
    path: &Path,
    expected_size: usize,
    expected_hash: &str,
) -> Result<()> {
    let mut file = File::open(path)?;
    if file.metadata()?.len() != expected_size as u64 {
        bail!("Unexpected visualizer asset size");
    }
    stream_verified(
        &mut file,
        expected_size,
        expected_hash,
        None,
        &|| true,
        |_| Ok(()),
    )
}

struct VerifiedSink<'a> {
    hasher: Sha256,
    total: usize,
    expected_size: usize,
    expected_hash: &'a str,
    deadline: Option<Instant>,
    active: &'a (dyn Fn() -> bool + Sync),
}

impl<'a> VerifiedSink<'a> {
    fn new(
        expected_size: usize,
        expected_hash: &'a str,
        deadline: Option<Instant>,
        active: &'a (dyn Fn() -> bool + Sync),
    ) -> Self {
        Self {
            hasher: Sha256::new(),
            total: 0,
            expected_size,
            expected_hash,
            deadline,
            active,
        }
    }

    fn check_liveness(&self) -> Result<()> {
        if !(self.active)() {
            bail!("Visualizer download cancelled");
        }
        if let Some(deadline) = self.deadline {
            ensure!(
                Instant::now() <= deadline,
                "Asset download exceeded timeout"
            );
        }
        Ok(())
    }

    fn push(
        &mut self,
        chunk: &[u8],
        mut on_chunk: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> Result<()> {
        self.check_liveness()?;
        if self.total.saturating_add(chunk.len()) > self.expected_size {
            bail!("Visualizer asset exceeds expected size");
        }
        on_chunk(chunk)?;
        self.hasher.update(chunk);
        self.total += chunk.len();
        Ok(())
    }

    fn finish(self) -> Result<()> {
        self.check_liveness()?;
        if self.total != self.expected_size
            || format!("{:x}", self.hasher.finalize()) != self.expected_hash
        {
            bail!("Visualizer asset failed its pinned size or SHA-256 check");
        }
        Ok(())
    }
}

fn stream_verified(
    reader: &mut impl Read,
    expected_size: usize,
    expected_hash: &str,
    deadline: Option<Instant>,
    active: &(impl Fn() -> bool + Sync),
    mut on_chunk: impl FnMut(&[u8]) -> io::Result<()>,
) -> Result<()> {
    let mut sink = VerifiedSink::new(expected_size, expected_hash, deadline, active);
    let mut buf = [0_u8; 32 * 1024];
    loop {
        sink.check_liveness()?;
        let count = reader.read(&mut buf)?;
        if count == 0 {
            break;
        }
        sink.push(&buf[..count], &mut on_chunk)?;
    }
    sink.finish()
}

pub(super) fn install(
    root: &Path,
    path: &Path,
    bytes: &[u8],
    active: &impl Fn() -> bool,
) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(root)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    if !active() {
        bail!("Visualizer download cancelled");
    }
    file.persist(path)?;
    Ok(())
}

pub(super) fn read_checked(path: &Path, size: usize, hash: &str) -> Result<Vec<u8>> {
    let file = File::open(path)?;
    if file.metadata()?.len() != size as u64 {
        bail!("Unexpected visualizer asset size");
    }
    let mut bytes = Vec::with_capacity(size);
    file.take(size as u64 + 1).read_to_end(&mut bytes)?;
    verify(&bytes, size, hash)?;
    Ok(bytes)
}

fn verify(bytes: &[u8], size: usize, hash: &str) -> Result<()> {
    if bytes.len() != size || format!("{:x}", Sha256::digest(bytes)) != hash {
        bail!("Visualizer asset failed its pinned size or SHA-256 check");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disabled_cleanup_removes_only_its_model() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join(MODEL_NAME);
        let unrelated = dir.path().join("runtime.dll");
        fs::write(&model, b"truncated").unwrap();
        fs::write(&unrelated, b"keep").unwrap();
        remove_model(dir.path()).unwrap();
        remove_model(dir.path()).unwrap();
        assert!(!model.exists());
        assert_eq!(fs::read(unrelated).unwrap(), b"keep");
    }

    #[test]
    fn cancellation_does_not_promote_staged_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join(MODEL_NAME);
        fs::write(&target, b"original").unwrap();
        assert!(install(dir.path(), &target, b"new", &|| false).is_err());
        assert_eq!(fs::read(target).unwrap(), b"original");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn pinned_verification_rejects_altered_and_wrong_length_bytes() {
        let bytes = b"model";
        let hash = format!("{:x}", Sha256::digest(bytes));
        assert!(verify(bytes, bytes.len(), &hash).is_ok());
        assert!(verify(b"Model", bytes.len(), &hash).is_err());
        assert!(verify(bytes, bytes.len() + 1, &hash).is_err());
    }
}
