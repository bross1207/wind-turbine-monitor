//! Live local conditions for a US ZIP code, from the free Open-Meteo API
//! (no API key; free for non-commercial use, attribution required).
//!
//! Two requests: the geocoding API turns the ZIP into coordinates, then the
//! forecast API returns current wind and temperature for that point.
//! `fetch` blocks, so the app calls it on a background thread.

use std::time::Duration;

use serde::Deserialize;

use crate::sim::Conditions;

const GEOCODING_URL: &str = "https://geocoding-api.open-meteo.com/v1/search";
const FORECAST_URL: &str = "https://api.open-meteo.com/v1/forecast";

/// Rough ratio of wind speed at 80 m to wind speed at 10 m over open land
/// (power-law wind profile, exponent 1/7). Only used if the API returns no
/// 80 m value.
const HUB_HEIGHT_FACTOR: f64 = 1.35;

#[derive(Debug, Clone, PartialEq)]
pub struct LocalWeather {
    pub zip: String,
    /// "Greer, South Carolina"
    pub place: String,
    /// Wind speed at hub height (80 m), m/s.
    pub wind_hub: f64,
    /// True when `wind_hub` was estimated from the 10 m reading.
    pub hub_estimated: bool,
    pub wind_10m: f64,
    /// Strongest gust of the past hour at 10 m, m/s.
    pub gusts: f64,
    pub temp_c: f64,
    /// Direction the wind is coming from, degrees.
    pub direction_deg: Option<f64>,
    /// Local time of the reading, "HH:MM".
    pub observed: String,
}

impl LocalWeather {
    /// What the simulator should use for this weather.
    pub fn conditions(&self) -> Conditions {
        // A gust is roughly the mean plus three standard deviations.
        let turbulence = ((self.gusts - self.wind_10m) / 3.0).clamp(0.2, 4.0);
        Conditions {
            mean_wind: self.wind_hub,
            turbulence,
            ambient_c: self.temp_c,
        }
    }

    pub fn compass(&self) -> Option<&'static str> {
        const POINTS: [&str; 8] = ["N", "NE", "E", "SE", "S", "SW", "W", "NW"];
        let degrees = self.direction_deg?.rem_euclid(360.0);
        Some(POINTS[((degrees + 22.5) / 45.0) as usize % 8])
    }
}

/// Five digits, as typed.
pub fn is_valid_zip(zip: &str) -> bool {
    zip.len() == 5 && zip.bytes().all(|b| b.is_ascii_digit())
}

/// Looks up current conditions for a ZIP code. Blocks on the network.
pub fn fetch(zip: &str) -> Result<LocalWeather, String> {
    let zip = zip.trim();
    if !is_valid_zip(zip) {
        return Err("Enter a 5-digit ZIP code".into());
    }

    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(10)))
            .https_only(true)
            .build(),
    );

    // The ZIP is digits only (checked above), so it is safe to put in a URL.
    // countryCode matters: 29650 is also a postal code in France.
    let body = get(
        &agent,
        &format!("{GEOCODING_URL}?name={zip}&count=5&countryCode=US&language=en&format=json"),
    )?;
    let location = parse_location(&body, zip)?;

    let body = get(
        &agent,
        &format!(
            "{FORECAST_URL}?latitude={:.4}&longitude={:.4}\
             &current=temperature_2m,wind_speed_10m,wind_speed_80m,wind_gusts_10m,wind_direction_10m\
             &wind_speed_unit=ms&timezone=auto",
            location.latitude, location.longitude
        ),
    )?;
    parse_current(&body, zip, &location)
}

fn get(agent: &ureq::Agent, url: &str) -> Result<String, String> {
    let mut response = agent.get(url).call().map_err(|e| match e {
        ureq::Error::StatusCode(code) => format!("Weather service returned HTTP {code}"),
        other => format!("Could not reach weather service: {other}"),
    })?;
    response
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("Could not read weather response: {e}"))
}

#[derive(Debug, PartialEq)]
struct Location {
    place: String,
    latitude: f64,
    longitude: f64,
}

#[derive(Deserialize)]
struct GeocodingResponse {
    // Absent entirely when nothing matches.
    #[serde(default)]
    results: Vec<GeocodingResult>,
}

#[derive(Deserialize)]
struct GeocodingResult {
    name: String,
    latitude: f64,
    longitude: f64,
    #[serde(default)]
    country_code: String,
    admin1: Option<String>,
    #[serde(default)]
    postcodes: Vec<String>,
}

