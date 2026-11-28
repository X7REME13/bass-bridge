use crate::audio::{AudioDebugSnapshot, AudioEngine};
use crate::dsp::{
    compute_rta_30_bands, compute_spectrum_db, crossover_response_db,
    estimated_filter_group_delay_ms, normalize_slope_order, CrossoverCurve, FFT_SIZE, RTA_30_FREQS,
};
use crate::settings::Settings;
use eframe::egui::{self, Color32, Mesh, Pos2, Rect, Shape, Stroke, Vec2};
use std::time::Duration;

const BG_APP: Color32 = Color32::from_rgb(19, 20, 23);
const BG_CARD: Color32 = Color32::from_rgb(27, 29, 34);
const BG_PLOT: Color32 = Color32::from_rgb(13, 15, 18);
const BORDER: Color32 = Color32::from_rgb(42, 45, 53);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(232, 235, 240);
const TEXT_MUTED: Color32 = Color32::from_rgb(138, 146, 160);
const TEXT_DIM: Color32 = Color32::from_rgb(92, 99, 112);

const ACCENT_AMBER: Color32 = Color32::from_rgb(235, 134, 52);
const ACCENT_BLUE: Color32 = Color32::from_rgb(104, 138, 178);
const STATUS_GREEN: Color32 = Color32::from_rgb(63, 185, 80);
const STATUS_RED: Color32 = Color32::from_rgb(229, 83, 75);
const STATUS_WARN: Color32 = Color32::from_rgb(218, 156, 56);

#[derive(PartialEq, Clone, Copy)]
enum VisualizerTab {
    Crossover,
    Rta30,
    Waveform,
}

pub struct BassBridgeApp {
    settings: Settings,
    audio: AudioEngine,
    output_devices: Vec<String>,
    input_devices: Vec<String>,
    default_output_name: Option<String>,
    last_error: Option<String>,
    active_tab: VisualizerTab,
    // Persistent visualizer buffers (zero per-frame heap allocations)
    in_wave: Vec<f32>,
    bass_wave: Vec<f32>,
    in_fft_db: Vec<f32>,
    bass_fft_db: Vec<f32>,
    smooth_in_db: Vec<f32>,
    smooth_bass_db: Vec<f32>,
    rta_bars: [f32; 30],
    rta_peaks: [f32; 30],
    rta_peak_hold: [f32; 30],
    meter_in: f32,
    meter_out: f32,
    debug_copied_timer: f32,
}

impl BassBridgeApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        Self::apply_theme(&cc.egui_ctx);

        let settings = Settings::load();
        let output_devices = AudioEngine::list_output_devices();
        let input_devices = AudioEngine::list_input_devices();
        let default_output_name = AudioEngine::default_output_device_name();
        let audio = AudioEngine::new();

        let half_fft = FFT_SIZE / 2;
        let mut app = Self {
            settings,
            audio,
            output_devices,
            input_devices,
            default_output_name,
            last_error: None,
            active_tab: VisualizerTab::Crossover,
            in_wave: vec![0.0; FFT_SIZE],
            bass_wave: vec![0.0; FFT_SIZE],
            in_fft_db: vec![-96.0; half_fft],
            bass_fft_db: vec![-96.0; half_fft],
            smooth_in_db: vec![-96.0; half_fft],
            smooth_bass_db: vec![-96.0; half_fft],
            rta_bars: [-96.0; 30],
            rta_peaks: [-96.0; 30],
            rta_peak_hold: [0.0; 30],
            meter_in: 0.0,
            meter_out: 0.0,
            debug_copied_timer: 0.0,
        };

        if app.settings.enabled {
            if let Err(e) = app.audio.start(&app.settings) {
                app.last_error = Some(e);
                app.settings.enabled = false;
            }
        }

        app
    }

    fn apply_theme(ctx: &egui::Context) {
        let mut visuals = egui::Visuals::dark();
        visuals.dark_mode = true;
        visuals.panel_fill = BG_APP;
        visuals.window_fill = BG_APP;
        visuals.extreme_bg_color = BG_PLOT;
        visuals.faint_bg_color = Color32::from_rgb(23, 25, 30);
        visuals.override_text_color = Some(TEXT_PRIMARY);
        visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(235, 134, 52, 48);
        visuals.selection.stroke = Stroke::new(1.0, ACCENT_AMBER);

        visuals.widgets.noninteractive.bg_fill = BG_CARD;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
        visuals.widgets.noninteractive.rounding = egui::Rounding::same(5.0);

        visuals.widgets.inactive.bg_fill = Color32::from_rgb(33, 36, 43);
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(52, 56, 66));
        visuals.widgets.inactive.rounding = egui::Rounding::same(5.0);

        visuals.widgets.hovered.bg_fill = Color32::from_rgb(42, 46, 56);
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT_AMBER);
        visuals.widgets.hovered.rounding = egui::Rounding::same(5.0);

        visuals.widgets.active.bg_fill = Color32::from_rgb(48, 52, 64);
        visuals.widgets.active.bg_stroke = Stroke::new(1.2, ACCENT_AMBER);
        visuals.widgets.active.rounding = egui::Rounding::same(5.0);

        ctx.set_visuals(visuals);
    }

    fn refresh_devices(&mut self) {
        self.output_devices = AudioEngine::list_output_devices();
        self.input_devices = AudioEngine::list_input_devices();
        self.default_output_name = AudioEngine::default_output_device_name();
    }

    fn restart_if_running(&mut self) {
        if self.audio.is_running() {
            match self.audio.start(&self.settings) {
                Ok(()) => self.last_error = None,
                Err(e) => {
                    self.last_error = Some(e);
                    self.settings.enabled = false;
                }
            }
        }
    }

    fn sync_dsp_parameters(&self) {
        self.audio.sync_settings(&self.settings);
    }

    fn has_same_device_loopback(&self) -> Option<String> {
        let in_is_loopback = match self.settings.input_device.as_deref() {
            None => true,
            Some(name) => self.output_devices.iter().any(|d| d == name),
        };
        if !in_is_loopback {
            return None;
        }
        let resolved_in = self
            .settings
            .input_device
            .as_deref()
            .or(self.default_output_name.as_deref())?;
        let resolved_out = self
            .settings
            .output_device
            .as_deref()
            .or(self.default_output_name.as_deref())?;
        if resolved_in == resolved_out {
            Some(resolved_in.to_string())
        } else {
            None
        }
    }

    fn update_visualizer_state(&mut self, dt: f32) {
        if self.debug_copied_timer > 0.0 {
            self.debug_copied_timer = (self.debug_copied_timer - dt).max(0.0);
        }

        if !self.audio.is_running() {
            self.meter_in = 0.0;
            self.meter_out = 0.0;
            self.in_wave.fill(0.0);
            self.bass_wave.fill(0.0);
            self.smooth_in_db.fill(-96.0);
            self.smooth_bass_db.fill(-96.0);
            self.rta_bars.fill(-96.0);
            self.rta_peaks.fill(-96.0);
            self.rta_peak_hold.fill(0.0);
            return;
        }

        let (pk_in, pk_out) = self.audio.tap.take_peaks();
        let decay = (-dt / 0.25).exp();
        self.meter_in = pk_in.max(self.meter_in * decay);
        self.meter_out = pk_out.max(self.meter_out * decay);

        self.audio.tap.snapshot_input(&mut self.in_wave);
        self.audio.tap.snapshot_bass(&mut self.bass_wave);

        let (in_rate, _) = self.audio.active_rates();
        let sr_in = if in_rate > 0 { in_rate as f32 } else { 48000.0 };

        match self.active_tab {
            VisualizerTab::Crossover => {
                compute_spectrum_db(&self.in_wave, &mut self.in_fft_db);
                compute_spectrum_db(&self.bass_wave, &mut self.bass_fft_db);

                let alpha_down = 1.0 - (-dt / 0.18).exp();
                for (cur, &raw) in self.smooth_in_db.iter_mut().zip(self.in_fft_db.iter()) {
                    let alpha = if raw > *cur { 0.65 } else { alpha_down };
                    *cur += alpha * (raw - *cur);
                }
                for (cur, &raw) in self.smooth_bass_db.iter_mut().zip(self.bass_fft_db.iter()) {
                    let alpha = if raw > *cur { 0.65 } else { alpha_down };
                    *cur += alpha * (raw - *cur);
                }
            }
            VisualizerTab::Rta30 => {
                compute_spectrum_db(&self.in_wave, &mut self.in_fft_db);
                let mut raw_bands = [-96.0f32; 30];
                compute_rta_30_bands(&self.in_fft_db, sr_in, &mut raw_bands);

                let alpha_down = 1.0 - (-dt / 0.16).exp();
                for i in 0..30 {
                    let raw = raw_bands[i];
                    let alpha = if raw > self.rta_bars[i] { 0.72 } else { alpha_down };
                    self.rta_bars[i] += alpha * (raw - self.rta_bars[i]);

                    if self.rta_bars[i] >= self.rta_peaks[i] {
                        self.rta_peaks[i] = self.rta_bars[i];
                        self.rta_peak_hold[i] = 0.35;
                    } else if self.rta_peak_hold[i] > 0.0 {
                        self.rta_peak_hold[i] = (self.rta_peak_hold[i] - dt).max(0.0);
                    } else {
                        self.rta_peaks[i] = (self.rta_peaks[i] - 28.0 * dt).max(self.rta_bars[i]);
                    }
                }
            }
            VisualizerTab::Waveform => {}
        }
    }
}

