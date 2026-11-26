use crate::{
    app, apply_circadian, apply_state, begin_back_power, begin_power, circadian, companion,
    hue_to_rgb, is_installed, kelvin_color, media, persist_settings, poll_state, popup, publish_rules, quit,
    refresh_album_power, rgb_of, set_bg_color, set_circadian_enabled, set_power, settings, show_bright_label, show_circadian,
    show_curve, show_mixer_pins, show_settings, show_turn_overrides, show_window, start_album, start_flow, start_sync,
    stop_album, stop_flow, stop_sync,
    test_lamp_settings, toggle_circadian_pause, touched, ui_do, unix_now, update_firmware, update_settings, winutil, AppWindow,
    KnobColour, Popup, SMOOTH_LABELS,
};
use detent::apps::TURN_MODES;
use detent::protocol::Msg;
use detent::setup::{SetupKind, SetupResult};
use serde_json::json;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

fn send_setup(ui: &AppWindow, msg: Msg, kind: SetupKind, summary: String) -> Result<(), &'static str> {
    if ui.get_fw_busy() { return Err("Wait for the firmware update to finish."); }
    if ui.get_setup_busy() { return Err("Wait for the current setup to finish."); }
    if !companion::send_setup(msg, move |result| ui_do(move |ui| {
        ui.set_setup_busy(false);
        let text = match (kind, result) {
            (SetupKind::Wifi, SetupResult::Saved) => "Wi-Fi settings saved. Check the knob for its network connection.",
            (SetupKind::Weather, SetupResult::Saved) => "Weather location saved.",
            (_, SetupResult::Failed) => "The knob could not save these settings. Try again.",
            (_, SetupResult::TimedOut) => "The knob did not confirm the save. Try again when USB reconnects.",
            (_, SetupResult::Disconnected) => "USB disconnected before the save was confirmed. Reconnect and try again.",
            (_, SetupResult::Busy) => "The knob is busy. Try again.",
        };
        let saved = result == SetupResult::Saved;
        match kind {
            SetupKind::Wifi => {
                ui.set_provision_result(text.into());
                ui.set_wifi_retry(!saved);
                if saved { ui.set_wifi_summary(summary.into()); }
            }
            SetupKind::Weather => {
                ui.set_weather_result(text.into());
                ui.set_weather_retry(!saved);
                if saved { ui.set_weather_summary(summary.into()); }
            }
        }
    })) {
        return Err("Connect the knob over USB first.");
    }
    ui.set_setup_busy(true);
    let waiting = "Waiting for the knob to confirm the save…".into();
    match kind {
        SetupKind::Wifi => ui.set_provision_result(waiting),
        SetupKind::Weather => ui.set_weather_result(waiting),
    }
    Ok(())
}

fn change_mixer_pins(change: impl Fn(&mut Vec<detent::apps::MixerPin>) -> bool + Send + 'static) {
    let st = {
        let mut st = app().settings.lock().unwrap();
        if st.edit(true, move |s| change(&mut s.mixer_pins).then_some(())).is_none() { return; }
        persist_settings(&st, Duration::ZERO);
        st.clone()
    };
    show_mixer_pins(&app().ui.unwrap(), &st);
    companion::refresh_mixer();
}

