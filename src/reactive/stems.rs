use super::{assets, runtime};
use anyhow::{bail, ensure, Context, Result};
use ort::{
    environment::Environment,
    session::Session,
    value::{TensorElementType, TensorRef},
};
use realfft::{num_complex::Complex, RealFftPlanner, RealToComplex};
use sha2::{Digest, Sha256};
use std::f32::consts::TAU;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(super) const RATE: u32 = 44_100;
pub(super) const FFT: usize = 4096;
pub(super) const HOP: usize = 1024;
pub(super) const FRAMES: usize = 512;

const BINS: usize = 256;
const HEAD_COUNT: usize = 4;
const MAX_PCM_FRAMES: usize = (FRAMES - 1) * HOP + FFT;
const HEAD_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const TEMP_PREFIX: &str = ".spleeter-stem-tmp-";
const LICENSE_FILE: &str = "spleeter-LICENSE";
const NOTICE_FILE: &str = "spleeter-NOTICE";
const LICENSE_BYTES: &[u8] = include_bytes!("stem_notices/LICENSE");
const LICENSE_SHA256: &str = "cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30";
const NOTICE_BYTES: &[u8] = include_bytes!("stem_notices/NOTICE");
const NOTICE_SHA256: &str = "0ea0b331f278e50583a5418f68164aa46c424bf583b3e1db92d68e3bd89aa5bc";

// Preliminary fixed normalization constants (no per-window gain or adaptive floor/peak).
// Chosen from 256-bin Spleeter real-track screens (-34 to -20 dBFS mean per stem);
// visually tuned amplitude floor remains to be verified in live playback.
const ABS_FLOOR_DBFS: f32 = -54.0;
const RANGE_DB: f32 = 48.0; // -54 dBFS .. -6 dBFS -> 0.0 .. 1.0
const ABS_FLOOR_RMS: f32 = 0.001_995_262_3; // 10^(-54 / 20)

struct HeadAsset {
    filename: &'static str,
    url: &'static str,
    size: usize,
    sha256: &'static str,
}

// Best-Practice/spleeter-4stems-onnx at 486643021f18a4d057d282fff1d11b89a30e9887.
// Float32 graphs avoid FP16 ConvTranspose overflow (>65504) in the decoder.
// Order matches output channels: [drums, bass, vocals, other].
const HEADS: [HeadAsset; HEAD_COUNT] = [
    HeadAsset {
        filename: "drums.wide.onnx",
        url: "https://huggingface.co/Best-Practice/spleeter-4stems-onnx/resolve/486643021f18a4d057d282fff1d11b89a30e9887/drums.wide.onnx",
        size: 39_318_369,
        sha256: "fe76859df85b28f2d0e26c68790957994763db64dc18fd2883550c1a4dab2bac",
    },
    HeadAsset {
        filename: "bass.wide.onnx",
        url: "https://huggingface.co/Best-Practice/spleeter-4stems-onnx/resolve/486643021f18a4d057d282fff1d11b89a30e9887/bass.wide.onnx",
        size: 39_318_368,
        sha256: "d5f579b8bb9e0b1d1c758e5c903a6cc2850c0b99189b854b83978b370dbe959b",
    },
    HeadAsset {
        filename: "vocals.wide.onnx",
        url: "https://huggingface.co/Best-Practice/spleeter-4stems-onnx/resolve/486643021f18a4d057d282fff1d11b89a30e9887/vocals.wide.onnx",
        size: 39_318_370,
        sha256: "dc1964f146b3e3293c7c14ddb87032467218af3469a5621e9106a8b21032d8ab",
    },
    HeadAsset {
        filename: "other.wide.onnx",
        url: "https://huggingface.co/Best-Practice/spleeter-4stems-onnx/resolve/486643021f18a4d057d282fff1d11b89a30e9887/other.wide.onnx",
        size: 39_318_369,
        sha256: "e097cb54e54989fa530cb290a75897888393aa7f41eab8203e357ce6400dd90e",
    },
];

// Exact cache filenames from the superseded FP16 pin for startup/exit cleanup.
const LEGACY_FP16_HEADS: [&str; HEAD_COUNT] = [
    "drums.wide.fp16.onnx",
    "bass.wide.fp16.onnx",
    "vocals.wide.fp16.onnx",
    "other.wide.fp16.onnx",
];

/// Returns `true` if any stem weight (current or legacy FP16), stem notice, or
/// partial stem download artifact is present in `root`, so startup cleanup
/// detects partial or superseded state.
pub(super) fn cached(root: &Path) -> bool {
    if HEADS
        .iter()
        .any(|head| root.join(head.filename).symlink_metadata().is_ok())
        || LEGACY_FP16_HEADS
            .iter()
            .any(|name| root.join(name).symlink_metadata().is_ok())
        || root.join(LICENSE_FILE).symlink_metadata().is_ok()
        || root.join(NOTICE_FILE).symlink_metadata().is_ok()
    {
        return true;
    }

    let Ok(entries) = fs::read_dir(root) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(TEMP_PREFIX))
    })
}

