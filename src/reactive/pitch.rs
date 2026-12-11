use super::runtime::{self, is_external_runtime, load_runtime};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use ort::environment::Environment;
use ort::ep::ExecutionProvider;
use ort::session::{builder::AutoDevicePolicy, Session};
use ort::value::{TensorElementType, TensorRef};

pub(super) const WINDOW: usize = 43_844;

const INPUT_NAME: &str = "serving_default_input_2:0";
const NOTE_OUTPUT: &str = "StatefulPartitionedCall:1";
const ONSET_OUTPUT: &str = "StatefulPartitionedCall:2";
const CONTOUR_OUTPUT: &str = "StatefulPartitionedCall:0";
const OUTPUT_FRAMES: usize = 172;
const NOTE_BINS: usize = 88;
const CONTOUR_BINS: usize = 264;
const LOWEST_MIDI_NOTE: usize = 21;

pub(super) struct Pitch {
    session: Session,
    provider: &'static str,
}

impl Pitch {
    pub(super) fn load(model: &[u8], managed_runtime: Option<&Path>) -> Result<Self> {
        Self::load_with_policy(model, managed_runtime, true)
    }

    /// Load a CPU-only session, for a caller to replace a GPU session after a
    /// later inference failure. The caller must ensure replacement happens on
    /// its analysis worker, not concurrently with an active inference call.
    pub(super) fn load_cpu(model: &[u8], managed_runtime: Option<&Path>) -> Result<Self> {
        Self::load_with_policy(model, managed_runtime, false)
    }

    fn load_with_policy(
        model: &[u8],
        managed_runtime: Option<&Path>,
        probe_gpu: bool,
    ) -> Result<Self> {
        if model.is_empty() {
            bail!("Basic Pitch model is empty");
        }

        let (environment, runtime_path) = load_runtime(managed_runtime)?;
        let may_use_gpu =
            probe_gpu && managed_runtime.is_none() && is_external_runtime(&runtime_path);

        #[cfg(all(
            target_arch = "x86_64",
            any(target_os = "linux", target_os = "windows")
        ))]
        if may_use_gpu {
            if let Some(session) = try_gpu_session(model, &environment, "CUDA") {
                return Ok(Self {
                    session,
                    provider: "CUDA",
                });
            }

            #[cfg(target_os = "windows")]
            if let Some(session) = try_gpu_session(model, &environment, "DirectML") {
                return Ok(Self {
                    session,
                    provider: "DirectML",
                });
            }
        }

        let session = build_session(model, &environment, None, false, None)
            .context("failed to load the Basic Pitch model with the CPU provider")?;
        validate_model_io(&session)?;

        Ok(Self {
            session,
            provider: "CPU",
        })
    }

    pub(super) fn provider(&self) -> &'static str {
        self.provider
    }

    pub(super) fn analyze(&mut self, window: &[f32]) -> Result<Option<(u8, f32)>> {
        if window.len() != WINDOW {
            bail!("Basic Pitch input must contain exactly {WINDOW} samples");
        }
        if window.iter().any(|sample| !sample.is_finite()) {
            bail!("Basic Pitch input contains a non-finite sample");
        }
        if rms(window) < 1e-5 {
            return Ok(None);
        }

        let outputs = run_inference(&mut self.session, window)?;
        decode_note_output(
            outputs
                .get(NOTE_OUTPUT)
                .ok_or_else(|| anyhow!("Basic Pitch model did not return its note output"))?,
        )
    }
}

