use super::{models, stems::RATE, Bus, Controller, Mode, TappedSource};
use crate::bandmix::stream::StemAudio;
use rodio::{buffer::SamplesBuffer, DeviceSinkBuilder, Player as Sink};
use std::{
    f32::consts::TAU,
    sync::{atomic::AtomicU64, Arc},
    thread,
    time::{Duration, Instant},
};

/// Identical local audio through WASAPI, with the stem job using an independent
/// decoder. The Windows harness samples CPU/working set for the timed interval.
#[test]
#[ignore = "requires pinned assets in a disposable cache and real Windows audio output"]
fn stem_playback_budget_fixture() -> anyhow::Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter("warn,bandmix::reactive=debug")
        .try_init();
    let root = std::env::var_os("BANDMIX_STEM_TEST_CACHE")
        .ok_or_else(|| anyhow::anyhow!("Set BANDMIX_STEM_TEST_CACHE"))?;
    let active = std::env::var("BANDMIX_STEM_TEST_MODE").as_deref() == Ok("stems");
    let fixture = std::env::var_os("BANDMIX_STEM_TEST_PCM");
    let is_real = fixture.is_some();
    let source = match fixture {
        Some(path) => read_pcm_fixture(std::path::Path::new(&path))?,
        None => synthetic_pcm(),
    };
    let audio = StemAudio::from_completed_fixture(&wave(&source))?;
    let mut input = Vec::with_capacity(source.len());
    input.extend(source.iter().map(|&sample| f32::from(sample) / 32768.0));

    let bus = Arc::new(Bus::default());
    let mut controller = Controller {
        bus: Arc::clone(&bus),
        mode: Mode::Off,
        worker: None,
        model: active.then(|| {
            models::Controller::start(root.into(), Arc::clone(&bus), models::Kind::Stems).unwrap()
        }),
    };
    let mode = if active { Mode::Stems } else { Mode::Off };
    controller.configure(mode);
    if active {
        let warm = Instant::now();
        while !bus.model_ready() && warm.elapsed() < Duration::from_secs(90) {
            anyhow::ensure!(!bus.status().contains("unavailable"), "{}", bus.status());
            thread::sleep(Duration::from_millis(30));
        }
        anyhow::ensure!(bus.model_ready(), "{}", bus.status());
    }
    let stream = DeviceSinkBuilder::from_default_device()?.open_stream()?;
    let sink = Sink::connect_new(stream.mixer());
    sink.set_volume(0.002);
    let source = SamplesBuffer::new(
        std::num::NonZero::new(2).unwrap(),
        std::num::NonZero::new(RATE).unwrap(),
        input,
    );
    let source_id = 1;
    sink.pause();
    sink.append(TappedSource::new(
        source,
        Arc::clone(&bus),
        Arc::new(AtomicU64::new(source_id)),
        Duration::ZERO,
    ));
    sink.play();

    let start = Instant::now();
    let mut last = Duration::ZERO;
    let mut last_move = start;
    let mut pause_at = None;
    let mut previous_cues = [0.0_f32; 4];
    let mut minimum = [f32::INFINITY; 4];
    let mut maximum = [f32::NEG_INFINITY; 4];
    let mut distinct_activity = 0_u64;
    let mut max_plateau = Duration::ZERO;
    println!("stem_fixture_started mode={mode:?}");
    while !sink.empty() && start.elapsed() < Duration::from_secs(50) {
        let position = sink.get_pos();
        if position >= Duration::from_secs(13) && pause_at.is_none() {
            sink.pause();
            assert_eq!(
                bus.playback_cues(source_id, position, false, Some(&audio)),
                Default::default()
            );
            thread::sleep(Duration::from_millis(180));
            assert!(position.abs_diff(sink.get_pos()) < Duration::from_millis(140));
            sink.play();
            pause_at = Some(position);
            last_move = Instant::now();
        }
        if last != position {
            max_plateau = max_plateau.max(last_move.elapsed());
            last_move = Instant::now();
            last = position;
        }
        let cues = bus.playback_cues(source_id, position, true, Some(&audio));
        if let Some(stems) = cues.stems {
            for i in 0..4 {
                minimum[i] = minimum[i].min(stems[i]);
                maximum[i] = maximum[i].max(stems[i]);
            }
            let changed = previous_cues
                .iter()
                .zip(stems)
                .filter(|(old, new)| (**old - *new).abs() > 0.015)
                .count();
            if changed > 0 && changed < 4 {
                distinct_activity += 1;
            }
            previous_cues = stems;
        }
        if !active {
            assert!(cues.stems.is_none() && !cues.stem_fallback);
        }
        thread::sleep(Duration::from_millis(25));
    }
    let (eligible, selected, first) = bus.stems.test_coverage();
    println!("stem_fixture_complete mode={mode:?} post_grace_eligible={eligible} post_grace_selected={selected} first_stem_ms={:?} max_plateau_ms={} wall_ms={}",
        first.map(|gap| gap.as_millis()), max_plateau.as_millis(), start.elapsed().as_millis());
    assert!(sink.empty() && pause_at.is_some() && start.elapsed() >= Duration::from_secs(34));
    assert!(max_plateau < Duration::from_millis(350));
    if active {
        println!("stem_fixture_activity min={minimum:?} max={maximum:?} distinct_ticks={distinct_activity}");
        assert!(
            eligible > 800 && 10 * selected >= 9 * eligible,
            "too much mix fallback"
        );
        if is_real {
            assert!(minimum
                .iter()
                .zip(maximum)
                .all(|(min, max)| max - *min > 0.025));
        } else {
            // The generated waveform exercises numerical stability but its pure
            // sine tones are not reliable labeled vocal or bass examples.
            assert!(
                minimum
                    .iter()
                    .zip(maximum)
                    .filter(|(min, max)| *max - **min > 0.025)
                    .count()
                    >= 2
            );
        }
        assert!(distinct_activity > 30);
        assert!(
            first.is_some_and(|gap| gap <= Duration::from_secs(4)),
            "warm startup exceeded grace"
        );
        controller.configure(Mode::Off);
        let cleanup = Instant::now();
        let path = std::env::var_os("BANDMIX_STEM_TEST_CACHE").unwrap();
        let path = std::path::Path::new(&path);
        while super::stems::cached(path) && cleanup.elapsed() < Duration::from_secs(10) {
            thread::sleep(Duration::from_millis(50));
        }
        assert!(!super::stems::cached(path), "model cleanup not complete");
        assert!(path.join("onnxruntime.dll").is_file());
        println!("stem_fixture_cleanup model_removed=true runtime_retained=true");
    }
    Ok(())
}

