//! Isolated CPU source-separation evaluation. Not part of the player binary.
use anyhow::{ensure, Context, Result};
use ort::{session::Session, value::TensorRef};
use realfft::RealFftPlanner;
use sha2::{Digest, Sha256};
use std::{f32::consts::TAU, fs, path::Path, time::Instant};

const RATE: usize = 44_100;
const FFT: usize = 4096;
const HOP: usize = 1024;
const FRAMES: usize = 512;
const REFERENCE_BINS: usize = 1024;
const MAX_PCM_SAMPLES: usize = RATE * 12;

fn read_pcm(path: &Path) -> Result<Vec<[f32; 2]>> {
    let mut reader = std::io::BufReader::new(fs::File::open(path)?);
    let mut bytes = Vec::new();
    use std::io::Read;
    reader
        .by_ref()
        .take((MAX_PCM_SAMPLES * 8 + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(
        !bytes.is_empty() && bytes.len() <= MAX_PCM_SAMPLES * 8 && bytes.len().is_multiple_of(8),
        "expected <=12 seconds of 44.1 kHz stereo f32le PCM"
    );
    Ok(bytes
        .as_chunks::<8>()
        .0
        .iter()
        .map(|b| {
            [
                f32::from_le_bytes(b[..4].try_into().unwrap()),
                f32::from_le_bytes(b[4..].try_into().unwrap()),
            ]
        })
        .collect())
}

fn spectrogram(
    frames: usize,
    bins: usize,
    mut sample: impl FnMut(usize, usize) -> f32,
) -> Vec<f32> {
    let transform = RealFftPlanner::<f32>::new().plan_fft_forward(FFT);
    let mut input = transform.make_input_vec();
    let mut output = transform.make_output_vec();
    let mut scratch = transform.make_scratch_vec();
    let window: Vec<_> = (0..FFT)
        .map(|i| 0.5 * (1.0 - (TAU * i as f32 / FFT as f32).cos()))
        .collect();
    let mut result = vec![0.0; 2 * FRAMES * bins];
    for channel in 0..2 {
        for frame in 0..frames.min(FRAMES) {
            for (i, value) in input.iter_mut().enumerate() {
                *value = sample(frame * HOP + i, channel) * window[i];
            }
            transform
                .process_with_scratch(&mut input, &mut output, &mut scratch)
                .unwrap();
            let offset = (channel * FRAMES + frame) * bins;
            for (value, bin) in result[offset..offset + bins].iter_mut().zip(&output) {
                *value = bin.norm();
            }
        }
    }
    result
}

/// Collapses complementary squared-magnitude masks into a per-stem energy
/// envelope. Reconstructing PCM with iSTFT is unnecessary for visual cues.
fn envelopes(mix: &[f32], stems: &[Vec<f32>], count: usize, bins: usize) -> Vec<Vec<f32>> {
    assert_eq!(mix.len(), 2 * FRAMES * bins);
    assert!(stems.iter().all(|stem| stem.len() == mix.len()));
    let count = count.min(FRAMES);
    let mut results = vec![vec![0.0_f32; count]; stems.len()];
    for channel in 0..2 {
        for frame in 0..count {
            for bin in 0..bins {
                let i = (channel * FRAMES + frame) * bins + bin;
                let sum = stems.iter().map(|stem| stem[i].powi(2)).sum::<f32>();
                if sum <= 1E-12 {
                    continue;
                }
                for (result, stem) in results.iter_mut().zip(stems) {
                    let magnitude = mix[i] * stem[i].powi(2) / sum;
                    result[frame] += magnitude * magnitude;
                }
            }
        }
    }
    for stem in &mut results {
        for energy in stem {
            *energy = energy.sqrt();
        }
    }
    results
}

#[test]
fn stem_cues_follow_masks_rather_than_raw_head_gain() {
    let bins = 16;
    let mut mix = vec![0.0; 2 * FRAMES * bins];
    let mut left = mix.clone();
    let mut right = mix.clone();
    mix[10] = 3.0;
    mix[bins + 10] = 4.0;
    left[10] = 0.5;
    right[bins + 10] = 0.01;
    let results = envelopes(&mix, &[left, right], 3, bins);
    assert_eq!(results[0], [3.0, 0.0, 0.0]);
    assert!((results[1][1] - 4.0).abs() < f32::EPSILON);
    assert_eq!(results[1][0], 0.0);
    assert_eq!(results[1][2], 0.0);
}

const TWO_HEADS: &[(&str, usize, &str)] = &[
    (
        "vocals.fp16.onnx",
        19_681_017,
        "24cef84aedcd1fe87c0b743ef3370ad34dc1fabf6c9014d6128a75a538c7b668",
    ),
    (
        "accompaniment.fp16.onnx",
        19_681_024,
        "d14cea55793cc531a5875f5f4da08207d1c5ab9292e8e0099a104eecb014fcc0",
    ),
];

// Best-Practice/spleeter-4stems-onnx at 486643021f18a4d057d282fff1d11b89a30e9887.
// Experimental only. Do not load user-supplied, unverified ONNX files.
const FOUR_HEADS: &[(&str, usize, &str)] = &[
    (
        "drums.fp16.onnx",
        19_714_140,
        "7ae4002e5633634674f74dc3356d5875b0da894d59ce0f60e844bb8f9cb8aa92",
    ),
    (
        "bass.fp16.onnx",
        19_714_139,
        "ba4c4949a27222492cca49859901a873b4b71461dc48c7c5a51f93d31eb11f55",
    ),
    (
        "vocals.fp16.onnx",
        19_714_141,
        "db47148ab1c52709ce694893f532c91abfe3edc4d46238939570e036a22878ca",
    ),
    (
        "other.fp16.onnx",
        19_714_140,
        "3cc59116cb7195946ab9596d8ca25984d09c0f8a70db8cf85d063132f97bc61d",
    ),
];

const WIDE_HEADS: &[(&str, usize, &str)] = &[
    (
        "drums.wide.fp16.onnx",
        19_681_063,
        "6249b765acde30520e9a5c0124aa0ffdae5c8615fa91da59b32653a3a5674764",
    ),
    (
        "bass.wide.fp16.onnx",
        19_681_062,
        "fa1c4ed68a97167c79908ee574ecf0bf97d667a9904a629a6103e5a63d8d4740",
    ),
    (
        "vocals.wide.fp16.onnx",
        19_681_064,
        "13c7cd7a17d63ee8121dcb0f890ae7ff883b4e6235723a1e993fa5775924723e",
    ),
    (
        "other.wide.fp16.onnx",
        19_681_063,
        "3dcf5740d23f1c3c7ea925865dc5f08bc823a107b7b6257d39bbb00b4997f6c4",
    ),
];

#[test]
#[ignore = "requires explicitly staged pinned model files and native CPU runtime"]
fn cpu_stem_trial() -> Result<()> {
    let dir = std::env::var_os("BANDMIX_STEM_TRIAL_DIR").context("Set BANDMIX_STEM_TRIAL_DIR")?;
    let runtime = std::env::var_os("BANDMIX_ONNX_RUNTIME").context("Set BANDMIX_ONNX_RUNTIME")?;
    let (environment, _) = super::runtime::load_runtime(Some(Path::new(&runtime)))?;
    let heads = match std::env::var("BANDMIX_STEM_TRIAL_HEADS").as_deref() {
        Ok("4") => FOUR_HEADS,
        Ok("wide") => WIDE_HEADS,
        Ok("2") | Err(std::env::VarError::NotPresent) => TWO_HEADS,
        _ => anyhow::bail!("BANDMIX_STEM_TRIAL_HEADS must be 2, 4, or wide"),
    };
    let bin_counts = if std::env::var("BANDMIX_STEM_TRIAL_HEADS").as_deref() == Ok("wide") {
        &[1024, 512, 256, 128][..]
    } else {
        &[REFERENCE_BINS][..]
    };
    let use_cpu_arena = std::env::var_os("BANDMIX_STEM_TRIAL_NO_ARENA").is_none();
    let load = Instant::now();
    let mut sessions = Vec::new();
    for &(name, size, hash) in heads {
        let path = Path::new(&dir).join(name);
        ensure!(
            fs::metadata(&path)?.len() == size as u64,
            "unexpected model size: {name}"
        );
        let model = fs::read(&path)?;
        ensure!(
            format!("{:x}", Sha256::digest(&model)) == hash,
            "unexpected model hash: {name}"
        );
        let session = Session::builder(&environment)?
            .with_intra_threads(1)
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .with_inter_threads(1)
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .with_intra_op_spinning(false)
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .with_memory_pattern(use_cpu_arena)
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .with_execution_providers([ort::ep::CPU::default()
                .with_arena_allocator(use_cpu_arena)
                .build()
                .error_on_failure()])
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .commit_from_memory(&model)?;
        sessions.push(session);
    }
    println!(
        "stem_trial_device=CPU dedicated_threads=1 arena={use_cpu_arena} heads={} load_ms={}",
        sessions.len(),
        load.elapsed().as_millis()
    );

    let fixture = std::env::var_os("BANDMIX_STEM_TRIAL_FIXTURE");
    let (pcm, reference) = if let Some(fixture) = fixture.as_deref() {
        ensure!(
            heads.len() == 4,
            "reference comparison requires the four-stem model"
        );
        let path = Path::new(fixture);
        let pcm = read_pcm(&path.join("mix.f32le"))?;
        ensure!(pcm.len() >= 2 * HOP, "reference mixture is too short");
        let mut reference = Vec::new();
        for name in ["drums", "bass", "vocals", "other"] {
            let source = read_pcm(&path.join(format!("{name}.f32le")))?;
            ensure!(
                source.len() == pcm.len(),
                "reference stem length differs: {name}"
            );
            let mag = spectrogram(FRAMES, REFERENCE_BINS, |frame, channel| {
                source.get(frame).map_or(0.0, |s| s[channel])
            });
            let energy = (0..pcm.len().min(FRAMES * HOP) / HOP)
                .map(|frame| {
                    (0..2)
                        .flat_map(|channel| {
                            let offset = (channel * FRAMES + frame) * REFERENCE_BINS;
                            mag[offset..offset + REFERENCE_BINS]
                                .iter()
                                .map(|sample| sample * sample)
                        })
                        .sum::<f32>()
                        .sqrt()
                })
                .collect::<Vec<_>>();
            reference.push(energy);
        }
        (Some(pcm), Some(reference))
    } else {
        (None, None)
    };

    for &bins in bin_counts {
        let mut full_cues = None;
        for count in [FRAMES, 128] {
            for pass in 0..4 {
                let started = Instant::now();
                let mix = spectrogram(count, bins, |i, channel| {
                    if let Some(pcm) = &pcm {
                        return pcm.get(i).map_or(0.0, |sample| sample[channel]);
                    }
                    let t = i as f32 / RATE as f32;
                    let stroke = (-32.0 * (t * 2.0).fract()).exp();
                    let kick = (TAU * 59.0 * t).sin() * stroke * 0.45;
                    let bass = (TAU * 105.0 * t).sin() * (TAU * 1.5 * t).sin().abs() * 0.22;
                    let f = 290.0 * t + (TAU * 4.0 * t).sin() * 0.18;
                    let voice = ((TAU * f).sin() + 0.28 * (TAU * f * 3.0).sin()) * 0.10;
                    kick + bass + voice * if channel == 0 { 1.0 } else { 0.72 }
                });
                let stft_ms = started.elapsed().as_millis();
                let input = TensorRef::from_array_view(([2, 1, FRAMES, bins], mix.as_slice()))?;
                let before = Instant::now();
                let mut magnitudes = Vec::new();
                for session in &mut sessions {
                    let output = session.run(ort::inputs![&*input])?;
                    let (shape, data) = output[0].try_extract_tensor::<f32>()?;
                    ensure!(shape.as_ref() == [2, 1, FRAMES as i64, bins as i64]);
                    ensure!(data.iter().all(|x| x.is_finite()));
                    magnitudes.push(data.to_vec());
                }
                let inference_ms = before.elapsed().as_millis();
                let cues = envelopes(&mix, &magnitudes, count, bins);
                let means: Vec<_> = cues
                    .iter()
                    .map(|values| values.iter().sum::<f32>() / count as f32)
                    .collect();
                ensure!(means.iter().all(|x| x.is_finite() && *x > 0.0));
                let total_ms = started.elapsed().as_millis();
                println!("stem_trial bins={bins} frames={count} pass={pass} stft_ms={stft_ms} inference_ms={inference_ms} total_ms={total_ms} cue_mean={means:?}");
                if count == FRAMES && pass == 0 {
                    if let Some(reference) = &reference {
                        let correlations = reference
                            .iter()
                            .zip(&cues)
                            .map(|(reference, cue)| {
                                let len = reference.len();
                                let count = len as f32;
                                let cue = &cue[..len];
                                let r_avg = reference.iter().sum::<f32>() / count;
                                let c_avg = cue.iter().sum::<f32>() / count;
                                let (rr, cc, rc) = reference.iter().zip(cue).fold(
                                    (0.0, 0.0, 0.0),
                                    |(rr, cc, rc), (r, c)| {
                                        let r = r - r_avg;
                                        let c = c - c_avg;
                                        (rr + r * r, cc + c * c, rc + r * c)
                                    },
                                );
                                (rr > 0.0 && cc > 0.0).then(|| rc / (rr * cc).sqrt())
                            })
                            .collect::<Vec<_>>();
                        println!("stem_trial_reference_envelope_correlation={correlations:?}");
                    }
                    full_cues = Some(cues);
                } else if count != FRAMES && pass == 0 {
                    let errors: Vec<_> = full_cues
                        .as_ref()
                        .unwrap()
                        .iter()
                        .zip(&cues)
                        .map(|(full, short)| {
                            // Skip the first 8 frames and the 16 frames nearest the cut.
                            let full = &full[8..count - 16];
                            let short = &short[8..count - 16];
                            let num: f32 = full.iter().zip(short).map(|(a, b)| (a - b).abs()).sum();
                            let den: f32 = full.iter().sum();
                            num / den.max(1e-9)
                        })
                        .collect();
                    println!("stem_trial_short_relative_envelope_error={errors:?}");
                }
            }
        }
    }
    Ok(())
}
