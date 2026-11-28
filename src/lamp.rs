// High-level wrapper around the miIO client for the Yeelight Screen Light Bar (lamp15).

use crate::miio::{Error, Guard, Miio};
use crate::backlight::Write;
use crate::capture_run::Run;
use crate::latest::Latest;
use crate::power_request::Request;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

// 'power' is on while any part of the lamp is lit; 'main_power' is the main light alone.
const PROPS: [&str; 7] = ["power", "bright", "ct", "bg_power", "bg_bright", "bg_rgb", "main_power"];

#[derive(Clone, Copy, Debug, Default)]
pub struct State {
    pub power: bool,
    pub bright: u32,
    pub ct: u32,
    pub bg_power: bool,
    pub bg_bright: u32,
    pub bg_rgb: u32,
}

type StatusFn = Box<dyn Fn(Option<bool>, Option<String>) + Send + Sync>;
type LogFn = Box<dyn Fn(String) + Send + Sync>;
type StreamResult = Box<dyn FnOnce(bool) + Send>;

struct ColourFrame {
    rgb: u32,
    transition_ms: u32,
    run: Run,
    report: Option<StreamResult>,
}

#[derive(Default)]
struct Connection {
    miio: Option<Arc<Miio>>,
    generation: u64,
    creds: (String, String),
    online: Option<bool>,
    failures: u32,
}

pub struct Lamp {
    connection: Mutex<Connection>,
    on_status: StatusFn,
    log: LogFn,
    stream: Arc<Latest<ColourFrame>>,
}

impl Lamp {
    pub fn new(on_status: StatusFn, log: LogFn) -> Arc<Lamp> {
        Arc::new_cyclic(|weak: &std::sync::Weak<Lamp>| {
            let w = weak.clone();
            // Real-time colour stream (screen sync, flows): one command in flight, newest colour wins.
            let stream = Latest::new(move |ColourFrame { rgb, transition_ms: ms, run, report }| {
                let Some(lamp) = w.upgrade() else { return };
                let params = if ms >= 30 { json!([rgb, "smooth", ms]) } else { json!([rgb, "sudden", 0]) };
                let result = lamp.call_guarded("bg_set_rgb", params, 400, 0, Some(Guard::Stream(&run)));
                if let Some(report) = report { report(result.is_ok()); }
                match result {
                    Ok(_) | Err(Error::Superseded) => {}
                    Err(_) => thread::sleep(Duration::from_millis(200)),
                }
            });
            Lamp {
                connection: Mutex::new(Connection::default()),
                on_status,
                log,
                stream,
            }
        })
    }

    pub fn configure(&self, ip: &str, token: &str) {
        self.set_connection(ip, token, Miio::new(ip, token), None);
    }

    pub fn test_connection(ip: &str, token: &str) -> Result<(Miio, State), Error> {
        let miio = Miio::new(ip, token).ok_or(Error::NotSetUp)?;
        let value = miio.call("get_prop", json!(PROPS), Duration::from_millis(800), 2, None)?;
        let state = parse_state(&value).ok_or_else(|| Error::Lamp("The lamp returned an invalid state.".into()))?;
        Ok((miio, state))
    }

    pub fn use_tested_connection(&self, ip: &str, token: &str, miio: Miio) {
        self.set_connection(ip, token, Some(miio), Some(true));
    }

    fn set_connection(&self, ip: &str, token: &str, miio: Option<Miio>, online: Option<bool>) {
        let mut connection = self.connection.lock().unwrap();
        *connection = Connection {
            miio: miio.map(Arc::new),
            generation: connection.generation.wrapping_add(1),
            creds: (ip.to_string(), token.to_string()),
            online,
            failures: 0,
        };
        (self.on_status)(online, None);
    }

    pub fn configured(&self) -> bool {
        self.connection.lock().unwrap().miio.is_some()
    }

    pub fn online(&self) -> Option<bool> {
        self.connection.lock().unwrap().online
    }