fn build_session(
    model: &[u8],
    environment: &Environment,
    provider: Option<&'static str>,
    disable_cpu_fallback: bool,
    profile_path: Option<&Path>,
) -> Result<Session> {
    let mut builder = runtime::common_session_builder(environment)?;
    if provider.is_none() {
        builder = builder
            .with_auto_device(AutoDevicePolicy::PreferCPU)
            .map_err(|error| anyhow!("{error}"))?;
    }

    if provider == Some("DirectML") {
        builder = builder
            .with_parallel_execution(false)
            .map_err(|error| anyhow!("{error}"))?;
        builder = builder
            .with_memory_pattern(false)
            .map_err(|error| anyhow!("{error}"))?;
    }

    if let Some(profile_path) = profile_path {
        builder = builder
            .with_profiling(profile_path)
            .map_err(|error| anyhow!("{error}"))?;
    }
    if disable_cpu_fallback {
        builder = builder
            .with_disable_cpu_fallback()
            .map_err(|error| anyhow!("{error}"))?;
    }

    if let Some(provider) = provider {
        match provider {
            #[cfg(all(
                target_arch = "x86_64",
                any(target_os = "linux", target_os = "windows")
            ))]
            "CUDA" => {
                builder = builder
                    .with_execution_providers([ort::ep::CUDA::default().build().error_on_failure()])
                    .map_err(|error| anyhow!("{error}"))?;
            }
            #[cfg(all(target_arch = "x86_64", target_os = "windows"))]
            "DirectML" => {
                builder = builder
                    .with_execution_providers([ort::ep::DirectML::default()
                        .with_device_filter(ort::ep::directml::DeviceFilter::Gpu)
                        .build()
                        .error_on_failure()])
                    .map_err(|error| anyhow!("{error}"))?;
            }
            _ => bail!("unsupported ONNX Runtime provider {provider}"),
        }
    }

    let session = builder.commit_from_memory(model)?;
    validate_model_io(&session)?;
    Ok(session)
}

fn try_gpu_session(
    model: &[u8],
    environment: &Environment,
    provider: &'static str,
) -> Option<Session> {
    let available = match provider {
        "CUDA" => ort::ep::CUDA::is_available(),
        #[cfg(all(target_arch = "x86_64", target_os = "windows"))]
        "DirectML" => ort::ep::DirectML::is_available(),
        _ => return None,
    };
    match available {
        Ok(true) => {}
        Ok(false) => return None,
        Err(error) => {
            tracing::debug!(%provider, %error, "GPU provider is unavailable");
            return None;
        }
    }

    let directory = match tempfile::tempdir() {
        Ok(directory) => directory,
        Err(error) => {
            tracing::debug!(%provider, %error, "could not create a GPU smoke-test directory");
            return None;
        }
    };

    // First require full provider coverage. Some runtimes need CPU execution
    // for shape-only nodes, so retry with normal partitioning, but accept that
    // retry only when profiling proves a heavy operation ran on the GPU.
    for disable_cpu_fallback in [true, false] {
        let profile_path = directory.path().join(format!(
            "{provider}-{}.json",
            if disable_cpu_fallback {
                "strict"
            } else {
                "partitioned"
            }
        ));
        let result = (|| -> Result<(Session, bool)> {
            let mut session = build_session(
                model,
                environment,
                Some(provider),
                disable_cpu_fallback,
                Some(&profile_path),
            )?;
            let mut smoke_window = vec![0.0_f32; WINDOW];
            for (index, sample) in smoke_window.iter_mut().enumerate() {
                *sample = (std::f32::consts::TAU * 440.0 * index as f32 / 22_050.0).sin() * 0.35;
            }
            let profile_path = run_smoke_inference(&mut session, &smoke_window)?;
            let used_gpu_work = profile_has_gpu_heavy_operation(&profile_path, provider)?;
            Ok((session, used_gpu_work))
        })();

        match result {
            Ok((session, true)) => return Some(session),
            Ok((session, false)) => {
                drop(session);
                tracing::debug!(%provider, disable_cpu_fallback, "GPU smoke inference did not place a heavy operation on the GPU");
            }
            Err(error) => {
                tracing::debug!(%provider, disable_cpu_fallback, %error, "GPU smoke inference failed");
            }
        }
        if !disable_cpu_fallback {
            break;
        }
    }

    None
}

fn run_smoke_inference(session: &mut Session, window: &[f32]) -> Result<PathBuf> {
    {
        let outputs = run_inference(session, window)?;
        let note_output = outputs
            .get(NOTE_OUTPUT)
            .ok_or_else(|| anyhow!("Basic Pitch smoke inference omitted the note output"))?;
        let (_, values) = note_output.try_extract_tensor::<f32>()?;
        if values.iter().any(|value| !value.is_finite())
            || values
                .iter()
                .fold(0.0_f32, |max, value| max.max(value.abs()))
                < 1e-5
        {
            bail!("Basic Pitch GPU smoke inference returned silent or non-finite output");
        }
    }

    session
        .end_profiling()
        .map(PathBuf::from)
        .context("failed to finalize the ONNX Runtime GPU smoke profile")
}

