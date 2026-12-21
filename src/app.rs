//! The egui user interface.
//!
//! egui is immediate mode: `ui()` runs every frame and describes the whole
//! window from the current state. There are no widgets to keep in sync, so
//! showing live data is just "drain the channel, then draw what we have".

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};
use egui_plot::{HLine, Line, Plot, PlotPoints};

use crate::mqtt::{self, Link, Publisher};
use crate::sim::{self, Conditions, Controls, Sample, State};
use crate::turbine_view::{self, TurbineView};
use crate::weather::{self, LocalWeather};

/// The version in Cargo.toml, shown in the top right corner.
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Where that version label links to.
const RELEASES_URL: &str = "https://github.com/bross1207/wind-turbine-monitor/releases";
/// Keep at most this much history, however the window slider is set.
const MAX_HISTORY_SECS: f64 = 600.0;
const MAX_SAMPLES: usize = 150_000;

/// How often live weather is re-fetched while in local mode. The service
/// updates its current conditions every 15 minutes.
const WEATHER_REFRESH: Duration = Duration::from_secs(600);

const ALARM_COLOR: Color32 = Color32::from_rgb(230, 70, 60);
const OK_COLOR: Color32 = Color32::from_rgb(120, 200, 120);
const WAIT_COLOR: Color32 = Color32::from_rgb(230, 170, 60);

/// What to start with, from the command line and the environment.
#[derive(Debug, Default, PartialEq)]
pub struct Startup {
    /// Start in local-weather mode for this ZIP.
    pub zip: Option<String>,
    /// What the MQTT boxes start with.
    pub mqtt: mqtt::Settings,
    /// Start publishing straight away.
    pub mqtt_on: bool,
}

/// Everything needed to draw one chart.
struct Channel {
    name: &'static str,
    unit: &'static str,
    color: Color32,
    value: fn(&Sample) -> f64,
    /// The y-axis always includes 0..=y_max so the scale doesn't jump around.
    y_max: f64,
    alarm: Option<f64>,
    decimals: usize,
}

const CHANNELS: [Channel; 5] = [
    Channel {
        name: "Wind speed",
        unit: "m/s",
        color: Color32::from_rgb(80, 160, 240),
        value: |s| s.wind_speed,
        y_max: 20.0,
        alarm: None,
        decimals: 1,
    },
    Channel {
        name: "Rotor speed",
        unit: "rpm",
        color: Color32::from_rgb(120, 200, 120),
        value: |s| s.rotor_rpm,
        y_max: 16.0,
        alarm: None,
        decimals: 1,
    },
    Channel {
        name: "Power output",
        unit: "kW",
        color: Color32::from_rgb(240, 180, 60),
        value: |s| s.power_kw,
        y_max: 3200.0,
        alarm: None,
        decimals: 0,
    },
    Channel {
        name: "Generator temp",
        unit: "°C",
        color: Color32::from_rgb(235, 120, 90),
        value: |s| s.gen_temp_c,
        y_max: 100.0,
        alarm: Some(sim::TEMP_ALARM_C),
        decimals: 1,
    },
    Channel {
        name: "Vibration",
        unit: "mm/s",
        color: Color32::from_rgb(190, 140, 230),
        value: |s| s.vibration,
        y_max: 10.0,
        alarm: Some(sim::VIBRATION_ALARM),
        decimals: 2,
    },
];

pub struct TurbineApp {
    controls: Arc<Controls>,
    samples_in: Receiver<Sample>,
    history: VecDeque<Sample>,
    // UI-side copies of the settings, bound to the sliders.
    interval_ms: f64,
    window_secs: f64,

    // Where the operating conditions come from.
    source: Source,
    manual: Conditions,
    zip: String,
    weather: Option<LocalWeather>,
    weather_error: Option<String>,
    fetch_started: Option<Instant>,
    fetching: bool,
    weather_tx: Sender<Result<LocalWeather, String>>,
    weather_rx: Receiver<Result<LocalWeather, String>>,
    ctx: egui::Context,
    turbine: TurbineView,