/// Removes the four cached stem heads (including legacy FP16 weights), stem
/// notices, and any partial stem temp files under `assets.lock`. Never removes
/// the shared ONNX Runtime or other files.
pub(super) fn remove(root: &Path) -> Result<()> {
    if !root.exists() {
        return Ok(());
    }
    let _lock = assets::acquire(root)?;
    remove_locked(root)
}

fn remove_locked(root: &Path) -> Result<()> {
    for head in &HEADS {
        remove_if_exists(&root.join(head.filename))?;
    }
    remove_legacy_fp16_locked(root)?;
    remove_if_exists(&root.join(LICENSE_FILE))?;
    remove_if_exists(&root.join(NOTICE_FILE))?;
    remove_temp_files(root)
}

fn remove_legacy_fp16_locked(root: &Path) -> Result<()> {
    for name in LEGACY_FP16_HEADS {
        remove_if_exists(&root.join(name))?;
    }
    Ok(())
}

fn remove_temp_files(root: &Path) -> Result<()> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(TEMP_PREFIX))
        {
            remove_if_exists(&entry.path())?;
        }
    }
    Ok(())
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

struct Stft {
    fft: Arc<dyn RealToComplex<f32>>,
    window: Vec<f32>,
    norm: f32,
    fft_input: Vec<f32>,
    fft_output: Vec<Complex<f32>>,
    fft_scratch: Vec<Complex<f32>>,
    mix: Vec<f32>,
}

impl Stft {
    fn new() -> Self {
        let fft = RealFftPlanner::<f32>::new().plan_fft_forward(FFT);
        let fft_input = fft.make_input_vec();
        let fft_output = fft.make_output_vec();
        let fft_scratch = fft.make_scratch_vec();
        let (window, norm) = hann_window_and_norm();
        Self {
            fft,
            window,
            norm,
            fft_input,
            fft_output,
            fft_scratch,
            mix: vec![0.0; 2 * FRAMES * BINS],
        }
    }

    fn compute(&mut self, pcm: &[[f32; 2]], active: &impl Fn() -> bool) -> Result<()> {
        ensure!(
            pcm.len() <= MAX_PCM_FRAMES,
            "Stem input length {} exceeds maximum {MAX_PCM_FRAMES} frames",
            pcm.len()
        );
        self.mix.fill(0.0);
        for channel in 0..2 {
            for frame in 0..FRAMES {
                if frame % 32 == 0 {
                    ensure!(active(), "Stem analysis cancelled");
                }
                let start = frame * HOP;
                if start >= pcm.len() {
                    break;
                }
                for (i, slot) in self.fft_input.iter_mut().enumerate() {
                    let sample = pcm
                        .get(start + i)
                        .map_or(0.0, |pair| sanitize_sample(pair[channel]));
                    *slot = sample * self.window[i];
                }
                self.fft
                    .process_with_scratch(
                        &mut self.fft_input,
                        &mut self.fft_output,
                        &mut self.fft_scratch,
                    )
                    .context("Computing stem STFT")?;
                let offset = (channel * FRAMES + frame) * BINS;
                for (dst, bin) in self.mix[offset..offset + BINS]
                    .iter_mut()
                    .zip(&self.fft_output)
                {
                    *dst = bin.norm();
                }
            }
        }
        Ok(())
    }
}

pub(super) struct Separator {
    sessions: [Session; HEAD_COUNT],
    stft: Stft,
    heads: [Vec<f32>; HEAD_COUNT],
}

pub(super) struct Analysis {
    pub rms: Vec<[f32; HEAD_COUNT]>,
    pub drum_flux: Vec<f32>,
}

impl Separator {
    pub(super) fn load(root: &Path, active: impl Fn() -> bool + Sync) -> Result<Self> {
        ensure!(active(), "Stem load cancelled");

        {
            let _lock = assets::acquire(root)?;
            if let Err(error) = ensure_cached_locked(root, &active) {
                let _ = remove_locked(root);
                return Err(error);
            }
        }

        let load_result = (|| -> Result<Self> {
            ensure!(active(), "Stem load cancelled");
            let environment = resolve_runtime(root, &active)?;
            ensure!(active(), "Stem load cancelled");

            let mut sessions = Vec::with_capacity(HEAD_COUNT);
            for head in &HEADS {
                ensure!(active(), "Stem load cancelled");
                let bytes = {
                    let _lock = assets::acquire(root)?;
                    assets::read_checked(&root.join(head.filename), head.size, head.sha256)
                        .with_context(|| format!("Verifying cached stem head {}", head.filename))?
                };
                if !active() {
                    drop(bytes);
                    bail!("Stem load cancelled");
                }
                let session = build_cpu_session(&environment, &bytes, head.filename);
                drop(bytes);
                sessions.push(session?);
            }
            ensure!(active(), "Stem load cancelled");

            let sessions: [Session; HEAD_COUNT] = sessions
                .try_into()
                .map_err(|_| anyhow::anyhow!("Unexpected stem session count"))?;

            Ok(Self {
                sessions,
                stft: Stft::new(),
                heads: std::array::from_fn(|_| vec![0.0; 2 * FRAMES * BINS]),
            })
        })();

        if load_result.is_err() {
            let _ = remove(root);
        }
        load_result
    }