impl eframe::App for BassBridgeApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let running = self.audio.is_running();
        if running || self.debug_copied_timer > 0.0 {
            ctx.request_repaint_after(Duration::from_millis(16));
        }

        let dt = ctx.input(|i| i.stable_dt).clamp(0.001, 0.1);
        self.update_visualizer_state(dt);

        let snap = if running || self.settings.show_debug {
            Some(self.audio.debug_snapshot())
        } else {
            None
        };

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);

                    // ==========================================
                    // 1. HEADER BAR
                    // ==========================================
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("BassBridge")
                                .size(18.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        egui::Frame::none()
                            .fill(Color32::from_rgb(33, 36, 43))
                            .stroke(Stroke::new(1.0, BORDER))
                            .rounding(egui::Rounding::same(4.0))
                            .inner_margin(egui::Margin::symmetric(6.0, 2.0))
                            .show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                                        .size(11.0)
                                        .monospace()
                                        .color(TEXT_MUTED),
                                );
                            });

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let btn_label = if running { "Stop" } else { "Start" };
                            let btn_fill = if running {
                                Color32::from_rgb(175, 58, 52)
                            } else {
                                Color32::from_rgb(194, 106, 38)
                            };
                            let btn = egui::Button::new(
                                egui::RichText::new(btn_label)
                                    .size(12.0)
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(btn_fill)
                            .min_size(Vec2::new(66.0, 26.0));

                            if ui.add(btn).clicked() {
                                if running {
                                    self.audio.stop();
                                    self.settings.enabled = false;
                                    self.settings.save();
                                    self.last_error = None;
                                } else {
                                    match self.audio.start(&self.settings) {
                                        Ok(()) => {
                                            self.last_error = None;
                                            self.settings.enabled = true;
                                            self.settings.save();
                                        }
                                        Err(e) => {
                                            self.last_error = Some(e);
                                            self.settings.enabled = false;
                                        }
                                    }
                                }
                            }

                            if seg_button(ui, self.settings.show_debug, "Debug")
                                .on_hover_text("Toggle live audio & DSP telemetry")
                                .clicked()
                            {
                                self.settings.show_debug = !self.settings.show_debug;
                                self.settings.save();
                            }

                            ui.add_space(4.0);

                            let status_text = if running {
                                let (ir, or) = self.audio.active_rates();
                                let buf_ms = self.audio.measured_buffer_ms();
                                let base = if ir > 0 && or > 0 {
                                    if ir == or {
                                        format!("Running · {} kHz", format_khz(or))
                                    } else {
                                        format!(
                                            "Running · {} -> {} kHz",
                                            format_khz(ir),
                                            format_khz(or)
                                        )
                                    }
                                } else {
                                    "Running".to_string()
                                };
                                if buf_ms > 0.0 {
                                    format!("{base} · {buf_ms:.0} ms")
                                } else {
                                    base
                                }
                            } else {
                                "Stopped".to_string()
                            };
                            let dot_color = if running { STATUS_GREEN } else { TEXT_DIM };

                            ui.label(
                                egui::RichText::new(status_text)
                                    .size(11.5)
                                    .color(if running { TEXT_PRIMARY } else { TEXT_MUTED }),
                            );
                            let (dot_rect, _) = ui.allocate_exact_size(
                                Vec2::new(8.0, 8.0),
                                egui::Sense::hover(),
                            );
                            ui.painter()
                                .circle_filled(dot_rect.center(), 3.5, dot_color);
                        });
                    });

                    // ==========================================
                    // 2. ROUTING CARD
                    // ==========================================
                    render_card(ui, "Routing", |ui| {
                        let combo_w = (ui.available_width() - 150.0).max(180.0);

                        egui::Grid::new("routing-grid")
                            .num_columns(2)
                            .spacing([10.0, 6.0])
                            .show(ui, |ui| {
                                ui.label(egui::RichText::new("Input").color(TEXT_MUTED));
                                ui.horizontal(|ui| {
                                    let default_in_label = match &self.default_output_name {
                                        Some(name) => format!("Default ({name})"),
                                        None => "System Default Playback".to_string(),
                                    };
                                    let selected_in = self
                                        .settings
                                        .input_device
                                        .clone()
                                        .unwrap_or_else(|| default_in_label.clone());

                                    let mut changed_in = false;
                                    egui::ComboBox::from_id_salt("input-device-combo")
                                        .selected_text(&selected_in)
                                        .width(combo_w)
                                        .show_ui(ui, |ui| {
                                            if ui
                                                .selectable_label(
                                                    self.settings.input_device.is_none(),
                                                    &default_in_label,
                                                )
                                                .clicked()
                                            {
                                                self.settings.input_device = None;
                                                changed_in = true;
                                            }
                                            for dev in &self.output_devices {
                                                let active = self.settings.input_device.as_deref()
                                                    == Some(dev.as_str());
                                                if ui
                                                    .selectable_label(
                                                        active,
                                                        format!("{dev} (Loopback)"),
                                                    )
                                                    .clicked()
                                                {
                                                    self.settings.input_device = Some(dev.clone());
                                                    changed_in = true;
                                                }
                                            }
                                            for dev in &self.input_devices {
                                                if !self.output_devices.contains(dev) {
                                                    let active =
                                                        self.settings.input_device.as_deref()
                                                            == Some(dev.as_str());
                                                    if ui
                                                        .selectable_label(
                                                            active,
                                                            format!("{dev} (Mic / Line)"),
                                                        )
                                                        .clicked()
                                                    {
                                                        self.settings.input_device =
                                                            Some(dev.clone());
                                                        changed_in = true;
                                                    }
                                                }
                                            }
                                        });

                                    if changed_in {
                                        self.settings.save();
                                        self.restart_if_running();
                                    }

                                    if ui
                                        .button("Refresh")
                                        .on_hover_text("Rescan audio endpoints")
                                        .clicked()
                                    {
                                        self.refresh_devices();
                                    }
                                });
                                ui.end_row();

                                ui.label(egui::RichText::new("Output").color(TEXT_MUTED));
                                ui.horizontal(|ui| {
                                    let default_out_label = match &self.default_output_name {
                                        Some(name) => format!("Default ({name})"),
                                        None => "System Default Output".to_string(),
                                    };
                                    let selected_out = self
                                        .settings
                                        .output_device
                                        .clone()
                                        .unwrap_or_else(|| default_out_label.clone());

                                    let mut changed_out = false;
                                    egui::ComboBox::from_id_salt("output-device-combo")
                                        .selected_text(&selected_out)
                                        .width(combo_w)
                                        .show_ui(ui, |ui| {
                                            if ui
                                                .selectable_label(
                                                    self.settings.output_device.is_none(),
                                                    &default_out_label,
                                                )
                                                .clicked()
                                            {
                                                self.settings.output_device = None;
                                                changed_out = true;
                                            }
                                            for dev in &self.output_devices {
                                                let active = self.settings.output_device.as_deref()
                                                    == Some(dev.as_str());
                                                if ui.selectable_label(active, dev).clicked() {
                                                    self.settings.output_device = Some(dev.clone());
                                                    changed_out = true;
                                                }
                                            }
                                        });

                                    if changed_out {
                                        self.settings.save();
                                        self.restart_if_running();
                                    }
                                });
                                ui.end_row();
                            });

                        let runtime_err = self
                            .last_error
                            .clone()
                            .or_else(|| self.audio.stream_error());

                        if let Some(err) = runtime_err {
                            render_notice(ui, &err, STATUS_RED);
                        } else if let Some(dev_name) = self.has_same_device_loopback() {
                            render_notice(
                                ui,
                                &format!(
                                    "Output matches loopback input ({dev_name}). Select a secondary output device before starting."
                                ),
                                STATUS_WARN,
                            );
                        }
                    });

                    // ==========================================
                    // 3. MONITOR CARD (CROSSOVER / 30-BAR / WAVEFORM)
                    // ==========================================
                    render_card(ui, "Monitor", |ui| {
                        ui.horizontal(|ui| {
                            if seg_button(
                                ui,
                                self.active_tab == VisualizerTab::Crossover,
                                "Crossover",
                            )
                            .clicked()
                            {
                                self.active_tab = VisualizerTab::Crossover;
                            }
                            if seg_button(ui, self.active_tab == VisualizerTab::Rta30, "30-Bar")
                                .on_hover_text("Full-range 30-band 1/3-octave RTA (25 Hz - 20 kHz)")
                                .clicked()
                            {
                                self.active_tab = VisualizerTab::Rta30;
                            }
                            if seg_button(
                                ui,
                                self.active_tab == VisualizerTab::Waveform,
                                "Waveform",
                            )
                            .clicked()
                            {
                                self.active_tab = VisualizerTab::Waveform;
                            }

                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    render_level_meter(
                                        ui,
                                        "OUT",
                                        self.meter_out,
                                        ACCENT_AMBER,
                                    );
                                    ui.add_space(6.0);
                                    render_level_meter(ui, "IN", self.meter_in, ACCENT_BLUE);
                                },
                            );
                        });

                        ui.add_space(2.0);

                        let (in_rate, out_rate) = self.audio.active_rates();
                        let sr_in = if in_rate > 0 { in_rate as f32 } else { 48000.0 };
                        let sr_out = if out_rate > 0 { out_rate as f32 } else { 48000.0 };

                        match self.active_tab {
                            VisualizerTab::Crossover => {
                                let (new_cutoff, finalize_drag) = render_spectrum_plot(
                                    ui,
                                    &self.smooth_in_db,
                                    &self.smooth_bass_db,
                                    sr_in,
                                    sr_out,
                                    &self.settings,
                                    running,
                                );
                                if let Some(hz) = new_cutoff {
                                    self.settings.cutoff_hz = hz;
                                    self.sync_dsp_parameters();
                                }
                                if finalize_drag {
                                    self.settings.save();
                                }
                            }
                            VisualizerTab::Rta30 => {
                                render_rta_30_plot(
                                    ui,
                                    &self.rta_bars,
                                    &self.rta_peaks,
                                    self.settings.cutoff_hz,
                                    running,
                                );
                            }
                            VisualizerTab::Waveform => {
                                render_oscilloscope(
                                    ui,
                                    &self.in_wave,
                                    &self.bass_wave,
                                    self.settings.bypass,
                                    running,
                                );
                            }
                        }
                    });

                    // ==========================================
                    // 4. CROSSOVER & OUTPUT CARD
                    // ==========================================
                    render_card(ui, "Crossover", |ui| {
                        let slider_w = (ui.available_width() - 255.0).max(120.0);
                        let mut needs_sync = false;
                        let mut needs_save = false;

                        egui::Grid::new("crossover-grid")
                            .num_columns(3)
                            .spacing([10.0, 7.0])
                            .show(ui, |ui| {
                                // Cutoff
                                ui.label(egui::RichText::new("Cutoff").color(TEXT_MUTED));
                                let mut cutoff = self.settings.cutoff_hz;
                                let r_cut = ui.add_sized(
                                    [slider_w, 20.0],
                                    egui::Slider::new(&mut cutoff, 20.0..=400.0)
                                        .step_by(1.0)
                                        .suffix(" Hz"),
                                );
                                if r_cut.changed() {
                                    self.settings.cutoff_hz = cutoff;
                                    needs_sync = true;
                                    if !r_cut.dragged() {
                                        needs_save = true;
                                    }
                                }
                                if r_cut.drag_stopped() {
                                    needs_save = true;
                                }

                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    for &hz in &[40.0f32, 80.0, 120.0, 160.0] {
                                        let active = (self.settings.cutoff_hz - hz).abs() < 0.5;
                                        if seg_button(ui, active, &format!("{hz:.0}")).clicked() {
                                            self.settings.cutoff_hz = hz;
                                            needs_sync = true;
                                            needs_save = true;
                                        }
                                    }
                                });
                                ui.end_row();

                                // Subsonic HPF
                                ui.label(egui::RichText::new("Subsonic").color(TEXT_MUTED));
                                let mut sub_hz = self.settings.subsonic_hz;
                                let r_sub = ui.add_sized(
                                    [slider_w, 20.0],
                                    egui::Slider::new(&mut sub_hz, 0.0..=60.0)
                                        .step_by(1.0)
                                        .suffix(" Hz"),
                                )
                                .on_hover_text("2nd-order high-pass filter protecting ported subs/shakers (< 5 Hz = Off)");
                                if r_sub.changed() {
                                    self.settings.subsonic_hz = if sub_hz < 5.0 { 0.0 } else { sub_hz };
                                    needs_sync = true;
                                    if !r_sub.dragged() {
                                        needs_save = true;
                                    }
                                }
                                if r_sub.drag_stopped() {
                                    needs_save = true;
                                }

                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    let is_off = self.settings.subsonic_hz < 5.0;
                                    if seg_button(ui, is_off, "Off").clicked() {
                                        self.settings.subsonic_hz = 0.0;
                                        needs_sync = true;
                                        needs_save = true;
                                    }
                                    for &hz in &[20.0f32, 30.0] {
                                        let active =
                                            (self.settings.subsonic_hz - hz).abs() < 0.5;
                                        if seg_button(ui, active, &format!("{hz:.0}")).clicked() {
                                            self.settings.subsonic_hz = hz;
                                            needs_sync = true;
                                            needs_save = true;
                                        }
                                    }
                                });
                                ui.end_row();

                                // Slope & Q Resonance
                                ui.label(egui::RichText::new("Slope / Q").color(TEXT_MUTED));
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    let cur_slope = normalize_slope_order(self.settings.slope_order);
                                    for &order in &[12u8, 24, 36, 48] {
                                        if seg_button(ui, cur_slope == order, &format!("{order} dB"))
                                            .clicked()
                                        {
                                            self.settings.slope_order = order;
                                            needs_sync = true;
                                            needs_save = true;
                                        }
                                    }
                                });
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    ui.label(egui::RichText::new("Q").size(11.0).color(TEXT_MUTED));
                                    let mut q = self.settings.filter_q;
                                    let r_q = ui.add_sized(
                                        [88.0, 20.0],
                                        egui::Slider::new(&mut q, 0.50..=2.00)
                                            .step_by(0.05)
                                            .fixed_decimals(2),
                                    )
                                    .on_hover_text("Crossover knee damping/resonance (0.71 = flat)");
                                    if r_q.changed() {
                                        self.settings.filter_q = q;
                                        needs_sync = true;
                                        if !r_q.dragged() {
                                            needs_save = true;
                                        }
                                    }
                                    if r_q.drag_stopped() {
                                        needs_save = true;
                                    }
                                    if (self.settings.filter_q - 0.707).abs() > 0.02
                                        && seg_button(ui, false, "Flat").clicked()
                                    {
                                        self.settings.filter_q = 0.707;
                                        needs_sync = true;
                                        needs_save = true;
                                    }
                                });
                                ui.end_row();

                                // Gain
                                ui.label(egui::RichText::new("Gain").color(TEXT_MUTED));
                                let mut gain = self.settings.gain_db;
                                let r_gain = ui.add_sized(
                                    [slider_w, 20.0],
                                    egui::Slider::new(&mut gain, -12.0..=30.0)
                                        .step_by(0.5)
                                        .suffix(" dB"),
                                );
                                if r_gain.changed() {
                                    self.settings.gain_db = gain;
                                    needs_sync = true;
                                    if !r_gain.dragged() {
                                        needs_save = true;
                                    }
                                }
                                if r_gain.drag_stopped() {
                                    needs_save = true;
                                }

                                let gr_db = snap.as_ref().map(|s| s.limiter_gr_db).unwrap_or(0.0);
                                if gr_db < -0.2 {
                                    ui.label(
                                        egui::RichText::new(format!("Limiter GR {gr_db:.1} dB"))
                                            .size(11.0)
                                            .monospace()
                                            .color(ACCENT_AMBER),
                                    );
                                } else {
                                    ui.label(
                                        egui::RichText::new(slope_summary_label(
                                            self.settings.slope_order,
                                        ))
                                        .size(11.0)
                                        .color(TEXT_DIM),
                                    );
                                }
                                ui.end_row();

                                // Delay
                                ui.label(egui::RichText::new("Delay").color(TEXT_MUTED));
                                let mut delay = self.settings.delay_ms;
                                let r_delay = ui.add_sized(
                                    [slider_w, 20.0],
                                    egui::Slider::new(&mut delay, 0.0..=500.0)
                                        .step_by(0.5)
                                        .suffix(" ms"),
                                );
                                if r_delay.changed() {
                                    self.settings.delay_ms = delay;
                                    needs_sync = true;
                                    if !r_delay.dragged() {
                                        needs_save = true;
                                    }
                                }
                                if r_delay.drag_stopped() {
                                    needs_save = true;
                                }
                                let dist_m = self.settings.delay_ms * 0.343;
                                ui.label(
                                    egui::RichText::new(format!("{dist_m:.2} m"))
                                        .size(11.5)
                                        .monospace()
                                        .color(TEXT_MUTED),
                                );
                                ui.end_row();
                            });

                        ui.separator();

                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);

                            if seg_button(ui, !self.settings.stereo, "Mono").clicked()
                                && self.settings.stereo
                            {
                                self.settings.stereo = false;
                                needs_sync = true;
                                needs_save = true;
                            }
                            if seg_button(ui, self.settings.stereo, "Stereo").clicked()
                                && !self.settings.stereo
                            {
                                self.settings.stereo = true;
                                needs_sync = true;
                                needs_save = true;
                            }

                            let sum_resp = ui.add_enabled(
                                !self.settings.stereo,
                                egui::Button::new(
                                    egui::RichText::new("Direct Sum (+6 dB)").size(11.5).color(
                                        if !self.settings.stereo && self.settings.direct_sum {
                                            TEXT_PRIMARY
                                        } else {
                                            TEXT_MUTED
                                        },
                                    ),
                                )
                                .fill(if !self.settings.stereo && self.settings.direct_sum {
                                    Color32::from_rgba_unmultiplied(235, 134, 52, 42)
                                } else {
                                    Color32::from_rgb(33, 36, 43)
                                })
                                .stroke(Stroke::new(
                                    1.0,
                                    if !self.settings.stereo && self.settings.direct_sum {
                                        ACCENT_AMBER
                                    } else {
                                        BORDER
                                    },
                                )),
                            );
                            if sum_resp
                                .on_hover_text("Sum L+R at full unity gain in Mono mode")
                                .clicked()
                            {
                                self.settings.direct_sum = !self.settings.direct_sum;
                                needs_sync = true;
                                needs_save = true;
                            }

                            if seg_button(ui, self.settings.limiter, "Limiter")
                                .on_hover_text(
                                    "Envelope peak limiter with C1 soft ceiling at -0.7 dBFS",
                                )
                                .clicked()
                            {
                                self.settings.limiter = !self.settings.limiter;
                                needs_sync = true;
                                needs_save = true;
                            }

                            if seg_button(ui, self.settings.phase_inverted, "Invert Phase")
                                .on_hover_text("Flip output polarity by 180 degrees")
                                .clicked()
                            {
                                self.settings.phase_inverted = !self.settings.phase_inverted;
                                needs_sync = true;
                                needs_save = true;
                            }

                            if seg_button(ui, self.settings.bypass, "Bypass")
                                .on_hover_text("Bypass crossover filtering for direct A/B comparison")
                                .clicked()
                            {
                                self.settings.bypass = !self.settings.bypass;
                                needs_sync = true;
                                needs_save = true;
                            }
                        });

                        if needs_sync {
                            self.sync_dsp_parameters();
                        }
                        if needs_save {
                            self.settings.save();
                        }
                    });

                    // ==========================================
                    // 5. COLLAPSIBLE DEBUG TELEMETRY CARD
                    // ==========================================
                    if self.settings.show_debug {
                        let debug_snap = snap.unwrap_or_default();
                        let cfg_path = Settings::config_path_string();
                        if render_debug_card(
                            ui,
                            &debug_snap,
                            &self.settings,
                            (self.meter_in, self.meter_out),
                            &cfg_path,
                            self.debug_copied_timer > 0.0,
                        ) {
                            let text = format_debug_report(
                                &debug_snap,
                                &self.settings,
                                (self.meter_in, self.meter_out),
                                &cfg_path,
                            );
                            ui.output_mut(|o| o.copied_text = text);
                            self.debug_copied_timer = 1.5;
                        }
                    }
                });
        });
    }
}