    // Publishing readings to an MQTT broker.
    publisher: Arc<Publisher>,
    mqtt: mqtt::Settings,
    mqtt_on: bool,
    /// Why publishing could not be turned on (a broker or topic that can
    /// never work). A broker that is merely down shows in the status.
    mqtt_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Manual,
    LocalWeather,
}

impl TurbineApp {
    pub fn new(cc: &eframe::CreationContext<'_>, startup: Startup) -> Self {
        let interval_ms = 100.0;
        let manual = Conditions::default();
        let controls = Arc::new(Controls::new(interval_ms, manual));
        let (tx, rx) = mpsc::channel();
        let (weather_tx, weather_rx) = mpsc::channel();

        // After every sample the generator thread offers it to MQTT (which
        // ignores it unless publishing is on) and wakes the UI. Without the
        // wake-up, egui would only repaint on mouse or keyboard input.
        // Publishing from that thread, not from the UI, keeps messages
        // going out while the window is hidden and not being redrawn.
        let publisher = Arc::new(Publisher::default());
        let ctx = cc.egui_ctx.clone();
        let offer_to = publisher.clone();
        sim::spawn_generator(controls.clone(), tx, move |sample| {
            offer_to.offer(sample);
            ctx.request_repaint();
        });

        let mut app = TurbineApp {
            controls,
            samples_in: rx,
            history: VecDeque::new(),
            interval_ms,
            window_secs: 60.0,
            source: Source::Manual,
            manual,
            zip: String::new(),
            weather: None,
            weather_error: None,
            fetch_started: None,
            fetching: false,
            weather_tx,
            weather_rx,
            ctx: cc.egui_ctx.clone(),
            turbine: TurbineView::default(),
            publisher,
            mqtt: startup.mqtt,
            mqtt_on: false,
            mqtt_error: None,
        };
        if let Some(zip) = startup.zip {
            app.zip = zip;
            app.source = Source::LocalWeather;
            app.start_weather_fetch();
        }
        if startup.mqtt_on {
            app.set_publishing(true);
        }
        app
    }

    /// Turns MQTT publishing on or off with the settings in the boxes.
    fn set_publishing(&mut self, on: bool) {
        self.mqtt_error = None;
        if !on {
            self.publisher.stop();
            self.mqtt_on = false;
            return;
        }
        let ctx = self.ctx.clone();
        match self.publisher.start(&self.mqtt, move || ctx.request_repaint()) {
            Ok(()) => self.mqtt_on = true,
            Err(message) => {
                self.mqtt_on = false;
                self.mqtt_error = Some(message);
            }
        }
    }

    /// The MQTT settings, folded away until wanted so the panel stays
    /// short. The heading says whether publishing is on, so it can be
    /// folded again while it runs.
    fn mqtt_section(&mut self, ui: &mut egui::Ui) {
        let (state, color) = match (self.mqtt_on, self.publisher.status().link) {
            (false, _) => ("off", ui.visuals().weak_text_color()),
            (true, Link::Connected) => ("on", OK_COLOR),
            (true, Link::Retrying(_)) => ("not connected", ALARM_COLOR),
            (true, _) => ("connecting", WAIT_COLOR),
        };
        let mut heading = egui::text::LayoutJob::default();
        RichText::new("Publish to MQTT").strong().append_to(
            &mut heading,
            ui.style(),
            egui::FontSelection::Default,
            egui::Align::Center,
        );
        RichText::new(format!("  {state}")).color(color).append_to(
            &mut heading,
            ui.style(),
            egui::FontSelection::Default,
            egui::Align::Center,
        );
        egui::CollapsingHeader::new(heading)
            .id_salt("mqtt_section")
            .default_open(self.mqtt_on)
            .show(ui, |ui| self.mqtt_settings(ui));
    }

