//! Microphone capture and the mouth level it drives: a voice-activity model gates an
//! envelope follower, and a first-formant estimate shapes how open the mouth looks.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use silero_vad_crs::SileroVad;

// ---- Stream tuning ----------------------------------------------------------------------

/// The VAD's native rate; capture is brought down to it for all analysis.
const VAD_RATE: u32 = 16_000;
/// How often the manager checks for device requests and stream health.
const POLL: Duration = Duration::from_millis(250);
/// Wait before retrying a device that failed to open, and the first wait before reopening
/// one that delivered no audio; that wait doubles per silent stream up to
/// `SILENT_REOPEN_MAX`, since a device that never captures will not start on a reopen.
const REOPEN_DELAY: Duration = Duration::from_secs(2);
const SILENT_REOPEN_MAX: Duration = Duration::from_secs(30);
/// A capture stream that has errored or stopped delivering this long is rebuilt: devices
/// vanish on unplug, sleep/resume or a default-device change, and some backends report
/// that only by going silent.
const STALE_STREAM: Duration = Duration::from_secs(2);
/// Capture chunks queued for the VAD thread before new ones are dropped.
const VAD_QUEUE: usize = 8;
/// ALSA lists these output and conversion plugins as inputs; they never capture a mic.
const PLAYBACK_PLUGINS: &[&str] = &[
    "Default ALSA Output",
    "Discard all samples",
    "Open Sound System",
    "Rate Converter Plugin",
    "Plugin using",
];

// ---- Mouth level tuning -----------------------------------------------------------------

/// Samples kept for formant analysis, and how many of the latest are analysed.
const HISTORY: usize = 1024;
const ANALYSIS_WINDOW: usize = 512;
/// VAD probability above which audio counts as speech.
const SPEECH_THRESHOLD: f32 = 0.5;
/// Envelope time constants in seconds: opening, closing, and the vowel shape's response.
const ATTACK_S: f32 = 0.015;
const RELEASE_S: f32 = 0.030;
const SHAPE_S: f32 = 0.03;
/// Time constant of the loudness peak the level is normalized against.
const PEAK_DECAY_S: f32 = 4.0;
/// Rate the noise floor creeps up per callback when the signal sits above it.
const FLOOR_RISE: f32 = 0.0008;
/// Speech quieter than this multiple of the noise floor (or the absolute minimum) is
/// treated as silence.
const GATE_OVER_FLOOR: f32 = 2.5;
const GATE_MIN: f32 = 0.002;
/// Fraction of the recent peak that already reads as a fully open mouth.
const PEAK_HEADROOM: f32 = 0.8;

// ---- Formant tuning ---------------------------------------------------------------------

/// Spectrum scanned for the formant estimate, and the band F1 lives in.
const SCAN_HZ: (f32, f32) = (250.0, 7000.0);
const SCAN_STEP_HZ: f32 = 62.5;
const F1_MAX_HZ: f32 = 1200.0;
/// Openness at F1 = `OPEN_AT_HZ`, growing by `OPEN_PER_HZ` per Hz above it.
const OPEN_BASE: f32 = 0.45;
const OPEN_AT_HZ: f32 = 300.0;
const OPEN_PER_HZ: f32 = 0.001;

// ---- Devices ----------------------------------------------------------------------------

pub fn read(level: &AtomicU32) -> f32 {
    f32::from_bits(level.load(Ordering::Relaxed))
}

fn store(level: &AtomicU32, value: f32) {
    level.store(value.to_bits(), Ordering::Relaxed);
}

fn display(device: &cpal::Device, host: &str) -> Option<String> {
    let description = device.description().ok()?;
    Some(format!("{} ({host})", description.name()))
}