fn slope_summary_label(order: u8) -> &'static str {
    match normalize_slope_order(order) {
        12 => "BW2 · -12 dB/oct",
        24 => "LR4 · -24 dB/oct",
        36 => "BW6 · -36 dB/oct",
        _ => "LR8 · -48 dB/oct",
    }
}

fn format_khz(rate_hz: u32) -> String {
    if rate_hz % 1000 == 0 {
        format!("{}", rate_hz / 1000)
    } else {
        format!("{:.1}", rate_hz as f32 / 1000.0)
    }
}

fn format_dbfs(linear: f32) -> String {
    if linear > 0.0001 {
        format!("{:.1} dBFS", (20.0 * linear.log10()).clamp(-80.0, 12.0))
    } else {
        "-inf dBFS".to_string()
    }
}

fn seg_button(ui: &mut egui::Ui, active: bool, label: &str) -> egui::Response {
    let fill = if active {
        Color32::from_rgba_unmultiplied(235, 134, 52, 42)
    } else {
        Color32::from_rgb(33, 36, 43)
    };
    let stroke_color = if active { ACCENT_AMBER } else { BORDER };
    let text_color = if active { TEXT_PRIMARY } else { TEXT_MUTED };
    ui.add(
        egui::Button::new(egui::RichText::new(label).size(11.5).color(text_color))
            .fill(fill)
            .stroke(Stroke::new(1.0, stroke_color))
            .min_size(Vec2::new(28.0, 22.0)),
    )
}