    /// Analyzes up to `(FRAMES - 1) * HOP + FFT` stereo 44.1 kHz PCM frames,
    /// zero-padding shorter inputs, and returns `FRAMES` linear RMS estimates
    /// in `[drums, bass, vocals, other]` order plus per-hop drum spectral flux.
    pub(super) fn analyze(
        &mut self,
        pcm: &[[f32; 2]],
        active: impl Fn() -> bool,
    ) -> Result<Analysis> {
        ensure!(active(), "Stem analysis cancelled");
        self.stft.compute(pcm, &active)?;

        let input =
            TensorRef::from_array_view(([2_usize, 1, FRAMES, BINS], self.stft.mix.as_slice()))?;
        for (idx, session) in self.sessions.iter_mut().enumerate() {
            ensure!(active(), "Stem analysis cancelled");
            let output = session
                .run(ort::inputs![&*input])
                .with_context(|| format!("Running stem head {}", HEADS[idx].filename))?;
            ensure!(
                output.len() == 1,
                "Stem head {} produced {} outputs",
                HEADS[idx].filename,
                output.len()
            );
            let (shape, data) = output[0].try_extract_tensor::<f32>()?;
            ensure!(
                shape.as_ref() == [2, 1, FRAMES as i64, BINS as i64],
                "Stem head {} produced unexpected output shape {:?}",
                HEADS[idx].filename,
                shape.as_ref()
            );
            validate_head_output(HEADS[idx].filename, data)?;
            self.heads[idx].copy_from_slice(data);
        }
        ensure!(active(), "Stem analysis cancelled");

        Ok(mask_analysis(
            &self.stft.mix,
            [
                &self.heads[0],
                &self.heads[1],
                &self.heads[2],
                &self.heads[3],
            ],
            self.stft.norm,
        ))
    }
}

fn ensure_cached_locked(root: &Path, active: &(impl Fn() -> bool + Sync)) -> Result<()> {
    remove_temp_files(root)?;
    remove_legacy_fp16_locked(root)?;
    install_notices_locked(root, active)?;

    let mut client: Option<assets::HttpsClient> = None;
    for head in &HEADS {
        ensure!(active(), "Stem download cancelled");
        let dest = root.join(head.filename);
        if verify_file_streaming(&dest, head.size, head.sha256).is_ok() {
            continue;
        }
        let http = match &client {
            Some(http) => http,
            None => client.insert(assets::https_client(HEAD_DOWNLOAD_TIMEOUT)?),
        };
        download_head_to_cache(http, root, head, &dest, active)?;
    }
    Ok(())
}

fn install_notices_locked(root: &Path, active: &impl Fn() -> bool) -> Result<()> {
    ensure_embedded_hash(LICENSE_BYTES, LICENSE_SHA256, LICENSE_FILE)?;
    ensure_embedded_hash(NOTICE_BYTES, NOTICE_SHA256, NOTICE_FILE)?;

    for (filename, bytes, hash) in [
        (LICENSE_FILE, LICENSE_BYTES, LICENSE_SHA256),
        (NOTICE_FILE, NOTICE_BYTES, NOTICE_SHA256),
    ] {
        ensure!(active(), "Stem load cancelled");
        let path = root.join(filename);
        if verify_file_streaming(&path, bytes.len(), hash).is_err() {
            assets::install(root, &path, bytes, active)?;
        }
    }
    Ok(())
}

fn ensure_embedded_hash(bytes: &[u8], expected_hash: &str, name: &str) -> Result<()> {
    ensure!(
        format!("{:x}", Sha256::digest(bytes)) == expected_hash,
        "Embedded {name} failed pinned SHA-256 verification"
    );
    Ok(())
}

fn download_head_to_cache(
    client: &assets::HttpsClient,
    root: &Path,
    head: &HeadAsset,
    dest: &Path,
    active: &(impl Fn() -> bool + Sync),
) -> Result<()> {
    ensure!(active(), "Stem download cancelled");
    let deadline = Instant::now() + HEAD_DOWNLOAD_TIMEOUT;
    client
        .download_verified_to_file(
            head.url,
            root,
            dest,
            TEMP_PREFIX,
            head.size,
            head.sha256,
            Some(deadline),
            active,
        )
        .with_context(|| format!("Downloading stem head {}", head.filename))
}

#[cfg(test)]
fn stream_verified_to_file(
    reader: impl io::Read,
    root: &Path,
    dest: &Path,
    expected_size: usize,
    expected_hash: &str,
    deadline: Instant,
    active: &(impl Fn() -> bool + Sync),
) -> Result<()> {
    assets::stream_verified_to_file(
        reader,
        root,
        dest,
        TEMP_PREFIX,
        expected_size,
        expected_hash,
        Some(deadline),
        active,
    )
}

fn verify_file_streaming(path: &Path, expected_size: usize, expected_hash: &str) -> Result<()> {
    assets::verify_file_streaming(path, expected_size, expected_hash)
}

