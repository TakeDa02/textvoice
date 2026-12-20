use crate::audio::{AudioChunk, RECOGNITION_CHANNEL_CAPACITY, RECOGNITION_SAMPLE_RATE};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    thread::{self, JoinHandle},
};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

const SPEECH_RMS_THRESHOLD: f32 = 0.004;
const MINIMUM_SIGNAL_RMS: f32 = 0.0015;
const MAX_UTTERANCE_SECONDS: usize = 20;
const TRIM_CONTEXT_MS: usize = 120;

#[derive(Debug)]
pub enum Event {
    Status(String),
    Phrase(String),
}

#[derive(Clone, Copy, Debug, Default)]
struct LatencyMetrics {
    audio_seconds: f32,
    trim_ms: u128,
    resample_ms: u128,
    inference_ms: u128,
    total_ms: u128,
    post_release_ms: u128,
}

#[derive(Debug)]
pub enum Command {
    Begin,
    End(std::time::Instant),
    Stop,
}

pub struct Recognition {
    command_tx: mpsc::Sender<Command>,
    audio_tx: SyncSender<AudioChunk>,
    dropped_audio_chunks: Arc<AtomicUsize>,
    event_rx: Receiver<Event>,
    worker: Option<JoinHandle<()>>,
}

impl Recognition {
    pub fn start(model_path: PathBuf) -> Result<Self, String> {
        let (audio_tx, audio_rx) = mpsc::sync_channel(RECOGNITION_CHANNEL_CAPACITY);
        let dropped_audio_chunks = Arc::new(AtomicUsize::new(0));
        let worker_dropped_audio_chunks = dropped_audio_chunks.clone();
        let (command_tx, command_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("textvoice-recognition".into())
            .spawn(move || {
                // Keep transcription below foreground work (games, input and UI).
                #[cfg(windows)]
                unsafe {
                    use windows_sys::Win32::System::Threading::{
                        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST,
                    };
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
                }
                eprintln!(
                    "TextVoice Whisper backend: {}",
                    if cfg!(feature = "vulkan") {
                        "Vulkan requested"
                    } else {
                        "CPU"
                    }
                );
                eprintln!("Whisper system info: {}", whisper_rs::print_system_info());
                let _ = event_tx.send(Event::Status("Загрузка модели Whisper…".into()));
                let mut context_params = WhisperContextParameters::default();
                context_params.use_gpu(cfg!(feature = "vulkan"));
                let context = match WhisperContext::new_with_params(model_path, context_params) {
                    Ok(context) => context,
                    Err(error) => {
                        let _ = ready_tx
                            .send(Err(format!("Не удалось загрузить модель Whisper: {error}")));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(()));
                let _ = event_tx.send(Event::Status(
                    "Whisper готов. Удерживайте кнопку записи.".into(),
                ));
                let mut session: Option<Session> = None;
                loop {
                    while let Ok(command) = command_rx.try_recv() {
                        match command {
                            Command::Begin => session = Some(Session::default()),
                            Command::End(release_at) => {
                                while let Ok(chunk) = audio_rx.try_recv() {
                                    if let Some(current) = session.as_mut() {
                                        current.push(chunk);
                                    }
                                }
                                if let Some(session) = session.take() {
                                    match session.finish() {
                                        Ok((samples, mut metrics)) => {
                                            metrics.post_release_ms =
                                                release_at.elapsed().as_millis();
                                            let dropped = worker_dropped_audio_chunks
                                                .swap(0, Ordering::Relaxed);
                                            transcribe(
                                                &context, &samples, metrics, dropped, &event_tx,
                                            );
                                        }
                                        Err(message) => {
                                            let _ = event_tx.send(Event::Status(message.into()));
                                        }
                                    }
                                }
                            }
                            Command::Stop => return,
                        }
                    }
                    match audio_rx.recv_timeout(std::time::Duration::from_millis(20)) {
                        Ok(chunk) => {
                            if let Some(session) = session.as_mut() {
                                session.push(chunk);
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
            })
            .map_err(|e| format!("Не удалось запустить распознавание: {e}"))?;
        match ready_rx.recv_timeout(std::time::Duration::from_secs(120)) {
            Ok(Ok(())) => Ok(Self {
                command_tx,
                audio_tx,
                dropped_audio_chunks,
                event_rx,
                worker: Some(worker),
            }),
            Ok(Err(error)) => {
                let _ = worker.join();
                Err(error)
            }
            Err(_) => {
                let _ = command_tx.send(Command::Stop);
                let _ = worker.join();
                Err("Истекло время загрузки модели Whisper".into())
            }
        }
    }

    pub fn audio_sender(&self) -> SyncSender<AudioChunk> {
        self.audio_tx.clone()
    }
    pub fn dropped_audio_counter(&self) -> Arc<AtomicUsize> {
        self.dropped_audio_chunks.clone()
    }
    pub fn begin(&self) -> Result<(), String> {
        self.command_tx
            .send(Command::Begin)
            .map_err(|e| e.to_string())
    }
    pub fn end(&self) -> Result<(), String> {
        self.command_tx
            .send(Command::End(std::time::Instant::now()))
            .map_err(|e| e.to_string())
    }
    pub fn try_event(&self) -> Result<Event, TryRecvError> {
        self.event_rx.try_recv()
    }
}

impl Drop for Recognition {
    fn drop(&mut self) {
        let _ = self.command_tx.send(Command::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[derive(Default)]
struct Session {
    samples: Vec<f32>,
    sample_rate: Option<u32>,
    channels: Option<u16>,
}

impl Session {
    fn push(&mut self, chunk: AudioChunk) {
        if chunk.channels == 0 || chunk.sample_rate == 0 {
            return;
        }
        if self.sample_rate.is_some_and(|r| r != chunk.sample_rate)
            || self.channels.is_some_and(|c| c != chunk.channels)
        {
            return;
        }
        self.sample_rate = Some(chunk.sample_rate);
        self.channels = Some(chunk.channels);
        self.samples.extend(chunk.samples);
        let max = chunk.sample_rate as usize * chunk.channels as usize * MAX_UTTERANCE_SECONDS;
        if self.samples.len() > max {
            self.samples.truncate(max);
        }
    }

    fn finish(self) -> Result<(Vec<f32>, LatencyMetrics), String> {
        let total_started = std::time::Instant::now();
        let rate = self
            .sample_rate
            .ok_or("Не удалось получить аудио. Проверьте микрофон.")?;
        let channels =
            self.channels
                .ok_or("Не удалось получить аудио. Проверьте микрофон.")? as usize;
        let audio_seconds = self.samples.len() as f32 / channels as f32 / rate as f32;
        let preprocessing_started = std::time::Instant::now();
        let mono: Vec<f32> = self
            .samples
            .chunks_exact(channels)
            .map(|frame| frame.iter().copied().sum::<f32>() / channels as f32)
            .collect();
        let minimum_speech_samples = rate as usize / 2;
        if mono.len() < minimum_speech_samples {
            return Err("Запись короче 0,5 секунды. Удерживайте Mouse4 дольше.".into());
        }
        let frame_len = (rate as usize / 100).max(1);
        let mut first = 0usize;
        let mut last = mono.len();
        while first + frame_len < last
            && frame_rms(&mono[first..first + frame_len]) < SPEECH_RMS_THRESHOLD
        {
            first += frame_len;
        }
        while last > first + frame_len
            && frame_rms(&mono[last - frame_len..last]) < SPEECH_RMS_THRESHOLD
        {
            last -= frame_len;
        }
        let context = rate as usize * TRIM_CONTEXT_MS / 1000;
        let speech = if last <= first {
            // Quiet microphones can fall below the VAD threshold throughout a valid
            // utterance. Keep the full recording instead of discarding it.
            if frame_rms(&mono) >= MINIMUM_SIGNAL_RMS {
                mono.as_slice()
            } else {
                return Err(format!(
                    "Сигнал микрофона слишком тихий (RMS {:.4}). Проверьте устройство и уровень входа.",
                    frame_rms(&mono)
                ));
            }
        } else {
            let start = first.saturating_sub(context);
            let end = (last + context).min(mono.len());
            let trimmed = &mono[start..end];
            if trimmed.len() < minimum_speech_samples
                && frame_rms(&mono) >= MINIMUM_SIGNAL_RMS
            {
                // VAD may isolate a transient/noisy fragment; fall back to the full
                // utterance so Whisper can make the final decision.
                mono.as_slice()
            } else {
                trimmed
            }
        };
        if frame_rms(speech) < MINIMUM_SIGNAL_RMS {
            return Err(format!(
                "Сигнал микрофона слишком тихий (RMS {:.4}). Проверьте устройство и уровень входа.",
                frame_rms(speech)
            ));
        }
        let trim_ms = preprocessing_started.elapsed().as_millis();
        let resample_started = std::time::Instant::now();
        let samples = resample_linear(speech, rate);
        let resample_ms = resample_started.elapsed().as_millis();
        let metrics = LatencyMetrics {
            audio_seconds,
            trim_ms,
            resample_ms,
            inference_ms: 0,
            total_ms: total_started.elapsed().as_millis(),
            post_release_ms: 0,
        };
        Ok((samples, metrics))
    }
}

fn normalize_asr_phrase(value: &str) -> String {
    let trimmed = value.trim();
    let without_periods = trimmed.trim_end_matches('.').trim_end();
    let mut chars = without_periods.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn frame_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

fn resample_linear(input: &[f32], source_rate: u32) -> Vec<f32> {
    if input.is_empty() || source_rate == 0 {
        return Vec::new();
    }
    let output_len = input.len() * RECOGNITION_SAMPLE_RATE as usize / source_rate as usize;
    (0..output_len)
        .map(|index| {
            let position = index as f64 * source_rate as f64 / RECOGNITION_SAMPLE_RATE as f64;
            let left = (position.floor() as usize).min(input.len() - 1);
            let right = (left + 1).min(input.len() - 1);
            let fraction = (position - left as f64) as f32;
            input[left] * (1.0 - fraction) + input[right] * fraction
        })
        .collect()
}

fn transcribe(
    context: &WhisperContext,
    samples: &[f32],
    mut metrics: LatencyMetrics,
    dropped_audio_chunks: usize,
    events: &mpsc::Sender<Event>,
) {
    if samples.len() < RECOGNITION_SAMPLE_RATE as usize / 2 {
        let _ = events.send(Event::Status(
            "Запись слишком короткая для распознавания. Удерживайте Mouse4 дольше и говорите ближе к микрофону.".into(),
        ));
        return;
    }
    let inference_started = std::time::Instant::now();
    let Ok(mut state) = context.create_state() else {
        let _ = events.send(Event::Status("Не удалось создать состояние Whisper".into()));
        return;
    };
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    // The application is configured for Russian-only speech; avoid per-utterance language guessing.
    params.set_language(Some("ru"));
    params.set_n_threads(
        std::thread::available_parallelism()
            .map(|n| n.get().min(2) as i32)
            .unwrap_or(2),
    );
    params.set_no_context(true);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    if let Err(error) = state.full(params, samples) {
        let _ = events.send(Event::Status(format!("Ошибка распознавания: {error}")));
        return;
    }
    metrics.inference_ms = inference_started.elapsed().as_millis();
    metrics.total_ms = metrics.post_release_ms + metrics.inference_ms;
    let text = normalize_asr_phrase(
        &(0..state.full_n_segments())
            .filter_map(|index| state.get_segment(index))
            .filter_map(|segment| segment.to_str().ok())
            .collect::<String>(),
    );
    if !text.is_empty() {
        let dropped_warning = if dropped_audio_chunks > 0 {
            format!(" · предупреждение: потеряно аудиопакетов {dropped_audio_chunks}")
        } else {
            String::new()
        };
        let _ = events.send(Event::Status(format!(
            "Распознано за {} мс · аудио {:.1} с · подготовка {} мс · trim {} мс · ресэмплинг {} мс · Whisper {} мс{}",
            metrics.total_ms, metrics.audio_seconds, metrics.post_release_ms, metrics.trim_ms, metrics.resample_ms, metrics.inference_ms, dropped_warning
        )));
        let _ = events.send(Event::Phrase(text));
    } else {
        let _ = events.send(Event::Status(
            "Whisper не распознал речь в записи. Проверьте микрофон и уровень сигнала.".into(),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_trailing_periods_and_capitalizes_only_first_character() {
        assert_eq!(normalize_asr_phrase("проверка."), "Проверка");
        assert_eq!(normalize_asr_phrase("проверка..."), "Проверка");
        assert_eq!(normalize_asr_phrase(" вопрос? "), "Вопрос?");
        assert_eq!(normalize_asr_phrase("да!"), "Да!");
        assert_eq!(normalize_asr_phrase("версия 2.0."), "Версия 2.0");
        assert_eq!(normalize_asr_phrase("éclair."), "Éclair");
        assert_eq!(normalize_asr_phrase("  "), "");
    }

    #[test]
    fn resamples_48khz_to_16khz() {
        let input = vec![0.25; 48_000];
        let output = resample_linear(&input, 48_000);
        assert_eq!(output.len(), 16_000);
        assert!(output.iter().all(|sample| (*sample - 0.25).abs() < 1e-6));
    }

    #[test]
    fn quiet_valid_recording_falls_back_to_untrimmed_audio() {
        let mut session = Session::default();
        session.push(AudioChunk {
            sample_rate: 16_000,
            channels: 1,
            samples: vec![0.003; 16_000],
        });
        let (samples, _) = session.finish().expect("quiet speech should be retained");
        assert_eq!(samples.len(), 16_000);
    }

    #[test]
    fn rejects_silent_and_short_sessions() {
        let mut silent = Session::default();
        silent.push(AudioChunk {
            sample_rate: 16_000,
            channels: 1,
            samples: vec![0.0; 16_000],
        });
        assert!(silent.finish().is_err());
        let mut short = Session::default();
        short.push(AudioChunk {
            sample_rate: 16_000,
            channels: 1,
            samples: vec![0.1; 2_000],
        });
        assert!(short.finish().is_err());
    }

    #[test]
    fn trims_silence_and_downmixes_stereo() {
        let mut session = Session::default();
        let samples = (0..24_000)
            .flat_map(|i| {
                let x = if (6_000..18_000).contains(&i) {
                    0.1
                } else {
                    0.0
                };
                [x, x]
            })
            .collect();
        session.push(AudioChunk {
            sample_rate: 16_000,
            channels: 2,
            samples,
        });
        let (result, _) = session.finish().expect("valid speech");
        assert!(result.len() < 24_000);
        assert!(result.len() > 10_000);
    }
}