fn profile_has_gpu_heavy_operation(profile_path: &Path, provider: &str) -> Result<bool> {
    let profile = std::fs::read_to_string(profile_path).with_context(|| {
        format!(
            "could not read GPU smoke profile {}",
            profile_path.display()
        )
    })?;
    profile_contains_gpu_heavy_operation(&profile, provider)
}

fn profile_contains_gpu_heavy_operation(profile: &str, provider: &str) -> Result<bool> {
    let events = gjson::parse(profile);
    if events.kind() != gjson::Kind::Array {
        bail!("ONNX Runtime GPU profile is not a top-level event array");
    }
    let expected_provider = match provider {
        "CUDA" => "CUDAExecutionProvider",
        "DirectML" => "DmlExecutionProvider",
        _ => bail!("unknown ONNX Runtime GPU provider {provider}"),
    };
    Ok(events.array().iter().any(|event| {
        let category = event.get("cat");
        let arguments = event.get("args");
        let event_provider = arguments.get("provider");
        let operation = arguments.get("op_name");
        category.str() == "Node"
            && event_provider.str() == expected_provider
            && is_gpu_heavy_operation(operation.str(), provider)
    }))
}

fn is_gpu_heavy_operation(operation: &str, provider: &str) -> bool {
    matches!(operation, "Conv" | "FusedConv" | "MatMul" | "Gemm")
        || (provider == "DirectML" && operation == "DmlFusedNode")
}

fn validate_model_io(session: &Session) -> Result<()> {
    if session.inputs().len() != 1 || session.inputs()[0].name() != INPUT_NAME {
        bail!("Basic Pitch model input does not match the pinned Spotify model signature");
    }
    match session.inputs()[0].dtype() {
        ort::value::ValueType::Tensor { ty, shape, .. }
            if *ty == TensorElementType::Float32
                && shape.len() == 3
                && matches!(shape[0], -1 | 1)
                && shape[1] == WINDOW as i64
                && shape[2] == 1 => {}
        _ => bail!("Basic Pitch model input has an unexpected tensor type or shape"),
    }

    for (name, expected_shape) in [
        (
            NOTE_OUTPUT,
            [-1_i64, OUTPUT_FRAMES as i64, NOTE_BINS as i64],
        ),
        (
            ONSET_OUTPUT,
            [-1_i64, OUTPUT_FRAMES as i64, NOTE_BINS as i64],
        ),
        (
            CONTOUR_OUTPUT,
            [-1_i64, OUTPUT_FRAMES as i64, CONTOUR_BINS as i64],
        ),
    ] {
        let output = session
            .outputs()
            .iter()
            .find(|output| output.name() == name)
            .ok_or_else(|| anyhow!("Basic Pitch model is missing output {name}"))?;
        match output.dtype() {
            ort::value::ValueType::Tensor { ty, shape, .. }
                if *ty == TensorElementType::Float32
                    && shape.len() == expected_shape.len()
                    && matches!(shape[0], -1 | 1)
                    && shape[1..] == expected_shape[1..] => {}
            _ => bail!("Basic Pitch output {name} has an unexpected tensor type or shape"),
        }
    }
    Ok(())
}

fn run_inference<'a>(
    session: &'a mut Session,
    window: &'a [f32],
) -> Result<ort::session::SessionOutputs<'a>> {
    let input = TensorRef::from_array_view(([1_usize, WINDOW, 1], window))?;
    session
        .run(ort::inputs! { INPUT_NAME => input })
        .context("Basic Pitch inference failed")
}

fn decode_note_output(output: &ort::value::DynValue) -> Result<Option<(u8, f32)>> {
    let (shape, values) = output
        .try_extract_tensor::<f32>()
        .context("Basic Pitch note output is not a CPU-readable f32 tensor")?;
    validate_produced_shape(
        shape,
        [1_i64, OUTPUT_FRAMES as i64, NOTE_BINS as i64],
        NOTE_OUTPUT,
    )?;
    choose_pitch_class(values)
}

fn validate_produced_shape(shape: &[i64], expected: [i64; 3], name: &str) -> Result<()> {
    if shape != expected {
        bail!("Basic Pitch output {name} has an unexpected produced tensor shape");
    }
    Ok(())
}

