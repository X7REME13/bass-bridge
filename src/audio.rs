use crate::dsp::{normalize_slope_order, AdaptiveResampler, JitterController, SubwooferDsp, FFT_SIZE};
use crate::settings::Settings;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, SizedSample, Stream, StreamConfig};
use crossbeam_channel::{bounded, Receiver, Sender};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

trait PcmSample: SizedSample {
    fn to_unit_f32(self) -> f32;
    fn from_unit_f32(v: f32) -> Self;
}

impl PcmSample for f32 {
    #[inline]
    fn to_unit_f32(self) -> f32 {
        if self.is_finite() {
            self
        } else {
            0.0
        }
    }

    #[inline]
    fn from_unit_f32(v: f32) -> Self {
        if v.is_finite() {
            v
        } else {
            0.0
        }
    }
}

impl PcmSample for i16 {
    #[inline]
    fn to_unit_f32(self) -> f32 {
        self as f32 / 32768.0
    }

    #[inline]
    fn from_unit_f32(v: f32) -> Self {
        let clamped = if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 };
        (clamped * 32767.0).round() as i16
    }
}

impl PcmSample for i32 {
    #[inline]
    fn to_unit_f32(self) -> f32 {
        (self as f64 / 2147483648.0) as f32
    }

    #[inline]
    fn from_unit_f32(v: f32) -> Self {
        let clamped = if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 };
        (clamped as f64 * 2147483647.0).round() as i32
    }
}

impl PcmSample for u16 {
    #[inline]
    fn to_unit_f32(self) -> f32 {
        (self as f32 - 32768.0) / 32768.0
    }

    #[inline]
    fn from_unit_f32(v: f32) -> Self {
        let clamped = if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 };
        ((clamped * 32767.0) + 32768.0).round() as u16
    }
}

/// Lock-free atomic bridge transferring DSP parameters from the UI thread to the audio thread.
pub struct SharedDspParams {
    cutoff_hz: AtomicU32,
    slope_order: AtomicU8,
    subsonic_hz: AtomicU32,
    filter_q: AtomicU32,
    gain_db: AtomicU32,
    delay_ms: AtomicU32,
    stereo: AtomicBool,
    phase_inverted: AtomicBool,
    bypass: AtomicBool,
    limiter: AtomicBool,
    direct_sum: AtomicBool,
}

impl SharedDspParams {
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            cutoff_hz: AtomicU32::new(settings.cutoff_hz.to_bits()),
            slope_order: AtomicU8::new(normalize_slope_order(settings.slope_order)),
            subsonic_hz: AtomicU32::new(settings.subsonic_hz.to_bits()),
            filter_q: AtomicU32::new(settings.filter_q.to_bits()),
            gain_db: AtomicU32::new(settings.gain_db.to_bits()),
            delay_ms: AtomicU32::new(settings.delay_ms.to_bits()),
            stereo: AtomicBool::new(settings.stereo),
            phase_inverted: AtomicBool::new(settings.phase_inverted),
            bypass: AtomicBool::new(settings.bypass),
            limiter: AtomicBool::new(settings.limiter),
            direct_sum: AtomicBool::new(settings.direct_sum),
        }
    }

    pub fn update_from_settings(&self, settings: &Settings) {
        self.cutoff_hz
            .store(settings.cutoff_hz.to_bits(), Ordering::Relaxed);
        self.slope_order
            .store(normalize_slope_order(settings.slope_order), Ordering::Relaxed);
        self.subsonic_hz
            .store(settings.subsonic_hz.to_bits(), Ordering::Relaxed);
        self.filter_q
            .store(settings.filter_q.to_bits(), Ordering::Relaxed);
        self.gain_db
            .store(settings.gain_db.to_bits(), Ordering::Relaxed);
        self.delay_ms
            .store(settings.delay_ms.to_bits(), Ordering::Relaxed);
        self.stereo.store(settings.stereo, Ordering::Relaxed);
        self.phase_inverted
            .store(settings.phase_inverted, Ordering::Relaxed);
        self.bypass.store(settings.bypass, Ordering::Relaxed);
        self.limiter.store(settings.limiter, Ordering::Relaxed);
        self.direct_sum
            .store(settings.direct_sum, Ordering::Relaxed);
    }

    pub fn apply_to(&self, dsp: &mut SubwooferDsp) {
        dsp.set_cutoff(f32::from_bits(self.cutoff_hz.load(Ordering::Relaxed)));
        dsp.set_slope_order(self.slope_order.load(Ordering::Relaxed));
        dsp.set_subsonic_hz(f32::from_bits(self.subsonic_hz.load(Ordering::Relaxed)));
        dsp.set_filter_q(f32::from_bits(self.filter_q.load(Ordering::Relaxed)));
        dsp.set_gain_db(f32::from_bits(self.gain_db.load(Ordering::Relaxed)));
        dsp.set_delay_ms(f32::from_bits(self.delay_ms.load(Ordering::Relaxed)));
        dsp.set_stereo(self.stereo.load(Ordering::Relaxed));
        dsp.set_phase_inverted(self.phase_inverted.load(Ordering::Relaxed));
        dsp.set_bypass(self.bypass.load(Ordering::Relaxed));
        dsp.set_limiter(self.limiter.load(Ordering::Relaxed));
        dsp.set_direct_sum(self.direct_sum.load(Ordering::Relaxed));
    }
}