    pub fn streaming(&self) -> bool {
        self.stream.busy()
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value, Error> {
        self.call_with(method, params, 800, 2)
    }

    pub fn call_with(&self, method: &str, params: Value, timeout_ms: u64, retries: u32) -> Result<Value, Error> {
        self.call_guarded(method, params, timeout_ms, retries, None)
    }

    pub fn call_guarded(
        &self, method: &str, params: Value, timeout_ms: u64, retries: u32, request: Option<Guard<'_>>,
    ) -> Result<Value, Error> {
        self.call_on(method, params, timeout_ms, retries, request, None)
    }

    fn call_on(
        &self, method: &str, params: Value, timeout_ms: u64, retries: u32, request: Option<Guard<'_>>,
        generation: Option<u64>,
    ) -> Result<Value, Error> {
        let (miio, generation) = {
            let connection = self.connection.lock().unwrap();
            if generation.is_some_and(|generation| connection.generation != generation) {
                return Err(Error::Superseded);
            }
            (connection.miio.clone().ok_or(Error::NotSetUp)?, connection.generation)
        };
        let result = miio.call(method, params, Duration::from_millis(timeout_ms), retries, request);
        self.finish_call(&miio, generation, result)
    }

    fn finish_call(&self, miio: &Arc<Miio>, generation: u64, result: Result<Value, Error>) -> Result<Value, Error> {
        let mut connection = self.connection.lock().unwrap();
        if connection.generation != generation {
            return Err(Error::Superseded);
        }
        if connection.miio.as_ref().is_none_or(|active| !Arc::ptr_eq(active, miio)) {
            return match result {
                Err(Error::Timeout(_)) => Err(Error::SocketReplaced),
                result => result,
            };
        }
        match &result {
            Ok(_) => {
                connection.failures = 0;
                if connection.online != Some(true) {
                    connection.online = Some(true);
                    (self.on_status)(Some(true), None);
                }
            }
            Err(Error::Lamp(_) | Error::Superseded) => {}
            Err(e) => {
                if connection.online != Some(false) {
                    connection.online = Some(false);
                    (self.on_status)(Some(false), Some(e.to_string()));
                }
                // A socket created before the network came up can stay broken.
                connection.failures = connection.failures.wrapping_add(1);
                if connection.failures % 3 == 0 {
                    (self.log)(format!("{} failed attempts, recreating socket", connection.failures));
                    let (ip, token) = &connection.creds;
                    if let Some(socket) = Miio::new(ip, token) {
                        connection.miio = Some(Arc::new(socket));
                    }
                }
            }
        }
        result
    }

    pub fn state(&self, request: Request<'_>) -> Result<State, Error> {
        let value = self.call_guarded("get_prop", json!(PROPS), 800, 2, Some(Guard::Power(request)))?;
        parse_state(&value).ok_or_else(|| Error::Lamp("The lamp returned an invalid state.".into()))
    }

    pub fn manual_backlight(&self, Write { change, request }: Write<'_>) -> Result<(), Error> {
        if let Some(on) = change.power {
            let mode = if on { "on" } else { "off" };
            self.power_call(request, "bg_set_power", json!([mode, "smooth", 300]), false)?;
        }
        if let Some(rgb) = change.rgb.filter(|_| change.power != Some(false)) {
            self.call_guarded("bg_set_rgb", json!([rgb, "smooth", 150]), 800, 2, Some(Guard::Power(request)))?;
        }
        Ok(())
    }

    /// Keeps trying for a while — used right after sign-in/wake when Wi-Fi may still be connecting.
    pub fn power_call(&self, request: Request<'_>, method: &str, params: Value, persist: bool) -> Result<Value, Error> {
        if !persist {
            return self.call_guarded(method, params, 800, 2, Some(Guard::Power(request)));
        }
        let generation = self.connection.lock().unwrap().generation;
        let until = Instant::now() + Duration::from_secs(180);
        loop {
            if !request.is_current() {
                return Err(Error::Superseded);
            }
            match self.call_on(method, params.clone(), 1000, 0, Some(Guard::Power(request)), Some(generation)) {
                Ok(v) => return Ok(v),
                Err(e) if !e.retryable() || Instant::now() >= until => return Err(e),
                Err(Error::SocketReplaced) => {}
                Err(_) => thread::sleep(Duration::from_secs(2)),
            }
        }
    }

    /// Synchronous "off" for when Windows is ending the session: the packets are
    /// sent before this returns, and the lamp then fades out on its own.
    /// Sent twice since there's no time to wait for replies.
    pub fn off_now(&self, include_backlight: bool, fade_ms: u32) -> bool {
        let Some(miio) = self.connection.lock().unwrap().miio.clone() else { return false };
        let mode = |cmd: &str| if fade_ms >= 30 { json!([cmd, "smooth", fade_ms]) } else { json!([cmd, "sudden", 0]) };
        let mut sent = false;
        for _ in 0..2 {
            sent |= miio.send_now("set_power", mode("off"));
            if include_backlight {
                miio.send_now("bg_set_power", mode("off"));
            }
        }
        sent
    }

    pub fn stream_for(&self, run: &Run, rgb: u32, transition_ms: u32) {
        self.queue_colour(run, rgb, transition_ms, None);
    }

    pub fn send_album_colour(&self, run: &Run, rgb: u32, report: impl FnOnce(bool) + Send + 'static) {
        self.queue_colour(run, rgb, 600, Some(Box::new(report)));
    }

    fn queue_colour(&self, run: &Run, rgb: u32, transition_ms: u32, report: Option<StreamResult>) {
        run.run(|| self.stream.push(ColourFrame { rgb, transition_ms, run: run.clone(), report }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_power_takes_precedence_with_a_fallback_for_older_lamps() {
        assert_eq!(PROPS[6], "main_power");
        assert!(!parse_state(&json!(["on", "50", "2700", "on", "60", "42", "off"])).unwrap().power);
        assert!(parse_state(&json!(["on", "50", "2700", "on", "60", "42"])).unwrap().power);
    }

    #[test]
    fn power_retry_survives_socket_replacement_but_ends_on_cancellation_or_reconfigure() {
        let lamp = Lamp::new(Box::new(|_, _| {}), Box::new(|_| {}));
        let configure = || lamp.configure("127.0.0.1", "00000000000000000000000000000000");
        configure();
        let (original, generation) = {
            let connection = lamp.connection.lock().unwrap();
            (connection.miio.clone().unwrap(), connection.generation)
        };
        let timeout = || Err(Error::Timeout("offline".into()));
        for _ in 0..3 {
            assert!(lamp.finish_call(&original, generation, timeout()).unwrap_err().retryable());
        }
        let replaced = lamp.finish_call(&original, generation, timeout()).unwrap_err();
        assert!(matches!(replaced, Error::SocketReplaced));
        assert!(replaced.retryable());
        let cancelled = lamp.finish_call(&original, generation, Err(Error::Superseded)).unwrap_err();
        assert!(!cancelled.retryable());

        configure();
        assert!(!lamp.finish_call(&original, generation, timeout()).unwrap_err().retryable());
        assert!(matches!(
            lamp.call_on("set_power", json!([]), 0, 0, None, Some(generation)),
            Err(Error::Superseded),
        ));
    }
}

/// The Yeelight reports properties as strings. Some versions omit main_power.
fn parse_state(value: &Value) -> Option<State> {
    let power = |i: usize| match value[i].as_str()? {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    };
    let number = |i: usize| value[i].as_u64().and_then(|n| u32::try_from(n).ok())
        .or_else(|| value[i].as_str()?.parse().ok());
    Some(State {
        power: power(6).or_else(|| power(0))?,
        bright: number(1)?,
        ct: number(2).unwrap_or(0),
        bg_power: power(3).unwrap_or(false),
        bg_bright: number(4).unwrap_or(0),
        bg_rgb: number(5).unwrap_or(0),
    })
}
