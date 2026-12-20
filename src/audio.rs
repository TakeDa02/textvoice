use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU32, Ordering},
    mpsc,
};

const MONITOR_BUFFER_SAMPLES: usize = 48_000;
pub const RECOGNITION_SAMPLE_RATE: u32 = 16_000;
pub const RECOGNITION_CHANNEL_CAPACITY: usize = 32;
type Streams = (cpal::Stream, cpal::Stream);

#[derive(Clone, Debug)]
pub struct InputDevice {
    pub name: String,
}

pub fn input_devices() -> Result<Vec<InputDevice>, String> {
    let host = cpal::default_host();
    // Enumerate all active endpoints, then ask CPAL which ones can capture.
    // On Windows, input_devices() can omit capture endpoints whose flow metadata
    // is reported inconsistently by a USB device/driver.
    let devices = host
        .devices()
        .map_err(|e| format!("Не удалось получить список аудиоустройств: {e}"))?;
    let mut result = Vec::new();
    for device in devices {
        if device.supported_input_configs().is_err() {
            continue;
        }
        if let Ok(name) = device.name() {
            if !result.iter().any(|d: &InputDevice| d.name == name) {
                result.push(InputDevice { name });
            }
        }
    }
    Ok(result)
}

pub struct AudioCapture {
    worker: Option<StreamWorker>,
}
impl Drop for AudioCapture {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.stop();
        }
    }
}

#[derive(Debug)]
pub struct AudioChunk {
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: Vec<f32>,
}

pub struct Monitor {
    worker: Option<StreamWorker>,
    level: Arc<AtomicU32>,
}
impl Drop for Monitor {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.stop();
        }
    }
}
impl Monitor {
    pub fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }
}

/// Lightweight test-monitor cleanup: rumble removal, high-frequency rolloff,
/// transient click suppression and a gentle noise gate; state persists across callbacks.
#[derive(Clone, Debug)]
struct MonitorFilter {
    sample_rate: f32,
    prev_input: f32,
    highpass: f32,
    lowpass: f32,
    prev_filtered: f32,
    envelope: f32,
    gate_gain: f32,
    click_hold: u32,
}
impl MonitorFilter {
    fn new(sample_rate: u32) -> Self {
        Self {
            sample_rate: sample_rate as f32,
            prev_input: 0.0,
            highpass: 0.0,
            lowpass: 0.0,
            prev_filtered: 0.0,
            envelope: 0.0,
            gate_gain: 0.0,
            click_hold: 0,
        }
    }
    fn process(&mut self, input: f32) -> f32 {
        let rate = self.sample_rate.max(8_000.0);
        let hp = (-2.0 * std::f32::consts::PI * 100.0 / rate).exp();
        let y = hp * (self.highpass + input - self.prev_input);
        self.prev_input = input;
        self.highpass = y;
        let lp = 1.0 - (-2.0 * std::f32::consts::PI * 7_000.0 / rate).exp();
        self.lowpass += lp * (y - self.lowpass);
        let sample = self.lowpass;
        let magnitude = sample.abs();
        let jump = (sample - self.prev_filtered).abs();
        self.prev_filtered = sample;
        if jump > 0.72 && magnitude > self.envelope * 5.0 + 0.05 {
            self.click_hold = (rate * 0.003) as u32;
        }
        let attack = 1.0 - (-1.0 / (rate * 0.008)).exp();
        let release = 1.0 - (-1.0 / (rate * 0.075)).exp();
        let coeff = if magnitude > self.envelope {
            attack
        } else {
            release
        };
        self.envelope += coeff * (magnitude - self.envelope);
        let target = if self.envelope > 0.012 { 1.0 } else { 0.0 };
        let gate_coeff = if target > self.gate_gain {
            attack
        } else {
            release
        };
        self.gate_gain += gate_coeff * (target - self.gate_gain);
        if self.click_hold > 0 {
            self.click_hold -= 1;
            return sample * self.gate_gain * 0.12;
        }
        sample * self.gate_gain
    }
}

