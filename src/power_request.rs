use std::sync::Mutex;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Output {
    Desk,
    Back,
    Both,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    On,
    Off,
    Wake,
}

#[derive(Default)]
struct Slot {
    generation: u64,
    intent: Option<Intent>,
}

impl Slot {
    fn advance(&mut self, intent: Option<Intent>) {
        self.generation = self.generation.wrapping_add(1);
        self.intent = intent;
    }

    fn cancel_wake(&mut self) {
        if self.intent == Some(Intent::Wake) {
            self.advance(None);
        }
    }
}

#[derive(Default)]
struct State {
    desk: Slot,
    back: Slot,
}

#[derive(Default)]
pub struct PowerRequests(Mutex<State>);

#[derive(Clone, Copy)]
pub struct Request<'a> {
    requests: &'a PowerRequests,
    desk: u64,
    back: u64,
    output: Output,
}

impl PowerRequests {
    pub fn next(&self) -> Request<'_> {
        self.next_with(|| ()).0
    }

    pub fn next_with<T>(&self, change: impl FnOnce() -> T) -> (Request<'_>, T) {
        let mut state = self.0.lock().unwrap();
        state.desk.advance(None);
        state.back.advance(None);
        (self.snapshot(&state), change())
    }

    pub fn begin(&self, output: Output, intent: Intent) -> Request<'_> {
        let mut state = self.0.lock().unwrap();
        if output != Output::Back {
            state.desk.advance(Some(intent));
        }
        if output != Output::Desk {
            state.back.advance(Some(intent));
        } else if intent == Intent::Off {
            state.back.cancel_wake();
        }
        self.snapshot(&state)
    }

    pub fn cancel_wake(&self) {
        let mut state = self.0.lock().unwrap();
        state.desk.cancel_wake();
        state.back.cancel_wake();
    }

    pub fn current(&self) -> Request<'_> {
        self.snapshot(&self.0.lock().unwrap())
    }

    fn snapshot(&self, state: &State) -> Request<'_> {
        Request {
            requests: self, desk: state.desk.generation, back: state.back.generation, output: Output::Both,
        }
    }
}

impl Request<'_> {
    pub fn for_output(self, output: Output) -> Self {
        Self { output, ..self }
    }

    pub fn is_current(self) -> bool {
        self.run(|| ()).is_some()
    }

    /// Orders a brief state change or send against incoming power requests.
    pub fn run<T>(self, f: impl FnOnce() -> T) -> Option<T> {
        let current = self.requests.0.lock().unwrap();
        let desk = self.output == Output::Back || current.desk.generation == self.desk;
        let back = self.output == Output::Desk || current.back.generation == self.back;
        (desk && back).then(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_off_supersedes_wake_through_network_recovery() {
        let requests = PowerRequests::default();
        let wake = requests.begin(Output::Both, Intent::Wake);
        let mut online = false;
        let mut commands = Vec::new();
        let mut shown = true;
        let attempt = |online, commands: &mut Vec<_>, command| {
            if online {
                commands.push(command);
            }
            online
        };

        assert_eq!(wake.run(|| attempt(online, &mut commands, "on")), Some(false));
        let off = requests.begin(Output::Desk, Intent::Off).for_output(Output::Desk);
        off.run(|| shown = false);
        online = true;
        off.run(|| attempt(online, &mut commands, "off"));
        wake.for_output(Output::Desk).run(|| attempt(online, &mut commands, "on"));
        wake.for_output(Output::Back).run(|| attempt(online, &mut commands, "backlight on"));
        wake.run(|| shown = true);
        assert_eq!(commands, ["off"]);
        assert!(!shown);
    }

    #[test]
    fn back_off_cancels_only_back_wake_and_lock_cancels_only_automatic_wakes() {
        let requests = PowerRequests::default();
        let wake = requests.begin(Output::Both, Intent::Wake);
        let back_off = requests.begin(Output::Back, Intent::Off).for_output(Output::Back);
        assert!(!wake.for_output(Output::Back).is_current());
        assert!(wake.for_output(Output::Desk).is_current());
        assert!(!wake.is_current());
        requests.cancel_wake();
        assert!(!wake.for_output(Output::Desk).is_current());
        assert!(back_off.is_current());

        let desk_off = requests.begin(Output::Desk, Intent::Off).for_output(Output::Desk);
        requests.cancel_wake();
        assert!(desk_off.is_current());
        assert!(back_off.is_current());
    }
}
