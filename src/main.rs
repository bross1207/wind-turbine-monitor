// Don't open a console window alongside the app on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod mqtt;
mod sim;
mod turbine_view;
mod weather;

use eframe::egui;

/// The app icon, embedded in the binary. It shows in the Dock while the app
/// runs; without it eframe would show its own default icon there.
fn app_icon() -> egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon-256.png"))
        .expect("assets/icon-256.png is a valid PNG")
}

const USAGE: &str = "\
Usage: turbine-monitor [ZIP] [options]

  ZIP                      start with live weather for this US ZIP code

  --mqtt HOST[:PORT]       publish readings to this MQTT broker (port 1883 if left out)
  --mqtt-topic TOPIC       topic to publish on (default windfarm/WT-01/telemetry)
  --mqtt-interval MS       at most one message per this many milliseconds
                           (default 1000; 0 sends every reading)
  -h, --help               show this

The same three settings can come from the environment: TURBINE_MQTT,
TURBINE_MQTT_TOPIC, TURBINE_MQTT_INTERVAL_MS. The command line wins.";

/// What the command line and the environment ask for.
fn startup(
    args: impl Iterator<Item = String>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<app::Startup, String> {
    let mut startup = app::Startup::default();
    let mut broker = env("TURBINE_MQTT").filter(|v| !v.trim().is_empty());
    let mut topic = env("TURBINE_MQTT_TOPIC").filter(|v| !v.trim().is_empty());
    let mut interval = env("TURBINE_MQTT_INTERVAL_MS").filter(|v| !v.trim().is_empty());

    let mut args = args;
    while let Some(arg) = args.next() {
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name.to_string(), Some(value.to_string())),
            _ => (arg.clone(), None),
        };
        let mut value = |what: &str| {
            inline
                .clone()
                .or_else(|| args.next())
                .ok_or_else(|| format!("{name} needs {what}."))
        };
        match name.as_str() {
            "--mqtt" => broker = Some(value("a broker address, like localhost:1883")?),
            "--mqtt-topic" => topic = Some(value("a topic")?),
            "--mqtt-interval" => interval = Some(value("a number of milliseconds")?),
            "-h" | "--help" => return Err(String::new()),
            // Older versions of macOS pass this to apps opened from Finder.
            _ if arg.starts_with("-psn_") => {}
            _ if weather::is_valid_zip(&arg) && startup.zip.is_none() => startup.zip = Some(arg),
            _ => return Err(format!("Not understood: {arg}")),
        }
    }

    if let Some(topic) = topic {
        mqtt::check_topic(&topic)?;
        startup.mqtt.topic = topic;
    }
    if let Some(interval) = interval {
        startup.mqtt.min_interval_ms = interval
            .trim()
            .parse()
            .map_err(|_| format!("\"{interval}\" is not a whole number of milliseconds."))?;
    }
    if let Some(broker) = broker {
        mqtt::parse_broker(&broker)?;
        startup.mqtt.broker = broker;
        startup.mqtt_on = true;
    }
    Ok(startup)
}

fn main() -> eframe::Result {
    // `turbine-monitor 29650` starts with that ZIP's live weather;
    // `--mqtt localhost:1883` starts publishing. See USAGE.
    let startup = match startup(std::env::args().skip(1), |name| std::env::var(name).ok()) {
        Ok(startup) => startup,
        Err(message) if message.is_empty() => {
            println!("{USAGE}");
            return Ok(());
        }
        Err(message) => {
            eprintln!("{message}\n\n{USAGE}");
            std::process::exit(2);
        }
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Turbine Monitor")
            .with_icon(app_icon())
            .with_inner_size([1120.0, 860.0])
            .with_min_inner_size([760.0, 620.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Turbine Monitor",
        options,
        Box::new(move |cc| Ok(Box::new(app::TurbineApp::new(cc, startup)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str], env: &[(&str, &str)]) -> Result<app::Startup, String> {
        startup(args.iter().map(|a| a.to_string()), |name| {
            env.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string())
        })
    }

    #[test]
    fn nothing_asked_for() {
        let startup = parse(&[], &[]).unwrap();
        assert_eq!(startup.zip, None);
        assert!(!startup.mqtt_on);
        assert_eq!(startup.mqtt, mqtt::Settings::default());
    }

    #[test]
    fn zip_and_mqtt_from_the_command_line() {
        let startup = parse(
            &["29650", "--mqtt", "pi.local", "--mqtt-topic=farm/a/telemetry", "--mqtt-interval", "0"],
            &[],
        )
        .unwrap();
        assert_eq!(startup.zip.as_deref(), Some("29650"));
        assert!(startup.mqtt_on);
        assert_eq!(startup.mqtt.broker, "pi.local");
        assert_eq!(startup.mqtt.topic, "farm/a/telemetry");
        assert_eq!(startup.mqtt.min_interval_ms, 0);
    }

    #[test]
    fn environment_applies_and_the_command_line_wins() {
        let env = [("TURBINE_MQTT", "from-env:1884"), ("TURBINE_MQTT_TOPIC", "env/telemetry")];
        let startup = parse(&[], &env).unwrap();
        assert!(startup.mqtt_on);
        assert_eq!(startup.mqtt.broker, "from-env:1884");
        assert_eq!(startup.mqtt.topic, "env/telemetry");
        assert_eq!(parse(&["--mqtt", "cli"], &env).unwrap().mqtt.broker, "cli");
        // A topic alone sets the box but does not turn publishing on.
        assert!(!parse(&["--mqtt-topic", "x/telemetry"], &[]).unwrap().mqtt_on);
    }

    #[test]
    fn mistakes_are_reported() {
        assert!(parse(&["--mqtt"], &[]).unwrap_err().contains("needs"));
        assert!(parse(&["--mqtt", "mqtts://x"], &[]).unwrap_err().contains("Encrypted"));
        assert!(parse(&["--mqtt-topic", "a/#"], &[]).is_err());
        assert!(parse(&["--mqtt-interval", "fast"], &[]).is_err());
        assert!(parse(&["--frobnicate"], &[]).unwrap_err().contains("Not understood"));
        assert_eq!(parse(&["--help"], &[]).unwrap_err(), "");
    }
}