struct StreamWorker {
    stop: mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl StreamWorker {
    fn stop(mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run_stream_worker<T: 'static>(
    name: &str,
    make: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<StreamWorker, String> {
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let (stop_tx, stop_rx) = mpsc::channel();
    let worker = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || match make() {
            Ok(streams) => {
                let _ = ready_tx.send(Ok(()));
                let _ = stop_rx.recv();
                drop(streams);
            }
            Err(error) => {
                let _ = ready_tx.send(Err(error));
            }
        })
        .map_err(|e| format!("Не удалось запустить аудиопоток: {e}"))?;
    ready_rx
        .recv()
        .map_err(|_| "Аудиопоток завершился неожиданно".to_string())??;
    Ok(StreamWorker { stop: stop_tx, thread: Some(worker) })
}

pub fn start_capture(
    device_name: Option<&str>,
    audio_tx: mpsc::SyncSender<AudioChunk>,
    dropped_chunks: Arc<std::sync::atomic::AtomicUsize>,
) -> Result<AudioCapture, String> {
    let name = device_name.map(str::to_owned);
    let worker = run_stream_worker("textvoice-microphone-capture", move || {
        create_capture_stream(name.as_deref(), audio_tx, dropped_chunks)
    })?;
    Ok(AudioCapture { worker: Some(worker) })
}
fn create_capture_stream(
    device_name: Option<&str>,
    audio_tx: mpsc::SyncSender<AudioChunk>,
    dropped_chunks: Arc<std::sync::atomic::AtomicUsize>,
) -> Result<cpal::Stream, String> {
    let host = cpal::default_host();
    let device = choose_input(&host, device_name)?;
    let supported = device
        .default_input_config()
        .map_err(|e| format!("Не удалось открыть формат микрофона: {e}"))?;
    let format = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();
    let sample_rate = config.sample_rate.0;
    let channels = config.channels;
    let stream = build_input_stream(
        &device,
        &config,
        format,
        None,
        Arc::new(AtomicU32::new(0)),
        false,
        Some((audio_tx, dropped_chunks, sample_rate, channels)),
    )?;
    stream
        .play()
        .map_err(|e| format!("Не удалось начать захват микрофона: {e}"))?;
    Ok(stream)
}

pub fn start_monitor(device_name: Option<&str>, filtering: bool) -> Result<Monitor, String> {
    let name = device_name.map(str::to_owned);
    let level = Arc::new(AtomicU32::new(0.0f32.to_bits()));
    let thread_level = level.clone();
    let worker = run_stream_worker("textvoice-microphone-test", move || {
        create_monitor_streams(name.as_deref(), thread_level, filtering)
    })?;
    Ok(Monitor { worker: Some(worker), level })
}
fn create_monitor_streams(
    device_name: Option<&str>,
    level: Arc<AtomicU32>,
    filtering: bool,
) -> Result<Streams, String> {
    let host = cpal::default_host();
    let input = choose_input(&host, device_name)?;
    let output = host
        .default_output_device()
        .ok_or("Не найдено устройство вывода звука")?;
    let ins = input
        .default_input_config()
        .map_err(|e| format!("Не удалось открыть микрофон: {e}"))?;
    let outs = output
        .default_output_config()
        .map_err(|e| format!("Не удалось открыть устройство вывода: {e}"))?;
    let in_config: cpal::StreamConfig = ins.clone().into();
    let out_config: cpal::StreamConfig = outs.clone().into();
    let queue = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(
        MONITOR_BUFFER_SAMPLES,
    )));
    let input_stream = build_input_stream(
        &input,
        &in_config,
        ins.sample_format(),
        Some(queue.clone()),
        level,
        filtering,
        None,
    )?;
    let output_stream = build_output_stream(&output, &out_config, outs.sample_format(), queue)?;
    input_stream
        .play()
        .map_err(|e| format!("Не удалось начать захват: {e}"))?;
    output_stream
        .play()
        .map_err(|e| format!("Не удалось начать мониторинг: {e}"))?;
    Ok((input_stream, output_stream))
}
fn choose_input(host: &cpal::Host, requested: Option<&str>) -> Result<cpal::Device, String> {
    let devices = host
        .devices()
        .map_err(|e| format!("Не удалось перечислить аудиоустройства: {e}"))?;
    if let Some(name) = requested {
        for device in devices {
            if device.name().is_ok_and(|device_name| device_name == name)
                && device.supported_input_configs().is_ok()
            {
                return Ok(device);
            }
        }
        return Err(format!(
            "Выбранный микрофон «{name}» не найден среди устройств записи или не поддерживает захват. Нажмите «Обновить» и выберите устройство снова."
        ));
    }
    host.default_input_device()
        .ok_or_else(|| "Не найдено устройство ввода звука".into())
}