#[cfg(feature = "experimental-ble")]
fn wire_bluetooth_settings(ui: &AppWindow) {
    use crate::{knob_ble, BleDeviceRow};

    ui.set_ble_supported(true);
    ui.on_ble_scan(|| {
        let ui = app().ui.unwrap();
        if ui.get_ble_scanning() { return; }
        ui.set_ble_scanning(true);
        ui.set_ble_scan_note("".into());
        thread::spawn(|| {
            let result = knob_ble::list_paired_devices();
            ui_do(move |ui| {
                ui.set_ble_scanning(false);
                match result {
                    Ok(mut devices) => {
                        devices.sort_by_cached_key(|device| (
                            !device.name.eq_ignore_ascii_case("Knob"), device.name.to_lowercase(), device.id.clone(),
                        ));
                        let rows = devices.iter().map(|device| {
                            let mut label = if device.name.is_empty() { "Unnamed Bluetooth device".into() } else { device.name.clone() };
                            if devices.iter().any(|other| other.id != device.id && other.name.eq_ignore_ascii_case(&device.name)) {
                                let start = device.id.char_indices().rev().nth(16).map_or(0, |(i, _)| i);
                                label.push_str(" · ");
                                label.push_str(&device.id[start..]);
                            }
                            BleDeviceRow { id: device.id.as_str().into(), label: label.into() }
                        });
                        ui.set_ble_devices(ModelRc::new(VecModel::from_iter(rows)));
                        if devices.is_empty() {
                            ui.set_ble_scan_note("No paired BLE devices. Pair the knob in Windows first.".into());
                        }
                    }
                    Err(error) => {
                        ui.set_ble_devices(ModelRc::default());
                        ui.set_ble_scan_note(knob_ble::short_error(&error).into());
                    }
                }
            });
        });
    });
    ui.on_ble_remember(|id| {
        let ui = app().ui.unwrap();
        if id == ui.get_ble_saved_id() { return; }
        let st = update_settings(true, move |s| s.ble_device_id = (!id.is_empty()).then(|| id.to_string()));
        ui.set_ble_saved_id(st.ble_device_id.as_deref().unwrap_or_default().into());
    });
}