#[derive(Clone, Debug, Default)]
pub struct StreamMeta {
    pub input_name: String,
    pub input_mode: String,
    pub input_format: String,
    pub input_channels: usize,
    pub input_rate: u32,
    pub input_buf_mode: String,
    pub output_name: String,
    pub output_format: String,
    pub output_channels: usize,
    pub output_rate: u32,
    pub output_buf_mode: String,
}

#[derive(Clone, Debug, Default)]
pub struct AudioDebugSnapshot {
    pub running: bool,
    pub meta: StreamMeta,
    pub primed: bool,
    pub capture_callbacks: u64,
    pub playback_callbacks: u64,
    pub channel_drops: u64,
    pub active_underruns: u64,
    pub overrun_trims: u64,
    pub cb_in_frames: u32,
    pub cb_out_frames: u32,
    pub fifo_post_frames: u32,
    pub fifo_trough_frames: u32,
    pub cushion_ms: f32,
    pub drift_ppm: f32,
    pub buffer_ms: f32,
    pub limiter_gr_db: f32,
}

pub struct AudioTelemetry {
    primed: AtomicBool,
    capture_callbacks: AtomicU64,
    playback_callbacks: AtomicU64,
    channel_drops: AtomicU64,
    active_underruns: AtomicU64,
    overrun_trims: AtomicU64,
    cb_in_frames: AtomicU32,
    cb_out_frames: AtomicU32,
    fifo_post_frames: AtomicU32,
    fifo_trough_frames: AtomicU32,
    cushion_ms_tenths: AtomicU32,
    drift_ppm_bits: AtomicU32,
    limiter_gr_db_bits: AtomicU32,
}

impl Default for AudioTelemetry {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioTelemetry {
    pub fn new() -> Self {
        Self {
            primed: AtomicBool::new(false),
            capture_callbacks: AtomicU64::new(0),
            playback_callbacks: AtomicU64::new(0),
            channel_drops: AtomicU64::new(0),
            active_underruns: AtomicU64::new(0),
            overrun_trims: AtomicU64::new(0),
            cb_in_frames: AtomicU32::new(0),
            cb_out_frames: AtomicU32::new(0),
            fifo_post_frames: AtomicU32::new(0),
            fifo_trough_frames: AtomicU32::new(0),
            cushion_ms_tenths: AtomicU32::new(30),
            drift_ppm_bits: AtomicU32::new(0.0f32.to_bits()),
            limiter_gr_db_bits: AtomicU32::new(0.0f32.to_bits()),
        }
    }

    pub fn reset(&self) {
        self.primed.store(false, Ordering::Relaxed);
        self.capture_callbacks.store(0, Ordering::Relaxed);
        self.playback_callbacks.store(0, Ordering::Relaxed);
        self.channel_drops.store(0, Ordering::Relaxed);
        self.active_underruns.store(0, Ordering::Relaxed);
        self.overrun_trims.store(0, Ordering::Relaxed);
        self.cb_in_frames.store(0, Ordering::Relaxed);
        self.cb_out_frames.store(0, Ordering::Relaxed);
        self.fifo_post_frames.store(0, Ordering::Relaxed);
        self.fifo_trough_frames.store(0, Ordering::Relaxed);
        self.cushion_ms_tenths.store(30, Ordering::Relaxed);
        self.drift_ppm_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.limiter_gr_db_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
    }

