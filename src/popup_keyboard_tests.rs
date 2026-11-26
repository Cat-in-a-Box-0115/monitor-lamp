use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Key, Platform, PlatformError, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalSize, PhysicalSize};
use std::cell::RefCell;
use std::rc::Rc;

slint::include_modules!();

struct TestPlatform(Rc<MinimalSoftwareWindow>);

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

#[test]
fn popup_focus_routes_keys_to_actions_and_faders() {
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(TestPlatform(adapter.clone()))).unwrap();
    let popup = Popup::new().unwrap();
    popup.set_has_screen(true);
    popup.set_has_media(true);
    let size = LogicalSize::new(popup.get_popup_width(), popup.get_popup_height());
    adapter.set_size(PhysicalSize::from_logical(size, 1.0));
    popup.show().unwrap();
    popup.window().dispatch_event(WindowEvent::Resized { size });
    popup.window().dispatch_event(WindowEvent::WindowActiveChanged(true));

    let actions = Rc::new(RefCell::new(Vec::new()));
    let record = |name| {
        let actions = actions.clone();
        move || actions.borrow_mut().push(name)
    };
    let desk = record("desk");
    let back = record("back");
    popup.on_main_toggled(move |_| desk());
    popup.on_bg_toggled(move |_| back());
    popup.on_auto_clicked(record("auto"));
    popup.on_open_window(record("open"));
    popup.on_dismiss(record("dismiss"));
    let media = Rc::new(RefCell::new(Vec::new()));
    popup.on_media({
        let media = media.clone();
        move |i| media.borrow_mut().push(i)
    });

    let press = |key: Key| {
        popup.window().dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        popup.window().dispatch_event(WindowEvent::KeyReleased { text: key.into() });
    };
    popup.invoke_focus_first();
    press(Key::Space);
    popup.window().dispatch_event(WindowEvent::KeyPressRepeated { text: Key::Space.into() });
    press(Key::Tab);
    press(Key::Return);
    press(Key::Tab);
    press(Key::Space);
    assert_eq!(*actions.borrow(), ["desk", "back", "auto"]);

    press(Key::Tab);
    press(Key::RightArrow);
    assert_eq!(popup.get_bright(), 61.0);
    popup.set_bright(100.0);
    press(Key::UpArrow);
    assert_eq!(popup.get_bright(), 100.0);
    press(Key::Tab);
    press(Key::DownArrow);
    assert_eq!(popup.get_temp(), 3950.0);
    press(Key::Tab);
    press(Key::LeftArrow);
    assert_eq!(popup.get_screen(), 49.0);

    for _ in 0..3 {
        press(Key::Tab);
        press(Key::Return);
    }
    assert_eq!(*media.borrow(), [0, 1, 2]);
    press(Key::Tab);
    press(Key::Return);
    press(Key::Escape);
    assert_eq!(*actions.borrow(), ["desk", "back", "auto", "open", "dismiss"]);

    popup.set_mic_endpoint("desk mic".into());
    let toggled = Rc::new(RefCell::new(Vec::new()));
    popup.on_mic_toggle({
        let toggled = toggled.clone();
        move |endpoint| toggled.borrow_mut().push(endpoint)
    });
    popup.invoke_focus_first();
    for _ in 0..9 { press(Key::Tab); }
    press(Key::Space);
    assert_eq!(toggled.borrow().first().map(|id| id.as_str()), Some("desk mic"));
    assert!(!popup.get_mic_muted()); // Only readback updates the displayed mute state.

    let seek = Rc::new(RefCell::new(Vec::new()));
    popup.on_seek_start({
        let seek = seek.clone();
        move || seek.borrow_mut().push(0.0)
    });
    popup.on_seek_done({
        let seek = seek.clone();
        move |position| seek.borrow_mut().push(position)
    });
    popup.set_seek_minimum(5000.0);
    popup.set_seek_maximum(200_000.0);
    popup.set_seek_position(6000.0);
    popup.set_can_seek(true);
    popup.invoke_focus_first();
    for _ in 0..9 { press(Key::Tab); }
    press(Key::RightArrow);
    assert_eq!(*seek.borrow(), [0.0, 7000.0]);
    for _ in 0..3 { press(Key::LeftArrow); }
    assert_eq!(seek.borrow().last(), Some(&5000.0));
}