    fn mqtt_settings(&mut self, ui: &mut egui::Ui) {
        let mut on = self.mqtt_on;
        if ui
            .checkbox(&mut on, "Publish readings")
            .on_hover_text("Send each reading to an MQTT broker as a JSON message.")
            .changed()
        {
            self.set_publishing(on);
        }

        // The settings belong to a connection, so they are fixed while it
        // is up: untick, change, tick again.
        let mut submitted = false;
        ui.add_enabled_ui(!self.mqtt_on, |ui| {
            egui::Grid::new("mqtt")
                .num_columns(2)
                .spacing([8.0, 4.0])
                .show(ui, |ui| {
                    ui.label("Broker");
                    let broker = ui.add(
                        egui::TextEdit::singleline(&mut self.mqtt.broker)
                            .desired_width(f32::INFINITY)
                            .hint_text(mqtt::DEFAULT_BROKER),
                    );
                    ui.end_row();
                    ui.label("Topic");
                    let topic = ui.add(
                        egui::TextEdit::singleline(&mut self.mqtt.topic)
                            .desired_width(f32::INFINITY)
                            .hint_text(mqtt::DEFAULT_TOPIC),
                    );
                    ui.end_row();
                    ui.label("At most every");
                    ui.add(
                        egui::DragValue::new(&mut self.mqtt.min_interval_ms)
                            .range(0..=3_600_000)
                            .speed(10)
                            .suffix(" ms"),
                    )
                    .on_hover_text(
                        "The shortest time between two messages. 0 sends every reading, \
                         which at a 5 ms interval is 200 messages a second.",
                    );
                    ui.end_row();

                    let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                    submitted = enter && (broker.lost_focus() || topic.lost_focus());
                });
        });
        if submitted {
            self.set_publishing(true);
        }

        if let Some(error) = &self.mqtt_error {
            ui.label(RichText::new(error).color(ALARM_COLOR));
        }
        if self.mqtt_on {
            let status = self.publisher.status();
            let (color, text) = match &status.link {
                Link::Connected => (OK_COLOR, "Connected".to_string()),
                Link::Connecting => (WAIT_COLOR, "Connecting…".to_string()),
                Link::Retrying(why) => (ALARM_COLOR, format!("{why} Trying again.")),
                Link::Off => (ui.visuals().weak_text_color(), "Off".to_string()),
            };
            ui.label(RichText::new(text).color(color));
            let mut counts = format!("{} sent", status.sent);
            if status.skipped > 0 {
                counts += &format!(" · {} skipped while not connected", status.skipped);
            }
            ui.label(RichText::new(counts).weak());
            if !self.controls.is_running() {
                ui.label(RichText::new("Paused: no readings to send.").weak());
            }
        } else if self.mqtt_error.is_none() {
            ui.label(RichText::new("No sign-in or encryption: for a broker on your own machine or network.").weak().small());
        }
    }