fn render_notice(ui: &mut egui::Ui, text: &str, color: Color32) {
    ui.add_space(4.0);
    let bg = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 22);
    egui::Frame::none()
        .fill(bg)
        .stroke(Stroke::new(1.0, color))
        .rounding(egui::Rounding::same(4.0))
        .inner_margin(egui::Margin::symmetric(8.0, 5.0))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).size(11.5).color(TEXT_PRIMARY));
        });
}

fn render_card<R>(
    ui: &mut egui::Ui,
    title: &str,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    egui::Frame::none()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .rounding(egui::Rounding::same(6.0))
        .inner_margin(egui::Margin::symmetric(12.0, 10.0))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(title)
                    .size(11.0)
                    .strong()
                    .color(TEXT_MUTED),
            );
            ui.add_space(2.0);
            add_contents(ui)
        })
        .inner
}

// ==========================================
// REAL-TIME FFT SPECTRUM + CROSSOVER CURVE
// ==========================================
fn sample_spectrum_band_db(
    bins: &[f32],
    sample_rate: f32,
    hz_lo: f32,
    hz_center: f32,
    hz_hi: f32,
) -> f32 {
    if bins.is_empty() {
        return -96.0;
    }
    let max_idx = bins.len() - 1;
    let df = sample_rate.max(8000.0) / FFT_SIZE as f32;
    let b_lo = (hz_lo / df).clamp(1.0, max_idx as f32);
    let b_hi = (hz_hi / df).clamp(1.0, max_idx as f32);

    if (b_hi - b_lo) <= 1.0 {
        let bf = (hz_center / df).clamp(1.0, max_idx as f32);
        let i0 = bf.floor() as usize;
        let i1 = (i0 + 1).min(max_idx);
        let frac = bf - i0 as f32;
        bins[i0] + (bins[i1] - bins[i0]) * frac
    } else {
        let i_start = b_lo.floor() as usize;
        let i_end = (b_hi.ceil() as usize).min(max_idx);
        let mut peak = -120.0f32;
        for &val in &bins[i_start..=i_end] {
            if val > peak {
                peak = val;
            }
        }
        peak
    }
}