pub(super) fn wire_callbacks(ui: &AppWindow) {
    #[cfg(feature = "experimental-ble")]
    wire_bluetooth_settings(ui);
    let w = ui.as_weak();

    ui.on_retry(poll_state);

    let u = w.clone();
    ui.on_main_toggled(move |on| {
        let ui = u.unwrap();
        let seq = touched();
        let request = begin_power(if on { crate::Intent::On } else { crate::Intent::Off }, false);
        ui.set_main_on(on);
        thread::spawn(move || {
            let s = set_power(request, on, false, false, 300);
            ui_do(move |ui| {
                if let Some(s) = s {
                    if app().input_seq.load(Ordering::SeqCst) == seq {
                        request.run(|| apply_state(ui, &s));
                    }
                }
            });
        });
    });

    let u = w.clone();
    ui.on_main_bright_moved(move |v| {
        touched();
        let bright = v.round() as u32;
        crate::set_user_brightness(bright, settings::SLIDER_SAVE_DELAY);
        show_bright_label(&u.unwrap());
        app().send_bright.push(bright);
    });

    let u = w.clone();
    ui.on_main_temp_moved(move |v| {
        touched();
        let ui = u.unwrap();
        let k = v.round() as u32;
        ui.set_main_tint(kelvin_color(k));
        // Picking a temperature by hand takes over from time-of-day lighting
        if settings().circadian.active(unix_now()) {
            app().circadian_requests.next_with(|| update_settings(true, |s| s.circadian.set_enabled(false)));
            show_settings(&ui);
        }
        app().send_temp.push(k);
    });

    let u = w.clone();
    ui.on_auto_clicked(move || {
        let ui = u.unwrap();
        set_circadian_enabled(&ui, !settings().circadian.enabled);
    });
    ui.on_auto_pause(|| toggle_circadian_pause(&app().ui.unwrap()));

    let u = w.clone();
    ui.on_bg_toggled(move |on| {
        touched();
        let request = begin_back_power(on);
        let ui = u.unwrap();
        ui.set_bg_on(on);
        if !on {
            refresh_album_power(&ui);
            stop_sync(&ui);
            if app().flow.running() {
                stop_flow(&ui);
            }
        }
        thread::spawn(move || {
            if app().lamp.power_call(request, "bg_set_power", json!([if on { "on" } else { "off" }, "smooth", 300]), false).is_ok() && on {
                ui_do(move |ui| { request.run(|| refresh_album_power(ui)); });
            }
        });
    });

    ui.on_bg_bright_moved(|v| {
        touched();
        app().send_bg_bright.push(v.round() as u32);
    });

    let u = w.clone();
    ui.on_hue_moved(move |h| {
        touched();
        set_bg_color(&u.unwrap(), hue_to_rgb(h as f64), false);
    });

    let u = w.clone();
    ui.on_pick_color(move |c| {
        touched();
        set_bg_color(&u.unwrap(), rgb_of(c), true);
    });

    let u = w.clone();
    ui.on_custom_hex(move |t| {
        let hex = t.trim().trim_start_matches('#');
        if let (6, Ok(rgb)) = (hex.len(), u32::from_str_radix(hex, 16)) {
            touched();
            set_bg_color(&u.unwrap(), rgb, true);
        }
    });

    let u = w.clone();
    ui.on_mode_selected(move |i| {
        let ui = u.unwrap();
        if i == 3 {
            start_album(&ui);
            return;
        }
        stop_album(&ui);
        if i != 2 {
            stop_sync(&ui);
        }
        ui.set_mode(i);
    });

    let u = w.clone();
    ui.on_flow_picked(move |name| start_flow(&u.unwrap(), &name));

    let u = w.clone();
    ui.on_sync_clicked(move || {
        let ui = u.unwrap();
        if app().sync.running() { stop_sync(&ui) } else { start_sync(&ui) }
    });

    ui.set_mode_names(ModelRc::new(VecModel::from_iter(TURN_MODES.iter().map(|mode| mode.label.into()))));
    ui.set_knob_colours(ModelRc::new(VecModel::from_iter(detent::settings::KNOB_COLOURS.map(|(name, rgb)| KnobColour {
        name: name.into(), fill: slint::Color::from_argb_encoded(0xff00_0000 | rgb),
    }))));
    let u = w.clone();
    ui.on_set_knob_colour(move |index| {
        let index = index as usize;
        if index < detent::settings::KNOB_COLOURS.len() {
            let st = update_settings(true, move |s| s.knob_colour = index);
            companion::set_knob_accent(st.knob_accent());
            show_settings(&u.unwrap());
        }
    });

    let u = w.clone();
    ui.on_set_bool(move |key, v| {
        let ui = u.unwrap();
        if key == "circadian.enabled" {
            set_circadian_enabled(&ui, v);
            return;
        }
        let setting = key.clone();
        update_settings(true, move |s| match setting.as_str() {
            "openAtLogin" => s.open_at_login = v,
            "startHidden" => s.start_hidden = v,
            "closeToTray" => s.close_to_tray = v,
            "lyricTranslations" => s.lyric_translations = v,
            "showBrowserMedia" => s.show_browser_media = v,
            "onAtLogin" => s.on_at_login = v,
            "offAtShutdown" => s.off_at_shutdown = v,
            "sleepWake" => s.sleep_wake = v,
            "lockUnlock" => s.lock_unlock = v,
            "backlightWithMain" => s.backlight_with_main = v,
            "circadian.dim" => s.circadian.dim = v,
            _ => {}
        });
        if key == "openAtLogin" && is_installed() {
            winutil::set_autostart(v);
        }
        if key == "showBrowserMedia" {
            media::refresh();
        }
        if key == "circadian.dim" {
            *app().circ_last.lock().unwrap() = (None, None);
            thread::spawn(apply_circadian);
        }
        show_settings(&ui);
    });

    let u = w.clone();
    ui.on_set_number(move |key, v, done| {
        let ui = u.unwrap();
        let n = v.round() as u32;
        let setting = key.clone();
        let st = update_settings(done, move |s| match setting.as_str() {
            "flowSpeed" => s.flow_speed = n,
            "syncSmoothing" => s.sync_smoothing = n,
            "circadian.windDown" => s.circadian.wind_down = n,
            "circadian.dayTemp" => s.circadian.day_temp = n,
            "circadian.nightTemp" => s.circadian.night_temp = n,
            "circadian.nightLevel" => s.circadian.night_level = n,
            _ => {}
        });
        match key.as_str() {
            "flowSpeed" => app().flow.set_speed(n),
            "syncSmoothing" => {
                app().sync.smoothing.store(n, Ordering::Relaxed);
                ui.set_sync_smooth_label(SMOOTH_LABELS[n.min(10) as usize].into());
            }
            _ => {
                show_curve(&ui, &st.circadian);
                if done {
                    show_circadian(&ui);
                    thread::spawn(apply_circadian);
                }
            }
        }
    });

    let u = w.clone();
    ui.on_set_text(move |key, t| {
        let t = t.trim().to_string();
        if circadian::to_minutes(&t).is_none() {
            return;
        }
        update_settings(true, move |s| match key.as_str() {
            "circadian.wake" => s.circadian.wake.clone_from(&t),
            "circadian.bed" => s.circadian.bed.clone_from(&t),
            _ => {}
        });
        show_circadian(&u.unwrap());
        thread::spawn(apply_circadian);
    });

    let u = w.clone();
    ui.on_save_lamp(move |ip, token| {
        let ui = u.unwrap();
        if ui.get_lamp_testing() {
            return;
        }
        match detent::setup::lamp_credentials(&ip, &token) {
            Ok((ip, token)) => {
                ui.set_lamp_testing(true);
                ui.set_lamp_test("Connecting…".into());
                thread::spawn(move || test_lamp_settings(ip, token));
            }
            Err(message) => ui.set_lamp_test(message.into()),
        }
    });

    ui.on_open_log(|| winutil::open_path(&winutil::log_file()));

    let u = w.clone();
    ui.on_settings_opened(move || {
        let ui = u.unwrap();
        let size = ui.window().size().to_logical(ui.window().scale_factor());
        if size.width < 760.0 || size.height < 560.0 {
            ui.window().set_size(slint::LogicalSize::new(size.width.max(760.0), size.height.max(560.0)));
        }
        show_settings(&ui);
        #[cfg(feature = "experimental-ble")]
        ui.invoke_ble_scan();
    });

    let u = w.clone();
    ui.on_set_app_mode(move |exe, mode| {
        let Some(choice) = TURN_MODES.get(mode as usize) else { return };
        let st = {
            let mut st = app().settings.lock().unwrap();
            let rule = exe.clone();
            if st.edit(true, move |s| detent::apps::set_rule_mode(&mut s.app_modes, &rule, choice.setting).then_some(())).is_some() {
                persist_settings(&st, Duration::ZERO);
                st.clone()
            } else {
                return;
            }
        };
        let ui = u.unwrap();
        let model = ui.get_app_modes();
        if let Some((i, mut row)) = model.iter().enumerate().find(|(_, row)| row.exe.eq_ignore_ascii_case(&exe)) {
            row.mode = mode;
            model.set_row_data(i, row);
        }
        show_turn_overrides(&ui, &st);
        companion::set_rules(st.app_modes);
    });

    ui.on_add_app_rule(|| {
        let Some(path) = winutil::pick_file("Add an app turn rule", &[("Windows programs (*.exe)", "*.exe")]) else { return };
        let ui = app().ui.unwrap();
        let result = {
            let mut st = app().settings.lock().unwrap();
            let result = st.edit(true, move |s| match detent::apps::add_rule(&mut s.app_modes, &path.to_string_lossy()) {
                Ok(false) => None,
                result => Some(result),
            });
            match result {
                Some(Ok(true)) => {
                    persist_settings(&st, Duration::ZERO);
                    Ok(Some(st.clone()))
                }
                Some(Err(e)) => Err(e),
                _ => Ok(None),
            }
        };
        match result {
            Ok(Some(st)) => {
                ui.set_app_editor_result("".into());
                publish_rules(&ui, &st);
            }
            Ok(None) => ui.set_app_editor_result("That executable name already has a rule.".into()),
            Err(message) => ui.set_app_editor_result(message.into()),
        }
    });

    ui.on_clear_turn_override(|path| {
        let st = {
            let mut st = app().settings.lock().unwrap();
            if st.edit(true, move |s| s.dial_modes.remove(path.as_str())).is_none() { return; }
            persist_settings(&st, Duration::ZERO);
            st.clone()
        };
        show_turn_overrides(&app().ui.unwrap(), &st);
        companion::set_rules(st.app_modes);
    });

    ui.on_pin_mixer_app(|| {
        let Some(path) = winutil::pick_file("Pin an app to the knob mixer", &[("Windows programs (*.exe)", "*.exe")]) else { return };
        if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe")) {
            change_mixer_pins(move |pins| detent::apps::pin_app(pins, &path.to_string_lossy()));
        }
    });
    ui.on_remove_mixer_pin(|id| change_mixer_pins(move |pins| {
        let len = pins.len();
        pins.retain(|pin| pin.id != id as u32);
        pins.len() != len
    }));
    ui.on_move_mixer_pin(|id, offset| change_mixer_pins(move |pins| detent::apps::move_pin(pins, id as u32, offset as isize)));

    ui.on_open_settings_file(|| {
        let path = settings::file();
        if path.is_file() {
            winutil::open_path(&path);
        } else {
            update_settings(true, |_| {});
            thread::spawn(move || {
                app().settings_writer.flush();
                if path.is_file() {
                    ui_do(move |_| winutil::open_path(&path));
                }
            });
        }
    });

    ui.window().on_close_requested(|| {
        app().visible.store(false, Ordering::Relaxed);
        if !settings().close_to_tray {
            quit();
        }
        slint::CloseRequestResponse::HideWindow
    });
}

