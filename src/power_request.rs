use std::sync::Mutex;

#[derive(Default)]
pub struct PowerRequests(Mutex<u64>);

#[derive(Clone, Copy)]
pub struct Request<'a> {
    requests: &'a PowerRequests,
    generation: u64,
}

impl PowerRequests {
    pub fn next(&self) -> Request<'_> {
        self.next_with(|| ()).0
    }

    pub fn next_with<T>(&self, change: impl FnOnce() -> T) -> (Request<'_>, T) {
        let mut generation = self.0.lock().unwrap();
        *generation = generation.wrapping_add(1);
        (Request { requests: self, generation: *generation }, change())
    }

    pub fn current(&self) -> Request<'_> {
        Request { requests: self, generation: *self.0.lock().unwrap() }
    }
}

impl Request<'_> {
    pub fn is_current(self) -> bool {
        self.run(|| ()).is_some()
    }

    /// Orders a brief state change or send against incoming power requests.
    pub fn run<T>(self, f: impl FnOnce() -> T) -> Option<T> {
        let current = self.requests.0.lock().unwrap();
        (*current == self.generation).then(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_off_supersedes_wake_through_network_recovery() {
        let requests = PowerRequests::default();
        let wake = requests.next();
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
        let off = requests.next();
        off.run(|| shown = false);
        online = true;
        off.run(|| attempt(online, &mut commands, "off"));
        wake.run(|| attempt(online, &mut commands, "on"));
        wake.run(|| attempt(online, &mut commands, "backlight on"));
        wake.run(|| shown = true);
        assert_eq!(commands, ["off"]);
        assert!(!shown);
    }
}
