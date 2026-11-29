use crate::{app, popup, quit, request_power, set_circadian_enabled, settings, show_window,
    start_sync, stop_sync, desktop, logging, platform::popup_window, Intent};
use std::cell::RefCell;

thread_local! {
    static TRAY_CIRCADIAN: RefCell<Option<tray_icon::menu::CheckMenuItem>> = const { RefCell::new(None) };
}

pub(super) fn set_circadian_checked(checked: bool) {
    TRAY_CIRCADIAN.with(|t| {
        if let Some(item) = t.borrow().as_ref() {
            item.set_checked(checked);
        }
    });
}

fn tray_icon_image() -> Option<tray_icon::Icon> {
    let mut dec = png::Decoder::new(std::io::Cursor::new(include_bytes!("../assets/tray@2x.png")));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::GrayscaleAlpha => buf.chunks_exact(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        _ => return None,
    };
    tray_icon::Icon::from_rgba(rgba, info.width, info.height).ok()
}

pub(super) fn create_tray() -> Option<tray_icon::TrayIcon> {
    use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let open = MenuItem::new("Open Detent", true, None);
    let on = MenuItem::new("Lamp on", true, None);
    let off = MenuItem::new("Lamp off", true, None);
    let sync = MenuItem::new("Screen sync", true, None);
    let circ = CheckMenuItem::new("Time-of-day lighting", true, settings().circadian.enabled, None);
    let open_log = MenuItem::new("Open log", true, None);
    let quit_item = MenuItem::new("Quit", true, None);
    let menu = Menu::new();
    menu.append_items(&[
        &open,
        &PredefinedMenuItem::separator(),
        &on,
        &off,
        &sync,
        &PredefinedMenuItem::separator(),
        &circ,
        &PredefinedMenuItem::separator(),
        &open_log,
        &quit_item,
    ])
    .ok()?;

    let ids = [open.id(), on.id(), off.id(), sync.id(), circ.id(), open_log.id(), quit_item.id()].map(|i| i.clone());
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
        let Some(which) = ids.iter().position(|id| *id == e.id) else { return };
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = app().ui.upgrade() else { return };
            match which {
                0 => show_window(&ui),
                1 => {
                    request_power(Intent::On, settings().backlight_with_main, false, 300);
                }
                2 => {
                    request_power(Intent::Off, settings().backlight_with_main, false, 300);
                }
                3 => {
                    if app().sync_running() { stop_sync(&ui) } else { start_sync(&ui) }
                }
                4 => set_circadian_enabled(&ui, !settings().circadian.enabled),
                5 => desktop::open_path(&logging::log_file()),
                _ => quit(),
            }
        });
    }));
    TrayIconEvent::set_event_handler(Some(|e: TrayIconEvent| {
        if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, position, .. } = e {
            let anchor = popup_window::anchor((position.x as i32, position.y as i32));
            let _ = slint::invoke_from_event_loop(move || {
                if let (Some(ui), Some(p)) = (app().ui.upgrade(), app().popup.upgrade()) {
                    popup::toggle(&p, &ui, anchor);
                }
            });
        }
    }));

    let mut b = TrayIconBuilder::new().with_menu(Box::new(menu)).with_tooltip("Detent").with_menu_on_left_click(false);
    if let Some(icon) = tray_icon_image() {
        b = b.with_icon(icon);
    }
    let tray = b.build().map_err(|e| logging::log(&format!("tray: {e}"))).ok()?;
    TRAY_CIRCADIAN.with(|t| *t.borrow_mut() = Some(circ));
    Some(tray)
}
