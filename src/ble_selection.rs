#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairedDevice {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preference<'a> {
    Disabled,
    Automatic,
    Exact(&'a str),
}

pub fn preference<'a>(
    saved: Option<&'a str>, env_id: Option<&'a str>, env_enabled: bool, wired_override: bool,
) -> Preference<'a> {
    let saved = saved.filter(|id| !id.is_empty());
    if wired_override || (saved.is_none() && !env_enabled) {
        return Preference::Disabled;
    }
    env_id.filter(|id| !id.is_empty()).or(saved).map_or(Preference::Automatic, Preference::Exact)
}

pub fn select_device<'a>(devices: &'a [PairedDevice], id: Option<&str>) -> Result<&'a PairedDevice, &'static str> {
    if let Some(id) = id {
        return devices.iter().find(|device| device.id == id)
            .ok_or("Selected device is no longer paired in Windows.");
    }
    let mut knobs = devices.iter().filter(|device| device.name.eq_ignore_ascii_case("Knob"));
    let first = knobs.next().ok_or("No paired Bluetooth knob found.")?;
    if knobs.next().is_some() {
        return Err("Several knobs are paired. Choose one in Settings.");
    }
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembered_selection_preserves_exact_id_and_testing_overrides() {
        assert_eq!(preference(None, None, false, false), Preference::Disabled);
        assert_eq!(preference(None, None, true, false), Preference::Automatic);
        assert_eq!(preference(Some("Id A"), None, false, false), Preference::Exact("Id A"));
        assert_eq!(preference(Some("Id A"), Some("Id B"), true, false), Preference::Exact("Id B"));
        assert_eq!(preference(Some("Id A"), Some("Id B"), true, true), Preference::Disabled);
        assert_eq!(preference(Some("Id A"), Some(""), true, false), Preference::Exact("Id A"));
    }

    #[test]
    fn paired_selection_rejects_a_missing_exact_id_and_ambiguous_automatic_matches() {
        let devices = [
            PairedDevice { id: "Id A".into(), name: "Knob".into() },
            PairedDevice { id: "Id B".into(), name: "knob".into() },
        ];
        assert_eq!(select_device(&devices, Some("Id B")), Ok(&devices[1]));
        assert!(select_device(&devices, Some("id b")).is_err());
        assert!(select_device(&devices, Some("Id C")).is_err());
        assert!(select_device(&devices, None).is_err());
        assert_eq!(select_device(&devices[..1], None), Ok(&devices[0]));

        let settings: crate::settings::Settings = serde_json::from_str(r#"{"bleDeviceId":"Id B"}"#).unwrap();
        assert_eq!(settings.ble_device_id.as_deref(), Some("Id B"));
        let previous: crate::settings::Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(previous.ble_device_id, None);
    }
}
