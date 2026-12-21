//! Mock wind turbine: a small physics-flavoured model plus the background
//! thread that samples it at a user-controlled interval.
//!
//! The model advances by real elapsed time (`dt`), so the signals look the
//! same whether you sample at 200 Hz or once every few seconds.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

pub const CUT_IN_WIND: f64 = 3.0; // m/s, rotor starts turning
pub const RATED_WIND: f64 = 12.0; // m/s, full power reached
pub const CUT_OUT_WIND: f64 = 25.0; // m/s, shut down for protection
pub const RATED_POWER_KW: f64 = 3000.0;
pub const RATED_RPM: f64 = 15.0;
pub const DEFAULT_AMBIENT_C: f64 = 15.0;
pub const DEFAULT_MEAN_WIND: f64 = 9.0;
/// Typical spread (standard deviation, m/s) of wind speed around its mean.
pub const DEFAULT_TURBULENCE: f64 = 1.6;

pub const TEMP_ALARM_C: f64 = 70.0;
pub const VIBRATION_ALARM: f64 = 4.5; // mm/s RMS

pub const MIN_INTERVAL_MS: f64 = 5.0;
pub const MAX_INTERVAL_MS: f64 = 5000.0;

/// One set of sensor readings.
#[derive(Debug, Clone, Copy)]
pub struct Sample {
    /// Seconds of running time since the simulation started.
    pub t: f64,
    pub wind_speed: f64,  // m/s
    pub rotor_rpm: f64,   // rev/min
    pub power_kw: f64,    // kW
    pub gen_temp_c: f64,  // °C
    pub vibration: f64,   // mm/s RMS
}

/// The environment the turbine is operating in. Set by hand with the
/// sliders, or from live local weather.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Conditions {
    /// Mean wind speed at hub height, m/s.
    pub mean_wind: f64,
    /// Standard deviation of the wind around the mean, m/s.
    pub turbulence: f64,
    /// Outside air temperature, °C.
    pub ambient_c: f64,
}

impl Default for Conditions {
    fn default() -> Self {
        Conditions {
            mean_wind: DEFAULT_MEAN_WIND,
            turbulence: DEFAULT_TURBULENCE,
            ambient_c: DEFAULT_AMBIENT_C,
        }
    }
}

/// Settings the UI changes while the generator thread reads them.
/// Atomics let both sides share them without a lock.
pub struct Controls {
    interval_us: AtomicU64,
    running: AtomicBool,
    // Conditions, stored as fixed-point integers (value x 100).
    mean_wind_x100: AtomicU32,
    turbulence_x100: AtomicU32,
    ambient_x100: AtomicI32,
}

impl Controls {
    pub fn new(interval_ms: f64, conditions: Conditions) -> Self {
        let controls = Controls {
            interval_us: AtomicU64::new(0),
            running: AtomicBool::new(true),
            mean_wind_x100: AtomicU32::new(0),
            turbulence_x100: AtomicU32::new(0),
            ambient_x100: AtomicI32::new(0),
        };
        controls.set_interval_ms(interval_ms);
        controls.set_conditions(conditions);
        controls
    }

    pub fn set_interval_ms(&self, ms: f64) {
        let ms = ms.clamp(MIN_INTERVAL_MS, MAX_INTERVAL_MS);
        self.interval_us
            .store((ms * 1000.0) as u64, Ordering::Relaxed);
    }

    pub fn interval(&self) -> Duration {
        Duration::from_micros(self.interval_us.load(Ordering::Relaxed))
    }