    pub fn snapshot(
        &self,
        running: bool,
        buffer_ms: f32,
        meta: StreamMeta,
    ) -> AudioDebugSnapshot {
        AudioDebugSnapshot {
            running,
            meta,
            primed: self.primed.load(Ordering::Relaxed),
            capture_callbacks: self.capture_callbacks.load(Ordering::Relaxed),
            playback_callbacks: self.playback_callbacks.load(Ordering::Relaxed),
            channel_drops: self.channel_drops.load(Ordering::Relaxed),
            active_underruns: self.active_underruns.load(Ordering::Relaxed),
            overrun_trims: self.overrun_trims.load(Ordering::Relaxed),
            cb_in_frames: self.cb_in_frames.load(Ordering::Relaxed),
            cb_out_frames: self.cb_out_frames.load(Ordering::Relaxed),
            fifo_post_frames: self.fifo_post_frames.load(Ordering::Relaxed),
            fifo_trough_frames: self.fifo_trough_frames.load(Ordering::Relaxed),
            cushion_ms: self.cushion_ms_tenths.load(Ordering::Relaxed) as f32 / 10.0,
            drift_ppm: f32::from_bits(self.drift_ppm_bits.load(Ordering::Relaxed)),
            buffer_ms,
            limiter_gr_db: f32::from_bits(self.limiter_gr_db_bits.load(Ordering::Relaxed)),
        }
    }
}

struct RingWave {
    buf: Vec<f32>,
    write_pos: usize,
}

impl RingWave {
    fn new(len: usize) -> Self {
        Self {
            buf: vec![0.0; len],
            write_pos: 0,
        }
    }

    fn push(&mut self, samples: &[f32]) {
        let cap = self.buf.len();
        if samples.is_empty() || cap == 0 {
            return;
        }
        if samples.len() >= cap {
            self.buf.copy_from_slice(&samples[samples.len() - cap..]);
            self.write_pos = 0;
            return;
        }
        let first = (cap - self.write_pos).min(samples.len());
        self.buf[self.write_pos..self.write_pos + first].copy_from_slice(&samples[..first]);
        let rem = samples.len() - first;
        if rem > 0 {
            self.buf[..rem].copy_from_slice(&samples[first..]);
            self.write_pos = rem;
        } else {
            self.write_pos = (self.write_pos + first) % cap;
        }
    }

    fn snapshot_into(&self, dst: &mut [f32]) {
        let cap = self.buf.len();
        if cap == 0 || dst.is_empty() {
            return;
        }
        let n = dst.len().min(cap);
        let start = (self.write_pos + cap - n) % cap;
        let first = (cap - start).min(n);
        dst[..first].copy_from_slice(&self.buf[start..start + first]);
        if first < n {
            dst[first..].copy_from_slice(&self.buf[..n - first]);
        }
    }

    fn clear(&mut self) {
        self.buf.fill(0.0);
        self.write_pos = 0;
    }
}

#[inline]
fn atomic_max_f32(target: &AtomicU32, val: f32) {
    if !val.is_finite() {
        return;
    }
    let mut cur = target.load(Ordering::Relaxed);
    loop {
        let cur_f = f32::from_bits(cur);
        if val <= cur_f {
            break;
        }
        match target.compare_exchange_weak(
            cur,
            val.to_bits(),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(next) => cur = next,
        }
    }
}

/// Real-time 4096-sample ring buffers and peak-hold atomics for FFT spectrum & oscilloscope UI.
#[derive(Clone)]
pub struct VisualizerTap {
    input_ring: Arc<Mutex<RingWave>>,
    bass_ring: Arc<Mutex<RingWave>>,
    peak_in_bits: Arc<AtomicU32>,
    peak_out_bits: Arc<AtomicU32>,
}

impl Default for VisualizerTap {
    fn default() -> Self {
        Self::new()
    }
}

impl VisualizerTap {
    pub fn new() -> Self {
        Self {
            input_ring: Arc::new(Mutex::new(RingWave::new(FFT_SIZE))),
            bass_ring: Arc::new(Mutex::new(RingWave::new(FFT_SIZE))),
            peak_in_bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
            peak_out_bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
        }
    }

    pub fn push_input(&self, samples: &[f32]) {
        let mut max_abs = 0.0f32;
        for &s in samples {
            let a = s.abs();
            if a > max_abs {
                max_abs = a;
            }
        }
        atomic_max_f32(&self.peak_in_bits, max_abs);
        if let Ok(mut ring) = self.input_ring.try_lock() {
            ring.push(samples);
        }
    }

