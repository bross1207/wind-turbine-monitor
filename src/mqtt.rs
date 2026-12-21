//! Publishing readings to an MQTT broker.
//!
//! Each reading becomes one JSON message on a topic such as
//! `windfarm/WT-01/telemetry`. A second, retained topic next to it
//! (`windfarm/WT-01/status`) says `online` or `offline`, and the broker
//! itself sets it to `offline` if the app disappears without saying
//! goodbye (MQTT's "last will").
//!
//! How it fits together:
//!
//! - The simulator thread calls [`Publisher::offer`] with every reading.
//!   That never blocks and never fails: a reading that can't be sent right
//!   now (not connected, or sooner than the chosen spacing) is skipped.
//!   Telemetry that arrives late is worth less than the next reading, so
//!   nothing is queued for later.
//! - A background thread owns the network connection. It reconnects by
//!   itself, waiting a little longer after each failure.
//! - The UI reads [`Publisher::status`] to show what is going on.
//!
//! This is plain MQTT 3.1.1 over TCP with no encryption and no sign-in,
//! which is what a broker on your own machine or network accepts. A hosted
//! broker (AWS IoT Core, HiveMQ Cloud) needs TLS and credentials on top;
//! [`connect_options`] is the one place that would change.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rumqttc::{Client, ConnectionError, Event, LastWill, MqttOptions, Outgoing, Packet, QoS};

use crate::sim::{self, Sample, State};

pub const DEFAULT_PORT: u16 = 1883;
pub const DEFAULT_BROKER: &str = "localhost:1883";
pub const DEFAULT_TOPIC: &str = "windfarm/WT-01/telemetry";
pub const TURBINE_ID: &str = "WT-01";
/// Default spacing between messages. Sampling can run at 200 Hz; a broker
/// rarely wants that.
pub const DEFAULT_MIN_INTERVAL_MS: u64 = 1000;

/// Longest wait between two connection attempts.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(10);

/// What the user chose.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// `host`, `host:port` or `mqtt://host:port`.
    pub broker: String,
    pub topic: String,
    /// Send at most one message per this many milliseconds. 0 sends every
    /// reading.
    pub min_interval_ms: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            broker: DEFAULT_BROKER.to_string(),
            topic: DEFAULT_TOPIC.to_string(),
            min_interval_ms: DEFAULT_MIN_INTERVAL_MS,
        }
    }
}

