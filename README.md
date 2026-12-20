# turbine-monitor

A small real-time dashboard written in Rust with [egui](https://github.com/emilk/egui).
A background thread simulates sensor readings from a wind turbine and the
window charts them live.

![Turbine monitor simulation](assets/Sim.png)

## Download

**[Download for macOS](https://github.com/bross1207/wind-turbine-monitor/releases/latest)**
(Apple silicon, macOS 11 or newer)

1. Get `Turbine-Monitor-<version>.dmg` from the
   [latest release](https://github.com/bross1207/wind-turbine-monitor/releases/latest).
2. Open it and drag Turbine Monitor into Applications.
3. Start it from Launchpad or Spotlight.

The app is signed with a Developer ID and notarized by Apple, so it opens
with the usual "downloaded from the internet" prompt and nothing more. It
needs no account or setup: the sensor data is simulated. Local weather, if
you turn it on, is looked up online for the ZIP code you enter.

The version is shown in the top right corner of the window; clicking it
opens the releases page. There is no download for Intel Macs, Windows or
Linux: on those, build it from source as below (needs
[Rust](https://rustup.rs)).

## Run

    cargo run             # first build takes a few minutes
    cargo run -- 29650    # start with live weather for a US ZIP code
    cargo run --release   # smoother at high sample rates
    cargo test

## Building  Mac app

    bash scripts/bundle-macos.sh             # builds target/release/bundle/Turbine Monitor.app
    bash scripts/bundle-macos.sh --install   # also copies it into /Applications
    bash scripts/bundle-macos.sh --release   # also signs, notarizes and packs it as Turbine-Monitor-<version>.dmg

The result is a normal macOS app with its own icon: open it from Launchpad
or Spotlight, keep it in the Dock, or drag it to the Desktop. Run the script
again after changing the code to rebuild it. The icon lives in `assets/`
(`icon.png` is the 1024-pixel master, `icon.icns` is what macOS uses).

`--release` is for publishing: it produces a disk image anyone can download
and open without a Gatekeeper warning. It needs an Apple Developer ID
certificate and the signing script in `~/dev/app_signing` (its README has
the one-time setup). The version in the file name comes from `Cargo.toml`.


## Controls

- **Interval**: time between samples, 5 ms to 5 s (200 Hz down to 0.2 Hz),
  with presets for 1, 10 and 100 Hz. Changes apply immediately.
- **Pause / Resume**: stops and restarts the data stream.
- **Conditions: Manual**: sliders for mean wind speed and outside temperature.
  Drop the wind below 3 m/s to watch the turbine idle, or push it past 25 m/s
  for a storm shutdown.
- **Conditions: Local weather**: enter a US ZIP code and the simulation uses
  that location's live conditions (see below).
- **Time window**: how many seconds of history the charts show (up to 10 minutes).

## Animated turbine

Under "Latest readings" a drawing of the turbine turns at the measured rotor
speed, in real time: at 15 rpm a blade takes four seconds to come back round.
The line below it gives the speed and the time per turn.

- Wind streaks drift across faster and brighter as the wind picks up.
- The hub color is the operating state: green generating, amber at rated
  power, red storm shutdown, grey idle.
- Pause freezes the picture along with the data.

## Local weather

Enter a 5-digit ZIP and press Fetch (or Enter). The app looks up the ZIP's
coordinates, then the current weather there, and feeds three things into
the simulation:

| From the weather service | Used as |
|---|---|
| Wind speed at 80 m (hub height) | Mean wind speed |
| Gusts minus mean wind at 10 m | How much the wind varies |
| Air temperature | Outside temperature the generator cools toward |

The reading refreshes every 10 minutes while the simulation is running. If a
lookup fails, the last good reading (or the manual settings) stays in effect
and the error is shown in the panel. The sensor readings are still simulated;
only the conditions are real.

Data comes from [Open-Meteo](https://open-meteo.com/), which needs no API key
and is free for non-commercial use.

## Signals

| Signal | How it is simulated |
|---|---|
| Wind speed | Random walk pulled back toward the mean (gusts and lulls) |
| Rotor speed | Follows wind between cut-in and rated speed, with inertia |
| Power output | Cubic power curve up to 3,000 kW rated, zero outside cut-in/cut-out |
| Generator temp | Rises with load, slow to change; alarm line at 70 °C |
| Vibration | Grows with rotor speed, occasional spikes; alarm line at 4.5 mm/s |

The model advances by real elapsed time, so the signals behave the same at
any sample rate.

## Layout

| File | What it does |
|---|---|
| `src/main.rs` | Opens the window. |
| `src/app.rs` | The egui UI: control panel, conditions source, readings, five linked charts. |
| `src/turbine_view.rs` | The animated turbine drawing, with unit tests. |
| `src/sim.rs` | Turbine model, shared controls, generator thread, unit tests. |
| `src/weather.rs` | ZIP lookup and current weather from Open-Meteo, with unit tests. |

## Ideas to extend

- Record samples to CSV (and open them in csv-viewer)
- Several turbines with a selector, or a farm overview
- Replace the simulator with a real source: serial port, MQTT, or a socket
- Fault injection buttons (bearing wear, overheating)