/// Input devices that can capture, by the names `Settings::mic` stores.
pub fn devices() -> Vec<String> {
    let host = cpal::default_host();
    let host_name = host.id().name().to_string();

    let mut list: Vec<String> = host
        .input_devices()
        .map(|devices| {
            devices
                .filter(supports_capture)
                .filter_map(|device| display(&device, &host_name))
                .filter(|name| !PLAYBACK_PLUGINS.iter().any(|plugin| name.contains(plugin)))
                .collect()
        })
        .unwrap_or_default();

    list.sort();
    list.dedup();
    list
}

fn supports_capture(device: &cpal::Device) -> bool {
    device
        .supported_input_configs()
        .is_ok_and(|mut ranges| ranges.any(|range| supported_format(range.sample_format())))
}

fn supported_format(format: cpal::SampleFormat) -> bool {
    matches!(
        format,
        cpal::SampleFormat::F32 | cpal::SampleFormat::I16 | cpal::SampleFormat::U16
    )
}

// ---- Capture ----------------------------------------------------------------------------

/// The capture device in use, kept open and rebuilt by a background thread.
pub struct Mic {
    level: Arc<AtomicU32>,
    requests: Sender<Option<String>>,
    error: Arc<Mutex<Option<String>>>,
}

impl Mic {
    pub fn start(initial: Option<String>) -> Self {
        let level = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let (requests, rx) = mpsc::channel();
        let error = Arc::new(Mutex::new(None));

        let (worker_level, worker_error) = (level.clone(), error.clone());
        std::thread::spawn(move || manage(&rx, &worker_level, initial, &worker_error));

        Self {
            level,
            requests,
            error,
        }
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|error| error.clone())
    }

    /// Mouth openness 0..=1, as `f32` bits; read it with `read`.
    pub fn level(&self) -> Arc<AtomicU32> {
        self.level.clone()
    }

    pub fn select(&self, device: Option<String>) {
        let _ = self.requests.send(device);
    }
}

/// Liveness of one capture stream, written by its callbacks and read by `manage`.
struct Health {
    failed: AtomicBool,
    /// Whether any data callback has run.
    delivered: AtomicBool,
    /// Milliseconds since `epoch` at the last data callback.
    beat: AtomicU64,
    epoch: Instant,
}

impl Health {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            failed: AtomicBool::new(false),
            delivered: AtomicBool::new(false),
            beat: AtomicU64::new(0),
            epoch: Instant::now(),
        })
    }

    fn mark(&self) {
        let now = self.epoch.elapsed().as_millis() as u64;
        self.beat.store(now, Ordering::Relaxed);
        self.delivered.store(true, Ordering::Relaxed);
    }

    fn delivered(&self) -> bool {
        self.delivered.load(Ordering::Relaxed)
    }

    fn dead(&self) -> bool {
        let now = self.epoch.elapsed().as_millis() as u64;
        let silent = now.saturating_sub(self.beat.load(Ordering::Relaxed));
        self.failed.load(Ordering::Relaxed) || silent > STALE_STREAM.as_millis() as u64
    }
}