fn resolve_runtime(root: &Path, active: &(impl Fn() -> bool + Sync)) -> Result<Environment> {
    if runtime::has_external_runtime() {
        match runtime::load_runtime(None) {
            Ok((env, _)) => return Ok(env),
            Err(error) => {
                tracing::warn!(operation = "reactive_stem_external_runtime_failed", %error);
            }
        }
    }
    ensure!(active(), "Stem load cancelled");
    let managed = assets::runtime(root, active)?;
    ensure!(active(), "Stem load cancelled");
    let (env, _) = runtime::load_runtime(managed.as_deref())
        .context("Loading ONNX Runtime for stem separation")?;
    Ok(env)
}

fn build_cpu_session(environment: &Environment, bytes: &[u8], name: &str) -> Result<Session> {
    let session = runtime::common_session_builder(environment)?
        .with_parallel_execution(false)
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .with_memory_pattern(false)
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .with_execution_providers([ort::ep::CPU::default()
            .with_arena_allocator(false)
            .build()
            .error_on_failure()])
        .map_err(|error| anyhow::anyhow!("{error}"))?
        .commit_from_memory(bytes)
        .with_context(|| format!("Loading stem ONNX session {name}"))?;
    validate_session_io(&session, name)?;
    Ok(session)
}

fn validate_session_io(session: &Session, name: &str) -> Result<()> {
    ensure!(
        session.inputs().len() == 1,
        "Stem model {name} must declare exactly 1 input"
    );
    match session.inputs()[0].dtype() {
        ort::value::ValueType::Tensor { ty, shape, .. }
            if *ty == TensorElementType::Float32
                && shape.len() == 4
                && matches!(shape[0], -1 | 2)
                && matches!(shape[1], -1 | 1)
                && (shape[2] == -1 || shape[2] == FRAMES as i64)
                && (shape[3] == -1 || shape[3] == BINS as i64) => {}
        _ => bail!("Stem model {name} input has unexpected tensor type or shape"),
    }
    ensure!(
        session.outputs().len() == 1,
        "Stem model {name} must declare exactly 1 output"
    );
    match session.outputs()[0].dtype() {
        ort::value::ValueType::Tensor { ty, shape, .. }
            if *ty == TensorElementType::Float32
                && shape.len() == 4
                && matches!(shape[0], -1 | 2)
                && matches!(shape[1], -1 | 1)
                && (shape[2] == -1 || shape[2] == FRAMES as i64)
                && (shape[3] == -1 || shape[3] == BINS as i64) => {}
        _ => bail!("Stem model {name} output has unexpected tensor type or shape"),
    }
    Ok(())
}

fn validate_head_output(name: &str, data: &[f32]) -> Result<()> {
    let expected = 2 * FRAMES * BINS;
    ensure!(
        data.len() == expected,
        "Stem head {name} produced {} values (expected {expected})",
        data.len()
    );

    let mut nan_count = 0_usize;
    let mut inf_count = 0_usize;
    let mut first_bad: Option<(usize, usize, usize, f32)> = None;
    let mut fin_min = f32::INFINITY;
    let mut fin_max = f32::NEG_INFINITY;

    for (idx, &value) in data.iter().enumerate() {
        if value.is_finite() {
            fin_min = fin_min.min(value);
            fin_max = fin_max.max(value);
        } else {
            if value.is_nan() {
                nan_count += 1;
            } else {
                inf_count += 1;
            }
            if first_bad.is_none() {
                let channel = idx / (FRAMES * BINS);
                let rem = idx % (FRAMES * BINS);
                let frame = rem / BINS;
                let bin = rem % BINS;
                first_bad = Some((channel, frame, bin, value));
            }
        }
    }

    if let Some((channel, frame, bin, sample)) = first_bad {
        let finite_range = if fin_min <= fin_max {
            format!("[{fin_min:.6}, {fin_max:.6}]")
        } else {
            "none".to_string()
        };
        bail!(
            "Stem head {name} produced non-finite output (nan={nan_count}, inf={inf_count}, first=ch{channel}/frame{frame}/bin{bin}:{sample}, finite_range={finite_range})"
        );
    }

    Ok(())
}

fn hann_window_and_norm() -> (Vec<f32>, f32) {
    let mut window = Vec::with_capacity(FFT);
    let mut win_sq_sum = 0.0_f64;
    for i in 0..FFT {
        let w = 0.5 * (1.0 - (TAU * i as f32 / FFT as f32).cos());
        win_sq_sum += f64::from(w) * f64::from(w);
        window.push(w);
    }
    let norm = (1.0 / (FFT as f64 * win_sq_sum)) as f32;
    (window, norm)
}

#[inline]
fn sanitize_sample(sample: f32) -> f32 {
    if sample.is_finite() {
        sample
    } else {
        0.0
    }
}