    pub fn set_running(&self, running: bool) {
        self.running.store(running, Ordering::Relaxed);
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    pub fn set_conditions(&self, c: Conditions) {
        let fixed = |value: f64, min: f64, max: f64| (value.clamp(min, max) * 100.0).round();
        self.mean_wind_x100
            .store(fixed(c.mean_wind, 0.0, 40.0) as u32, Ordering::Relaxed);
        self.turbulence_x100
            .store(fixed(c.turbulence, 0.0, 10.0) as u32, Ordering::Relaxed);
        self.ambient_x100
            .store(fixed(c.ambient_c, -60.0, 60.0) as i32, Ordering::Relaxed);
    }

    pub fn conditions(&self) -> Conditions {
        Conditions {
            mean_wind: self.mean_wind_x100.load(Ordering::Relaxed) as f64 / 100.0,
            turbulence: self.turbulence_x100.load(Ordering::Relaxed) as f64 / 100.0,
            ambient_c: self.ambient_x100.load(Ordering::Relaxed) as f64 / 100.0,
        }
    }
}

/// Starts the generator thread. `on_sample` runs after each sample is sent,
/// on this thread; the app uses it to ask egui for a repaint and to pass the
/// reading on to MQTT, so it must return quickly. The thread ends by itself
/// when the receiving side of `tx` is dropped.
pub fn spawn_generator(
    controls: Arc<Controls>,
    tx: Sender<Sample>,
    on_sample: impl Fn(&Sample) + Send + 'static,
) {
    thread::spawn(move || {
        let mut turbine = Turbine::new(fastrand::Rng::new());
        let mut sim_time = 0.0;
        let mut last_tick = Instant::now();

        loop {
            if !controls.is_running() {
                thread::sleep(Duration::from_millis(20));
                last_tick = Instant::now(); // paused time doesn't count
                continue;
            }

            // Sleep in short slices and re-read the interval each time, so a
            // change from 5 s to 10 ms takes effect right away.
            let due = last_tick + controls.interval();
            let now = Instant::now();
            if now < due {
                thread::sleep((due - now).min(Duration::from_millis(20)));
                continue;
            }

            let dt = now.duration_since(last_tick).as_secs_f64();
            last_tick = now;
            sim_time += dt;

            let sample = turbine.step(sim_time, dt, controls.conditions());
            if tx.send(sample).is_err() {
                break; // UI is gone
            }
            on_sample(&sample);
        }
    });
}

/// Internal state of the simulated turbine.
pub struct Turbine {
    rng: fastrand::Rng,
    wind: f64,
    rpm: f64,
    power: f64,
    temp: f64,
}

impl Turbine {
    pub fn new(rng: fastrand::Rng) -> Self {
        Turbine {
            rng,
            wind: DEFAULT_MEAN_WIND,
            rpm: rpm_for_wind(DEFAULT_MEAN_WIND),
            power: power_for_wind(DEFAULT_MEAN_WIND),
            temp: DEFAULT_AMBIENT_C + 25.0,
        }
    }

    /// Advances the model by `dt` seconds and returns noisy sensor readings.
    pub fn step(&mut self, t: f64, dt: f64, conditions: Conditions) -> Sample {
        let dt = dt.clamp(0.0, 10.0);

        // Wind: a random walk that keeps getting pulled back to the mean
        // (an Ornstein-Uhlenbeck process), which gives gusts and lulls.
        // `kick` is sized so the long-run spread equals `turbulence`.
        let pull: f64 = 0.15;
        let kick = conditions.turbulence * (2.0 * pull).sqrt();
        self.wind +=
            pull * (conditions.mean_wind - self.wind) * dt + kick * dt.sqrt() * self.gauss();
        self.wind = self.wind.clamp(0.0, 45.0);

        // Rotor and generator can't change instantly; each lags its target.
        self.rpm = lag(self.rpm, rpm_for_wind(self.wind), dt, 4.0);
        self.power = lag(self.power, power_for_wind(self.wind), dt, 2.0);

        // Generator heats up with load and cools toward ambient, slowly.
        let temp_target = conditions.ambient_c + 60.0 * (self.power / RATED_POWER_KW);
        self.temp = lag(self.temp, temp_target, dt, 60.0);

        // Vibration grows with rotor speed, with an occasional spike
        // (about one every 50 seconds, whatever the sample rate).
        let mut vibration = 0.3 + 2.5 * (self.rpm / RATED_RPM).powi(2) + 0.12 * self.gauss();
        if self.rng.f64() < 0.02 * dt {
            vibration += 2.5 + 3.0 * self.rng.f64();
        }

        Sample {
            t,
            wind_speed: (self.wind + 0.1 * self.gauss()).max(0.0),
            rotor_rpm: (self.rpm + 0.04 * self.gauss()).max(0.0),
            power_kw: (self.power * (1.0 + 0.005 * self.gauss())).max(0.0),
            gen_temp_c: self.temp + 0.15 * self.gauss(),
            vibration: vibration.max(0.0),
        }
    }