fn build_gradient_area_mesh(
    points: &[Pos2],
    bottom_y: f32,
    top_color: Color32,
    bottom_color: Color32,
) -> Mesh {
    let mut mesh = Mesh::default();
    if points.len() < 2 {
        return mesh;
    }
    for (i, &pt) in points.iter().enumerate() {
        mesh.colored_vertex(pt, top_color);
        mesh.colored_vertex(Pos2::new(pt.x, bottom_y), bottom_color);
        if i > 0 {
            let base = (i as u32 - 1) * 2;
            mesh.add_triangle(base, base + 2, base + 1);
            mesh.add_triangle(base + 1, base + 2, base + 3);
        }
    }
    mesh
}

fn render_spectrum_plot(
    ui: &mut egui::Ui,
    smooth_in_db: &[f32],
    smooth_bass_db: &[f32],
    sample_rate_in: f32,
    sample_rate_out: f32,
    settings: &Settings,
    running: bool,
) -> (Option<f32>, bool) {
    let desired_size = Vec2::new(ui.available_width(), 160.0);
    let (rect, response) = ui.allocate_exact_size(desired_size, egui::Sense::click_and_drag());
    let painter = ui.painter_at(rect);

    painter.rect_filled(rect, 5.0, BG_PLOT);
    painter.rect_stroke(rect, 5.0, Stroke::new(1.0, BORDER));

    let plot = Rect::from_min_max(
        Pos2::new(rect.left() + 34.0, rect.top() + 10.0),
        Pos2::new(rect.right() - 10.0, rect.bottom() - 18.0),
    );
    let (low_log, high_log) = (20f32.log10(), 1000f32.log10());
    let x_of = |hz: f32| plot.left() + (hz.log10() - low_log) / (high_log - low_log) * plot.width();

    let min_db = -54.0f32;
    let max_db = 18.0f32;
    let y_of = |db: f32| {
        let norm = (db.clamp(min_db, max_db) - min_db) / (max_db - min_db);
        plot.bottom() - norm * plot.height()
    };

    for &db in &[0.0f32, -12.0, -24.0, -36.0, -48.0] {
        let y = y_of(db);
        let grid_color = if db == 0.0 {
            Color32::from_rgb(56, 62, 74)
        } else {
            Color32::from_rgb(26, 30, 37)
        };
        painter.line_segment(
            [Pos2::new(plot.left(), y), Pos2::new(plot.right(), y)],
            Stroke::new(0.7, grid_color),
        );
        painter.text(
            Pos2::new(plot.left() - 4.0, y),
            egui::Align2::RIGHT_CENTER,
            format!("{db:.0}"),
            egui::FontId::monospace(9.5),
            TEXT_DIM,
        );
    }

    for &hz in &[30.0f32, 50.0, 80.0, 120.0, 200.0, 400.0, 700.0] {
        let x = x_of(hz);
        painter.line_segment(
            [Pos2::new(x, plot.top()), Pos2::new(x, plot.bottom())],
            Stroke::new(0.7, Color32::from_rgb(26, 30, 37)),
        );
        painter.text(
            Pos2::new(x, plot.bottom() + 4.0),
            egui::Align2::CENTER_TOP,
            format!("{hz:.0}"),
            egui::FontId::monospace(9.5),
            TEXT_DIM,
        );
    }

    let steps = 160usize;
    let freqs: Vec<f32> = (0..=steps)
        .map(|s| {
            let t = s as f32 / steps as f32;
            10f32.powf(low_log + t * (high_log - low_log))
        })
        .collect();

    if running {
        let mut in_pts = Vec::with_capacity(freqs.len());
        let mut bass_pts = Vec::with_capacity(freqs.len());

        for i in 0..freqs.len() {
            let f_curr = freqs[i];
            let f_prev = if i > 0 { freqs[i - 1] } else { f_curr * 0.95 };
            let f_next = if i + 1 < freqs.len() {
                freqs[i + 1]
            } else {
                f_curr * 1.05
            };
            let lo = 0.5 * (f_prev + f_curr);
            let hi = 0.5 * (f_curr + f_next);
            let x = x_of(f_curr);

            let db_in = sample_spectrum_band_db(smooth_in_db, sample_rate_in, lo, f_curr, hi);
            let db_bass = sample_spectrum_band_db(smooth_bass_db, sample_rate_out, lo, f_curr, hi);

            in_pts.push(Pos2::new(x, y_of(db_in)));
            bass_pts.push(Pos2::new(x, y_of(db_bass)));
        }

        let in_mesh = build_gradient_area_mesh(
            &in_pts,
            plot.bottom(),
            Color32::from_rgba_unmultiplied(104, 138, 178, 52),
            Color32::from_rgba_unmultiplied(104, 138, 178, 4),
        );
        painter.add(Shape::mesh(in_mesh));
        painter.add(Shape::line(
            in_pts,
            Stroke::new(1.1, Color32::from_rgba_unmultiplied(104, 138, 178, 175)),
        ));

        let bass_mesh = build_gradient_area_mesh(
            &bass_pts,
            plot.bottom(),
            Color32::from_rgba_unmultiplied(235, 134, 52, 80),
            Color32::from_rgba_unmultiplied(235, 134, 52, 8),
        );
        painter.add(Shape::mesh(bass_mesh));
        painter.add(Shape::line(bass_pts, Stroke::new(1.8, ACCENT_AMBER)));
    }

    // Analytical multi-slope crossover + subsonic HPF overlay (lock-free)
    let curve = CrossoverCurve::new(
        settings.cutoff_hz as f64,
        settings.slope_order,
        settings.filter_q as f64,
        settings.subsonic_hz as f64,
        settings.gain_db as f64,
        settings.bypass,
        sample_rate_out as f64,
    );
    let curve_pts: Vec<Pos2> = freqs
        .iter()
        .map(|&hz| Pos2::new(x_of(hz), y_of(curve.gain_db_at(hz as f64) as f32)))
        .collect();

    let curve_color = if settings.bypass {
        TEXT_MUTED
    } else {
        Color32::from_rgb(245, 200, 145)
    };
    painter.add(Shape::line(curve_pts, Stroke::new(1.5, curve_color)));

    // Subsonic HPF marker when enabled
    if settings.subsonic_hz >= 5.0 && !settings.bypass {
        let hpf_x = x_of(settings.subsonic_hz.clamp(20.0, 60.0));
        if settings.subsonic_hz >= 20.0 {
            painter.line_segment(
                [Pos2::new(hpf_x, plot.top()), Pos2::new(hpf_x, plot.bottom())],
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(104, 138, 178, 95)),
            );
        }
    }

    // Cutoff marker & interactive handle
    let cut_hz = settings.cutoff_hz.clamp(20.0, 1000.0);
    let cut_x = x_of(cut_hz);
    let cut_db = crossover_response_db(
        cut_hz as f64,
        settings.slope_order,
        settings.filter_q as f64,
        settings.subsonic_hz as f64,
        settings.gain_db as f64,
        settings.bypass,
        sample_rate_out as f64,
        cut_hz as f64,
    ) as f32;
    let cut_y = y_of(cut_db);

    painter.line_segment(
        [Pos2::new(cut_x, plot.top()), Pos2::new(cut_x, plot.bottom())],
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(235, 134, 52, 110)),
    );
    painter.circle_filled(Pos2::new(cut_x, cut_y), 4.5, ACCENT_AMBER);
    painter.circle_stroke(
        Pos2::new(cut_x, cut_y),
        4.5,
        Stroke::new(1.0, Color32::WHITE),
    );

    let corner_text = if running {
        format!("{cut_hz:.0} Hz · {} dB", normalize_slope_order(settings.slope_order))
    } else {
        "Idle".to_string()
    };
    painter.text(
        Pos2::new(plot.right() - 2.0, plot.top() + 2.0),
        egui::Align2::RIGHT_TOP,
        corner_text,
        egui::FontId::monospace(10.0),
        if running { TEXT_MUTED } else { TEXT_DIM },
    );

    let mut dragged_cutoff = None;
    if response.dragged() || response.clicked() {
        if let Some(pos) = response.interact_pointer_pos() {
            let frac = ((pos.x - plot.left()) / plot.width().max(1.0)).clamp(0.0, 1.0);
            let hz = 10f32
                .powf(low_log + frac * (high_log - low_log))
                .clamp(20.0, 400.0);
            dragged_cutoff = Some(hz.round());
        }
    }
    let finalize = response.drag_stopped() || response.clicked();
    (dragged_cutoff, finalize)
}