fn parse_location(json: &str, zip: &str) -> Result<Location, String> {
    let response: GeocodingResponse =
        serde_json::from_str(json).map_err(|e| format!("Unexpected geocoding response: {e}"))?;

    let us_results = || response.results.iter().filter(|r| r.country_code == "US");
    // Prefer a place that lists this exact ZIP; otherwise take the top match.
    let best = us_results()
        .find(|r| r.postcodes.iter().any(|p| p == zip))
        .or_else(|| us_results().next())
        .ok_or_else(|| format!("No US location found for ZIP {zip}"))?;

    let place = match &best.admin1 {
        Some(state) => format!("{}, {state}", best.name),
        None => best.name.clone(),
    };
    Ok(Location {
        place,
        latitude: best.latitude,
        longitude: best.longitude,
    })
}

#[derive(Deserialize)]
struct ForecastResponse {
    current: Option<Current>,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize)]
struct Current {
    #[serde(default)]
    time: String,
    temperature_2m: Option<f64>,
    wind_speed_10m: Option<f64>,
    wind_speed_80m: Option<f64>,
    wind_gusts_10m: Option<f64>,
    wind_direction_10m: Option<f64>,
}

fn parse_current(json: &str, zip: &str, location: &Location) -> Result<LocalWeather, String> {
    let response: ForecastResponse =
        serde_json::from_str(json).map_err(|e| format!("Unexpected weather response: {e}"))?;
    let current = match (response.current, response.reason) {
        (Some(current), _) => current,
        (None, Some(reason)) => return Err(format!("Weather service error: {reason}")),
        (None, None) => return Err("Weather response had no current conditions".into()),
    };

    let wind_10m = current
        .wind_speed_10m
        .ok_or("Weather response had no wind speed")?;
    let temp_c = current
        .temperature_2m
        .ok_or("Weather response had no temperature")?;
    let (wind_hub, hub_estimated) = match current.wind_speed_80m {
        Some(wind) => (wind, false),
        None => (wind_10m * HUB_HEIGHT_FACTOR, true),
    };

    // "2026-12-16T13:15" -> "13:15"
    let observed = current
        .time
        .split_once('T')
        .map(|(_, time)| time.to_string())
        .unwrap_or(current.time);

    Ok(LocalWeather {
        zip: zip.to_string(),
        place: location.place.clone(),
        wind_hub: wind_hub.max(0.0),
        hub_estimated,
        wind_10m: wind_10m.max(0.0),
        gusts: current.wind_gusts_10m.unwrap_or(wind_10m).max(0.0),
        temp_c,
        direction_deg: current.wind_direction_10m,
        observed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real responses captured from the API on 2026-12-16.
    const GEOCODING_29650: &str = r#"{"results":[{"id":4580599,"name":"Greer","latitude":34.93873,"longitude":-82.22706,"elevation":312.0,"feature_code":"PPL","country_code":"US","admin1_id":4597040,"admin2_id":4580549,"timezone":"America/New_York","population":28365,"postcodes":["29650","29651","29652"],"country_id":6252001,"country":"United States","admin1":"South Carolina","admin2":"Greenville County"}],"generationtime_ms":0.17082691}"#;
    const GEOCODING_NO_MATCH: &str = r#"{"generationtime_ms":0.13053417}"#;
    const FORECAST: &str = r#"{"latitude":34.952007,"longitude":-82.22518,"generationtime_ms":169.1828966140747,"utc_offset_seconds":-18000,"timezone":"America/New_York","timezone_abbreviation":"GMT-5","elevation":311.0,"current_units":{"time":"iso8601","interval":"seconds","temperature_2m":"°C","wind_speed_10m":"m/s","wind_speed_80m":"m/s","wind_gusts_10m":"m/s","wind_direction_10m":"°"},"current":{"time":"2026-12-16T13:15","interval":900,"temperature_2m":5.7,"wind_speed_10m":0.91,"wind_speed_80m":1.00,"wind_gusts_10m":2.90,"wind_direction_10m":16}}"#;

    fn greer() -> Location {
        parse_location(GEOCODING_29650, "29650").unwrap()
    }

    #[test]
    fn validates_zip_codes() {
        assert!(is_valid_zip("29650"));
        assert!(is_valid_zip("00501"));
        for bad in ["", "2965", "296500", "2965a", "29 50", "29650-1234", "２９６５０"] {
            assert!(!is_valid_zip(bad), "{bad:?} should be rejected");
        }
        assert!(fetch("abc").is_err()); // rejected before any network use
    }

    #[test]
    fn parses_a_real_geocoding_response() {
        assert_eq!(
            greer(),
            Location {
                place: "Greer, South Carolina".into(),
                latitude: 34.93873,
                longitude: -82.22706,
            }
        );
    }

    #[test]
    fn reports_unknown_zip_codes() {
        let err = parse_location(GEOCODING_NO_MATCH, "00000").unwrap_err();
        assert_eq!(err, "No US location found for ZIP 00000");
    }

    #[test]
    fn ignores_matches_outside_the_us_and_prefers_exact_zip() {
        let json = r#"{"results":[
            {"name":"Guerlesquin","latitude":48.5,"longitude":-3.6,"country_code":"FR","postcodes":["29650"]},
            {"name":"Nearby","latitude":1.0,"longitude":2.0,"country_code":"US","postcodes":["11111"]},
            {"name":"Greer","latitude":34.9,"longitude":-82.2,"country_code":"US","admin1":"South Carolina","postcodes":["29650"]}
        ]}"#;
        assert_eq!(parse_location(json, "29650").unwrap().place, "Greer, South Carolina");

        let only_foreign = r#"{"results":[{"name":"Guerlesquin","latitude":48.5,"longitude":-3.6,"country_code":"FR"}]}"#;
        assert!(parse_location(only_foreign, "29650").is_err());
    }

    #[test]
    fn parses_a_real_forecast_response() {
        let weather = parse_current(FORECAST, "29650", &greer()).unwrap();
        assert_eq!(weather.place, "Greer, South Carolina");
        assert_eq!(weather.wind_hub, 1.0);
        assert!(!weather.hub_estimated);
        assert_eq!(weather.wind_10m, 0.91);
        assert_eq!(weather.gusts, 2.9);
        assert_eq!(weather.temp_c, 5.7);
        assert_eq!(weather.observed, "13:15");
        assert_eq!(weather.compass(), Some("N"));
    }

    #[test]
    fn estimates_hub_wind_when_80m_is_missing() {
        let json = r#"{"current":{"time":"2026-01-01T08:00","temperature_2m":-3.5,"wind_speed_10m":6.0,"wind_speed_80m":null}}"#;
        let weather = parse_current(json, "29650", &greer()).unwrap();
        assert!(weather.hub_estimated);
        assert!((weather.wind_hub - 8.1).abs() < 1e-9);
        assert_eq!(weather.gusts, 6.0); // falls back to the mean
        assert_eq!(weather.temp_c, -3.5);
        assert_eq!(weather.compass(), None);
    }

    #[test]
    fn surfaces_api_errors_and_bad_payloads() {
        let err = parse_current(r#"{"error":true,"reason":"Latitude must be in range"}"#, "1", &greer());
        assert_eq!(err.unwrap_err(), "Weather service error: Latitude must be in range");
        assert!(parse_current("<html>", "1", &greer()).is_err());
        assert!(parse_current(r#"{"current":{"time":"x"}}"#, "1", &greer()).is_err());
        assert!(parse_location("not json", "29650").is_err());
    }

    #[test]
    fn converts_weather_to_simulator_conditions() {
        let weather = parse_current(FORECAST, "29650", &greer()).unwrap();
        let c = weather.conditions();
        assert_eq!(c.mean_wind, 1.0);
        assert_eq!(c.ambient_c, 5.7);
        assert!((c.turbulence - (2.9 - 0.91) / 3.0).abs() < 1e-9);

        let calm = LocalWeather { gusts: 0.91, ..weather.clone() };
        assert_eq!(calm.conditions().turbulence, 0.2);
        let stormy = LocalWeather { gusts: 40.0, ..weather };
        assert_eq!(stormy.conditions().turbulence, 4.0);
    }

    #[test]
    fn compass_points() {
        let w = parse_current(FORECAST, "29650", &greer()).unwrap();
        let at = |deg: f64| LocalWeather { direction_deg: Some(deg), ..w.clone() }.compass().unwrap();
        assert_eq!(at(0.0), "N");
        assert_eq!(at(359.0), "N");
        assert_eq!(at(45.0), "NE");
        assert_eq!(at(180.0), "S");
        assert_eq!(at(270.0), "W");
        assert_eq!(at(-90.0), "W");
    }
}
