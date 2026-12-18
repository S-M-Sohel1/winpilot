//! Microphone recording (cpal) and speech-to-text over an OpenAI-compatible API.

use anyhow::{Context, Result, anyhow, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Sample, SampleFormat, SizedSample};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TARGET_RATE: u32 = 16_000;

enum Cmd {
    Start(mpsc::Sender<Result<()>>),
    Stop(mpsc::Sender<Result<Clip>>),
}

/// A finished recording, as a 16 kHz mono WAV.
pub struct Clip {
    pub wav: Vec<u8>,
    pub seconds: f32,
}

/// Owns the audio thread; the cpal stream never leaves it.
#[derive(Clone)]
pub struct Recorder {
    tx: mpsc::Sender<Cmd>,
}

struct Capture {
    samples: Arc<Mutex<Vec<f32>>>,
    rate: u32,
}

fn build<T: SizedSample>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    channels: usize,
    samples: Arc<Mutex<Vec<f32>>>,
) -> Result<cpal::Stream>
where
    f32: cpal::FromSample<T>,
{
    let stream = device.build_input_stream(
        config,
        move |data: &[T], _: &_| {
            let mut buf = samples.lock().unwrap();
            for frame in data.chunks(channels.max(1)) {
                let sum: f32 = frame.iter().map(|s| f32::from_sample(*s)).sum();
                buf.push(sum / frame.len() as f32);
            }
        },
        |e| tracing::warn!("microphone error: {e}"),
        None,
    )?;
    Ok(stream)
}

fn start_stream() -> Result<(cpal::Stream, Capture)> {
    let host = cpal::default_host();
    let device = host.default_input_device().ok_or_else(|| anyhow!("no microphone found"))?;
    let supported = device.default_input_config().context("the microphone has no usable format")?;
    let rate = supported.sample_rate();
    let channels = supported.channels() as usize;
    let samples = Arc::new(Mutex::new(Vec::with_capacity(rate as usize * 10)));
    let config = supported.config();
    let s = samples.clone();
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, config, channels, s)?,
        SampleFormat::I16 => build::<i16>(&device, config, channels, s)?,
        SampleFormat::I32 => build::<i32>(&device, config, channels, s)?,
        SampleFormat::U16 => build::<u16>(&device, config, channels, s)?,
        SampleFormat::I8 => build::<i8>(&device, config, channels, s)?,
        f => bail!("unsupported microphone format {f}"),
    };
    stream.play()?;
    Ok((stream, Capture { samples, rate }))
}

/// Linear resampling to 16 kHz.
fn resample(input: &[f32], from: u32) -> Vec<f32> {
    if from == TARGET_RATE || input.is_empty() {
        return input.to_vec();
    }
    let ratio = from as f64 / TARGET_RATE as f64;
    let n = (input.len() as f64 / ratio).floor() as usize;
    (0..n)
        .map(|i| {
            let pos = i as f64 * ratio;
            let j = pos as usize;
            let frac = (pos - j as f64) as f32;
            let a = input[j];
            let b = *input.get(j + 1).unwrap_or(&a);
            a + (b - a) * frac
        })
        .collect()
}

/// 16-bit PCM mono WAV.
pub fn wav(samples: &[f32], rate: u32) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&((s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16).to_le_bytes());
    }
    out
}

impl Recorder {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel::<Cmd>();
        std::thread::Builder::new()
            .name("winpilot-audio".into())
            .spawn(move || {
                let mut active: Option<(cpal::Stream, Capture)> = None;
                for cmd in rx {
                    match cmd {
                        Cmd::Start(reply) => {
                            active = None;
                            let r = start_stream().map(|a| {
                                active = Some(a);
                            });
                            let _ = reply.send(r);
                        }
                        Cmd::Stop(reply) => {
                            let r = match active.take() {
                                None => Err(anyhow!("not recording")),
                                Some((stream, cap)) => {
                                    drop(stream);
                                    let raw = std::mem::take(&mut *cap.samples.lock().unwrap());
                                    let mono = resample(&raw, cap.rate);
                                    let seconds = mono.len() as f32 / TARGET_RATE as f32;
                                    Ok(Clip { wav: wav(&mono, TARGET_RATE), seconds })
                                }
                            };
                            let _ = reply.send(r);
                        }
                    }
                }
            })
            .expect("audio thread");
        Self { tx }
    }

    pub fn start(&self) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        self.tx.send(Cmd::Start(tx)).map_err(|_| anyhow!("audio thread stopped"))?;
        rx.recv_timeout(Duration::from_secs(5)).map_err(|_| anyhow!("the microphone didn't start"))?
    }

    pub fn stop(&self) -> Result<Clip> {
        let (tx, rx) = mpsc::channel();
        self.tx.send(Cmd::Stop(tx)).map_err(|_| anyhow!("audio thread stopped"))?;
        rx.recv_timeout(Duration::from_secs(5)).map_err(|_| anyhow!("the microphone didn't stop"))?
    }
}

/// Sends a WAV to `{base_url}/audio/transcriptions` and returns the text.
pub async fn transcribe(base_url: &str, model: &str, api_key: &str, clip: Clip) -> Result<String> {
    if api_key.is_empty() {
        bail!("no API key for speech to text; add one in Settings");
    }
    let url = format!("{}/audio/transcriptions", base_url.trim_end_matches('/'));
    let form = reqwest::multipart::Form::new()
        .text("model", model.to_string())
        .text("response_format", "json")
        .part("file", reqwest::multipart::Part::bytes(clip.wav).file_name("speech.wav").mime_str("audio/wav")?);
    let resp = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()?
        .post(&url)
        .bearer_auth(api_key)
        .multipart(form)
        .send()
        .await
        .with_context(|| format!("couldn't reach {url}"))?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        let short: String = text.chars().take(300).collect();
        bail!("speech to text returned {status}: {short}");
    }
    let v: serde_json::Value = serde_json::from_str(&text).context("speech to text returned something that isn't JSON")?;
    Ok(v["text"].as_str().unwrap_or("").trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_and_length() {
        let w = wav(&[0.0, 0.5, -0.5, 1.0], 16_000);
        assert_eq!(&w[..4], b"RIFF");
        assert_eq!(&w[8..12], b"WAVE");
        assert_eq!(w.len(), 44 + 8);
        assert_eq!(u32::from_le_bytes(w[24..28].try_into().unwrap()), 16_000);
    }

    #[test]
    fn resample_48k_to_16k_keeps_duration() {
        let one_second: Vec<f32> = (0..48_000).map(|i| (i as f32 / 48.0).sin()).collect();
        let out = resample(&one_second, 48_000);
        assert!((out.len() as i64 - 16_000).abs() <= 1, "{}", out.len());
    }
}