fn mask_analysis(mix: &[f32], heads: [&[f32]; HEAD_COUNT], norm: f32) -> Analysis {
    let expected = 2 * FRAMES * BINS;
    debug_assert_eq!(mix.len(), expected);
    debug_assert!(heads.iter().all(|head| head.len() == expected));

    let mut power = vec![[0.0_f32; HEAD_COUNT]; FRAMES];
    let mut drum_flux = vec![0.0_f32; FRAMES];
    let amp_scale = 2.0 / FFT as f32;
    for channel in 0..2 {
        let mut prev_log_mag = [0.0_f32; BINS];
        for (frame, frame_power) in power.iter_mut().enumerate() {
            let offset = (channel * FRAMES + frame) * BINS;
            let mut channel_flux = 0.0_f32;
            for (bin, prev) in prev_log_mag.iter_mut().enumerate() {
                let i = offset + bin;
                let mix_mag = mix[i];
                if mix_mag <= 0.0 || !mix_mag.is_finite() {
                    *prev = 0.0;
                    continue;
                }
                let sq = [
                    heads[0][i] * heads[0][i],
                    heads[1][i] * heads[1][i],
                    heads[2][i] * heads[2][i],
                    heads[3][i] * heads[3][i],
                ];
                let sum = sq[0] + sq[1] + sq[2] + sq[3];
                if !sum.is_finite() || sum <= 1e-12 {
                    *prev = 0.0;
                    continue;
                }
                // Channel-averaged Hann power scale: 0.5 * norm for DC (bin 0),
                // 0.5 * (2 * norm) = norm for AC bins (1..BINS).
                let scale = if bin == 0 { 0.5 * norm } else { norm };
                let mix_power = mix_mag * mix_mag * scale;
                let drum_ratio = sq[0] / sum;
                for stem in 0..HEAD_COUNT {
                    let ratio = sq[stem] / sum;
                    frame_power[stem] += mix_power * ratio * ratio;
                }
                let log_mag = (1.0 + 60.0 * (mix_mag * drum_ratio * amp_scale)).ln();
                if frame > 0 {
                    channel_flux += (log_mag - *prev).max(0.0);
                }
                *prev = log_mag;
            }
            drum_flux[frame] += 0.5 * channel_flux;
        }
    }

    for frame in &mut power {
        *frame = frame.map(f32::sqrt);
    }
    Analysis {
        rms: power,
        drum_flux,
    }
}

#[cfg(test)]
fn mask_rms(mix: &[f32], heads: [&[f32]; HEAD_COUNT], norm: f32) -> Vec<[f32; HEAD_COUNT]> {
    mask_analysis(mix, heads, norm).rms
}

#[cfg(test)]
fn mask_envelopes(mix: &[f32], heads: [&[f32]; HEAD_COUNT], norm: f32) -> Vec<[f32; HEAD_COUNT]> {
    mask_rms(mix, heads, norm)
        .into_iter()
        .map(|frame| frame.map(normalize_rms))
        .collect()
}

