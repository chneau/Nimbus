use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    BufferSize, ErrorKind, FromSample, Sample, SampleFormat, SizedSample, StreamConfig,
    SupportedBufferSize,
};
use parking_lot::Mutex;

pub fn muted() -> bool {
    ["NIMBUS_MUTE", "NIMBUS_SCREENSHOT"]
        .iter()
        .any(|v| std::env::var_os(v).is_some())
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AudioStatsSnapshot {
    pub opened: bool,
    pub muted: bool,
    pub input_rate: u32,
    pub output_rate: u32,
    pub target_ms: u32,
    pub device_latency_ms: f32,
    pub queue_ms: f32,
    pub resampled: bool,
    pub decoded_packets: u64,
    pub decode_errors: u64,
    pub underruns: u64,
    pub overruns: u64,
    pub xruns: u64,
    pub device_changes: u64,
    pub open_failures: u64,
}

#[derive(Default)]
pub struct AudioStats {
    opened: AtomicBool,
    muted: AtomicBool,
    input_rate: AtomicU32,
    output_rate: AtomicU32,
    target_ms: AtomicU32,
    device_latency_bits: AtomicU32,
    queue_bits: AtomicU32,
    resampled: AtomicBool,
    decoded_packets: AtomicU64,
    decode_errors: AtomicU64,
    underruns: AtomicU64,
    overruns: AtomicU64,
    xruns: AtomicU64,
    device_changes: AtomicU64,
    open_failures: AtomicU64,
}

impl AudioStats {
    fn opened(&self, input_rate: u32, output_rate: u32, target_ms: u32, resampled: bool) {
        self.input_rate.store(input_rate, Ordering::Relaxed);
        self.output_rate.store(output_rate, Ordering::Relaxed);
        self.target_ms.store(target_ms, Ordering::Relaxed);
        self.resampled.store(resampled, Ordering::Relaxed);
        self.opened.store(true, Ordering::Relaxed);
    }

    pub(crate) fn closed(&self) {
        self.opened.store(false, Ordering::Relaxed);
    }

    pub(crate) fn muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub(crate) fn decoded(&self) {
        self.decoded_packets.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn decode_error(&self) {
        self.decode_errors.fetch_add(1, Ordering::Relaxed);
    }

    fn underrun(&self) {
        self.underruns.fetch_add(1, Ordering::Relaxed);
    }

    fn overrun(&self) {
        self.overruns.fetch_add(1, Ordering::Relaxed);
    }

    fn xrun(&self) {
        self.xruns.fetch_add(1, Ordering::Relaxed);
    }

    fn device_changed(&self) {
        self.device_changes.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn open_failed(&self) {
        self.open_failures.fetch_add(1, Ordering::Relaxed);
        self.closed();
    }

    fn latency(&self, latency_ms: f32) {
        self.device_latency_bits
            .store(latency_ms.to_bits(), Ordering::Relaxed);
    }

    fn queue(&self, queue_ms: f32) {
        self.queue_bits.store(queue_ms.to_bits(), Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> AudioStatsSnapshot {
        AudioStatsSnapshot {
            opened: self.opened.load(Ordering::Relaxed),
            muted: self.muted.load(Ordering::Relaxed),
            input_rate: self.input_rate.load(Ordering::Relaxed),
            output_rate: self.output_rate.load(Ordering::Relaxed),
            target_ms: self.target_ms.load(Ordering::Relaxed),
            device_latency_ms: f32::from_bits(self.device_latency_bits.load(Ordering::Relaxed)),
            queue_ms: f32::from_bits(self.queue_bits.load(Ordering::Relaxed)),
            resampled: self.resampled.load(Ordering::Relaxed),
            decoded_packets: self.decoded_packets.load(Ordering::Relaxed),
            decode_errors: self.decode_errors.load(Ordering::Relaxed),
            underruns: self.underruns.load(Ordering::Relaxed),
            overruns: self.overruns.load(Ordering::Relaxed),
            xruns: self.xruns.load(Ordering::Relaxed),
            device_changes: self.device_changes.load(Ordering::Relaxed),
            open_failures: self.open_failures.load(Ordering::Relaxed),
        }
    }
}

struct Jitter {
    samples: VecDeque<f32>,
    playing: bool,
    starving: bool,
    prime: usize,
    target: usize,
    per_ms: usize,
    last: [f32; 2],
    fade: f32,
}

pub struct AudioOut {
    _stream: cpal::Stream,
    jitter: Arc<Mutex<Jitter>>,
    failed: Arc<AtomicBool>,
    stats: Arc<AudioStats>,
    resampler: Option<Resampler>,
    scratch: Vec<f32>,
    max: usize,
}

impl AudioOut {
    pub fn open(input_rate: u32, buffer_ms: u32, stats: Arc<AudioStats>) -> Result<Self> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .context("no audio output device")?;
        let def = device.default_output_config()?;
        let format = def.sample_format();
        let channels = def.channels().max(1);
        let mut rate = def.sample_rate();
        if rate != input_rate && cfg!(target_os = "linux") {
            let supported = device.supported_output_configs().is_ok_and(|mut it| {
                it.any(|r| {
                    r.sample_format() == format
                        && r.channels() == channels
                        && (r.min_sample_rate()..=r.max_sample_rate()).contains(&input_rate)
                })
            });
            if supported {
                rate = input_rate;
            }
        }
        let buffer_size = match def.buffer_size() {
            SupportedBufferSize::Range { min, max } => {
                BufferSize::Fixed((rate / 200).clamp(*min, *max))
            }
            SupportedBufferSize::Unknown => BufferSize::Default,
        };

        let per_ms = rate as usize * 2 / 1000;
        let target = buffer_ms.max(10) as usize * per_ms;
        let jitter = Arc::new(Mutex::new(Jitter {
            samples: VecDeque::with_capacity(target * 4),
            playing: false,
            starving: false,
            prime: target / 2,
            target,
            per_ms,
            last: [0.0; 2],
            fade: 0.0,
        }));
        let failed = Arc::new(AtomicBool::new(false));

        let mut config = StreamConfig {
            channels,
            sample_rate: rate,
            buffer_size,
        };
        let stream = match build(&device, format, &config, &jitter, &failed, &stats) {
            Ok(s) => s,
            Err(e) if config.buffer_size != BufferSize::Default => {
                tracing::debug!("fixed audio buffer rejected ({e}), using the default");
                config.buffer_size = BufferSize::Default;
                build(&device, format, &config, &jitter, &failed, &stats)?
            }
            Err(e) => return Err(e),
        };
        stream.play()?;
        let name = device
            .description()
            .map(|d| d.name().to_owned())
            .unwrap_or_default();
        tracing::info!(
            device = %name,
            rate,
            channels,
            ?format,
            buffer = ?config.buffer_size,
            target_ms = buffer_ms,
            resampled = rate != input_rate,
            "audio output opened"
        );
        stats.opened(input_rate, rate, buffer_ms, rate != input_rate);
        Ok(Self {
            _stream: stream,
            jitter,
            failed,
            stats,
            resampler: (rate != input_rate).then(|| Resampler::new(input_rate, rate)),
            scratch: Vec::new(),
            max: target * 2 + 20 * per_ms,
        })
    }

    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }

    pub fn push(&mut self, pcm: &[f32]) {
        let data = match &mut self.resampler {
            Some(r) => {
                self.scratch.clear();
                r.process(pcm, &mut self.scratch);
                &self.scratch[..]
            }
            None => pcm,
        };
        let mut j = self.jitter.lock();
        if j.samples.len() + data.len() > self.max {
            let excess = (j.samples.len() + data.len() - j.target).min(j.samples.len());
            j.samples.drain(..excess);
            self.stats.overrun();
        }
        j.samples.extend(data);
    }
}

fn build(
    device: &cpal::Device,
    format: SampleFormat,
    config: &StreamConfig,
    jitter: &Arc<Mutex<Jitter>>,
    failed: &Arc<AtomicBool>,
    stats: &Arc<AudioStats>,
) -> Result<cpal::Stream> {
    Ok(match format {
        SampleFormat::F32 => build_typed::<f32>(device, config, jitter, failed, stats)?,
        SampleFormat::I16 => build_typed::<i16>(device, config, jitter, failed, stats)?,
        SampleFormat::I32 => build_typed::<i32>(device, config, jitter, failed, stats)?,
        SampleFormat::U16 => build_typed::<u16>(device, config, jitter, failed, stats)?,
        other => bail!("unsupported output sample format {other:?}"),
    })
}

fn build_typed<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    jitter: &Arc<Mutex<Jitter>>,
    failed: &Arc<AtomicBool>,
    stats: &Arc<AudioStats>,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = config.channels as usize;
    let jitter = jitter.clone();
    let failed = failed.clone();
    let stats = stats.clone();
    let error_stats = stats.clone();
    device.build_output_stream::<T, _, _>(
        *config,
        move |out: &mut [T], info| {
            let timestamp = info.timestamp();
            let latency = timestamp
                .playback
                .saturating_duration_since(timestamp.callback);
            fill(&jitter, out, channels, &stats, latency);
        },
        move |e| match e.kind() {
            ErrorKind::DeviceChanged => {
                error_stats.device_changed();
                tracing::info!("audio output rerouted: {e}");
            }
            ErrorKind::Xrun => {
                error_stats.xrun();
                tracing::debug!("audio output xrun: {e}");
            }
            ErrorKind::RealtimeDenied => {
                tracing::warn!("audio real-time scheduling denied: {e}");
            }
            ErrorKind::DeviceNotAvailable
            | ErrorKind::HostUnavailable
            | ErrorKind::StreamInvalidated => {
                tracing::warn!("audio output lost: {e}");
                failed.store(true, Ordering::Relaxed);
                error_stats.closed();
            }
            _ => {
                tracing::warn!("audio output error: {e}");
                failed.store(true, Ordering::Relaxed);
                error_stats.closed();
            }
        },
        None,
    )
}

fn fill<T: Sample + FromSample<f32>>(
    jitter: &Mutex<Jitter>,
    out: &mut [T],
    channels: usize,
    stats: &AudioStats,
    device_latency: std::time::Duration,
) {
    let mut j = jitter.lock();
    let frames = out.len() / channels;
    let available = j.samples.len() / 2;
    if !j.playing && available >= j.prime.max(2) {
        j.playing = true;
    }
    if j.playing && available < frames {
        if !j.starving {
            stats.underrun();
            j.starving = true;
            j.fade = 1.0;
        }
    } else if available >= frames {
        j.starving = false;
    }
    for frame in out.chunks_mut(channels) {
        let [l, r] = if j.playing && j.samples.len() >= 2 {
            let l = j.samples.pop_front().unwrap_or(0.0);
            let r = j.samples.pop_front().unwrap_or(0.0);
            j.last = [l, r];
            j.fade = 1.0;
            [l, r]
        } else if j.playing && j.fade > 0.0 {
            let faded = [j.last[0] * j.fade, j.last[1] * j.fade];
            j.fade = (j.fade - 1.0 / 64.0).max(0.0);
            faded
        } else {
            [0.0, 0.0]
        };
        match frame {
            [mono] => *mono = T::from_sample((l + r) * 0.5),
            [fl, fr, rest @ ..] => {
                *fl = T::from_sample(l);
                *fr = T::from_sample(r);
                rest.fill(T::EQUILIBRIUM);
            }
            [] => {}
        }
    }
    stats.latency(device_latency.as_secs_f32() * 1000.0);
    stats.queue(j.samples.len() as f32 / j.per_ms as f32);
}

struct Resampler {
    step: f64,
    pos: f64,
    prev: [f32; 2],
}

impl Resampler {
    fn new(from: u32, to: u32) -> Self {
        Self {
            step: from as f64 / to as f64,
            pos: 0.0,
            prev: [0.0; 2],
        }
    }

    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let n = input.len() / 2;
        if n == 0 {
            return;
        }
        let prev = self.prev;
        let at = |i: usize| -> [f32; 2] {
            if i == 0 {
                prev
            } else {
                [input[2 * (i - 1)], input[2 * (i - 1) + 1]]
            }
        };
        while self.pos < n as f64 {
            let i = self.pos as usize;
            let f = (self.pos - i as f64) as f32;
            let (a, b) = (at(i), at(i + 1));
            out.push(a[0] + (b[0] - a[0]) * f);
            out.push(a[1] + (b[1] - a[1]) * f);
            self.pos += self.step;
        }
        self.pos -= n as f64;
        self.prev = at(n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn jitter(samples: usize) -> Mutex<Jitter> {
        Mutex::new(Jitter {
            samples: VecDeque::from(vec![0.5; samples]),
            playing: true,
            starving: false,
            prime: 4,
            target: 16,
            per_ms: 2,
            last: [0.0; 2],
            fade: 0.0,
        })
    }

    #[test]
    fn underrun_keeps_playing_and_counts_once() {
        let jitter = jitter(4);
        let stats = AudioStats::default();
        let mut out = [0.0f32; 8];

        fill(&jitter, &mut out, 2, &stats, Duration::from_millis(5));
        assert_eq!(stats.snapshot().underruns, 1);
        assert_eq!(out[0], 0.5);
        assert!(out[6] < 0.5);

        fill(&jitter, &mut out, 2, &stats, Duration::from_millis(5));
        assert_eq!(stats.snapshot().underruns, 1);

        jitter.lock().samples.extend(vec![0.25; 8]);
        fill(&jitter, &mut out, 2, &stats, Duration::from_millis(5));
        assert_eq!(out[0], 0.25);
        assert_eq!(stats.snapshot().underruns, 1);
    }

    #[test]
    fn resampler_preserves_duration() {
        let mut resampler = Resampler::new(48_000, 44_100);
        let input = vec![0.0f32; 480 * 2];
        let mut out = Vec::new();
        resampler.process(&input, &mut out);
        assert!((out.len() as f32 / 2.0 - 441.0).abs() < 2.0);
    }
}