// ==========================================
// 30-BAR FULL-RANGE RTA (25 Hz - 20 kHz)
// ==========================================
fn render_rta_30_plot(
    ui: &mut egui::Ui,
    rta_bars: &[f32; 30],
    rta_peaks: &[f32; 30],
    cutoff_hz: f32,
    running: bool,
) {
    let desired_size = Vec2::new(ui.available_width(), 160.0);
    let (rect, _response) = ui.allocate_exact_size(desired_size, egui::Sense::hover());
    let painter = ui.painter_at(rect);

    painter.rect_filled(rect, 5.0, BG_PLOT);
    painter.rect_stroke(rect, 5.0, Stroke::new(1.0, BORDER));

    let plot = Rect::from_min_max(
        Pos2::new(rect.left() + 30.0, rect.top() + 10.0),
        Pos2::new(rect.right() - 8.0, rect.bottom() - 18.0),
    );
    let min_db = -60.0f32;
    let max_db = 0.0f32;
    let y_of = |db: f32| {
        let norm = (db.clamp(min_db, max_db) - min_db) / (max_db - min_db);
        plot.bottom() - norm * plot.height()
    };

    for &db in &[0.0f32, -12.0, -24.0, -36.0, -48.0] {
        let y = y_of(db);
        let grid_color = if db == 0.0 {
            Color32::from_rgb(56, 62, 74)
        } else {
            Color32::from_rgb(24, 28, 35)
        };
        painter.line_segment(
            [Pos2::new(plot.left(), y), Pos2::new(plot.right(), y)],
            Stroke::new(0.7, grid_color),
        );
        painter.text(
            Pos2::new(plot.left() - 4.0, y),
            egui::Align2::RIGHT_CENTER,
            format!("{db:.0}"),
            egui::FontId::monospace(9.0),
            TEXT_DIM,
        );
    }

    let slot_w = plot.width() / 30.0;
    let gap = (slot_w * 0.22).clamp(1.5, 4.0);
    let bar_w = (slot_w - gap).max(3.0);

    for i in 0..30 {
        let x0 = plot.left() + i as f32 * slot_w + gap * 0.5;
        let track_rect = Rect::from_min_max(
            Pos2::new(x0, plot.top()),
            Pos2::new(x0 + bar_w, plot.bottom()),
        );
        painter.rect_filled(track_rect, 1.5, Color32::from_rgb(19, 22, 28));

        let fc = RTA_30_FREQS[i];
        let is_sub = fc <= cutoff_hz;
        let bar_color = if is_sub { ACCENT_AMBER } else { ACCENT_BLUE };

        if running {
            let norm = ((rta_bars[i] - min_db) / (max_db - min_db)).clamp(0.0, 1.0);
            if norm > 0.005 {
                let top_y = plot.bottom() - norm * plot.height();
                let bar_rect = Rect::from_min_max(
                    Pos2::new(x0, top_y),
                    Pos2::new(x0 + bar_w, plot.bottom()),
                );
                painter.rect_filled(bar_rect, 1.5, bar_color);

                if rta_bars[i] > -1.0 {
                    let clip_bottom = (top_y + 4.0).min(plot.bottom());
                    let clip_rect = Rect::from_min_max(
                        Pos2::new(x0, top_y),
                        Pos2::new(x0 + bar_w, clip_bottom),
                    );
                    painter.rect_filled(clip_rect, 1.0, STATUS_RED);
                }
            }

            let peak_norm = ((rta_peaks[i] - min_db) / (max_db - min_db)).clamp(0.0, 1.0);
            if peak_norm > 0.01 {
                let peak_y = plot.bottom() - peak_norm * plot.height();
                let cap_color = if rta_peaks[i] > -1.0 {
                    STATUS_RED
                } else if is_sub {
                    Color32::from_rgb(248, 195, 140)
                } else {
                    Color32::from_rgb(185, 205, 228)
                };
                painter.line_segment(
                    [Pos2::new(x0, peak_y), Pos2::new(x0 + bar_w, peak_y)],
                    Stroke::new(1.8, cap_color),
                );
            }
        }
    }

    // Octave labels aligned under every 3rd ISO 1/3-octave bar
    for &(idx, label) in &[
        (1usize, "31"),
        (4, "63"),
        (7, "125"),
        (10, "250"),
        (13, "500"),
        (16, "1k"),
        (19, "2k"),
        (22, "4k"),
        (25, "8k"),
        (28, "16k"),
    ] {
        let cx = plot.left() + (idx as f32 + 0.5) * slot_w;
        painter.text(
            Pos2::new(cx, plot.bottom() + 4.0),
            egui::Align2::CENTER_TOP,
            label,
            egui::FontId::monospace(9.0),
            TEXT_DIM,
        );
    }

    painter.text(
        Pos2::new(plot.left() + 4.0, plot.top() + 2.0),
        egui::Align2::LEFT_TOP,
        "Sub Band",
        egui::FontId::proportional(9.5),
        ACCENT_AMBER,
    );
    painter.text(
        Pos2::new(plot.left() + 62.0, plot.top() + 2.0),
        egui::Align2::LEFT_TOP,
        "Full Range (30-Band)",
        egui::FontId::proportional(9.5),
        ACCENT_BLUE,
    );
    if !running {
        painter.text(
            Pos2::new(plot.right() - 2.0, plot.top() + 2.0),
            egui::Align2::RIGHT_TOP,
            "Idle",
            egui::FontId::monospace(10.0),
            TEXT_DIM,
        );
    }
}

