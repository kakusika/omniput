//! Cross-platform `cpal` audio capture and playback streams.
//!
//! - Playback uses the default output device and pulls frames from [`JitterBuffer`].
//! - Capture uses WASAPI loopback (`default_output_device().build_input_stream`)
//!   on Windows and the default input device on Linux.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Sample, SampleFormat, Stream, StreamConfig};
use omniput_audio_core::{AudioConfig, JitterBuffer};

pub struct AudioPlayback {
    _stream: Stream,
}

pub struct AudioCapture {
    _stream: Stream,
}

fn build_output_for_format<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    frame_samples: usize,
    jitter: Arc<Mutex<JitterBuffer>>,
) -> Result<Stream, String>
where
    T: cpal::SizedSample + cpal::FromSample<i16>,
{
    let mut pending: VecDeque<i16> = VecDeque::with_capacity(frame_samples * 2);
    let stream = device
        .build_output_stream(
            config,
            move |data: &mut [T], _| {
                if let Ok(mut jb) = jitter.try_lock() {
                    while pending.len() < data.len() {
                        pending.extend(jb.pop_frame(frame_samples));
                    }
                }
                for sample in data.iter_mut() {
                    let s = pending.pop_front().unwrap_or(0);
                    *sample = T::from_sample(s);
                }
            },
            |err| eprintln!("omniput-audio: playback stream error: {err}"),
            None,
        )
        .map_err(|e| format!("failed to build output stream: {e}"))?;
    stream
        .play()
        .map_err(|e| format!("failed to start playback stream: {e}"))?;
    Ok(stream)
}

pub fn start_playback(
    cfg: &AudioConfig,
    jitter: Arc<Mutex<JitterBuffer>>,
) -> Result<AudioPlayback, String> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| "no default audio output device found".to_string())?;
    let default_cfg = device
        .default_output_config()
        .map_err(|e| format!("failed to query default output config: {e}"))?;
    let stream_cfg = StreamConfig {
        channels: cfg.channels,
        sample_rate: cpal::SampleRate(cfg.sample_rate),
        buffer_size: cpal::BufferSize::Default,
    };
    let frame_samples = cfg.frame_samples();

    let stream = match default_cfg.sample_format() {
        SampleFormat::I16 => {
            build_output_for_format::<i16>(&device, &stream_cfg, frame_samples, jitter)?
        }
        SampleFormat::U16 => {
            build_output_for_format::<u16>(&device, &stream_cfg, frame_samples, jitter)?
        }
        SampleFormat::F32 => {
            build_output_for_format::<f32>(&device, &stream_cfg, frame_samples, jitter)?
        }
        other => {
            return Err(format!("unsupported output sample format: {other:?}"));
        }
    };
    Ok(AudioPlayback { _stream: stream })
}

fn build_input_for_format<T, F>(
    device: &cpal::Device,
    config: &StreamConfig,
    frame_samples: usize,
    mut on_frame: F,
) -> Result<Stream, String>
where
    T: cpal::SizedSample,
    i16: cpal::FromSample<T>,
    F: FnMut(Vec<i16>) + Send + 'static,
{
    let mut accum: Vec<i16> = Vec::with_capacity(frame_samples);
    let stream = device
        .build_input_stream(
            config,
            move |data: &[T], _| {
                for &s in data {
                    accum.push(i16::from_sample(s));
                    if accum.len() >= frame_samples {
                        let frame = std::mem::replace(
                            &mut accum,
                            Vec::with_capacity(frame_samples),
                        );
                        on_frame(frame);
                    }
                }
            },
            |err| eprintln!("omniput-audio: capture stream error: {err}"),
            None,
        )
        .map_err(|e| format!("failed to build capture stream: {e}"))?;
    stream
        .play()
        .map_err(|e| format!("failed to start capture stream: {e}"))?;
    Ok(stream)
}

pub fn start_capture<F>(cfg: &AudioConfig, on_frame: F) -> Result<AudioCapture, String>
where
    F: FnMut(Vec<i16>) + Send + 'static,
{
    let host = cpal::default_host();
    #[cfg(target_os = "windows")]
    let device = host
        .default_output_device()
        .ok_or_else(|| "no default audio output device for WASAPI loopback".to_string())?;
    #[cfg(not(target_os = "windows"))]
    let device = host
        .default_input_device()
        .ok_or_else(|| "no default audio input device found".to_string())?;

    #[cfg(target_os = "windows")]
    let default_cfg = device
        .default_output_config()
        .map_err(|e| format!("failed to query loopback config: {e}"))?;
    #[cfg(not(target_os = "windows"))]
    let default_cfg = device
        .default_input_config()
        .map_err(|e| format!("failed to query input config: {e}"))?;

    let stream_cfg = StreamConfig {
        channels: cfg.channels,
        sample_rate: cpal::SampleRate(cfg.sample_rate),
        buffer_size: cpal::BufferSize::Default,
    };
    let frame_samples = cfg.frame_samples();

    let stream = match default_cfg.sample_format() {
        SampleFormat::I16 => {
            build_input_for_format::<i16, _>(&device, &stream_cfg, frame_samples, on_frame)?
        }
        SampleFormat::U16 => {
            build_input_for_format::<u16, _>(&device, &stream_cfg, frame_samples, on_frame)?
        }
        SampleFormat::F32 => {
            build_input_for_format::<f32, _>(&device, &stream_cfg, frame_samples, on_frame)?
        }
        other => {
            return Err(format!("unsupported capture sample format: {other:?}"));
        }
    };
    Ok(AudioCapture { _stream: stream })
}