/// Keeps a stream open on the desired device, switching on request and rebuilding one
/// that died. The level is only written by a live stream, so it is zeroed whenever there
/// is none: otherwise the mouth would freeze at its last openness.
fn manage(
    requests: &Receiver<Option<String>>,
    level: &Arc<AtomicU32>,
    mut desired: Option<String>,
    error: &Mutex<Option<String>>,
) {
    let mut stream: Option<(cpal::Stream, Arc<Health>)> = None;
    let mut retry_at = Instant::now();
    // Consecutive streams on this device that died without delivering any audio.
    let mut silent: u32 = 0;
    let report = |text: Option<String>| {
        if let Ok(mut slot) = error.lock() {
            *slot = text;
        }
    };

    loop {
        match requests.recv_timeout(POLL) {
            Ok(next) => {
                if next != desired {
                    desired = next;
                    stream = None;
                    store(level, 0.0);
                    retry_at = Instant::now();
                    silent = 0;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        if let Some((_, health)) = &stream {
            if health.dead() {
                if health.delivered() {
                    log!("mic: stream lost, reopening");
                    silent = 0;
                    retry_at = Instant::now();
                } else {
                    silent = silent.saturating_add(1);
                    let wait = REOPEN_DELAY
                        .saturating_mul(1 << (silent - 1).min(8))
                        .min(SILENT_REOPEN_MAX);
                    log!(
                        "mic: no audio from {desired:?}, reopening in {}s",
                        wait.as_secs()
                    );
                    report(Some(match &desired {
                        Some(name) => format!("Microphone \"{name}\" delivers no audio"),
                        None => "Default microphone delivers no audio".to_owned(),
                    }));
                    retry_at = Instant::now() + wait;
                }
                stream = None;
                store(level, 0.0);
            } else if silent > 0 && health.delivered() {
                silent = 0;
                report(None);
            }
        }

        if stream.is_none() && Instant::now() >= retry_at {
            let health = Health::new();
            stream = build(desired.as_deref(), level, &health).map(|built| (built, health));
            if stream.is_none() {
                report(Some(match &desired {
                    Some(name) => format!("Microphone \"{name}\" unavailable"),
                    None => "No microphone found".to_owned(),
                }));
                log!("mic: cannot open {desired:?}, retrying");
                retry_at = Instant::now() + REOPEN_DELAY;
            } else if silent == 0 {
                // A silent device keeps its error until it actually delivers.
                report(None);
            }
        }
    }
}

fn candidate_rates(ranges: &[cpal::SupportedStreamConfigRange]) -> Vec<u32> {
    let supported = |rate: u32| {
        ranges
            .iter()
            .any(|range| range.min_sample_rate() <= rate && rate <= range.max_sample_rate())
    };

    // Order matters: the first rate that actually opens wins. Some ALSA plugins advertise
    // absurd ranges (down to 1 Hz), so sort nothing and clamp the fallbacks to sane values.
    let mut rates: Vec<u32> = Vec::new();
    for rate in [VAD_RATE, cpal::SAMPLE_RATE_48K, cpal::SAMPLE_RATE_CD] {
        if supported(rate) && !rates.contains(&rate) {
            rates.push(rate);
        }
    }

    for range in ranges {
        for rate in [range.max_sample_rate(), range.min_sample_rate()] {
            let rate = rate.clamp(8_000, 96_000);
            if !rates.contains(&rate) {
                rates.push(rate);
            }
        }
    }

    rates
}

/// Opens `target` (or the default device) at the first rate and format that works.
fn build(
    target: Option<&str>,
    level: &Arc<AtomicU32>,
    health: &Arc<Health>,
) -> Option<cpal::Stream> {
    let host = cpal::default_host();
    let host_name = host.id().name().to_string();

    let (device, resolved) = if let Some(wanted) = target {
        let device = host
            .input_devices()
            .ok()?
            .find(|device| display(device, &host_name).as_deref() == Some(wanted))?;
        (device, wanted.to_owned())
    } else {
        let device = host.default_input_device()?;
        let name = display(&device, &host_name).unwrap_or_else(|| "system default".to_owned());
        (device, name)
    };

    let ranges: Vec<cpal::SupportedStreamConfigRange> = device
        .supported_input_configs()
        .ok()?
        .filter(|range| supported_format(range.sample_format()))
        .collect();

    if ranges.is_empty() {
        return None;
    }

    // WASAPI shared mode typically refuses anything but the mix rate, and ALSA/Pulse will
    // resample anything. Try each candidate and keep the first that actually opens.
    for rate in candidate_rates(&ranges) {
        for range in ranges
            .iter()
            .filter(|range| range.min_sample_rate() <= rate && rate <= range.max_sample_rate())
        {
            let config = range.with_sample_rate(rate);

            let stream = match config.sample_format() {
                cpal::SampleFormat::F32 => {
                    build_for::<f32>(&device, &config, level.clone(), health, |sample| sample)
                }
                cpal::SampleFormat::I16 => {
                    build_for::<i16>(&device, &config, level.clone(), health, |sample| {
                        f32::from(sample) / 32768.0
                    })
                }
                cpal::SampleFormat::U16 => {
                    build_for::<u16>(&device, &config, level.clone(), health, |sample| {
                        (f32::from(sample) - 32768.0) / 32768.0
                    })
                }
                _ => None,
            };

            if let Some(stream) = stream {
                log!(
                    "mic: {resolved} @ {rate} Hz, {} ch, {:?}",
                    config.channels(),
                    config.sample_format()
                );
                return Some(stream);
            }
        }
    }

    None
}

/// Builds the capture stream and its VAD thread. The data callback mixes to mono,
/// downsamples to `VAD_RATE`, and turns the speech-gated envelope and vowel shape into the
/// level.
fn build_for<T: cpal::SizedSample + 'static>(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
    level: Arc<AtomicU32>,
    health: &Arc<Health>,
    convert: fn(T) -> f32,
) -> Option<cpal::Stream> {
    let beat = health.clone();
    let failure = health.clone();
    let channels = config.channels() as usize;
    let capture_rate = config.sample_rate() as f32;
    let analysis_rate = capture_rate.min(VAD_RATE as f32);

    let speech = Arc::new(AtomicU32::new(1.0f32.to_bits()));
    let vad = VadFeed::spawn(analysis_rate as usize, speech.clone());

    let mut envelope = 0.0f32;
    let mut floor = 1e-4f32;
    let mut peak = 0.01f32;
    let mut shape = 1.0f32;
    let mut history: Vec<f32> = Vec::with_capacity(HISTORY);
    let mut mono = Vec::with_capacity(2048);
    let mut block: Vec<f32> = Vec::with_capacity(HISTORY);
    let mut downsample = Downsample::new(capture_rate);

    let stream = device
        .build_input_stream(
            config.config(),
            move |data: &[T], _| {
                beat.mark();
                let frames = data.len() / channels.max(1);
                if frames == 0 {
                    return;
                }

                let mut sum = 0.0f32;
                mono.clear();
                for frame in data.chunks_exact(channels.max(1)) {
                    let mixed: f32 = frame.iter().map(|value| convert(*value)).sum();
                    let sample = mixed / channels as f32;
                    mono.push(sample);
                    sum += sample * sample;
                }

                // One non-finite sample from a misbehaving driver would otherwise poison
                // the floor, peak and envelope for the rest of the stream.
                if !sum.is_finite() {
                    return;
                }

                downsample.process(&mono, &mut block);
                if block.is_empty() {
                    return;
                }

                let speech = read(&speech) > SPEECH_THRESHOLD;
                vad.send(&block);

                let rms = (sum / frames as f32).sqrt();
                let dt = block.len() as f32 / analysis_rate;
                floor = if rms < floor {
                    rms
                } else {
                    floor + (rms - floor) * FLOOR_RISE
                };

                history.extend_from_slice(&block);
                if history.len() > HISTORY {
                    let excess = history.len() - HISTORY;
                    history.drain(..excess);
                }

                if speech && history.len() >= ANALYSIS_WINDOW {
                    let window = &history[history.len() - ANALYSIS_WINDOW..];
                    let target = vowel_openness(window, analysis_rate);
                    shape += (target - shape) * (1.0 - (-dt / SHAPE_S).exp());
                }

                let gate = (floor * GATE_OVER_FLOOR).max(GATE_MIN);
                let target = if speech && rms > gate { rms } else { 0.0 };

                let tau = if target > envelope {
                    ATTACK_S
                } else {
                    RELEASE_S
                };
                envelope += (target - envelope) * (1.0 - (-dt / tau).exp());

                let decay = (-dt / PEAK_DECAY_S).exp();
                peak = envelope.max(peak * decay).max(0.005);

                let out = (envelope / (peak * PEAK_HEADROOM)).clamp(0.0, 1.0) * shape;
                store(&level, out.clamp(0.0, 1.0));
            },
            move |error| {
                log!("mic: {error}");
                failure.failed.store(true, Ordering::Relaxed);
            },
            None,
        )
        .ok()?;

    stream.play().ok()?;
    Some(stream)
}

/// Hands capture blocks to a voice-activity thread through a fixed pool of buffers that the
/// thread returns, so the capture callback never allocates or frees.
struct VadFeed {
    chunks: SyncSender<Vec<f32>>,
    pool: Receiver<Vec<f32>>,
    spares: SyncSender<Vec<f32>>,
}

impl VadFeed {
    /// Starts the thread, which stores each block's speech probability in `speech`. It
    /// ends when the feed is dropped.
    fn spawn(rate: usize, speech: Arc<AtomicU32>) -> Self {
        let (chunks, received) = mpsc::sync_channel::<Vec<f32>>(VAD_QUEUE);
        let (spares, pool) = mpsc::sync_channel(VAD_QUEUE + 1);
        for _ in 0..=VAD_QUEUE {
            let _ = spares.try_send(Vec::with_capacity(HISTORY));
        }

        let returned = spares.clone();
        std::thread::spawn(move || {
            let Ok(mut vad) = SileroVad::with_sample_rate(rate) else {
                return;
            };
            while let Ok(chunk) = received.recv() {
                if let Ok(probabilities) = vad.push(&chunk)
                    && let Some(probability) = probabilities.last()
                {
                    store(&speech, *probability);
                }
                let _ = returned.try_send(chunk);
            }
        });

        Self {
            chunks,
            pool,
            spares,
        }
    }

    /// Queues a copy of `block`, or drops it while the thread is behind.
    fn send(&self, block: &[f32]) {
        let Ok(mut chunk) = self.pool.try_recv() else {
            return;
        };
        chunk.clear();
        chunk.extend_from_slice(block);
        if let Err(mpsc::TrySendError::Full(chunk)) = self.chunks.try_send(chunk) {
            let _ = self.spares.try_send(chunk);
        }
    }
}

// ---- Analysis ---------------------------------------------------------------------------

/// Brings capture audio down to `VAD_RATE` so the model, the envelope and the formant
/// analysis all work on the same stream. Integer ratios use a boxcar (anti-aliasing);
/// odd ratios drop samples, which only folds content above 8 kHz and so never reaches
/// the F1 band the analysis cares about.
struct Downsample {
    factor: usize,
    phase: f32,
    ratio: f32,
}

impl Downsample {
    fn new(rate: f32) -> Self {
        let ratio = rate / VAD_RATE as f32;
        let factor = if ratio > 1.0 && (ratio - ratio.round()).abs() < 0.001 {
            ratio.round() as usize
        } else {
            1
        };

        Self {
            factor,
            phase: 0.0,
            ratio,
        }
    }

    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        out.clear();

        if self.ratio <= 1.0 {
            out.extend_from_slice(input);
            return;
        }

        if self.factor > 1 {
            for chunk in input.chunks_exact(self.factor) {
                out.push(chunk.iter().sum::<f32>() / self.factor as f32);
            }
            return;
        }

        for &sample in input {
            self.phase += 1.0;
            if self.phase >= self.ratio {
                self.phase -= self.ratio;
                out.push(sample);
            }
        }
    }
}

/// Power of `samples` at one frequency.
fn goertzel(samples: &[f32], frequency: f32, sample_rate: f32) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }

    let bins = samples.len() as f32;
    let k = (bins * frequency / sample_rate).round();
    let omega = 2.0 * std::f32::consts::PI * k / bins;
    let coeff = 2.0 * omega.cos();

    let (mut s1, mut s2) = (0.0f32, 0.0f32);
    for sample in samples {
        let s0 = sample + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }

    (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0)
}

