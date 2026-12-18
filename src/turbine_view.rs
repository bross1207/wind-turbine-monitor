//! An animated picture of the turbine for the side panel.
//!
//! The rotor turns at the rotor speed from the latest sample, in real time:
//! at 15 rpm a blade takes four seconds to come back round, as it would on
//! the real machine. Wind streaks drift past at a rate that follows the wind
//! speed. Everything is drawn with egui's painter; there are no image files.

use std::f32::consts::TAU;
use std::time::Duration;

use eframe::egui::{self, pos2, vec2, Color32, Pos2, Rect, Sense, Shape, Stroke};

use crate::sim::{Sample, State};

/// Frames per second while something is moving.
const ANIMATION_FPS: u64 = 30;
/// Longest step taken in one frame, so the rotor doesn't jump after the
/// window was hidden or the app stalled.
const MAX_STEP_SECS: f64 = 0.1;
/// How far a wind streak moves per second for each m/s of wind, as a share
/// of the picture's width. 10 m/s crosses the picture in about 2.5 s.
const STREAK_SPEED: f32 = 0.04;

/// Blade outline for a rotor of radius 1 pointing along +x: widest near the
/// root, tapering to the tip.
const BLADE: [(f32, f32); 5] = [
    (0.06, -0.030),
    (0.24, -0.078),
    (1.00, -0.014),
    (1.00, 0.012),
    (0.06, 0.030),
];

/// Where each wind streak sits: (height as a share of the picture, starting
/// offset, length as a share of the width).
const STREAKS: [(f32, f32, f32); 5] = [
    (0.12, 0.05, 0.16),
    (0.30, 0.55, 0.11),
    (0.47, 0.30, 0.18),
    (0.63, 0.80, 0.10),
    (0.80, 0.15, 0.14),
];

/// The moving parts of the picture.
#[derive(Default)]
pub struct TurbineView {
    /// Rotor position in radians.
    angle: f32,
    /// How far the wind streaks have drifted, in picture widths.
    drift: f32,
    /// Clock reading at the previous frame.
    last_time: Option<f64>,
}

/// Rotor angle after `dt` seconds at `rpm`, kept within one turn.
pub fn advance_angle(angle: f32, rpm: f64, dt: f64) -> f32 {
    let turned = rpm.max(0.0) / 60.0 * dt * TAU as f64;
    ((angle as f64 + turned) % TAU as f64) as f32
}

/// Seconds for one full turn, or None when the rotor is (nearly) stopped.
pub fn seconds_per_turn(rpm: f64) -> Option<f64> {
    (rpm >= 0.05).then(|| 60.0 / rpm)
}

impl TurbineView {
    /// Draws the turbine for `sample`, `height` points tall and as wide as
    /// the panel. When `running` is false the picture holds still.
    pub fn show(&mut self, ui: &mut egui::Ui, sample: &Sample, running: bool, height: f32) {
        let now = ui.input(|i| i.time);
        let dt = self.last_time.map_or(0.0, |last| (now - last).clamp(0.0, MAX_STEP_SECS));
        self.last_time = Some(now);

        let moving = running && (sample.rotor_rpm >= 0.05 || sample.wind_speed >= 0.1);
        if running {
            self.angle = advance_angle(self.angle, sample.rotor_rpm, dt);
            self.drift = (self.drift + sample.wind_speed as f32 * STREAK_SPEED * dt as f32).fract();
        }
        if moving {
            // New samples already wake the UI; this keeps the motion smooth
            // between them when the sample rate is low.
            ui.ctx().request_repaint_after(Duration::from_millis(1000 / ANIMATION_FPS));
        }

        let size = vec2(ui.available_width(), height);
        let (response, painter) = ui.allocate_painter(size, Sense::hover());
        let rect = response.rect;
        let state = State::of(sample);

        let visuals = ui.visuals();
        let structure = visuals.text_color();
        let shade = visuals.weak_text_color();
        let accent = match state {
            State::StormShutdown => Color32::from_rgb(230, 70, 60),
            State::Idle => shade,
            State::Generating => Color32::from_rgb(120, 200, 120),
            State::Rated => Color32::from_rgb(240, 180, 60),
        };

        // Layout: the rotor fills the top, the tower runs to the ground line.
        let radius = (rect.width() * 0.36).min(rect.height() * 0.40);
        let hub = pos2(rect.center().x, rect.top() + radius + 6.0);
        let ground = rect.bottom() - 4.0;

        draw_wind(&painter, rect, self.drift, sample.wind_speed, shade);

        painter.line_segment(
            [pos2(rect.left() + 12.0, ground), pos2(rect.right() - 12.0, ground)],
            Stroke::new(1.0, shade),
        );
        // Tower, slightly wider at the base.
        let (top_half, base_half) = (radius * 0.035, radius * 0.075);
        painter.add(Shape::convex_polygon(
            vec![
                pos2(hub.x - top_half, hub.y),
                pos2(hub.x + top_half, hub.y),
                pos2(hub.x + base_half, ground),
                pos2(hub.x - base_half, ground),
            ],
            shade,
            Stroke::NONE,
        ));

        for blade in 0..3 {
            let angle = self.angle + blade as f32 * TAU / 3.0;
            painter.add(Shape::convex_polygon(
                blade_points(hub, radius, angle),
                structure,
                Stroke::NONE,
            ));
        }
        // Hub: its color shows the operating state.
        painter.circle_filled(hub, radius * 0.10, accent);
        painter.circle_stroke(hub, radius * 0.10, Stroke::new(1.0, structure));

        response.on_hover_text(
            "The rotor turns at the measured rotor speed, in real time.\n\
             Hub color: green generating, amber at rated power, red storm shutdown, grey idle.",
        );
    }
}

