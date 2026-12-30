//! Picture formats that Windows only knows with an extension from its store.

use windows::Win32::Graphics::Imaging::{GUID_ContainerFormatHeif, GUID_ContainerFormatWebp};

use crate::gfx::wic;

/// Something to install before a picture can be shown.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Missing {
    /// As it is called in the store.
    pub title: &'static str,
    number: &'static str,
    /// Whether it really is missing. Otherwise the picture may as well be damaged.
    pub is_certain: bool,
}

impl Missing {
    const fn new(title: &'static str, number: &'static str, is_certain: bool) -> Missing {
        Missing { title, number, is_certain }
    }

    /// Its page in the store.
    pub fn address(&self) -> String {
        format!("ms-windows-store://pdp/?ProductId={}", self.number)
    }
}

const HEIF: Missing = Missing::new("HEIF Image Extension", "9PMMSR1CGPWG", true);
const HEVC: Missing = Missing::new("HEVC Video Extensions", "9NMZLZ57R3T7", false);
const AV1: Missing = Missing::new("AV1 Video Extension", "9MVZQVXJBQ9V", false);
const WEBP: Missing = Missing::new("WebP Image Extension", "9PG2DK419DRG", true);
const JPEG_XL: Missing = Missing::new("JPEG XL Image Extension", "9MZPRTH5C0TB", false);

/// What Windows may lack for a picture with this name that could not be read.
pub fn missing(name: &str) -> Option<Missing> {
    let knows = |format| unsafe { wic().and_then(|w| w.CreateDecoder(format, std::ptr::null())).is_ok() };
    choose(name, || knows(&GUID_ContainerFormatHeif), || knows(&GUID_ContainerFormatWebp))
}

fn choose(name: &str, knows_heif: impl Fn() -> bool, knows_webp: impl Fn() -> bool) -> Option<Missing> {
    match name.rsplit_once('.')?.1.to_lowercase().as_str() {
        // The container is one thing, the video format inside of it another.
        "heic" | "heif" | "hif" => Some(if knows_heif() { HEVC } else { HEIF }),
        "avif" => Some(if knows_heif() { AV1 } else { HEIF }),
        "webp" if !knows_webp() => Some(WEBP),
        "jxl" => Some(JPEG_XL),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_right_extension_is_suggested() {
        let (yes, no) = (|| true, || false);
        assert_eq!(choose("사진/IMG_1.HEIC", no, no), Some(HEIF));
        assert_eq!(choose("IMG_1.heic", yes, no), Some(HEVC));
        assert_eq!(choose("DSC_1.HIF", yes, no), Some(HEVC));
        assert_eq!(choose("a.avif", no, yes), Some(HEIF));
        assert_eq!(choose("a.avif", yes, yes), Some(AV1));
        assert_eq!(choose("a.webp", yes, no), Some(WEBP));
        // Broken files of known formats need nothing.
        assert_eq!(choose("a.webp", yes, yes), None);
        assert_eq!(choose("a.jpg", no, no), None);
        assert_eq!(choose("이름만", no, no), None);
        assert!(HEIF.address().ends_with("9PMMSR1CGPWG"));
    }
}
