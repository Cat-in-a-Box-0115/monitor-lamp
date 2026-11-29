use crate::platform::Event;
use std::sync::OnceLock;

type Handler = Box<dyn Fn(Event) + Send + Sync>;
static HANDLER: OnceLock<Handler> = OnceLock::new();

extern "C" {
    fn detent_observe_session(notify: extern "C" fn(i32));
}

extern "C" fn notify(index: i32) {
    let events = [Event::SessionEnd, Event::Suspend, Event::Resume, Event::Lock, Event::Unlock];
    if let (Some(event), Some(handler)) = (events.get(index as usize), HANDLER.get()) {
        handler(*event);
    }
}

pub fn start(handler: impl Fn(Event) + Send + Sync + 'static) {
    if HANDLER.set(Box::new(handler)).is_ok() {
        unsafe { detent_observe_session(notify) };
    }
}