fn build_input_stream(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    format: cpal::SampleFormat,
    queue: Option<Arc<Mutex<VecDeque<f32>>>>,
    level: Arc<AtomicU32>,
    filtering: bool,
    recognition: Option<(
        mpsc::SyncSender<AudioChunk>,
        Arc<std::sync::atomic::AtomicUsize>,
        u32,
        u16,
    )>,
) -> Result<cpal::Stream, String> {
    let err = |e| eprintln!("CPAL input stream error: {e}");
    macro_rules! build {
        ($ty:ty, $conv:expr) => {{
            let queue = queue.clone();
            let meter = level.clone();
            let recognition = recognition.clone();
            let mut filter = MonitorFilter::new(config.sample_rate.0);
            device
                .build_input_stream(
                    config,
                    move |data: &[$ty], _| {
                        let mut peak: f32 = 0.0;
                        let mut recognition_samples =
                            recognition.as_ref().map(|_| Vec::with_capacity(data.len()));
                        let mut guard = queue.as_ref().and_then(|q| q.try_lock().ok());
                        for raw in data {
                            let input = ($conv)(*raw).clamp(-1.0, 1.0);
                            let value = if filtering {
                                filter.process(input)
                            } else {
                                input
                            };
                            peak = peak.max(value.abs());
                            if let Some(samples) = recognition_samples.as_mut() {
                                samples.push(input);
                            }
                            if let Some(q) = guard.as_mut() {
                                if q.len() == MONITOR_BUFFER_SAMPLES {
                                    q.pop_front();
                                }
                                q.push_back(value);
                            }
                        }
                        if let (Some((tx, dropped_chunks, sample_rate, channels)), Some(samples)) =
                            (recognition.as_ref(), recognition_samples)
                        {
                            if tx
                                .try_send(AudioChunk {
                                    sample_rate: *sample_rate,
                                    channels: *channels,
                                    samples,
                                })
                                .is_err()
                            {
                                dropped_chunks.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        let old = f32::from_bits(meter.load(Ordering::Relaxed));
                        meter.store(peak.max(old * 0.78).to_bits(), Ordering::Relaxed);
                    },
                    err,
                    None,
                )
                .map_err(|e| format!("Не удалось открыть микрофон: {e}"))?
        }};
    }
    let stream = match format {
        cpal::SampleFormat::F32 => build!(f32, |v: f32| v),
        cpal::SampleFormat::I16 => build!(i16, |v: i16| v as f32 / i16::MAX as f32),
        cpal::SampleFormat::U16 => build!(u16, |v: u16| (v as f32 / u16::MAX as f32) * 2.0 - 1.0),
        other => return Err(format!("Формат микрофона {other:?} пока не поддерживается")),
    };
    Ok(stream)
}
fn build_output_stream(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    format: cpal::SampleFormat,
    queue: Arc<Mutex<VecDeque<f32>>>,
) -> Result<cpal::Stream, String> {
    let err = |e| eprintln!("CPAL output stream error: {e}");
    macro_rules! build { ($ty:ty, $conv:expr) => {{ let queue = queue.clone(); device.build_output_stream(config, move |output: &mut [$ty], _| {
        if let Ok(mut q) = queue.try_lock() { for sample in output { *sample = ($conv)(q.pop_front().unwrap_or(0.0)); } } else { output.fill(Default::default()); }
    }, err, None).map_err(|e| format!("Не удалось открыть вывод звука: {e}"))? }}; }
    let stream = match format {
        cpal::SampleFormat::F32 => build!(f32, |v: f32| v),
        cpal::SampleFormat::I16 => build!(i16, |v: f32| (v * i16::MAX as f32) as i16),
        cpal::SampleFormat::U16 => build!(u16, |v: f32| ((v * 0.5 + 0.5) * u16::MAX as f32) as u16),
        other => {
            return Err(format!(
                "Формат устройства вывода {other:?} пока не поддерживается"
            ));
        }
    };
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::MonitorFilter;
    #[test]
    fn filter_reduces_impulse() {
        let mut f = MonitorFilter::new(48_000);
        let mut peak = 0.0f32;
        for i in 0..1200 {
            let sample = if i == 200 { 1.0 } else { 0.0 };
            peak = peak.max(f.process(sample).abs());
        }
        assert!(peak < 0.8, "impulse peak was {peak}");
    }
    #[test]
    fn filter_preserves_speech_band_tone() {
        let mut f = MonitorFilter::new(48_000);
        let mut peak = 0.0f32;
        for i in 0..24_000 {
            let x = 0.12 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin();
            let y = f.process(x);
            if i > 8_000 {
                peak = peak.max(y.abs());
            }
        }
        assert!(peak > 0.025, "speech-band tone attenuated too much: {peak}");
    }
    #[test]
    fn filter_state_continues_between_chunks() {
        let mut f = MonitorFilter::new(48_000);
        let mut first_peak = 0.0f32;
        for i in 0..500 {
            first_peak = first_peak.max(f.process(0.1 * (i as f32 * 0.1).sin()).abs());
        }
        let next = f.process(0.1 * 50.0f32.sin());
        assert!(first_peak > 0.001);
        assert!(next.abs() > 0.001);
    }
}
