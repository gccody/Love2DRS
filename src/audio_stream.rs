//! The stream to the audio device, which can be put to sleep and woken up. rodio has
//! one that can't, so this opens cpal's own and only leaves the mixing to rodio.

use std::num::NonZero;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rodio::cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use rodio::cpal::{self, BufferSize, SampleFormat, StreamConfig, SupportedStreamConfig};
use rodio::mixer::{Mixer, MixerSource, mixer};

/// How much sound to have ready, in thousandths of a second.
const BUFFER_MS: u32 = 50;

/// An open stream, and the mixer that feeds it. Closes when it's dropped.
pub(super) struct Stream {
    pub mixer: Mixer,
    pub power: Arc<Power>,
}

/// Puts a stream to sleep and wakes it up.
///
/// On Apple's systems either can take as long as two frames, so they happen on a
/// thread of their own, which only lives that long. It's needed once in ten seconds
/// at the very most.
pub(super) struct Power {
    stream: cpal::Stream,
    wanted: AtomicBool,
    /// Whether the stream is running. Held while that changes.
    running: Mutex<bool>,
    failed: Arc<AtomicBool>,
}

impl Power {
    pub fn is_on(&self) -> bool {
        self.wanted.load(Ordering::SeqCst)
    }

    /// Returns right away, and does nothing if that's how it is already.
    pub fn set(self: &Arc<Self>, on: bool) {
        if self.wanted.swap(on, Ordering::SeqCst) == on {
            return;
        }
        let power = self.clone();
        let thread = std::thread::Builder::new().name("love2drs audio".into());
        if thread.spawn(move || power.catch_up()).is_err() {
            self.catch_up();
        }
    }

    /// Makes the stream do what was asked for last.
    fn catch_up(&self) {
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let wanted = self.is_on();
            if *running == wanted {
                return;
            }
            if wanted {
                if let Err(e) = self.stream.play() {
                    log::warn!("can't wake the audio stream: {e}");
                    // Gets a new one opened.
                    self.failed.store(true, Ordering::Release);
                }
            } else if let Err(e) = self.stream.pause() {
                // It plays silence then, as it would have without this.
                log::debug!("can't pause the audio stream: {e}");
            }
            *running = wanted;
        }
    }
}

/// Opens a stream to the default device, or if `search_all` is set, whichever
/// device works. `failed` is set if the stream stops working later.
pub(super) fn open(failed: &Arc<AtomicBool>, search_all: bool) -> Result<Stream, String> {
    let host = cpal::default_host();
    let default = match host.default_output_device() {
        Some(device) => open_device(&device, failed),
        None => Err("there's no output device".into()),
    };
    default.or_else(|error| {
        if !search_all {
            return Err(error);
        }
        let real = |device: &cpal::Device| {
            let driver = device.description().ok().and_then(|d| d.driver().map(|driver| driver != "null"));
            driver == Some(true)
        };
        let mut others = host.output_devices().map_err(|_| error.clone())?;
        others
            .find_map(|device| real(&device).then(|| open_device(&device, failed).ok()).flatten())
            .ok_or(error)
    })
}

/// Tries the device's own settings, then anything else it says it can do.
fn open_device(device: &cpal::Device, failed: &Arc<AtomicBool>) -> Result<Stream, String> {
    let default = device.default_output_config().map_err(|e| e.to_string())?;
    // As a power of two, which is what devices work in.
    let frames = default.sample_rate() * BUFFER_MS / 1000;
    let (above, below) = (frames.next_power_of_two(), frames.next_power_of_two() / 2);
    let frames = if frames - below <= above - frames { below } else { above };
    open_with(device, &default, BufferSize::Fixed(frames.max(1)), failed).or_else(|error| {
        rodio::stream::supported_output_configs(device)
            .map_err(|_| error.clone())?
            .find_map(|config| open_with(device, &config, BufferSize::Default, failed).ok())
            .ok_or(error)
    })
}

fn open_with(
    device: &cpal::Device,
    config: &SupportedStreamConfig,
    buffer_size: BufferSize,
    failed: &Arc<AtomicBool>,
) -> Result<Stream, String> {
    let (Some(channels), Some(rate)) = (NonZero::new(config.channels()), NonZero::new(config.sample_rate())) else {
        return Err("the device has no channels or no sample rate".into());
    };
    let (mixer, samples) = mixer(channels, rate);
    let settings = StreamConfig {
        channels: config.channels(),
        sample_rate: config.sample_rate(),
        buffer_size,
    };
    let open = match config.sample_format() {
        SampleFormat::F32 => build::<f32>,
        SampleFormat::F64 => build::<f64>,
        SampleFormat::I8 => build::<i8>,
        SampleFormat::I16 => build::<i16>,
        SampleFormat::I24 => build::<cpal::I24>,
        SampleFormat::I32 => build::<i32>,
        SampleFormat::I64 => build::<i64>,
        SampleFormat::U8 => build::<u8>,
        SampleFormat::U16 => build::<u16>,
        SampleFormat::U24 => build::<cpal::U24>,
        SampleFormat::U32 => build::<u32>,
        SampleFormat::U64 => build::<u64>,
        other => return Err(format!("the device wants {other} samples")),
    };
    let stream = open(device, &settings, samples, failed.clone()).map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;
    Ok(Stream {
        mixer,
        power: Arc::new(Power {
            stream,
            wanted: AtomicBool::new(true),
            running: Mutex::new(true),
            failed: failed.clone(),
        }),
    })
}

fn build<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut samples: MixerSource,
    failed: Arc<AtomicBool>,
) -> Result<cpal::Stream, cpal::BuildStreamError>
where
    T: cpal::SizedSample + cpal::FromSample<rodio::Sample>,
{
    device.build_output_stream(
        config,
        // The mixer has nothing to give while nothing plays.
        move |out: &mut [T], _| out.fill_with(|| samples.next().map_or(T::EQUILIBRIUM, T::from_sample)),
        move |error| {
            // A glitch, which doesn't stop the stream.
            if !matches!(error, cpal::StreamError::BufferUnderrun) {
                log::warn!("audio stream error: {error}");
                failed.store(true, Ordering::Release);
            }
        },
        None,
    )
}