    /// Looks up weather for the ZIP in the text box on a background thread,
    /// so a slow network never freezes the window.
    fn start_weather_fetch(&mut self) {
        if self.fetching || !weather::is_valid_zip(&self.zip) {
            return;
        }
        self.fetching = true;
        self.fetch_started = Some(Instant::now());
        self.weather_error = None;

        let zip = self.zip.clone();
        let tx = self.weather_tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(weather::fetch(&zip));
            ctx.request_repaint();
        });
    }

    /// Picks up a finished lookup, and re-fetches when the data is stale.
    fn receive_weather(&mut self) {
        let finished: Vec<_> = self.weather_rx.try_iter().collect();
        for result in finished {
            self.fetching = false;
            match result {
                Ok(weather) => {
                    self.weather = Some(weather);
                    self.weather_error = None;
                }
                // Keep showing (and using) the last good reading.
                Err(message) => self.weather_error = Some(message),
            }
            self.apply_conditions();
        }

        let stale = self
            .fetch_started
            .is_some_and(|started| started.elapsed() >= WEATHER_REFRESH);
        if self.source == Source::LocalWeather && stale && self.controls.is_running() {
            self.start_weather_fetch();
        }
    }

    /// Sends the active conditions (manual sliders or live weather) to the
    /// simulator. Until the first lookup succeeds, the manual values stay
    /// in effect.
    fn apply_conditions(&mut self) {
        let conditions = match (self.source, &self.weather) {
            (Source::LocalWeather, Some(weather)) => weather.conditions(),
            _ => self.manual,
        };
        self.controls.set_conditions(conditions);
    }

    /// Moves newly arrived samples into the history and drops old ones.
    fn receive_samples(&mut self) {
        self.history.extend(self.samples_in.try_iter());
        if let Some(latest) = self.history.back().map(|s| s.t) {
            while self.history.len() > MAX_SAMPLES
                || self
                    .history
                    .front()
                    .is_some_and(|s| latest - s.t > MAX_HISTORY_SECS)
            {
                self.history.pop_front();
            }
        }
    }

    /// Sample rate actually being achieved, from the most recent samples.
    fn measured_hz(&self) -> Option<f64> {
        let n = self.history.len().min(50);
        if n < 2 {
            return None;
        }
        let first = self.history[self.history.len() - n].t;
        let last = self.history[self.history.len() - 1].t;
        (last > first).then(|| (n - 1) as f64 / (last - first))
    }

    fn controls_panel(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        ui.heading("Wind turbine WT-01");
        ui.label(RichText::new("Simulated sensor data").weak());
        ui.separator();

        // --- Sampling ---------------------------------------------------
        ui.label(RichText::new("Sampling").strong());
        let running = self.controls.is_running();
        if ui
            .button(if running { "Pause" } else { "Resume" })
            .clicked()
        {
            self.controls.set_running(!running);
        }

        ui.add_space(6.0);
        ui.label("Interval");
        let slider = egui::Slider::new(
            &mut self.interval_ms,
            sim::MIN_INTERVAL_MS..=sim::MAX_INTERVAL_MS,
        )
        .logarithmic(true)
        .suffix(" ms");
        if ui.add(slider).changed() {
            self.controls.set_interval_ms(self.interval_ms);
        }
        ui.horizontal(|ui| {
            for (label, ms) in [("10 Hz", 100.0), ("1 Hz", 1000.0), ("100 Hz", 10.0)] {
                if ui.small_button(label).clicked() {
                    self.interval_ms = ms;
                    self.controls.set_interval_ms(ms);
                }
            }
        });
        let target_hz = 1000.0 / self.interval_ms;
        let measured = match self.measured_hz() {
            Some(hz) if running => format!("{hz:.1} Hz"),
            _ => "–".to_string(),
        };
        ui.label(
            RichText::new(format!("Target {target_hz:.1} Hz · measured {measured}")).weak(),
        );

        ui.add_space(10.0);
        ui.label(RichText::new("Conditions").strong());
        let mut source_changed = false;
        ui.horizontal(|ui| {
            source_changed |= ui
                .radio_value(&mut self.source, Source::Manual, "Manual")
                .changed();
            source_changed |= ui
                .radio_value(&mut self.source, Source::LocalWeather, "Local weather")
                .changed();
        });
        if source_changed {
            self.apply_conditions();
            if self.source == Source::LocalWeather && self.weather.is_none() {
                self.start_weather_fetch();
            }
        }

        match self.source {
            Source::Manual => self.manual_conditions(ui),
            Source::LocalWeather => self.local_conditions(ui),
        }
        ui.label(
            RichText::new(format!(
                "Cut-in {} · rated {} · cut-out {} m/s",
                sim::CUT_IN_WIND,
                sim::RATED_WIND,
                sim::CUT_OUT_WIND
            ))
            .weak(),
        );

        ui.add_space(10.0);
        ui.label(RichText::new("Display").strong());
        ui.label("Time window");
        ui.add(
            egui::Slider::new(&mut self.window_secs, 5.0..=MAX_HISTORY_SECS)
                .logarithmic(true)
                .suffix(" s"),
        );
        if ui.button("Clear history").clicked() {
            self.history.clear();
        }

        ui.add_space(10.0);
        self.mqtt_section(ui);

        ui.separator();

        // --- Latest readings --------------------------------------------
        ui.label(RichText::new("Latest readings").strong());
        let Some(latest) = self.history.back().copied() else {
            ui.label("Waiting for data…");
            return;
        };

        let state = State::of(&latest);
        let state_color = match state {
            State::StormShutdown => ALARM_COLOR,
            State::Idle => ui.visuals().weak_text_color(),
            _ => Color32::from_rgb(120, 200, 120),
        };
        ui.label(RichText::new(state.label()).color(state_color));
        ui.add_space(4.0);

        egui::Grid::new("readings")
            .num_columns(2)
            .spacing([12.0, 4.0])
            .show(ui, |ui| {
                for channel in &CHANNELS {
                    let value = (channel.value)(&latest);
                    let in_alarm = channel.alarm.is_some_and(|limit| value >= limit);
                    ui.label(channel.name);
                    let text = RichText::new(format!(
                        "{value:.prec$} {}",
                        channel.unit,
                        prec = channel.decimals
                    ))
                    .monospace();
                    ui.label(if in_alarm {
                        text.color(ALARM_COLOR).strong()
                    } else {
                        text
                    });
                    ui.end_row();
                }
            });

        ui.add_space(6.0);
        ui.label(
            RichText::new(format!(
                "{} samples · {:.0} s elapsed",
                self.history.len(),
                latest.t
            ))
            .weak(),
        );

        // --- Animated turbine -------------------------------------------
        ui.add_space(4.0);
        ui.separator();
        // Use the space that's left, within sensible limits. In a short
        // window the panel scrolls instead of squashing the picture.
        let height = (ui.available_height() - 44.0).clamp(150.0, 250.0);
        self.turbine.show(ui, &latest, running, height);
        let turning = match turbine_view::seconds_per_turn(latest.rotor_rpm) {
            _ if !running => "Paused".to_string(),
            Some(secs) => format!("{:.1} rpm · one turn every {secs:.1} s", latest.rotor_rpm),
            None => "Rotor stopped".to_string(),
        };
        ui.vertical_centered(|ui| {
            ui.label(turning);
            ui.label(RichText::new(format!("Wind {:.1} m/s", latest.wind_speed)).weak());
        });
    }

    fn manual_conditions(&mut self, ui: &mut egui::Ui) {
        ui.label("Mean wind speed");
        let wind = ui.add(egui::Slider::new(&mut self.manual.mean_wind, 0.0..=30.0).suffix(" m/s"));
        ui.label("Outside temperature");
        let temp = ui.add(egui::Slider::new(&mut self.manual.ambient_c, -20.0..=40.0).suffix(" °C"));
        if wind.changed() || temp.changed() {
            self.apply_conditions();
        }
    }

    fn local_conditions(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("ZIP code");
            let zip_box = ui.add(
                egui::TextEdit::singleline(&mut self.zip)
                    .desired_width(56.0)
                    .char_limit(5)
                    .hint_text("29650"),
            );
            self.zip.retain(|c| c.is_ascii_digit());

            let pressed_enter =
                zip_box.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let can_fetch = !self.fetching && weather::is_valid_zip(&self.zip);
            let label = if self.weather.is_some() { "Refresh" } else { "Fetch" };
            let clicked = ui.add_enabled(can_fetch, egui::Button::new(label)).clicked();
            if clicked || (pressed_enter && can_fetch) {
                self.start_weather_fetch();
            }
            if self.fetching {
                ui.spinner();
            }
        });

        if let Some(error) = &self.weather_error {
            ui.label(RichText::new(error).color(ALARM_COLOR));
        }

        match &self.weather {
            Some(w) => {
                ui.label(RichText::new(format!("{} ({})", w.place, w.zip)).strong());
                let direction = w.compass().map(|c| format!(" from {c}")).unwrap_or_default();
                let height = if w.hub_estimated { "80 m, estimated" } else { "80 m" };
                egui::Grid::new("weather")
                    .num_columns(2)
                    .spacing([12.0, 4.0])
                    .show(ui, |ui| {
                        ui.label("Wind");
                        ui.label(format!("{:.1} m/s{direction}", w.wind_hub));
                        ui.end_row();
                        ui.label("");
                        ui.label(RichText::new(format!("at {height}")).weak());
                        ui.end_row();
                        ui.label("Gusts");
                        ui.label(format!("{:.1} m/s", w.gusts));
                        ui.end_row();
                        ui.label("Temperature");
                        ui.label(format!("{:.1} °C", w.temp_c));
                        ui.end_row();
                        ui.label("Reading from");
                        ui.label(format!("{} local", w.observed));
                        ui.end_row();
                    });
                if w.wind_hub < sim::CUT_IN_WIND {
                    ui.label(
                        RichText::new("Wind is below cut-in, so the turbine will sit idle.").weak(),
                    );
                }
            }
            None if !self.fetching && self.weather_error.is_none() => {
                ui.label(RichText::new("Enter a US ZIP code to use its live weather.").weak());
            }
            None => {}
        }
        ui.hyperlink_to(
            RichText::new("Weather data by Open-Meteo.com").small(),
            "https://open-meteo.com/",
        );
    }

    fn charts(&self, ui: &mut egui::Ui) {
        let Some(now) = self.history.back().map(|s| s.t) else {
            ui.centered_and_justified(|ui| ui.label("Waiting for data…"));
            return;
        };

        // The history is ordered by time, so the visible part is a suffix.
        let start = self
            .history
            .partition_point(|s| now - s.t > self.window_secs);
        let visible = self.history.range(start..);

        let spacing = ui.spacing().item_spacing.y;
        let label_height = ui.text_style_height(&egui::TextStyle::Body) + spacing;
        let count = CHANNELS.len() as f32;
        let plot_height =
            ((ui.available_height() - count * (label_height + spacing)) / count).max(60.0);
        let link_group = ui.scope_id().with("time_axis");

        for (i, channel) in CHANNELS.iter().enumerate() {
            ui.label(
                RichText::new(format!("{} ({})", channel.name, channel.unit))
                    .color(channel.color)
                    .strong(),
            );

            // x is "seconds ago", so the newest sample is always at 0 on
            // the right edge and the trace scrolls left.
            let points: PlotPoints = visible
                .clone()
                .map(|s| [s.t - now, (channel.value)(s)])
                .collect();

            let is_last = i == CHANNELS.len() - 1;
            Plot::new(channel.name)
                .height(plot_height)
                .link_axis(link_group, [true, false])
                .include_x(-self.window_secs)
                .include_x(0.0)
                .include_y(0.0)
                .include_y(channel.y_max)
                .y_axis_min_width(44.0)
                .show_axes([is_last, true])
                .allow_drag(false)
                .allow_zoom(false)
                .allow_scroll(false)
                .allow_boxed_zoom(false)
                .show(ui, |plot_ui| {
                    if let Some(limit) = channel.alarm {
                        plot_ui.hline(
                            HLine::new("Alarm limit", limit)
                                .color(ALARM_COLOR.gamma_multiply(0.7))
                                .width(1.0),
                        );
                    }
                    plot_ui.line(Line::new(channel.name, points).color(channel.color).width(1.5));
                });
        }
    }
}

impl eframe::App for TurbineApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.receive_samples();
        self.receive_weather();

        egui::Panel::left("controls")
            .resizable(false)
            .exact_size(270.0)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink(false)
                    .show(ui, |ui| self.controls_panel(ui));
            });

        egui::CentralPanel::default().show(ui, |ui| self.charts(ui));

        // The version, in the top right corner, on the line of the first
        // chart's title. Clicking it opens the releases page.
        egui::Area::new(egui::Id::unique("version"))
            .anchor(egui::Align2::RIGHT_TOP, [-10.0, 6.0])
            .show(ui.ctx(), |ui| {
                ui.add(egui::Hyperlink::from_label_and_url(
                    RichText::new(format!("v{VERSION}")).weak(),
                    RELEASES_URL,
                ))
                .on_hover_text(format!(
                    "Turbine Monitor {VERSION}. Click to see all releases on GitHub."
                ));
            });
    }
}