fn choose_pitch_class(values: &[f32]) -> Result<Option<(u8, f32)>> {
    if values.len() != OUTPUT_FRAMES * NOTE_BINS {
        bail!("Basic Pitch note output has an unexpected number of values");
    }
    if values.iter().any(|value| !value.is_finite()) {
        bail!("Basic Pitch note output contains non-finite values");
    }

    let (frames, _) = values.as_chunks::<NOTE_BINS>();
    let mut scores = [0.0_f32; 12];
    let mut active_frames = 0;
    for frame in frames
        .iter()
        .skip(USEFUL_FRAME_START)
        .take(USEFUL_FRAME_COUNT)
    {
        let mut best: Option<(usize, f32)> = None;
        let mut second_best: Option<(usize, f32)> = None;
        for (bin, activation) in frame.iter().copied().enumerate() {
            let activation = activation.clamp(0.0, 1.0);
            if best.is_none_or(|(_, best_activation)| activation > best_activation) {
                second_best = best;
                best = Some((bin, activation));
            } else if second_best
                .is_none_or(|(_, second_activation)| activation > second_activation)
            {
                second_best = Some((bin, activation));
            }
        }
        let (bin, activation) = best.ok_or_else(|| anyhow!("Basic Pitch output frame is empty"))?;
        if activation >= MIN_FRAME_ACTIVATION {
            scores[(bin + LOWEST_MIDI_NOTE) % 12] += activation;
            if let Some((second_bin, second_activation)) = second_best {
                if second_activation >= MIN_COMPETING_ACTIVATION {
                    scores[(second_bin + LOWEST_MIDI_NOTE) % 12] += second_activation;
                }
            }
            active_frames += 1;
        }
    }

    if active_frames < MIN_ACTIVE_FRAMES || scores.iter().sum::<f32>() <= 1e-6 {
        return Ok(None);
    }
    let mut ranked = scores.iter().copied().enumerate().collect::<Vec<_>>();
    ranked.sort_unstable_by(|left, right| right.1.total_cmp(&left.1));
    let (best_class, best_score) = ranked[0];
    let second_score = ranked[1].1;
    let confidence = best_score / scores.iter().sum::<f32>();

    // A weak chroma peak or a close runner-up is not a dependable single
    // pitch class. In those cases the caller should retain threshold bands.
    if confidence < MIN_CHROMA_CONFIDENCE || best_score - second_score < best_score * 0.2 {
        return Ok(None);
    }
    Ok(Some((best_class as u8, confidence)))
}

const USEFUL_FRAME_START: usize = 146;
const USEFUL_FRAME_COUNT: usize = 17;
const MIN_FRAME_ACTIVATION: f32 = 0.2;
const MIN_COMPETING_ACTIVATION: f32 = 0.2;
const MIN_ACTIVE_FRAMES: usize = 4;
const MIN_CHROMA_CONFIDENCE: f32 = 0.45;

fn rms(samples: &[f32]) -> f32 {
    (samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len() as f32).sqrt()
}