    pub fn push_bass(&self, samples: &[f32]) {
        let mut max_abs = 0.0f32;
        for &s in samples {
            let a = s.abs();
            if a > max_abs {
                max_abs = a;
            }
        }
        atomic_max_f32(&self.peak_out_bits, max_abs);
        if let Ok(mut ring) = self.bass_ring.try_lock() {
            ring.push(samples);
        }
    }

    pub fn take_peaks(&self) -> (f32, f32) {
        let p_in = f32::from_bits(self.peak_in_bits.swap(0.0f32.to_bits(), Ordering::Relaxed));
        let p_out = f32::from_bits(self.peak_out_bits.swap(0.0f32.to_bits(), Ordering::Relaxed));
        (p_in, p_out)
    }

    pub fn snapshot_input(&self, dst: &mut [f32]) {
        if let Ok(ring) = self.input_ring.lock() {
            ring.snapshot_into(dst);
        }
    }

    pub fn snapshot_bass(&self, dst: &mut [f32]) {
        if let Ok(ring) = self.bass_ring.lock() {
            ring.snapshot_into(dst);
        }
    }

    pub fn clear(&self) {
        self.peak_in_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        self.peak_out_bits
            .store(0.0f32.to_bits(), Ordering::Relaxed);
        if let Ok(mut ring) = self.input_ring.lock() {
            ring.clear();
        }
        if let Ok(mut ring) = self.bass_ring.lock() {
            ring.clear();
        }
    }
}

pub struct AudioEngine {
    _capture_stream: Option<Stream>,
    _playback_stream: Option<Stream>,
    pub running: Arc<AtomicBool>,
    pub params: Arc<SharedDspParams>,
    pub tap: VisualizerTap,
    pub in_rate: Arc<AtomicU32>,
    pub out_rate: Arc<AtomicU32>,
    pub buffer_ms_tenths: Arc<AtomicU32>,
    pub telemetry: Arc<AudioTelemetry>,
    pub meta: Arc<Mutex<StreamMeta>>,
    pub input_error: Arc<Mutex<Option<String>>>,
    pub output_error: Arc<Mutex<Option<String>>>,
}

impl Default for AudioEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioEngine {
    pub fn new() -> Self {
        Self {
            _capture_stream: None,
            _playback_stream: None,
            running: Arc::new(AtomicBool::new(false)),
            params: Arc::new(SharedDspParams::from_settings(&Settings::default())),
            tap: VisualizerTap::new(),
            in_rate: Arc::new(AtomicU32::new(0)),
            out_rate: Arc::new(AtomicU32::new(0)),
            buffer_ms_tenths: Arc::new(AtomicU32::new(0)),
            telemetry: Arc::new(AudioTelemetry::new()),
            meta: Arc::new(Mutex::new(StreamMeta::default())),
            input_error: Arc::new(Mutex::new(None)),
            output_error: Arc::new(Mutex::new(None)),
        }
    }

    pub fn list_output_devices() -> Vec<String> {
        let host = cpal::default_host();
        host.output_devices()
            .map(|devices| devices.filter_map(|d| d.name().ok()).collect())
            .unwrap_or_default()
    }

    pub fn list_input_devices() -> Vec<String> {
        let host = cpal::default_host();
        host.input_devices()
            .map(|devices| devices.filter_map(|d| d.name().ok()).collect())
            .unwrap_or_default()
    }

    pub fn default_output_device_name() -> Option<String> {
        cpal::default_host()
            .default_output_device()
            .and_then(|d| d.name().ok())
    }

    pub fn sync_settings(&self, settings: &Settings) {
        self.params.update_from_settings(settings);
    }

    pub fn active_rates(&self) -> (u32, u32) {
        (
            self.in_rate.load(Ordering::Relaxed),
            self.out_rate.load(Ordering::Relaxed),
        )
    }

    pub fn measured_buffer_ms(&self) -> f32 {
        self.buffer_ms_tenths.load(Ordering::Relaxed) as f32 / 10.0
    }

    pub fn debug_snapshot(&self) -> AudioDebugSnapshot {
        let meta = self
            .meta
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default();
        self.telemetry
            .snapshot(self.is_running(), self.measured_buffer_ms(), meta)
    }

