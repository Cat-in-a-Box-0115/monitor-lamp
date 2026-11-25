// High-level wrapper around the miIO client for the Yeelight Screen Light Bar (lamp15).

use detent::miio::{Error, Guard, Miio};
use detent::capture_run::Run;
use detent::latest::Latest;
use detent::power_request::Request;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

// 'power' is on while any part of the lamp is lit; 'main_power' is the main light alone.
const PROPS: [&str; 8] = ["power", "bright", "ct", "bg_power", "bg_bright", "bg_rgb", "bg_flowing", "main_power"];

#[derive(Clone, Copy, Debug, Default)]
pub struct State {
    pub power: bool,
    pub bright: u32,
    pub ct: u32,
    pub bg_power: bool,
    pub bg_bright: u32,
    pub bg_rgb: u32,
    pub bg_flowing: bool,
}

type StatusFn = Box<dyn Fn(Option<bool>, Option<String>) + Send + Sync>;
type LogFn = Box<dyn Fn(String) + Send + Sync>;

#[derive(Default)]
struct Connection {
    miio: Option<Arc<Miio>>,
    creds: (String, String),
    online: Option<bool>,
    failures: u32,
}

pub struct Lamp {
    connection: Mutex<Connection>,
    on_status: StatusFn,
    log: LogFn,
    stream: Arc<Latest<(u32, u32, Option<Run>)>>,
}

impl Lamp {
    pub fn new(on_status: StatusFn, log: LogFn) -> Arc<Lamp> {
        Arc::new_cyclic(|weak: &std::sync::Weak<Lamp>| {
            let w = weak.clone();
            // Real-time colour stream (screen sync, flows): one command in flight, newest colour wins.
            let stream = Latest::new(move |(rgb, ms, run): (u32, u32, Option<Run>)| {
                let Some(lamp) = w.upgrade() else { return };
                let params = if ms >= 30 { json!([rgb, "smooth", ms]) } else { json!([rgb, "sudden", 0]) };
                match lamp.call_guarded("bg_set_rgb", params, 400, 0, run.as_ref().map(Guard::Screen)) {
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

    pub(crate) fn call_guarded(
        &self, method: &str, params: Value, timeout_ms: u64, retries: u32, request: Option<Guard<'_>>,
    ) -> Result<Value, Error> {
        let miio = self.connection.lock().unwrap().miio.clone().ok_or(Error::NotSetUp)?;
        let result = miio.call(method, params, Duration::from_millis(timeout_ms), retries, request);
        let mut connection = self.connection.lock().unwrap();
        if connection.miio.as_ref().is_none_or(|active| !Arc::ptr_eq(active, &miio)) {
            return Err(Error::Superseded);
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

    /// Keeps trying for a while — used right after sign-in/wake when Wi-Fi may still be connecting.
    pub fn power_call(&self, request: Request<'_>, method: &str, params: Value, persist: bool) -> Result<Value, Error> {
        if !persist {
            return self.call_guarded(method, params, 800, 2, Some(Guard::Power(request)));
        }
        let until = Instant::now() + Duration::from_secs(180);
        loop {
            match self.call_guarded(method, params.clone(), 1000, 0, Some(Guard::Power(request))) {
                Ok(v) => return Ok(v),
                Err(e @ (Error::Lamp(_) | Error::NotSetUp | Error::Superseded)) => return Err(e),
                Err(e) if Instant::now() > until => return Err(e),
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

    pub fn stream(&self, rgb: u32, transition_ms: u32) {
        self.stream.push((rgb, transition_ms, None));
    }

    pub fn stream_screen(&self, run: &Run, rgb: u32, transition_ms: u32) {
        run.run(|| self.stream.push((rgb, transition_ms, Some(run.clone()))));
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
        power: power(7).or_else(|| power(0))?,
        bright: number(1)?,
        ct: number(2).unwrap_or(0),
        bg_power: power(3).unwrap_or(false),
        bg_bright: number(4).unwrap_or(0),
        bg_rgb: number(5).unwrap_or(0),
        bg_flowing: number(6) == Some(1),
    })
}