pub(super) fn wire_popup(p: &Popup, ui: &AppWindow) {
    let w = ui.as_weak();
    let pw = p.as_weak();
    p.on_main_toggled({
        let w = w.clone();
        move |v| w.unwrap().invoke_main_toggled(v)
    });
    p.on_bg_toggled({
        let w = w.clone();
        move |v| w.unwrap().invoke_bg_toggled(v)
    });
    p.on_auto_clicked({
        let w = w.clone();
        move || w.unwrap().invoke_auto_clicked()
    });
    p.on_auto_pause(|| toggle_circadian_pause(&app().ui.unwrap()));
    p.on_bright_moved({
        let w = w.clone();
        move |v| {
            let ui = w.unwrap();
            ui.set_main_bright(v);
            ui.invoke_main_bright_moved(v);
        }
    });
    p.on_temp_moved({
        let w = w.clone();
        move |v| {
            let ui = w.unwrap();
            ui.set_main_temp(v);
            ui.invoke_main_temp_moved(v);
        }
    });
    p.on_media(|i| {
        media::key(match i {
            0 => media::MediaKey::Prev,
            2 => media::MediaKey::Next,
            _ => media::MediaKey::PlayPause,
        })
    });
    let open = {
        let (w, pw) = (w.clone(), pw.clone());
        move || {
            if let Some(p) = pw.upgrade() {
                popup::hide(&p);
            }
            let ui = w.unwrap();
            ui.set_view(0);
            show_window(&ui);
        }
    };
    p.on_dismiss({
        let pw = pw.clone();
        move || {
            if let Some(p) = pw.upgrade() {
                popup::hide(&p);
            }
        }
    });
    p.on_bg_options(open.clone());
    p.on_open_window(open);
    p.on_screen_moved(|v| companion::set_monitor(v.round().clamp(0.0, 100.0) as u8));
    p.on_mic_toggle(|endpoint| companion::toggle_mic(endpoint.to_string()));
    p.on_seek_start(popup::start_seek);
    p.on_seek_cancel({
        let pw = pw.clone();
        move || { if let Some(p) = pw.upgrade() { popup::cancel_seek(&p); } }
    });
    p.on_seek_done({
        let pw = pw.clone();
        move |position| { if let Some(p) = pw.upgrade() { popup::finish_seek(&p, position); } }
    });

    ui.on_update_firmware(|| {
        let ui = app().ui.unwrap();
        if ui.get_knob_wired() && !ui.get_fw_busy() && !ui.get_setup_busy() {
            ui.set_fw_busy(true);
            thread::spawn(update_firmware);
        }
    });

    ui.on_provision(|ssid, pass| {
        let ui = app().ui.unwrap();
        let st = settings();
        match detent::setup::provision(ssid.to_string(), pass.to_string(), &st.ip, &st.token)
            .and_then(|msg| send_setup(&ui, msg, SetupKind::Wifi, ssid.to_string())) {
            Ok(()) => true,
            Err(message) => {
                ui.set_provision_result(message.into());
                false
            }
        }
    });
    ui.on_weather_location(|lat, lon| {
        let ui = app().ui.unwrap();
        let coordinates = lat.trim().parse::<f64>().ok().zip(lon.trim().parse::<f64>().ok());
        let msg = match coordinates {
            Some((lat, lon)) if (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) => {
                let msg = Msg::WeatherLocation { lat: format!("{lat:.6}"), lon: format!("{lon:.6}") };
                match send_setup(&ui, msg, SetupKind::Weather, format!("{lat:.6}, {lon:.6}")) {
                    Ok(()) => return true,
                    Err(message) => message,
                }
            }
            _ => "Enter latitude and longitude in decimal degrees.",
        };
        ui.set_weather_result(msg.into());
        false
    });
}