    pub fn stream_error(&self) -> Option<String> {
        let in_err = self.input_error.lock().ok().and_then(|e| e.clone());
        let out_err = self.output_error.lock().ok().and_then(|e| e.clone());
        match (in_err, out_err) {
            (Some(a), Some(b)) => Some(format!("{a} | {b}")),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    pub fn start(&mut self, settings: &Settings) -> Result<(), String> {
        self.stop();
        self.params.update_from_settings(settings);
        self.telemetry.reset();

        let host = cpal::default_host();

        // 1. Resolve Capture Device (WASAPI loopback on an output device, or physical input device)
        let (input_device, input_is_loopback) = if let Some(ref name) = settings.input_device {
            if let Some(dev) = host
                .output_devices()
                .ok()
                .and_then(|mut devs| devs.find(|d| d.name().ok().as_deref() == Some(name)))
            {
                (dev, true)
            } else if let Some(dev) = host
                .input_devices()
                .ok()
                .and_then(|mut devs| devs.find(|d| d.name().ok().as_deref() == Some(name)))
            {
                (dev, false)
            } else if let Some(dev) = host.default_output_device() {
                (dev, true)
            } else {
                return Err(format!("Capture device \"{name}\" not found."));
            }
        } else if let Some(dev) = host.default_output_device() {
            (dev, true)
        } else if let Some(dev) = host.default_input_device() {
            (dev, false)
        } else {
            return Err("No default playback device found for loopback capture.".to_string());
        };

        // 2. Resolve Subwoofer Output Device
        let output_device = if let Some(ref name) = settings.output_device {
            host.output_devices()
                .map_err(|e| e.to_string())?
                .find(|d| d.name().ok().as_deref() == Some(name))
                .or_else(|| host.default_output_device())
        } else {
            host.default_output_device()
        }
        .ok_or_else(|| "No output device found for subwoofer routing.".to_string())?;

        // 3. Feedback Loop Guard: prevent capturing WASAPI loopback and playing back into the same endpoint
        let in_name = input_device.name().ok();
        let out_name = output_device.name().ok();
        if input_is_loopback && in_name.is_some() && in_name == out_name {
            return Err(format!(
                "Input and output are both set to \"{}\". Select a different secondary output device to avoid an audio feedback loop.",
                in_name.unwrap()
            ));
        }

        let in_config = if input_is_loopback {
            input_device
                .default_output_config()
                .or_else(|_| input_device.default_input_config())
        } else {
            input_device
                .default_input_config()
                .or_else(|_| input_device.default_output_config())
        }
        .map_err(|e| format!("Failed to read capture format: {e}"))?;

        let out_config = output_device
            .default_output_config()
            .map_err(|e| format!("Failed to read output format: {e}"))?;

        let in_rate = in_config.sample_rate().0;
        let out_rate = out_config.sample_rate().0;
        let in_channels = (in_config.channels() as usize).max(1);
        let out_channels = (out_config.channels() as usize).max(1);
        let in_format = in_config.sample_format();
        let out_format = out_config.sample_format();
        let (low_cfg_in, low_frames_in) = low_latency_stream_config(&in_config, 4);
        let default_cfg_in = in_config.config();
        let (low_cfg_out, low_frames_out) = low_latency_stream_config(&out_config, 4);
        let default_cfg_out = out_config.config();

        let (tx, rx): (Sender<[f32; 2]>, Receiver<[f32; 2]>) = bounded(16384);

        let tap_in = self.tap.clone();
        let in_error = self.input_error.clone();
        let telemetry_in = self.telemetry.clone();
        if let Ok(mut e) = in_error.lock() {
            *e = None;
        }

        let (capture_stream, in_used_fixed) = match in_format {
            SampleFormat::F32 => try_build_capture::<f32>(
                &input_device,
                &low_cfg_in,
                &default_cfg_in,
                in_channels,
                tx,
                tap_in,
                in_error,
                telemetry_in,
            ),
            SampleFormat::I16 => try_build_capture::<i16>(
                &input_device,
                &low_cfg_in,
                &default_cfg_in,
                in_channels,
                tx,
                tap_in,
                in_error,
                telemetry_in,
            ),
            SampleFormat::I32 => try_build_capture::<i32>(
                &input_device,
                &low_cfg_in,
                &default_cfg_in,
                in_channels,
                tx,
                tap_in,
                in_error,
                telemetry_in,
            ),
            SampleFormat::U16 => try_build_capture::<u16>(
                &input_device,
                &low_cfg_in,
                &default_cfg_in,
                in_channels,
                tx,
                tap_in,
                in_error,
                telemetry_in,
            ),
            other => {
                return Err(format!("Unsupported capture audio format: {other:?}"));
            }
        }
        .map_err(|e| format!("Failed to create capture stream: {e}"))?;

        let params_shared = self.params.clone();
        let tap_bass = self.tap.clone();
        let out_error = self.output_error.clone();
        let telemetry_out = self.telemetry.clone();
        if let Ok(mut e) = out_error.lock() {
            *e = None;
        }

        let mut dsp = SubwooferDsp::new(
            settings.cutoff_hz,
            settings.gain_db,
            settings.delay_ms,
            settings.stereo,
            settings.phase_inverted,
            settings.bypass,
            settings.limiter,
            settings.direct_sum,
            out_rate,
        );
        params_shared.apply_to(&mut dsp);

        self.buffer_ms_tenths.store(0, Ordering::Relaxed);
        let buf_ms_tenths = self.buffer_ms_tenths.clone();

        let (playback_stream, out_used_fixed) = match out_format {
            SampleFormat::F32 => try_build_playback::<f32>(
                &output_device,
                &low_cfg_out,
                &default_cfg_out,
                in_rate,
                out_rate,
                out_channels,
                rx,
                dsp,
                params_shared,
                tap_bass,
                out_error,
                buf_ms_tenths,
                telemetry_out,
            ),
            SampleFormat::I16 => try_build_playback::<i16>(
                &output_device,
                &low_cfg_out,
                &default_cfg_out,
                in_rate,
                out_rate,
                out_channels,
                rx,
                dsp,
                params_shared,
                tap_bass,
                out_error,
                buf_ms_tenths,
                telemetry_out,
            ),
            SampleFormat::I32 => try_build_playback::<i32>(
                &output_device,
                &low_cfg_out,
                &default_cfg_out,
                in_rate,
                out_rate,
                out_channels,
                rx,
                dsp,
                params_shared,
                tap_bass,
                out_error,
                buf_ms_tenths,
                telemetry_out,
            ),
            SampleFormat::U16 => try_build_playback::<u16>(
                &output_device,
                &low_cfg_out,
                &default_cfg_out,
                in_rate,
                out_rate,
                out_channels,
                rx,
                dsp,
                params_shared,
                tap_bass,
                out_error,
                buf_ms_tenths,
                telemetry_out,
            ),
            other => {
                return Err(format!("Unsupported output audio format: {other:?}"));
            }
        }
        .map_err(|e| format!("Failed to create subwoofer output stream: {e}"))?;

        if let Ok(mut meta) = self.meta.lock() {
            *meta = StreamMeta {
                input_name: in_name.unwrap_or_else(|| "Unknown".to_string()),
                input_mode: if input_is_loopback {
                    "WASAPI Loopback".to_string()
                } else {
                    "Direct Input".to_string()
                },
                input_format: format!("{in_format:?}"),
                input_channels: in_channels,
                input_rate: in_rate,
                input_buf_mode: format_buf_mode(in_used_fixed, low_frames_in, in_rate),
                output_name: out_name.unwrap_or_else(|| "Unknown".to_string()),
                output_format: format!("{out_format:?}"),
                output_channels: out_channels,
                output_rate: out_rate,
                output_buf_mode: format_buf_mode(out_used_fixed, low_frames_out, out_rate),
            };
        }

        capture_stream.play().map_err(|e| e.to_string())?;
        playback_stream.play().map_err(|e| e.to_string())?;

        self.in_rate.store(in_rate, Ordering::Relaxed);
        self.out_rate.store(out_rate, Ordering::Relaxed);
        self._capture_stream = Some(capture_stream);
        self._playback_stream = Some(playback_stream);
        self.running.store(true, Ordering::SeqCst);

        Ok(())
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        self._capture_stream = None;
        self._playback_stream = None;
        self.in_rate.store(0, Ordering::Relaxed);
        self.out_rate.store(0, Ordering::Relaxed);
        self.buffer_ms_tenths.store(0, Ordering::Relaxed);
        self.telemetry.reset();
        if let Ok(mut meta) = self.meta.lock() {
            *meta = StreamMeta::default();
        }
        self.tap.clear();
        if let Ok(mut e) = self.input_error.lock() {
            *e = None;
        }
        if let Ok(mut e) = self.output_error.lock() {
            *e = None;
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }
}

fn format_buf_mode(used_fixed: bool, fixed_frames: u32, rate: u32) -> String {
    if used_fixed {
        let ms = fixed_frames as f32 * 1000.0 / rate.max(1) as f32;
        format!("Fixed ({fixed_frames}f / {ms:.1} ms)")
    } else {
        "Default (driver)".to_string()
    }
}

fn low_latency_stream_config(
    supported: &cpal::SupportedStreamConfig,
    target_ms: u32,
) -> (StreamConfig, u32) {
    let mut cfg = supported.config();
    let desired = ((supported.sample_rate().0 as u64 * target_ms as u64) / 1000).max(64)
        as cpal::FrameCount;
    let chosen = match supported.buffer_size() {
        cpal::SupportedBufferSize::Range { min, max } => desired.clamp(*min, *max),
        cpal::SupportedBufferSize::Unknown => desired,
    };
    cfg.buffer_size = cpal::BufferSize::Fixed(chosen);
    (cfg, chosen)
}

#[allow(clippy::too_many_arguments)]
fn try_build_capture<S: PcmSample + 'static>(
    device: &cpal::Device,
    low_cfg: &StreamConfig,
    default_cfg: &StreamConfig,
    channels: usize,
    tx: Sender<[f32; 2]>,
    tap_in: VisualizerTap,
    error_slot: Arc<Mutex<Option<String>>>,
    telemetry: Arc<AudioTelemetry>,
) -> Result<(Stream, bool), cpal::BuildStreamError> {
    match build_capture_stream::<S>(
        device,
        low_cfg,
        channels,
        tx.clone(),
        tap_in.clone(),
        error_slot.clone(),
        telemetry.clone(),
    ) {
        Ok(s) => Ok((s, true)),
        Err(_) => build_capture_stream::<S>(
            device,
            default_cfg,
            channels,
            tx,
            tap_in,
            error_slot,
            telemetry,
        )
        .map(|s| (s, false)),
    }
}

#[allow(clippy::too_many_arguments)]
fn try_build_playback<S: PcmSample + 'static>(
    device: &cpal::Device,
    low_cfg: &StreamConfig,
    default_cfg: &StreamConfig,
    in_rate: u32,
    out_rate: u32,
    out_channels: usize,
    rx: Receiver<[f32; 2]>,
    dsp: SubwooferDsp,
    params: Arc<SharedDspParams>,
    tap_bass: VisualizerTap,
    error_slot: Arc<Mutex<Option<String>>>,
    buffer_ms_tenths: Arc<AtomicU32>,
    telemetry: Arc<AudioTelemetry>,
) -> Result<(Stream, bool), cpal::BuildStreamError> {
    match build_playback_stream::<S>(
        device,
        low_cfg,
        in_rate,
        out_rate,
        out_channels,
        rx.clone(),
        dsp.clone(),
        params.clone(),
        tap_bass.clone(),
        error_slot.clone(),
        buffer_ms_tenths.clone(),
        telemetry.clone(),
    ) {
        Ok(s) => Ok((s, true)),
        Err(_) => build_playback_stream::<S>(
            device,
            default_cfg,
            in_rate,
            out_rate,
            out_channels,
            rx,
            dsp,
            params,
            tap_bass,
            error_slot,
            buffer_ms_tenths,
            telemetry,
        )
        .map(|s| (s, false)),
    }
}

fn build_capture_stream<S: PcmSample + 'static>(
    device: &cpal::Device,
    config: &StreamConfig,
    channels: usize,
    tx: Sender<[f32; 2]>,
    tap_in: VisualizerTap,
    error_slot: Arc<Mutex<Option<String>>>,
    telemetry: Arc<AudioTelemetry>,
) -> Result<Stream, cpal::BuildStreamError> {
    let mut viz_buf: Vec<f32> = Vec::with_capacity(2048);
    device.build_input_stream(
        config,
        move |data: &[S], _: &cpal::InputCallbackInfo| {
            viz_buf.clear();
            let cb_frames = (data.len() / channels) as u32;
            let mut drops = 0u64;
            for frame in data.chunks_exact(channels) {
                let l = frame[0].to_unit_f32();
                let r = if channels > 1 {
                    frame[1].to_unit_f32()
                } else {
                    l
                };
                if tx.try_send([l, r]).is_err() {
                    drops += 1;
                }
                viz_buf.push((l + r) * 0.5);
            }
            telemetry.capture_callbacks.fetch_add(1, Ordering::Relaxed);
            telemetry.cb_in_frames.store(cb_frames, Ordering::Relaxed);
            if drops > 0 {
                telemetry.channel_drops.fetch_add(drops, Ordering::Relaxed);
            }
            tap_in.push_input(&viz_buf);
        },
        move |err| {
            if let Ok(mut slot) = error_slot.lock() {
                *slot = Some(format!("Capture error: {err}"));
            }
        },
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_playback_stream<S: PcmSample + 'static>(
    device: &cpal::Device,
    config: &StreamConfig,
    in_rate: u32,
    out_rate: u32,
    out_channels: usize,
    rx: Receiver<[f32; 2]>,
    mut dsp: SubwooferDsp,
    params: Arc<SharedDspParams>,
    tap_bass: VisualizerTap,
    error_slot: Arc<Mutex<Option<String>>>,
    buffer_ms_tenths: Arc<AtomicU32>,
    telemetry: Arc<AudioTelemetry>,
) -> Result<Stream, cpal::BuildStreamError> {
    let mut resampler = AdaptiveResampler::new(in_rate, out_rate);
    let mut jitter = JitterController::new(in_rate, out_rate);
    let mut fifo: VecDeque<[f32; 2]> = VecDeque::with_capacity(16384);
    let mut viz_buf: Vec<f32> = Vec::with_capacity(2048);

    device.build_output_stream(
        config,
        move |data: &mut [S], _: &cpal::OutputCallbackInfo| {
            params.apply_to(&mut dsp);

            let mut received = 0usize;
            while let Ok(frame) = rx.try_recv() {
                fifo.push_back(frame);
                received += 1;
            }

            let needed_frames = (data.len() / out_channels).max(1);
            let step_ratio = jitter.begin_callback(&mut fifo, received, needed_frames);

            viz_buf.clear();
            let zero = S::from_unit_f32(0.0);
            let mut underran = false;

            for frame in data.chunks_exact_mut(out_channels) {
                let raw = if jitter.is_primed() {
                    match resampler.next_frame(&mut fifo, step_ratio) {
                        Some(f) => {
                            let gain = jitter.next_fade_gain();
                            [f[0] * gain, f[1] * gain]
                        }
                        None => {
                            underran = true;
                            if jitter.silent_callbacks <= 4 {
                                telemetry.active_underruns.fetch_add(1, Ordering::Relaxed);
                            }
                            jitter.on_underrun();
                            resampler.reset();
                            [0.0, 0.0]
                        }
                    }
                } else {
                    [0.0, 0.0]
                };

                let out = dsp.process_frame(raw);
                frame.fill(zero);
                frame[0] = S::from_unit_f32(out[0]);
                if out_channels > 1 {
                    frame[1] = S::from_unit_f32(out[1]);
                }
                viz_buf.push((out[0] + out[1]) * 0.5);
            }

            jitter.end_callback(&mut fifo, needed_frames, underran);
            let ms_tenths = if jitter.is_primed() {
                (jitter.estimated_buffer_ms(fifo.len(), needed_frames) * 10.0)
                    .round()
                    .clamp(0.0, 9999.0) as u32
            } else {
                0
            };
            buffer_ms_tenths.store(ms_tenths, Ordering::Relaxed);

            telemetry.playback_callbacks.fetch_add(1, Ordering::Relaxed);
            telemetry.primed.store(jitter.is_primed(), Ordering::Relaxed);
            telemetry
                .cb_out_frames
                .store(needed_frames as u32, Ordering::Relaxed);
            telemetry
                .fifo_post_frames
                .store(fifo.len() as u32, Ordering::Relaxed);
            telemetry
                .fifo_trough_frames
                .store(jitter.trough_frames() as u32, Ordering::Relaxed);
            telemetry.cushion_ms_tenths.store(
                (jitter.cushion_ms() * 10.0).round() as u32,
                Ordering::Relaxed,
            );
            telemetry
                .drift_ppm_bits
                .store(jitter.drift_ppm().to_bits(), Ordering::Relaxed);
            telemetry
                .overrun_trims
                .store(jitter.overrun_trims(), Ordering::Relaxed);
            telemetry
                .limiter_gr_db_bits
                .store(dsp.limiter_gain_reduction_db().to_bits(), Ordering::Relaxed);

            tap_bass.push_bass(&viz_buf);
        },
        move |err| {
            if let Ok(mut slot) = error_slot.lock() {
                *slot = Some(format!("Playback error: {err}"));
            }
        },
        None,
    )
}