fn read_pcm_fixture(path: &std::path::Path) -> anyhow::Result<Vec<i16>> {
    use std::io::Read;
    const MAX_BYTES: u64 = 40 * RATE as u64 * 4;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() >= 34 * RATE as usize * 4
            && bytes.len() as u64 <= MAX_BYTES
            && bytes.len().is_multiple_of(4),
        "expected 34-40 seconds of stereo s16le PCM at 44.1 kHz"
    );
    Ok(bytes
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(i16::from_le_bytes)
        .collect())
}

fn synthetic_pcm() -> Vec<i16> {
    (0..35 * RATE)
        .flat_map(|i| {
            let t = i as f32 / RATE as f32;
            let decay = (-30.0 * (t * 2.0).fract()).exp();
            let drums = (TAU * 63.0 * t).sin() * decay * 0.6;
            let bass = (TAU * 97.0 * t).sin() * (TAU * 1.5 * t).sin().abs() * 0.2;
            let vocals = (TAU * 293.0 * t + 0.2 * (TAU * 4.0 * t).sin()).sin() * 0.1;
            let keys = ((TAU * 523.25 * t).sin() + (TAU * 659.25 * t).sin()) * 0.04;
            [
                (drums + bass + vocals + keys),
                (drums + bass + 0.75 * vocals + keys),
            ]
            .map(|s| (s.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16)
        })
        .collect()
}

fn wave(data: &[i16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(44 + data.len() * 2);
    let payload = (data.len() * 2) as u32;
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + payload).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&[1, 0, 2, 0]);
    bytes.extend_from_slice(&RATE.to_le_bytes());
    bytes.extend_from_slice(&(RATE * 4).to_le_bytes());
    bytes.extend_from_slice(&[4, 0, 16, 0]);
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&payload.to_le_bytes());
    for sample in data {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}