// ==========================================
// TRIGGERED DUAL OSCILLOSCOPE
// ==========================================
fn find_rising_trigger(wave: &[f32], window: usize) -> Option<usize> {
    if wave.len() <= window + 2 {
        return None;
    }
    let mut peak = 0.0f32;
    for &s in wave {
        peak = peak.max(s.abs());
    }
    if peak < 0.002 {
        return None;
    }

    let max_start = wave.len() - window;
    for i in (1..max_start).rev() {
        if wave[i - 1] <= 0.0 && wave[i] > 0.0 && wave[i + 1] >= wave[i] {
            return Some(i);
        }
    }
    None
}

fn render_oscilloscope(
    ui: &mut egui::Ui,
    in_wave: &[f32],
    bass_wave: &[f32],
    bypass: bool,
    running: bool,
) {
    let desired_size = Vec2::new(ui.available_width(), 160.0);
    let (rect, _response) = ui.allocate_exact_size(desired_size, egui::Sense::hover());
    let painter = ui.painter_at(rect);

    painter.rect_filled(rect, 5.0, BG_PLOT);
    painter.rect_stroke(rect, 5.0, Stroke::new(1.0, BORDER));

    let mid_y = rect.center().y;
    painter.line_segment(
        [
            Pos2::new(rect.left() + 1.0, mid_y),
            Pos2::new(rect.right() - 1.0, mid_y),
        ],
        Stroke::new(0.8, Color32::from_rgb(35, 40, 50)),
    );

    let window = 1600usize.min(in_wave.len()).min(bass_wave.len());
    if running && window >= 8 {
        let trig = if !bypass {
            find_rising_trigger(bass_wave, window).or_else(|| find_rising_trigger(in_wave, window))
        } else {
            find_rising_trigger(in_wave, window)
        }
        .unwrap_or(in_wave.len().saturating_sub(window));

        let in_slice = &in_wave[trig..trig + window];
        let bass_slice = &bass_wave[trig..trig + window];

        let stride = (window / 400).max(1);
        let draw_count = window / stride;
        let step_x = rect.width() / (draw_count.saturating_sub(1).max(1)) as f32;
        let amp = rect.height() * 0.43;

        let in_points: Vec<Pos2> = (0..draw_count)
            .map(|i| {
                let s = in_slice[i * stride];
                Pos2::new(
                    rect.left() + i as f32 * step_x,
                    mid_y - s.clamp(-1.0, 1.0) * amp,
                )
            })
            .collect();

        let bass_points: Vec<Pos2> = (0..draw_count)
            .map(|i| {
                let s = bass_slice[i * stride];
                Pos2::new(
                    rect.left() + i as f32 * step_x,
                    mid_y - s.clamp(-1.0, 1.0) * amp,
                )
            })
            .collect();

        if in_points.len() >= 2 {
            painter.add(Shape::line(
                in_points,
                Stroke::new(1.1, Color32::from_rgba_unmultiplied(104, 138, 178, 150)),
            ));
        }
        if bass_points.len() >= 2 {
            painter.add(Shape::line(bass_points, Stroke::new(2.0, ACCENT_AMBER)));
        }
    } else {
        painter.text(
            Pos2::new(rect.right() - 8.0, rect.top() + 8.0),
            egui::Align2::RIGHT_TOP,
            "Idle",
            egui::FontId::monospace(10.0),
            TEXT_DIM,
        );
    }

    painter.text(
        Pos2::new(rect.left() + 8.0, rect.top() + 8.0),
        egui::Align2::LEFT_TOP,
        "Input",
        egui::FontId::proportional(10.5),
        ACCENT_BLUE,
    );
    painter.text(
        Pos2::new(rect.left() + 50.0, rect.top() + 8.0),
        egui::Align2::LEFT_TOP,
        "Bass",
        egui::FontId::proportional(10.5),
        ACCENT_AMBER,
    );
}

// ==========================================
// HORIZONTAL LEVEL METER WITH dBFS READOUT
// ==========================================
fn render_level_meter(ui: &mut egui::Ui, label: &str, peak: f32, bar_color: Color32) {
    let db_str = if peak > 0.0005 {
        format!("{:.0} dB", (20.0 * peak.log10()).clamp(-60.0, 6.0))
    } else {
        "-inf".to_string()
    };

    let db = if peak > 0.0001 {
        20.0 * peak.log10()
    } else {
        -60.0
    };

    let bar_w = 54.0;
    let bar_h = 7.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(bar_w + 68.0, 16.0), egui::Sense::hover());
    let painter = ui.painter_at(rect);

    painter.text(
        Pos2::new(rect.left(), rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::monospace(10.0),
        TEXT_MUTED,
    );

    let bar_rect = Rect::from_min_size(
        Pos2::new(rect.left() + 26.0, rect.center().y - bar_h * 0.5),
        Vec2::new(bar_w, bar_h),
    );
    painter.rect_filled(bar_rect, 2.0, BG_PLOT);
    painter.rect_stroke(bar_rect, 2.0, Stroke::new(0.8, BORDER));

    let frac = ((db + 48.0) / 48.0).clamp(0.0, 1.0);
    if frac > 0.01 {
        let fill_rect = Rect::from_min_size(bar_rect.min, Vec2::new(bar_w * frac, bar_h));
        let fill_color = if db > -0.5 { STATUS_RED } else { bar_color };
        painter.rect_filled(fill_rect, 2.0, fill_color);
    }

    painter.text(
        Pos2::new(rect.right(), rect.center().y),
        egui::Align2::RIGHT_CENTER,
        db_str,
        egui::FontId::monospace(9.5),
        TEXT_DIM,
    );
}