/// Scans the spectrum and returns the energy-weighted F1 and how much of the spectrum
/// sits in the F1 band. Fricatives (f, v, s, sh) put almost nothing there, which is why
/// they should tighten the mouth rather than open it.
fn analyse(samples: &[f32], sample_rate: f32) -> (f32, f32) {
    let mut weighted = 0.0f32;
    let mut low = 0.0f32;
    let mut low_bins = 0.0f32;
    let mut total = 0.0f32;
    let mut bins = 0.0f32;

    let mut frequency = SCAN_HZ.0;
    while frequency <= SCAN_HZ.1 {
        let power = goertzel(samples, frequency, sample_rate);
        total += power;
        bins += 1.0;

        if frequency <= F1_MAX_HZ {
            low += power;
            low_bins += 1.0;
            weighted += power * frequency;
        }

        frequency += SCAN_STEP_HZ;
    }

    if low <= 1e-12 {
        return (500.0, 0.0);
    }

    let f1 = weighted / low;
    let voiced = ((low / low_bins) / (total / bins + 1e-12)).clamp(0.0, 1.0);

    (f1, voiced)
}

fn smoothstep(edge0: f32, edge1: f32, value: f32) -> f32 {
    let t = ((value - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// How open the mouth should look for this window: wider with a higher F1, and pulled
/// toward closed when little of the energy is voiced.
fn vowel_openness(samples: &[f32], sample_rate: f32) -> f32 {
    let (f1, voiced) = analyse(samples, sample_rate);

    let openness = OPEN_BASE + (f1 - OPEN_AT_HZ) * OPEN_PER_HZ;
    let voicing = 0.15 + 0.85 * smoothstep(0.05, 0.6, voiced);

    (openness * voicing).clamp(0.12, 1.10)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(frequency: f32) -> Vec<f32> {
        (0..ANALYSIS_WINDOW)
            .map(|i| (std::f32::consts::TAU * frequency * i as f32 / VAD_RATE as f32).sin())
            .collect()
    }

    fn openness(frequency: f32) -> f32 {
        vowel_openness(&tone(frequency), VAD_RATE as f32)
    }

    #[test]
    fn downsample_decimates_48k_to_16k() {
        let mut down = Downsample::new(48_000.0);
        let input: Vec<f32> = (0..4_800)
            .map(|i| (std::f32::consts::TAU * 1_000.0 * i as f32 / 48_000.0).sin())
            .collect();

        let mut out = Vec::new();
        down.process(&input, &mut out);

        assert_eq!(out.len(), 1_600);

        let rms = |samples: &[f32]| {
            (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
        };
        assert!(
            (rms(&input) - rms(&out)).abs() < 0.05,
            "{} vs {}",
            rms(&input),
            rms(&out)
        );
    }

    #[test]
    fn downsample_passes_the_vad_rate_through_unchanged() {
        let mut down = Downsample::new(VAD_RATE as f32);
        let input = tone(700.0);
        let mut out = Vec::new();
        down.process(&input, &mut out);
        assert_eq!(out, input);
    }

    #[test]
    fn formant_tracks_tone_frequency() {
        for (frequency, expected) in [(300.0, 260.0..380.0), (700.0, 620.0..780.0)] {
            let (f1, _) = analyse(&tone(frequency), VAD_RATE as f32);
            assert!(expected.contains(&f1), "{frequency} Hz tracked as {f1} Hz");
        }
    }

    #[test]
    fn mouth_opens_with_the_first_formant_and_tightens_on_fricatives() {
        let (narrow, rounded, open) = (openness(300.0), openness(500.0), openness(800.0));
        let fricative = openness(3500.0);

        assert!(
            narrow < rounded && rounded < open,
            "{narrow} {rounded} {open}"
        );
        assert!(
            fricative < narrow / 2.0,
            "a fricative must read far tighter than the narrowest vowel: {fricative} vs {narrow}"
        );
    }
}