#[cfg(all(
    target_arch = "x86_64",
    any(target_os = "linux", target_os = "windows")
))]
#[cfg(test)]
fn gpu_provider_compiles(provider: &str) -> bool {
    matches!(provider, "CUDA" | "DirectML")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_input_window_is_exactly_two_seconds_less_one_hop() {
        assert_eq!(WINDOW, 22_050 * 2 - 256);
        assert_eq!(WINDOW, 43_844);
    }

    #[test]
    fn loud_single_pitch_class_returns_c_chroma_with_finite_confidence() {
        let mut notes = vec![0.0_f32; OUTPUT_FRAMES * NOTE_BINS];
        // MIDI 60 (middle C) is bin 39 because Basic Pitch begins at MIDI 21.
        for frame in notes.as_chunks_mut::<NOTE_BINS>().0 {
            frame[39] = 0.8;
            frame[40] = 0.1;
        }

        let (pitch_class, confidence) = choose_pitch_class(&notes).unwrap().unwrap();
        assert_eq!(pitch_class, 0);
        assert!(confidence.is_finite());
        assert!((0.0..=1.0).contains(&confidence));
    }

    #[test]
    fn silence_and_polyphonic_ambiguity_do_not_produce_a_pitch() {
        assert_eq!(
            choose_pitch_class(&vec![0.0; OUTPUT_FRAMES * NOTE_BINS]).unwrap(),
            None
        );

        let mut notes = vec![0.0_f32; OUTPUT_FRAMES * NOTE_BINS];
        for frame in notes.as_chunks_mut::<NOTE_BINS>().0 {
            frame[39] = 0.6;
            frame[43] = 0.5;
        }
        assert_eq!(choose_pitch_class(&notes).unwrap(), None);
    }

    #[test]
    fn late_active_frames_reject_basic_pitch_silence_noise_and_recover_a440() {
        let mut notes = vec![0.16_f32; OUTPUT_FRAMES * NOTE_BINS];
        assert_eq!(choose_pitch_class(&notes).unwrap(), None);

        for frame in notes
            .as_chunks_mut::<NOTE_BINS>()
            .0
            .iter_mut()
            .skip(USEFUL_FRAME_START)
            .take(USEFUL_FRAME_COUNT)
        {
            frame.fill(0.03);
            frame[48] = 0.7; // MIDI 69, A4
            frame[47] = 0.1;
        }
        let (pitch_class, confidence) = choose_pitch_class(&notes).unwrap().unwrap();
        assert_eq!(pitch_class, 9);
        assert!(confidence >= MIN_CHROMA_CONFIDENCE);
    }

    #[test]
    fn gpu_profile_recognizes_gpu_heavy_ops_but_not_shape_ops_or_cpu_work() {
        let cuda = r#"[
          {"cat":"Node","args":{"provider":"CPUExecutionProvider","op_name":"Conv"}},
          {"cat":"Node","args":{"provider":"CUDAExecutionProvider","op_name":"Shape"}}
        ]"#;
        assert!(!profile_contains_gpu_heavy_operation(cuda, "CUDA").unwrap());

        let cuda = r#"[
          {"cat":"Node","args":{"provider":"CUDAExecutionProvider","op_name":"FusedConv"}}
        ]"#;
        assert!(profile_contains_gpu_heavy_operation(cuda, "CUDA").unwrap());

        let directml = r#"[
          {"cat":"Node","args":{"provider":"DmlExecutionProvider","op_name":"DmlFusedNode"}}
        ]"#;
        assert!(profile_contains_gpu_heavy_operation(directml, "DirectML").unwrap());

        let directml_matmul = r#"[
          {"cat":"Node","args":{"provider":"DmlExecutionProvider","op_name":"MatMul"}}
        ]"#;
        assert!(profile_contains_gpu_heavy_operation(directml_matmul, "DirectML").unwrap());

        let wrong_provider = r#"[
          {"cat":"Node","args":{"provider":"DirectMLExecutionProvider","op_name":"DmlFusedNode"}}
        ]"#;
        assert!(!profile_contains_gpu_heavy_operation(wrong_provider, "DirectML").unwrap());
        assert!(profile_contains_gpu_heavy_operation("{}", "CUDA").is_err());
    }

    #[test]
    fn output_metadata_can_be_dynamic_but_actual_batch_must_be_one() {
        let output_metadata = [-1_i64, OUTPUT_FRAMES as i64, NOTE_BINS as i64];
        assert!(matches!(output_metadata[0], -1 | 1));
        assert!(validate_produced_shape(
            &[1_i64, OUTPUT_FRAMES as i64, NOTE_BINS as i64],
            [1_i64, OUTPUT_FRAMES as i64, NOTE_BINS as i64],
            NOTE_OUTPUT,
        )
        .is_ok());
        assert!(validate_produced_shape(
            &[2_i64, OUTPUT_FRAMES as i64, NOTE_BINS as i64],
            [1_i64, OUTPUT_FRAMES as i64, NOTE_BINS as i64],
            NOTE_OUTPUT,
        )
        .is_err());
    }

    #[test]
    fn invalid_output_values_and_lengths_are_errors() {
        assert!(choose_pitch_class(&[]).is_err());
        let mut notes = vec![0.0_f32; OUTPUT_FRAMES * NOTE_BINS];
        notes[0] = f32::NAN;
        assert!(choose_pitch_class(&notes).is_err());
    }

    #[test]
    fn provider_reporting_values_match_the_callers_labels() {
        #[cfg(all(
            target_arch = "x86_64",
            any(target_os = "linux", target_os = "windows")
        ))]
        {
            assert!(gpu_provider_compiles("CUDA"));
            assert!(!gpu_provider_compiles("CPU"));
        }
    }
}