#[inline]
pub(super) fn normalize_rms(rms: f32) -> f32 {
    if !rms.is_finite() || rms <= ABS_FLOOR_RMS {
        return 0.0;
    }
    let db = 20.0 * rms.log10();
    ((db - ABS_FLOOR_DBFS) / RANGE_DB).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Read};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn pins_and_embedded_notices_match_expected_hashes() {
        assert_eq!(RATE, 44_100);
        assert_eq!(FFT, 4096);
        assert_eq!(HOP, 1024);
        assert_eq!(FRAMES, 512);
        assert_eq!(BINS, 256);
        assert_eq!(MAX_PCM_FRAMES, (FRAMES - 1) * HOP + FFT);

        assert_eq!(HEADS[0].filename, "drums.wide.onnx");
        assert_eq!(HEADS[1].filename, "bass.wide.onnx");
        assert_eq!(HEADS[2].filename, "vocals.wide.onnx");
        assert_eq!(HEADS[3].filename, "other.wide.onnx");
        assert_eq!(
            LEGACY_FP16_HEADS,
            [
                "drums.wide.fp16.onnx",
                "bass.wide.fp16.onnx",
                "vocals.wide.fp16.onnx",
                "other.wide.fp16.onnx",
            ]
        );
        for head in &HEADS {
            assert!(head.url.starts_with("https://huggingface.co/Best-Practice/spleeter-4stems-onnx/resolve/486643021f18a4d057d282fff1d11b89a30e9887/"));
            assert!(head.url.ends_with(head.filename));
            assert!(head.size > 39_000_000);
            assert_eq!(head.sha256.len(), 64);
            assert!(head
                .sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        }

        assert_eq!(
            format!("{:x}", Sha256::digest(LICENSE_BYTES)),
            LICENSE_SHA256
        );
        assert_eq!(format!("{:x}", Sha256::digest(NOTICE_BYTES)), NOTICE_SHA256);
    }

    #[test]
    fn mask_envelopes_follow_masks_rather_than_raw_head_gain() {
        let (_, norm) = hann_window_and_norm();
        let len = 2 * FRAMES * BINS;
        let mut mix = vec![0.0_f32; len];
        let mut drums = vec![0.0_f32; len];
        let mut bass = vec![0.0_f32; len];
        let mut vocals = vec![0.0_f32; len];
        let mut other = vec![0.0_f32; len];

        // Frame 0: mix amplitude corresponds to RMS 0.25 (-12.04 dBFS), drums owns bin 10.
        let target_rms = 0.25_f32;
        let mix_mag = target_rms / (2.0 * norm).sqrt();
        mix[10] = mix_mag;
        mix[FRAMES * BINS + 10] = mix_mag;
        drums[10] = 0.05;
        drums[FRAMES * BINS + 10] = 0.05;

        // Frame 1: vocals owns bin 20 with huge raw value, bass tiny -> mix energy still caps vocals.
        let f1_l = BINS + 20;
        let f1_r = FRAMES * BINS + BINS + 20;
        mix[f1_l] = mix_mag;
        mix[f1_r] = mix_mag;
        vocals[f1_l] = 500.0;
        vocals[f1_r] = 500.0;
        bass[f1_l] = 0.001;
        bass[f1_r] = 0.001;

        // Frame 2: zero mix even with non-zero head masks stays zero.
        other[2 * BINS + 10] = 10.0;

        let heads = [&drums[..], &bass[..], &vocals[..], &other[..]];
        let raw = mask_rms(&mix, heads, norm);
        assert!((raw[0][0] - target_rms).abs() < 1e-6);
        assert_eq!(raw[0][1..], [0.0; 3]);
        let analysis = mask_analysis(&mix, heads, norm);
        assert!(analysis.drum_flux.iter().all(|&f| f == 0.0));

        // Frame 3: sudden jump in drum-masked bin energy registers in drum_flux,
        // while frame 4 where vocals dominate does not leak into drum_flux.
        let mut drums_hit = drums.clone();
        let mut vocals_hit = vocals.clone();
        let mut mix_hit = mix.clone();
        let f3_l = 3 * BINS + 15;
        let f3_r = FRAMES * BINS + 3 * BINS + 15;
        mix_hit[f3_l] = 400.0;
        mix_hit[f3_r] = 400.0;
        drums_hit[f3_l] = 1.0;
        drums_hit[f3_r] = 1.0;
        let f4_l = 4 * BINS + 25;
        let f4_r = FRAMES * BINS + 4 * BINS + 25;
        mix_hit[f4_l] = 400.0;
        mix_hit[f4_r] = 400.0;
        vocals_hit[f4_l] = 1.0;
        vocals_hit[f4_r] = 1.0;
        let hit_analysis = mask_analysis(
            &mix_hit,
            [&drums_hit[..], &bass[..], &vocals_hit[..], &other[..]],
            norm,
        );
        assert!(hit_analysis.drum_flux[3] > 2.0);
        assert_eq!(hit_analysis.drum_flux[4], 0.0);

        let out = mask_envelopes(&mix, heads, norm);
        assert_eq!(out.len(), FRAMES);

        let expected = normalize_rms(target_rms);
        assert!((out[0][0] - expected).abs() < 1e-5);
        assert_eq!(out[0][1], 0.0);
        assert_eq!(out[0][2], 0.0);
        assert_eq!(out[0][3], 0.0);

        assert!((out[1][2] - expected).abs() < 1e-5);
        assert_eq!(out[1][0], 0.0);
        assert_eq!(out[1][1], 0.0);
        assert_eq!(out[1][3], 0.0);

        assert_eq!(out[2], [0.0; 4]);
    }

    #[test]
    fn polyphonic_stems_separate_independently_and_conserve_mix_scale() {
        let (_, norm) = hann_window_and_norm();
        let len = 2 * FRAMES * BINS;
        let mut mix = vec![0.0_f32; len];
        let mut drums = vec![0.0_f32; len];
        let mut bass = vec![0.0_f32; len];
        let mut vocals = vec![0.0_f32; len];
        let mut other = vec![0.0_f32; len];

        let rms_a = 0.20_f32;
        let rms_b = 0.10_f32;
        let mag_a = rms_a / (2.0 * norm).sqrt();
        let mag_b = rms_b / (2.0 * norm).sqrt();

        // Simultaneous drums (bin 5), bass (bin 12), vocals (bin 40), other (bin 90) in frame 4.
        for ch in 0..2 {
            let base = (ch * FRAMES + 4) * BINS;
            mix[base + 5] = mag_a;
            drums[base + 5] = 1.0;

            mix[base + 12] = mag_b;
            bass[base + 12] = 1.0;

            mix[base + 40] = mag_a;
            vocals[base + 40] = 1.0;

            mix[base + 90] = mag_b;
            other[base + 90] = 1.0;
        }

        let out = mask_envelopes(&mix, [&drums, &bass, &vocals, &other], norm);
        let expected_a = normalize_rms(rms_a);
        let expected_b = normalize_rms(rms_b);
        assert!((out[4][0] - expected_a).abs() < 1e-5);
        assert!((out[4][1] - expected_b).abs() < 1e-5);
        assert!((out[4][2] - expected_a).abs() < 1e-5);
        assert!((out[4][3] - expected_b).abs() < 1e-5);
    }

    #[test]
    fn silence_below_floor_and_hann_rms_calibration() {
        let (window, norm) = hann_window_and_norm();
        let fft = RealFftPlanner::<f32>::new().plan_fft_forward(FFT);
        let mut input = fft.make_input_vec();
        let mut output = fft.make_output_vec();
        let mut scratch = fft.make_scratch_vec();

        // Synthesize 440 Hz stereo sine with peak 0.5 -> RMS = 0.5 / sqrt(2).
        let amp = 0.5_f32;
        for (i, slot) in input.iter_mut().enumerate() {
            let s = amp * (TAU * 440.0 * i as f32 / RATE as f32).sin();
            *slot = s * window[i];
        }
        fft.process_with_scratch(&mut input, &mut output, &mut scratch)
            .unwrap();

        let len = 2 * FRAMES * BINS;
        let mut mix = vec![0.0_f32; len];
        let mut vocals = vec![0.0_f32; len];
        let zeros = vec![0.0_f32; len];

        for ch in 0..2 {
            let offset = ch * FRAMES * BINS;
            for (bin, c) in output.iter().take(BINS).enumerate() {
                let mag = c.norm();
                mix[offset + bin] = mag;
                vocals[offset + bin] = mag;
            }
        }

        // Frame 1 carries sub-floor signal (-66 dBFS).
        let quiet_rms = 5e-4_f32;
        mix[BINS + 30] = quiet_rms / (2.0 * norm).sqrt();
        mix[FRAMES * BINS + BINS + 30] = quiet_rms / (2.0 * norm).sqrt();
        vocals[BINS + 30] = 1.0;
        vocals[FRAMES * BINS + BINS + 30] = 1.0;

        let out = mask_envelopes(&mix, [&zeros, &zeros, &vocals, &zeros], norm);
        let expected_sine = normalize_rms(amp / std::f32::consts::SQRT_2);
        assert!(
            (out[0][2] - expected_sine).abs() < 1e-3,
            "got {}, expected {expected_sine}",
            out[0][2]
        );
        assert_eq!(out[1], [0.0; 4]);
        assert!(out[2..].iter().all(|frame| *frame == [0.0; 4]));
        assert!(out
            .iter()
            .flatten()
            .all(|v| v.is_finite() && (0.0..=1.0).contains(v)));
    }

    #[test]
    fn partial_cache_detection_and_targeted_cleanup_preserve_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        assert!(!cached(root));

        let runtime = root.join("onnxruntime.dll");
        let rt_notice = root.join("onnxruntime-LICENSE");
        let pitch_model = root.join("basic-pitch-v0.4.0.onnx");
        let user_file = root.join("keep.txt");
        fs::write(&runtime, b"runtime").unwrap();
        fs::write(&rt_notice, b"rt-license").unwrap();
        fs::write(&pitch_model, b"pitch").unwrap();
        fs::write(&user_file, b"user").unwrap();
        assert!(!cached(root));

        // Single partially staged head is detected by `cached` and cleaned by `remove`.
        let one_head = root.join(HEADS[1].filename);
        fs::write(&one_head, b"partial-head").unwrap();
        assert!(cached(root));
        remove(root).unwrap();
        assert!(!cached(root));
        assert!(!one_head.exists());

        // Partial temp file, notice, and legacy FP16 head leftovers are detected and cleaned.
        let orphan_tmp = root.join(format!("{TEMP_PREFIX}orphan"));
        let notice = root.join(NOTICE_FILE);
        let legacy_fp16 = root.join(LEGACY_FP16_HEADS[1]);
        fs::write(&orphan_tmp, b"tmp").unwrap();
        fs::write(&notice, NOTICE_BYTES).unwrap();
        fs::write(&legacy_fp16, b"legacy-fp16").unwrap();
        assert!(cached(root));
        remove(root).unwrap();
        assert!(!cached(root));
        assert!(!orphan_tmp.exists());
        assert!(!notice.exists());
        assert!(!legacy_fp16.exists());

        // Legacy cleanup removes only the exact FP16 filenames while leaving float32 heads and runtime intact.
        let live_head = root.join(HEADS[0].filename);
        fs::write(&live_head, b"f32-head").unwrap();
        for name in LEGACY_FP16_HEADS {
            fs::write(root.join(name), b"legacy-fp16").unwrap();
        }
        remove_legacy_fp16_locked(root).unwrap();
        assert!(live_head.exists());
        for name in LEGACY_FP16_HEADS {
            assert!(!root.join(name).exists());
        }
        remove(root).unwrap();
        assert!(!live_head.exists());

        // Runtime, runtime notices, Basic Pitch, and user files remain untouched.
        assert_eq!(fs::read(&runtime).unwrap(), b"runtime");
        assert_eq!(fs::read(&rt_notice).unwrap(), b"rt-license");
        assert_eq!(fs::read(&pitch_model).unwrap(), b"pitch");
        assert_eq!(fs::read(&user_file).unwrap(), b"user");
    }

    #[test]
    fn streaming_verification_handles_cancellation_and_rejects_bad_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let dest = root.join(HEADS[0].filename);
        let payload = b"verified stem model payload bytes";
        let hash = format!("{:x}", Sha256::digest(payload));

        // Successful streaming write + sync + atomic persist + streaming verify.
        stream_verified_to_file(
            Cursor::new(payload),
            root,
            &dest,
            payload.len(),
            &hash,
            Instant::now() + Duration::from_secs(10),
            &|| true,
        )
        .unwrap();
        assert!(verify_file_streaming(&dest, payload.len(), &hash).is_ok());

        // Altered content or wrong length fails streaming check.
        let mut altered = payload.to_vec();
        altered[0] ^= 1;
        fs::write(&dest, &altered).unwrap();
        assert!(verify_file_streaming(&dest, payload.len(), &hash).is_err());
        fs::write(&dest, payload).unwrap();
        assert!(verify_file_streaming(&dest, payload.len() + 1, &hash).is_err());

        // Mid-stream cancellation leaves original target untouched and drops temp file.
        struct CancelingReader<'a> {
            data: &'a [u8],
            pos: usize,
            active: &'a AtomicBool,
        }
        impl Read for CancelingReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let n = (self.data.len() - self.pos).min(buf.len()).min(8);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                self.active.store(false, Ordering::Release);
                Ok(n)
            }
        }

        let active = AtomicBool::new(true);
        let result = stream_verified_to_file(
            CancelingReader {
                data: payload,
                pos: 0,
                active: &active,
            },
            root,
            &dest,
            payload.len(),
            &hash,
            Instant::now() + Duration::from_secs(10),
            &|| active.load(Ordering::Acquire),
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&dest).unwrap(), payload);
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);
    }

    #[test]
    fn remove_and_load_respect_assets_lock() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join(HEADS[0].filename), b"staged").unwrap();

        let _held = assets::acquire(root).unwrap();
        assert!(remove(root).is_err());
        assert!(Separator::load(root, || true).is_err());
        assert!(root.join(HEADS[0].filename).exists());
    }

    #[test]
    fn stft_pads_short_inputs_sanitizes_non_finite_and_checks_bounds_and_cancel() {
        let mut stft = Stft::new();

        // Empty input produces zeroed spectrogram and zero envelopes.
        stft.compute(&[], &|| true).unwrap();
        assert!(stft.mix.iter().all(|&v| v == 0.0));
        let zeros = vec![0.0_f32; 2 * FRAMES * BINS];
        let env = mask_envelopes(&stft.mix, [&zeros, &zeros, &zeros, &zeros], stft.norm);
        assert_eq!(env.len(), FRAMES);
        assert!(env.iter().all(|frame| *frame == [0.0; 4]));

        // Short input with non-finite samples pads trailing frames cleanly.
        let mut short = vec![[0.25_f32, -0.25_f32]; HOP * 4 + 128];
        short[10] = [f32::NAN, f32::INFINITY];
        short[11] = [f32::NEG_INFINITY, 0.1];
        stft.compute(&short, &|| true).unwrap();
        assert!(stft.mix.iter().all(|v| v.is_finite()));
        for ch in 0..2 {
            let first = (ch * FRAMES) * BINS;
            assert!(stft.mix[first..first + BINS].iter().any(|&v| v > 0.0));
            let padded = (ch * FRAMES + 10) * BINS;
            assert!(stft.mix[padded..padded + BINS].iter().all(|&v| v == 0.0));
        }

        // Exact max frames succeeds; +1 frame fails.
        assert!(stft.compute(&[], &|| false).is_err());
        let oversized = vec![[0.0_f32; 2]; MAX_PCM_FRAMES + 1];
        assert!(stft.compute(&oversized, &|| true).is_err());
    }

    #[test]
    fn streaming_rejects_oversized_and_installs_exact_notices() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let dest = root.join(HEADS[0].filename);
        let payload = b"1234567890";
        let hash = format!("{:x}", Sha256::digest(payload));

        assert!(stream_verified_to_file(
            Cursor::new(payload),
            root,
            &dest,
            payload.len() - 1,
            &hash,
            Instant::now() + Duration::from_secs(10),
            &|| true,
        )
        .is_err());
        assert!(!dest.exists());
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);

        install_notices_locked(root, &|| true).unwrap();
        assert_eq!(fs::read(root.join(LICENSE_FILE)).unwrap(), LICENSE_BYTES);
        assert_eq!(fs::read(root.join(NOTICE_FILE)).unwrap(), NOTICE_BYTES);
        assert!(cached(root));
        remove(root).unwrap();
        assert!(!cached(root));
    }

    #[test]
    fn head_output_validator_distinguishes_length_and_non_finite_locations() {
        let mut data = vec![0.25_f32; 2 * FRAMES * BINS];
        assert!(validate_head_output("test.onnx", &data).is_ok());

        let short_err = validate_head_output("test.onnx", &data[..16])
            .unwrap_err()
            .to_string();
        assert!(short_err.contains("16 values"), "{short_err}");

        let bad_idx = (FRAMES + 190) * BINS + 14;
        data[bad_idx] = f32::NAN;
        data[bad_idx + 1] = f32::INFINITY;
        let nan_err = validate_head_output("test.onnx", &data)
            .unwrap_err()
            .to_string();
        assert!(nan_err.contains("nan=1, inf=1"), "{nan_err}");
        assert!(nan_err.contains("ch1/frame190/bin14"), "{nan_err}");
    }
}
