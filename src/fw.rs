//! Knob firmware images: the checks Detent runs before sending one over USB (FW_BEGIN / FW_DATA / FW_END).

pub const SLOT_SIZE: usize = 4 * 1024 * 1024;
const ESP32S31_CHIP_ID: u16 = 0x0020;
const APP_DESC_START: usize = 32;
const APP_DESC_END: usize = APP_DESC_START + 256;
const ELF_SHA256_START: usize = APP_DESC_START + 144;

/// CRC-32 (IEEE, the zlib / esp_rom_crc32_le one)
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// What an ESP-IDF app image says about itself
#[derive(Debug, PartialEq)]
pub struct AppInfo {
    pub version: String,
    pub project: String,
    pub elf_sha256: [u8; 32],
}

fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// Checks that `image` is an ESP-IDF app image and reads its version and ELF SHA-256.
/// Layout: 24-byte image header (magic 0xE9), 8-byte segment header, then esp_app_desc_t
/// (magic 0xABCD5432, version at +16, project name at +48, ELF SHA-256 at +144).
pub fn app_info(image: &[u8]) -> Result<AppInfo, String> {
    if image.len() > SLOT_SIZE {
        return Err("the firmware exceeds the knob's 4 MiB slot".into());
    }
    if image.len() < APP_DESC_END || image[0] != 0xE9 || image[1] == 0 {
        return Err("not a knob firmware file (pick the app .bin from the build folder)".into());
    }
    if u16::from_le_bytes(image[12..14].try_into().unwrap()) != ESP32S31_CHIP_ID {
        return Err("the firmware must target the ESP32-S31".into());
    }
    let segment_size = u32::from_le_bytes(image[28..32].try_into().unwrap()) as usize;
    let magic = u32::from_le_bytes(image[32..36].try_into().unwrap());
    if magic != 0xABCD_5432 || segment_size < 256 || segment_size > image.len() - 32 {
        return Err("this .bin has no app description: pick the app .bin, not the merged or bootloader one".into());
    }
    let project = cstr(&image[80..112]);
    if project != "knob_v0" {
        return Err(format!("expected knob_v0 firmware, found project {project:?}"));
    }
    let version = cstr(&image[48..80]);
    if version.trim().is_empty() {
        return Err("the firmware has no version to confirm after reboot".into());
    }
    let elf_sha256 = image[ELF_SHA256_START..ELF_SHA256_START + 32].try_into().unwrap();
    Ok(AppInfo { version, project, elf_sha256 })
}

#[cfg(test)]
pub(crate) fn fake_image(version: &str, project: &str, len: usize) -> Vec<u8> {
    let mut img = vec![0u8; len.max(APP_DESC_END)];
    img[0] = 0xE9;
    img[1] = 1;
    img[12..14].copy_from_slice(&ESP32S31_CHIP_ID.to_le_bytes());
    img[28..32].copy_from_slice(&256u32.to_le_bytes());
    img[32..36].copy_from_slice(&0xABCD_5432u32.to_le_bytes());
    img[48..48 + version.len()].copy_from_slice(version.as_bytes());
    img[80..80 + project.len()].copy_from_slice(project.as_bytes());
    for (i, b) in img.iter_mut().enumerate().skip(112) {
        *b = (i * 31 % 251) as u8;
    }
    img
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_known_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn app_info_reads_descriptor_and_rejects_other_files() {
        let mut img = fake_image("0.4.1", "knob_v0", 4000);
        let elf_sha256 = std::array::from_fn(|i| i as u8);
        img[176..208].copy_from_slice(&elf_sha256);
        assert_eq!(app_info(&img).unwrap(), AppInfo { version: "0.4.1".into(), project: "knob_v0".into(), elf_sha256 });
        assert!(app_info(b"PK\x03\x04 a zip").is_err());
        let mut no_desc = img.clone();
        no_desc[32] = 0;
        assert!(app_info(&no_desc).unwrap_err().contains("merged"));
        assert!(app_info(&img[..112]).is_err());
        let mut wrong_chip = img;
        wrong_chip[12] = 0x09;
        assert!(app_info(&wrong_chip).unwrap_err().contains("ESP32-S31"));
        assert!(app_info(&fake_image("0.4.1", "other", 4000)).unwrap_err().contains("knob_v0"));
        assert!(app_info(&fake_image("", "knob_v0", 4000)).is_err());
        let mut full = fake_image("0.4.1", "knob_v0", SLOT_SIZE);
        assert!(app_info(&full).is_ok());
        full.push(0);
        assert!(app_info(&full).unwrap_err().contains("4 MiB"));
    }
}