/// Splits what was typed in the broker box into host and port.
pub fn parse_broker(text: &str) -> Result<(String, u16), String> {
    let text = text.trim();
    if text.starts_with("mqtts://") || text.starts_with("ssl://") || text.starts_with("tls://") {
        return Err("Encrypted connections (mqtts) aren't supported yet.".to_string());
    }
    if text.starts_with("ws://") || text.starts_with("wss://") {
        return Err("MQTT over WebSocket isn't supported; use host:port.".to_string());
    }
    let rest = text
        .strip_prefix("mqtt://")
        .or_else(|| text.strip_prefix("tcp://"))
        .unwrap_or(text)
        .trim_end_matches('/');
    if rest.contains('@') {
        return Err("Sign-in isn't supported yet; leave the user name out.".to_string());
    }
    let (host, port) = match rest.rsplit_once(':') {
        // "[::1]:1883" has a port; a bare "::1" does not.
        Some((host, port)) if !host.contains(':') || host.ends_with(']') => {
            let port: u16 = port
                .parse()
                .ok()
                .filter(|p| *p != 0)
                .ok_or_else(|| format!("\"{port}\" is not a port number (1 to 65535)."))?;
            (host, port)
        }
        _ => (rest, DEFAULT_PORT),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() || host.contains(char::is_whitespace) || host.contains('/') {
        return Err("Enter the broker as host:port, for example localhost:1883.".to_string());
    }
    Ok((host.to_string(), port))
}

/// A topic to publish on: not empty, no wildcards, not absurdly long.
pub fn check_topic(topic: &str) -> Result<(), String> {
    if topic.trim().is_empty() {
        return Err("Enter a topic, for example windfarm/WT-01/telemetry.".to_string());
    }
    if topic.contains('#') || topic.contains('+') {
        return Err("A topic to publish on can't contain # or +.".to_string());
    }
    if topic.len() > 512 || topic.chars().any(char::is_control) {
        return Err("That topic is too long or has characters a broker won't accept.".to_string());
    }
    Ok(())
}

/// The topic that says whether this turbine is connected: the telemetry
/// topic with its last part replaced by `status`.
pub fn status_topic(topic: &str) -> String {
    match topic.rsplit_once('/') {
        Some((parent, _)) if !parent.is_empty() => format!("{parent}/status"),
        _ => format!("{topic}/status"),
    }
}

/// Where the connection stands, for the UI.
#[derive(Debug, Clone, PartialEq)]
pub enum Link {
    Off,
    Connecting,
    Connected,
    /// Not connected; the text says why. Another attempt follows shortly.
    Retrying(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub link: Link,
    /// Messages handed to the network since publishing was turned on.
    pub sent: u64,
    /// Readings that were due but skipped because the broker was not
    /// reachable or was not keeping up.
    pub skipped: u64,
}

/// State shared by the publisher, the connection thread and the UI.
struct Shared {
    link: Mutex<Link>,
    connected: AtomicBool,
    sent: AtomicU64,
    skipped: AtomicU64,
    stop: AtomicBool,
}

impl Shared {
    fn set_link(&self, link: Link) {
        self.connected.store(link == Link::Connected, Ordering::Relaxed);
        *self.link.lock().unwrap() = link;
    }
}

/// One period of publishing, from turning it on to turning it off.
struct Session {
    client: Client,
    shared: Arc<Shared>,
    topic: String,
    min_interval: Duration,
    last_sent: Option<Instant>,
    seq: u64,
}

/// The handle the rest of the app holds. Cheap to share between threads.
#[derive(Default)]
pub struct Publisher {
    session: Mutex<Option<Session>>,
}

impl Publisher {
    /// Starts publishing with these settings, replacing any earlier
    /// session. Returns an error only for settings that can never work;
    /// a broker that is down is not an error here, it shows as
    /// [`Link::Retrying`] and is tried again.
    ///
    /// `on_change` runs whenever the status changes, so the UI can redraw.
    pub fn start(
        &self,
        settings: &Settings,
        on_change: impl Fn() + Send + 'static,
    ) -> Result<(), String> {
        let (host, port) = parse_broker(&settings.broker)?;
        check_topic(&settings.topic)?;
        self.stop();

        let topic = settings.topic.trim().to_string();
        let shared = Arc::new(Shared {
            link: Mutex::new(Link::Connecting),
            connected: AtomicBool::new(false),
            sent: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
            stop: AtomicBool::new(false),
        });
        let (client, connection) = Client::new(connect_options(&host, port, &topic), 64);

        let thread_shared = shared.clone();
        let thread_client = client.clone();
        let status = status_topic(&topic);
        thread::Builder::new()
            .name("mqtt".to_string())
            .spawn(move || run_connection(connection, thread_client, thread_shared, status, on_change))
            .map_err(|e| format!("Could not start the MQTT thread: {e}"))?;

        *self.session.lock().unwrap() = Some(Session {
            client,
            shared,
            topic,
            min_interval: Duration::from_millis(settings.min_interval_ms),
            last_sent: None,
            seq: 0,
        });
        Ok(())
    }

    /// Stops publishing. The connection thread says goodbye to the broker
    /// and ends by itself.
    pub fn stop(&self) {
        if let Some(session) = self.session.lock().unwrap().take() {
            session.shared.stop.store(true, Ordering::Relaxed);
        }
    }

    pub fn status(&self) -> Status {
        match &*self.session.lock().unwrap() {
            Some(session) => Status {
                link: session.shared.link.lock().unwrap().clone(),
                sent: session.shared.sent.load(Ordering::Relaxed),
                skipped: session.shared.skipped.load(Ordering::Relaxed),
            },
            None => Status { link: Link::Off, sent: 0, skipped: 0 },
        }
    }

    /// Offers one reading. Called from the simulator thread for every
    /// sample; returns at once whatever the network is doing.
    pub fn offer(&self, sample: &Sample) {
        let mut guard = self.session.lock().unwrap();
        let Some(session) = guard.as_mut() else {
            return;
        };
        let now = Instant::now();
        if session
            .last_sent
            .is_some_and(|last| now.duration_since(last) < session.min_interval)
        {
            return; // not due yet
        }
        session.last_sent = Some(now);
        if !session.shared.connected.load(Ordering::Relaxed) {
            session.shared.skipped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        session.seq += 1;
        let payload = payload(sample, session.seq, SystemTime::now());
        // QoS 0, "at most once": no acknowledgement and no resend. Right
        // for a stream where the next reading replaces this one.
        if session
            .client
            .try_publish(&session.topic, QoS::AtMostOnce, false, payload)
            .is_err()
        {
            // The outgoing queue is full: the broker isn't keeping up.
            session.shared.skipped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Everything about how to reach the broker. TLS and credentials for a
/// hosted broker would be added here (`set_transport`, `set_credentials`).
fn connect_options(host: &str, port: u16, topic: &str) -> MqttOptions {
    // Two clients with the same id throw each other off the broker, so two
    // copies of the app must not share one.
    let client_id = format!("turbine-monitor-{TURBINE_ID}-{:06x}", fastrand::u32(..0x100_0000));
    let mut options = MqttOptions::new(client_id, host, port);
    options.set_keep_alive(Duration::from_secs(20));
    options.set_clean_session(true);
    options.set_last_will(LastWill::new(status_topic(topic), "offline", QoS::AtLeastOnce, true));
    options
}

/// Owns the connection until the session is stopped.
fn run_connection(
    mut connection: rumqttc::Connection,
    client: Client,
    shared: Arc<Shared>,
    status_topic: String,
    on_change: impl Fn(),
) {
    let mut failures = 0u32;
    loop {
        if shared.stop.load(Ordering::Relaxed) {
            break;
        }
        // Each call makes progress on the connection, connecting first if
        // needed. The timeout is only so the stop flag gets looked at.
        match connection.recv_timeout(Duration::from_millis(200)) {
            Ok(Ok(Event::Incoming(Packet::ConnAck(_)))) => {
                failures = 0;
                let _ = client.try_publish(&status_topic, QoS::AtLeastOnce, true, "online");
                shared.set_link(Link::Connected);
                on_change();
            }
            Ok(Ok(Event::Outgoing(Outgoing::Publish(0)))) => {
                // Packet id 0 is a QoS 0 publish: a reading, not the status.
                shared.sent.fetch_add(1, Ordering::Relaxed);
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                failures += 1;
                shared.set_link(Link::Retrying(explain(&error)));
                on_change();
                // 1 s, 2 s, 4 s, 8 s, then every 10 s.
                let wait = Duration::from_secs(1 << failures.min(4).saturating_sub(1)).min(MAX_RETRY_WAIT);
                let until = Instant::now() + wait;
                while Instant::now() < until && !shared.stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(50));
                }
            }
            Err(rumqttc::RecvTimeoutError::Timeout) => {}
            Err(rumqttc::RecvTimeoutError::Disconnected) => break,
        }
    }

    // Leaving on purpose: say so, then close properly so the broker does
    // not publish the last will on top.
    if shared.connected.load(Ordering::Relaxed) {
        let _ = client.try_publish(&status_topic, QoS::AtLeastOnce, true, "offline");
        let _ = client.try_disconnect();
        let until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < until {
            match connection.recv_timeout(Duration::from_millis(200)) {
                Ok(Ok(Event::Outgoing(Outgoing::Disconnect))) | Ok(Err(_)) => break,
                Err(rumqttc::RecvTimeoutError::Disconnected) => break,
                _ => {}
            }
        }
    }
    shared.set_link(Link::Off);
    on_change();
}

/// A connection failure in words a person can act on.
fn explain(error: &ConnectionError) -> String {
    match error {
        ConnectionError::Io(io) => match io.kind() {
            std::io::ErrorKind::ConnectionRefused => {
                "Nothing is listening at that address. Is the broker running?".to_string()
            }
            std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::UnexpectedEof => "The broker closed the connection.".to_string(),
            std::io::ErrorKind::TimedOut => "The broker did not answer in time.".to_string(),
            _ => {
                let text = io.to_string();
                if text.contains("lookup") || text.contains("resolve") || text.contains("not known") {
                    "That host name could not be found.".to_string()
                } else {
                    format!("Network error: {text}")
                }
            }
        },
        ConnectionError::NetworkTimeout | ConnectionError::FlushTimeout => {
            "The broker did not answer in time.".to_string()
        }
        ConnectionError::ConnectionRefused(code) => {
            format!("The broker refused the connection ({code:?}). It may require a sign-in.")
        }
        ConnectionError::MqttState(state) => format!("The connection was lost ({state})."),
        other => format!("Could not connect: {other}"),
    }
}

/// The message for one reading.
///
/// Field names carry their units, so a consumer never has to guess.
/// `ts` is when the message was made (UTC); `seq` counts up by one per
/// message, so a consumer can tell that some were missed.
pub fn payload(sample: &Sample, seq: u64, now: SystemTime) -> String {
    let since_epoch = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let state = match State::of(sample) {
        State::Idle => "idle",
        State::Generating => "generating",
        State::Rated => "rated",
        State::StormShutdown => "storm_shutdown",
    };
    let mut alarms = Vec::new();
    if sample.gen_temp_c >= sim::TEMP_ALARM_C {
        alarms.push("generator_temp");
    }
    if sample.vibration >= sim::VIBRATION_ALARM {
        alarms.push("vibration");
    }
    let round = |value: f64, decimals: i32| {
        let scale = 10f64.powi(decimals);
        (value * scale).round() / scale
    };
    serde_json::json!({
        "turbine_id": TURBINE_ID,
        "ts": iso_utc(since_epoch),
        "ts_ms": since_epoch.as_millis() as u64,
        "seq": seq,
        "wind_speed_m_s": round(sample.wind_speed, 2),
        "rotor_speed_rpm": round(sample.rotor_rpm, 2),
        "power_kw": round(sample.power_kw, 1),
        "generator_temp_c": round(sample.gen_temp_c, 2),
        "vibration_mm_s": round(sample.vibration, 3),
        "state": state,
        "alarms": alarms,
        "simulated": true,
    })
    .to_string()
}

/// Time since 1970 as `2026-12-21T13:15:02.123Z`.
fn iso_utc(since_epoch: Duration) -> String {
    let secs = since_epoch.as_secs();
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Days since 1970-01-01 to a calendar date (Howard Hinnant's
    // "civil from days").
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60,
        since_epoch.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;

    fn sample() -> Sample {
        Sample {
            t: 12.5,
            wind_speed: 9.123_456,
            rotor_rpm: 11.4,
            power_kw: 1312.44,
            gen_temp_c: 71.0,
            vibration: 2.2,
        }
    }

    #[test]
    fn broker_addresses() {
        assert_eq!(parse_broker("localhost:1883"), Ok(("localhost".into(), 1883)));
        assert_eq!(parse_broker(" 192.168.1.20 "), Ok(("192.168.1.20".into(), 1883)));
        assert_eq!(parse_broker("mqtt://broker.local:1884/"), Ok(("broker.local".into(), 1884)));
        assert_eq!(parse_broker("tcp://pi:1883"), Ok(("pi".into(), 1883)));
        assert_eq!(parse_broker("[::1]:1883"), Ok(("::1".into(), 1883)));
        assert_eq!(parse_broker("::1"), Ok(("::1".into(), 1883)));
        assert!(parse_broker("").is_err());
        assert!(parse_broker("host:port").is_err());
        assert!(parse_broker("host:0").is_err());
        assert!(parse_broker("host:70000").is_err());
        assert!(parse_broker("mqtts://host:8883").unwrap_err().contains("Encrypted"));
        assert!(parse_broker("mqtt://me:secret@host").unwrap_err().contains("Sign-in"));
        assert!(parse_broker("two words").is_err());
    }

    #[test]
    fn topics() {
        assert!(check_topic("windfarm/WT-01/telemetry").is_ok());
        assert!(check_topic("  ").is_err());
        assert!(check_topic("windfarm/#").is_err());
        assert!(check_topic("windfarm/+/telemetry").is_err());
        assert_eq!(status_topic("windfarm/WT-01/telemetry"), "windfarm/WT-01/status");
        assert_eq!(status_topic("telemetry"), "telemetry/status");
        assert_eq!(status_topic("/telemetry"), "/telemetry/status");
    }

    #[test]
    fn timestamps() {
        assert_eq!(iso_utc(Duration::ZERO), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_utc(Duration::from_millis(951_782_400_250)), "2000-02-29T00:00:00.250Z");
        assert_eq!(iso_utc(Duration::from_secs(1_798_761_599)), "2026-12-31T23:59:59.000Z");
        assert_eq!(iso_utc(Duration::from_secs(1_798_761_600)), "2027-01-01T00:00:00.000Z");
    }

    #[test]
    fn payload_fields() {
        let at = UNIX_EPOCH + Duration::from_millis(1_798_761_599_500);
        let message: serde_json::Value = serde_json::from_str(&payload(&sample(), 7, at)).unwrap();
        assert_eq!(message["turbine_id"], "WT-01");
        assert_eq!(message["ts"], "2026-12-31T23:59:59.500Z");
        assert_eq!(message["ts_ms"], 1_798_761_599_500u64);
        assert_eq!(message["seq"], 7);
        assert_eq!(message["wind_speed_m_s"], 9.12);
        assert_eq!(message["power_kw"], 1312.4);
        assert_eq!(message["state"], "generating");
        assert_eq!(message["alarms"], serde_json::json!(["generator_temp"]));
        assert_eq!(message["simulated"], true);
    }

    // ---- a very small broker, enough to check what goes over the wire ----

    /// One packet: its type (the high four bits of the first byte), the
    /// flags (the low four), and the rest.
    fn read_packet(stream: &mut TcpStream) -> Option<(u8, u8, Vec<u8>)> {
        let mut first = [0u8; 1];
        stream.read_exact(&mut first).ok()?;
        let (mut length, mut shift) = (0usize, 0);
        loop {
            let mut byte = [0u8; 1];
            stream.read_exact(&mut byte).ok()?;
            length |= ((byte[0] & 0x7f) as usize) << shift;
            if byte[0] & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        let mut body = vec![0u8; length];
        stream.read_exact(&mut body).ok()?;
        Some((first[0] >> 4, first[0] & 0x0f, body))
    }

    #[derive(Debug, PartialEq)]
    enum Seen {
        /// Client id and the last-will topic and message.
        Connect(String, String, String),
        /// Topic, message, retained?
        Publish(String, String, bool),
        Disconnect,
    }

    fn text(bytes: &[u8], at: &mut usize) -> String {
        let length = u16::from_be_bytes([bytes[*at], bytes[*at + 1]]) as usize;
        let value = String::from_utf8_lossy(&bytes[*at + 2..*at + 2 + length]).into_owned();
        *at += 2 + length;
        value
    }

    /// Accepts one client and reports what it sends.
    fn tiny_broker() -> (String, mpsc::Receiver<Seen>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else { return };
            while let Some((kind, flags, body)) = read_packet(&mut stream) {
                match kind {
                    1 => {
                        // CONNECT: protocol name, level, flags, keep-alive,
                        // then client id, will topic, will message.
                        let mut at = 0;
                        let _protocol = text(&body, &mut at);
                        at += 4;
                        let id = text(&body, &mut at);
                        let will_topic = text(&body, &mut at);
                        let will = text(&body, &mut at);
                        let _ = tx.send(Seen::Connect(id, will_topic, will));
                        let _ = stream.write_all(&[0x20, 2, 0, 0]); // CONNACK, accepted
                    }
                    3 => {
                        let mut at = 0;
                        let topic = text(&body, &mut at);
                        let qos = (flags >> 1) & 3;
                        if qos > 0 {
                            let id = [body[at], body[at + 1]];
                            at += 2;
                            let _ = stream.write_all(&[0x40, 2, id[0], id[1]]); // PUBACK
                        }
                        let message = String::from_utf8_lossy(&body[at..]).into_owned();
                        let _ = tx.send(Seen::Publish(topic, message, flags & 1 == 1));
                    }
                    12 => {
                        let _ = stream.write_all(&[0xd0, 0]); // PINGRESP
                    }
                    14 => {
                        let _ = tx.send(Seen::Disconnect);
                        return;
                    }
                    _ => {}
                }
            }
        });
        (address, rx)
    }

    fn wait_for(publisher: &Publisher, link: Link) {
        let until = Instant::now() + Duration::from_secs(5);
        while publisher.status().link != link {
            assert!(Instant::now() < until, "still {:?}", publisher.status().link);
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn readings_reach_the_broker() {
        let (address, seen) = tiny_broker();
        let next = || seen.recv_timeout(Duration::from_secs(5)).expect("the broker saw nothing");
        let publisher = Publisher::default();
        let settings = Settings {
            broker: address,
            topic: "windfarm/WT-01/telemetry".into(),
            min_interval_ms: 0,
        };

        publisher.offer(&sample()); // off: ignored
        assert_eq!(publisher.status().link, Link::Off);

        publisher.start(&settings, || {}).unwrap();
        match next() {
            Seen::Connect(id, will_topic, will) => {
                assert!(id.starts_with("turbine-monitor-WT-01-"));
                assert_eq!((will_topic.as_str(), will.as_str()), ("windfarm/WT-01/status", "offline"));
            }
            other => panic!("expected a connect, got {other:?}"),
        }
        assert_eq!(next(), Seen::Publish("windfarm/WT-01/status".into(), "online".into(), true));
        wait_for(&publisher, Link::Connected);

        publisher.offer(&sample());
        publisher.offer(&sample());
        for seq in 1..=2 {
            match next() {
                Seen::Publish(topic, message, retained) => {
                    assert_eq!(topic, "windfarm/WT-01/telemetry");
                    assert!(!retained);
                    let message: serde_json::Value = serde_json::from_str(&message).unwrap();
                    assert_eq!(message["seq"], seq);
                    assert_eq!(message["rotor_speed_rpm"], 11.4);
                }
                other => panic!("expected a reading, got {other:?}"),
            }
        }
        let until = Instant::now() + Duration::from_secs(5);
        while publisher.status().sent < 2 {
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(10));
        }

        publisher.stop();
        assert_eq!(next(), Seen::Publish("windfarm/WT-01/status".into(), "offline".into(), true));
        assert_eq!(next(), Seen::Disconnect);
        assert_eq!(publisher.status().link, Link::Off);
    }

    #[test]
    fn spacing_between_messages() {
        let (address, seen) = tiny_broker();
        let publisher = Publisher::default();
        let settings = Settings { broker: address, topic: "t/telemetry".into(), min_interval_ms: 60_000 };
        publisher.start(&settings, || {}).unwrap();
        wait_for(&publisher, Link::Connected);
        for _ in 0..20 {
            publisher.offer(&sample());
        }
        publisher.stop();
        let mut readings = 0;
        while let Ok(packet) = seen.recv_timeout(Duration::from_secs(5)) {
            match packet {
                Seen::Publish(topic, ..) if topic == "t/telemetry" => readings += 1,
                Seen::Disconnect => break,
                _ => {}
            }
        }
        assert_eq!(readings, 1);
    }

    #[test]
    fn a_broker_that_is_down_is_retried_not_fatal() {
        // A port nothing listens on: bind one, note it, close it.
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let publisher = Publisher::default();
        let settings = Settings { broker: format!("127.0.0.1:{port}"), ..Settings::default() };
        publisher.start(&settings, || {}).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if let Link::Retrying(why) = publisher.status().link {
                assert!(why.contains("Is the broker running?"), "{why}");
                break;
            }
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(10));
        }
        publisher.offer(&sample());
        let status = publisher.status();
        assert_eq!((status.sent, status.skipped), (0, 1));
        publisher.stop();
    }

    #[test]
    fn settings_that_can_never_work_are_refused() {
        let publisher = Publisher::default();
        let bad_broker = Settings { broker: "mqtts://x:8883".into(), ..Settings::default() };
        assert!(publisher.start(&bad_broker, || {}).is_err());
        let bad_topic = Settings { topic: "windfarm/#".into(), ..Settings::default() };
        assert!(publisher.start(&bad_topic, || {}).is_err());
        assert_eq!(publisher.status().link, Link::Off);
    }
}