// ==========================================
// COLLAPSIBLE DEBUG TELEMETRY CARD
// ==========================================
fn render_debug_card(
    ui: &mut egui::Ui,
    snap: &AudioDebugSnapshot,
    settings: &Settings,
    peaks: (f32, f32),
    config_path: &str,
    copied_recently: bool,
) -> bool {
    let mut copy_clicked = false;

    egui::Frame::none()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .rounding(egui::Rounding::same(6.0))
        .inner_margin(egui::Margin::symmetric(12.0, 10.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Debug")
                        .size(11.0)
                        .strong()
                        .color(TEXT_MUTED),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let lbl = if copied_recently { "Copied" } else { "Copy" };
                    if seg_button(ui, copied_recently, lbl).clicked() {
                        copy_clicked = true;
                    }
                });
            });
            ui.add_space(4.0);

            let (in_str, out_str, cb_str) = if snap.running {
                let m = &snap.meta;
                let in_cb_ms = snap.cb_in_frames as f32 * 1000.0 / m.input_rate.max(1) as f32;
                let out_cb_ms = snap.cb_out_frames as f32 * 1000.0 / m.output_rate.max(1) as f32;
                (
                    format!(
                        "{} ({}) · {} · {}ch · {} Hz · {}",
                        m.input_name,
                        m.input_mode,
                        m.input_format,
                        m.input_channels,
                        m.input_rate,
                        m.input_buf_mode
                    ),
                    format!(
                        "{} · {} · {}ch · {} Hz · {}",
                        m.output_name,
                        m.output_format,
                        m.output_channels,
                        m.output_rate,
                        m.output_buf_mode
                    ),
                    format!(
                        "in: {} ({}f / {:.1} ms) · out: {} ({}f / {:.1} ms)",
                        snap.capture_callbacks,
                        snap.cb_in_frames,
                        in_cb_ms,
                        snap.playback_callbacks,
                        snap.cb_out_frames,
                        out_cb_ms
                    ),
                )
            } else {
                (
                    "Stopped".to_string(),
                    "Stopped".to_string(),
                    "Idle".to_string(),
                )
            };

            let gd_ms = estimated_filter_group_delay_ms(
                settings.cutoff_hz as f64,
                settings.slope_order,
                settings.bypass,
            );
            let sub_str = if settings.subsonic_hz >= 5.0 {
                format!("{:.0} Hz", settings.subsonic_hz)
            } else {
                "Off".to_string()
            };
            let mode_str = if settings.stereo {
                "Stereo"
            } else if settings.direct_sum {
                "Mono +6dB"
            } else {
                "Mono -6dB"
            };
            let in_rate = snap.meta.input_rate.max(48000) as f32;
            let fifo_ms = snap.fifo_post_frames as f32 * 1000.0 / in_rate;
            let trough_ms = snap.fifo_trough_frames as f32 * 1000.0 / in_rate;

            egui::Grid::new("debug-telemetry-grid")
                .num_columns(2)
                .spacing([12.0, 4.0])
                .show(ui, |ui| {
                    debug_row(ui, "Input", &in_str);
                    debug_row(ui, "Output", &out_str);
                    debug_row(ui, "Callbacks", &cb_str);
                    debug_row(
                        ui,
                        "Jitter / FIFO",
                        &format!(
                            "primed: {} · fifo: {}f ({:.1} ms) · trough: {}f ({:.1} ms) · cushion: {:.1} ms",
                            if snap.primed { "yes" } else { "no" },
                            snap.fifo_post_frames,
                            fifo_ms,
                            snap.fifo_trough_frames,
                            trough_ms,
                            snap.cushion_ms
                        ),
                    );
                    debug_row(
                        ui,
                        "Sync / Delay",
                        &format!(
                            "drift: {:+.0} ppm · est buf: {:.1} ms · filter gd: {:.1} ms · user delay: {:.1} ms",
                            snap.drift_ppm, snap.buffer_ms, gd_ms, settings.delay_ms
                        ),
                    );
                    debug_row(
                        ui,
                        "Events",
                        &format!(
                            "ch drops: {} · underruns: {} · overrun trims: {}",
                            snap.channel_drops, snap.active_underruns, snap.overrun_trims
                        ),
                    );
                    debug_row(
                        ui,
                        "DSP Chain",
                        &format!(
                            "{} dB/oct @ {:.0} Hz · Q {:.2} · HPF {} · {} · gain {:+.1} dB · GR {:.1} dB",
                            normalize_slope_order(settings.slope_order),
                            settings.cutoff_hz,
                            settings.filter_q,
                            sub_str,
                            mode_str,
                            settings.gain_db,
                            snap.limiter_gr_db
                        ),
                    );
                    debug_row(
                        ui,
                        "Peaks",
                        &format!("IN {} · OUT {}", format_dbfs(peaks.0), format_dbfs(peaks.1)),
                    );
                    debug_row(ui, "Config", config_path);
                });
        });

    copy_clicked
}

fn debug_row(ui: &mut egui::Ui, key: &str, val: &str) {
    ui.label(
        egui::RichText::new(key)
            .size(10.5)
            .monospace()
            .color(TEXT_DIM),
    );
    ui.label(
        egui::RichText::new(val)
            .size(10.5)
            .monospace()
            .color(TEXT_PRIMARY),
    );
    ui.end_row();
}

fn format_debug_report(
    snap: &AudioDebugSnapshot,
    settings: &Settings,
    peaks: (f32, f32),
    config_path: &str,
) -> String {
    let m = &snap.meta;
    let gd_ms = estimated_filter_group_delay_ms(
        settings.cutoff_hz as f64,
        settings.slope_order,
        settings.bypass,
    );
    format!(
        "BassBridge v{} Debug Report\n\
         Running: {} | Primed: {}\n\
         Input: {} ({}) | {} | {}ch | {} Hz | {}\n\
         Output: {} | {} | {}ch | {} Hz | {}\n\
         Callbacks: in={} ({}f) out={} ({}f)\n\
         FIFO: post={}f trough={}f cushion={:.1}ms drift={:+.0}ppm est_buf={:.1}ms filter_gd={:.1}ms\n\
         Events: drops={} underruns={} overruns={}\n\
         DSP: {}dB/oct fc={:.0}Hz Q={:.2} hpf={:.0}Hz gain={:+.1}dB stereo={} direct_sum={} limiter={} phase_inv={} bypass={} GR={:.1}dB\n\
         Peaks: IN={} OUT={}\n\
         Config: {}",
        env!("CARGO_PKG_VERSION"),
        snap.running,
        snap.primed,
        m.input_name,
        m.input_mode,
        m.input_format,
        m.input_channels,
        m.input_rate,
        m.input_buf_mode,
        m.output_name,
        m.output_format,
        m.output_channels,
        m.output_rate,
        m.output_buf_mode,
        snap.capture_callbacks,
        snap.cb_in_frames,
        snap.playback_callbacks,
        snap.cb_out_frames,
        snap.fifo_post_frames,
        snap.fifo_trough_frames,
        snap.cushion_ms,
        snap.drift_ppm,
        snap.buffer_ms,
        gd_ms,
        snap.channel_drops,
        snap.active_underruns,
        snap.overrun_trims,
        normalize_slope_order(settings.slope_order),
        settings.cutoff_hz,
        settings.filter_q,
        settings.subsonic_hz,
        settings.gain_db,
        settings.stereo,
        settings.direct_sum,
        settings.limiter,
        settings.phase_inverted,
        settings.bypass,
        snap.limiter_gr_db,
        format_dbfs(peaks.0),
        format_dbfs(peaks.1),
        config_path
    )
}