    /// Standard normal random number (Box-Muller transform).
    fn gauss(&mut self) -> f64 {
        let u1 = self.rng.f64().max(f64::MIN_POSITIVE);
        let u2 = self.rng.f64();
        (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
    }
}

/// Moves `current` toward `target` with time constant `tau` seconds.
fn lag(current: f64, target: f64, dt: f64, tau: f64) -> f64 {
    target + (current - target) * (-dt / tau).exp()
}

fn is_generating(wind: f64) -> bool {
    (CUT_IN_WIND..CUT_OUT_WIND).contains(&wind)
}

/// Steady-state rotor speed for a given wind speed.
pub fn rpm_for_wind(wind: f64) -> f64 {
    if !is_generating(wind) {
        return 0.0;
    }
    let fraction = ((wind - CUT_IN_WIND) / (RATED_WIND - CUT_IN_WIND)).min(1.0);
    6.0 + (RATED_RPM - 6.0) * fraction
}

/// Steady-state power curve: zero below cut-in, cubic up to rated wind,
/// flat at rated power, zero again past cut-out.
pub fn power_for_wind(wind: f64) -> f64 {
    if !is_generating(wind) {
        return 0.0;
    }
    let cubed = |v: f64| v.powi(3);
    let fraction = (cubed(wind) - cubed(CUT_IN_WIND)) / (cubed(RATED_WIND) - cubed(CUT_IN_WIND));
    RATED_POWER_KW * fraction.min(1.0)
}

/// Operating state shown in the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Idle,
    Generating,
    Rated,
    StormShutdown,
}

impl State {
    pub fn of(sample: &Sample) -> State {
        if sample.wind_speed >= CUT_OUT_WIND {
            State::StormShutdown
        } else if sample.wind_speed < CUT_IN_WIND || sample.power_kw < 1.0 {
            State::Idle
        } else if sample.power_kw >= 0.98 * RATED_POWER_KW {
            State::Rated
        } else {
            State::Generating
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            State::Idle => "Idle (below cut-in)",
            State::Generating => "Generating",
            State::Rated => "At rated power",
            State::StormShutdown => "Storm shutdown",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at_wind(mean_wind: f64) -> Conditions {
        Conditions { mean_wind, ..Conditions::default() }
    }

    #[test]
    fn power_curve_has_the_expected_shape() {
        assert_eq!(power_for_wind(0.0), 0.0);
        assert_eq!(power_for_wind(2.9), 0.0);
        assert_eq!(power_for_wind(CUT_IN_WIND), 0.0);
        assert!(power_for_wind(8.0) > 0.0 && power_for_wind(8.0) < RATED_POWER_KW);
        assert!(power_for_wind(10.0) > power_for_wind(8.0));
        assert_eq!(power_for_wind(RATED_WIND), RATED_POWER_KW);
        assert_eq!(power_for_wind(20.0), RATED_POWER_KW);
        assert_eq!(power_for_wind(CUT_OUT_WIND), 0.0);
    }

    #[test]
    fn rotor_speed_tracks_wind() {
        assert_eq!(rpm_for_wind(1.0), 0.0);
        assert_eq!(rpm_for_wind(CUT_IN_WIND), 6.0);
        assert_eq!(rpm_for_wind(RATED_WIND), RATED_RPM);
        assert_eq!(rpm_for_wind(18.0), RATED_RPM);
        assert_eq!(rpm_for_wind(30.0), 0.0);
    }

    #[test]
    fn lag_approaches_target_without_overshoot() {
        assert_eq!(lag(5.0, 5.0, 1.0, 2.0), 5.0);
        let partway = lag(0.0, 10.0, 2.0, 2.0);
        assert!((partway - 6.321).abs() < 0.01); // 1 - 1/e after one tau
        assert!(lag(0.0, 10.0, 1000.0, 2.0) > 9.999);
        assert_eq!(lag(3.0, 10.0, 0.0, 2.0), 3.0);
    }

    #[test]
    fn readings_stay_physical_at_any_sample_rate() {
        for dt in [0.005, 0.1, 1.0, 5.0] {
            let mut turbine = Turbine::new(fastrand::Rng::with_seed(42));
            let mut t = 0.0;
            for _ in 0..5000 {
                t += dt;
                let s = turbine.step(t, dt, at_wind(10.0));
                assert!((0.0..=45.5).contains(&s.wind_speed), "wind {}", s.wind_speed);
                assert!((0.0..=RATED_RPM + 1.0).contains(&s.rotor_rpm));
                assert!((0.0..=RATED_POWER_KW * 1.05).contains(&s.power_kw));
                assert!((DEFAULT_AMBIENT_C - 2.0..=DEFAULT_AMBIENT_C + 62.0).contains(&s.gen_temp_c));
                assert!(s.vibration >= 0.0 && s.vibration < 10.0);
            }
        }
    }

    #[test]
    fn wind_settles_around_the_requested_mean() {
        let mut turbine = Turbine::new(fastrand::Rng::with_seed(7));
        let (mut t, mut sum, n) = (0.0, 0.0, 20_000);
        for _ in 0..2000 {
            t += 0.1;
            turbine.step(t, 0.1, at_wind(18.0)); // let it move from 9 to 18 m/s
        }
        for _ in 0..n {
            t += 0.1;
            sum += turbine.step(t, 0.1, at_wind(18.0)).wind_speed;
        }
        let mean = sum / n as f64;
        assert!((mean - 18.0).abs() < 1.0, "mean wind was {mean}");
    }

    #[test]
    fn turbulence_sets_how_much_the_wind_varies() {
        let spread = |turbulence: f64| {
            let mut turbine = Turbine::new(fastrand::Rng::with_seed(3));
            let conditions = Conditions { mean_wind: 15.0, turbulence, ..Conditions::default() };
            let (mut t, n) = (0.0, 40_000);
            let mut winds = Vec::with_capacity(n);
            for i in 0..n + 2000 {
                t += 0.1;
                let s = turbine.step(t, 0.1, conditions);
                if i >= 2000 {
                    winds.push(s.wind_speed);
                }
            }
            let mean = winds.iter().sum::<f64>() / n as f64;
            (winds.iter().map(|w| (w - mean).powi(2)).sum::<f64>() / n as f64).sqrt()
        };
        let (calm, gusty) = (spread(0.5), spread(3.0));
        assert!((0.3..0.8).contains(&calm), "calm spread {calm}");
        assert!((2.2..3.8).contains(&gusty), "gusty spread {gusty}");
    }

    #[test]
    fn generator_temperature_follows_ambient() {
        // No wind, so no load: the generator should settle at outside temperature.
        let mut turbine = Turbine::new(fastrand::Rng::with_seed(5));
        let cold = Conditions { mean_wind: 0.0, turbulence: 0.0, ambient_c: -10.0 };
        let mut last = 0.0;
        for i in 0..3000 {
            last = turbine.step(i as f64, 1.0, cold).gen_temp_c;
        }
        assert!((last - -10.0).abs() < 1.0, "settled at {last}");
    }

    #[test]
    fn controls_clamp_and_round_trip() {
        let c = Controls::new(100.0, at_wind(9.5));
        assert_eq!(c.interval(), Duration::from_millis(100));
        assert_eq!(c.conditions(), at_wind(9.5));
        let winter = Conditions { mean_wind: 1.0, turbulence: 0.66, ambient_c: -12.3 };
        c.set_conditions(winter);
        assert_eq!(c.conditions(), winter);
        c.set_conditions(Conditions { mean_wind: 999.0, turbulence: -1.0, ambient_c: 500.0 });
        assert_eq!(c.conditions(), Conditions { mean_wind: 40.0, turbulence: 0.0, ambient_c: 60.0 });
        c.set_interval_ms(0.1);
        assert_eq!(c.interval(), Duration::from_millis(5));
        c.set_interval_ms(1e9);
        assert_eq!(c.interval(), Duration::from_millis(5000));
        assert!(c.is_running());
        c.set_running(false);
        assert!(!c.is_running());
    }

    #[test]
    fn generator_follows_interval_changes_and_pause() {
        let controls = Arc::new(Controls::new(MAX_INTERVAL_MS, Conditions::default()));
        let (tx, rx) = std::sync::mpsc::channel();
        spawn_generator(controls.clone(), tx, |_| {});

        // At a 5 s interval nothing should arrive yet.
        thread::sleep(Duration::from_millis(150));
        assert_eq!(rx.try_iter().count(), 0);

        // Switching to 10 ms must take effect without waiting out the 5 s.
        controls.set_interval_ms(10.0);
        thread::sleep(Duration::from_millis(600));
        let fast: Vec<Sample> = rx.try_iter().collect();
        assert!(fast.len() >= 20, "only {} samples at 10 ms", fast.len());
        assert!(fast.windows(2).all(|w| w[1].t > w[0].t), "time must increase");

        // Pausing stops the stream.
        controls.set_running(false);
        thread::sleep(Duration::from_millis(100));
        let _ = rx.try_iter().count();
        thread::sleep(Duration::from_millis(200));
        assert_eq!(rx.try_iter().count(), 0);
    }

    #[test]
    fn state_follows_readings() {
        let base = Sample {
            t: 0.0,
            wind_speed: 9.0,
            rotor_rpm: 12.0,
            power_kw: 1200.0,
            gen_temp_c: 40.0,
            vibration: 1.0,
        };
        assert_eq!(State::of(&base), State::Generating);
        assert_eq!(State::of(&Sample { wind_speed: 2.0, power_kw: 0.0, ..base }), State::Idle);
        assert_eq!(State::of(&Sample { wind_speed: 15.0, power_kw: 3000.0, ..base }), State::Rated);
        assert_eq!(State::of(&Sample { wind_speed: 27.0, power_kw: 0.0, ..base }), State::StormShutdown);
    }
}