/// One blade's outline on screen. Angles are clockwise from pointing right.
fn blade_points(hub: Pos2, radius: f32, angle: f32) -> Vec<Pos2> {
    let (sin, cos) = angle.sin_cos();
    BLADE
        .iter()
        .map(|&(along, across)| {
            let (x, y) = (along * radius, across * radius);
            pos2(hub.x + x * cos - y * sin, hub.y + x * sin + y * cos)
        })
        .collect()
}

/// Streaks drifting left to right. Faster and brighter in stronger wind,
/// absent in calm air.
fn draw_wind(painter: &egui::Painter, rect: Rect, drift: f32, wind_speed: f64, color: Color32) {
    if wind_speed < 0.1 {
        return;
    }
    let strength = (wind_speed as f32 / 15.0).clamp(0.15, 1.0);
    let stroke = Stroke::new(1.5, color.gamma_multiply(0.25 + 0.55 * strength));
    let painter = painter.with_clip_rect(rect);
    for (row, offset, length) in STREAKS {
        // Streaks start off the left edge and leave off the right one.
        let travel = 1.0 + length;
        let head = ((offset + drift) * travel).rem_euclid(travel);
        let y = rect.top() + row * rect.height();
        let x1 = rect.left() + head * rect.width();
        let x0 = x1 - length * rect.width();
        painter.line_segment([pos2(x0, y), pos2(x1, y)], stroke);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotor_turns_at_the_measured_speed() {
        // 15 rpm is a quarter turn per second.
        let quarter = advance_angle(0.0, 15.0, 1.0);
        assert!((quarter - TAU / 4.0).abs() < 1e-5);
        // 60 rpm for half a second is half a turn.
        assert!((advance_angle(0.0, 60.0, 0.5) - TAU / 2.0).abs() < 1e-5);
        // Many small steps add up to the same place as one big one.
        let mut angle = 0.0;
        for _ in 0..30 {
            angle = advance_angle(angle, 12.0, 1.0 / 30.0);
        }
        assert!((angle - advance_angle(0.0, 12.0, 1.0)).abs() < 1e-4);
    }

    #[test]
    fn angle_wraps_and_never_runs_backwards() {
        let after = advance_angle(TAU - 0.1, 15.0, 1.0);
        assert!((0.0..TAU).contains(&after));
        assert!((after - (TAU / 4.0 - 0.1)).abs() < 1e-4);
        assert_eq!(advance_angle(1.0, 0.0, 5.0), 1.0);
        assert_eq!(advance_angle(1.0, -3.0, 5.0), 1.0);
        assert_eq!(advance_angle(1.0, 15.0, 0.0), 1.0);
    }

    #[test]
    fn turn_time() {
        assert_eq!(seconds_per_turn(15.0), Some(4.0));
        assert_eq!(seconds_per_turn(0.0), None);
        assert_eq!(seconds_per_turn(0.01), None);
    }

    #[test]
    fn blades_reach_the_rotor_radius_and_stay_inside_it() {
        let hub = pos2(100.0, 100.0);
        for step in 0..12 {
            let points = blade_points(hub, 50.0, step as f32 * TAU / 12.0);
            let farthest = points.iter().map(|p| p.distance(hub)).fold(0.0, f32::max);
            assert!((farthest - 50.0).abs() < 0.5, "tip at {farthest}");
        }
        // Pointing right, the tip is to the right of the hub; a quarter turn
        // later it is below (screen y grows downward, so that is clockwise).
        let right = blade_points(hub, 50.0, 0.0);
        assert!(right.iter().any(|p| p.x > 149.0));
        let down = blade_points(hub, 50.0, TAU / 4.0);
        assert!(down.iter().any(|p| p.y > 149.0));
    }
}
