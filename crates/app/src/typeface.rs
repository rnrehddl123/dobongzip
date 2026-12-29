//! The font that everything is written in. It is no part of the program, which would be almost twice as large with it.
//!
//! Many people have Pretendard already. The others are asked once whether it is to be brought here, see
//! [`crate::update::Parts`], and until then everything is written in what Windows has. In the full package it lies next to
//! the program and only has to be unpacked once.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use dz_engine::lang::Text;
use dz_engine::streams::lock;
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Graphics::DirectWrite::*;

use crate::config::KEY;
use crate::gfx::{with_fonts, EmbeddedFont};
use crate::portable;
use crate::registry;
use crate::update;

/// What everything was designed with, as one file for all weights or as one file for each.
const BEST: [PCWSTR; 2] = [w!("Pretendard Variable"), w!("Pretendard")];

/// What comes closest. Every Windows has the last one.
const OTHERS: [(PCWSTR, Text); 2] = [(w!("Noto Sans KR"), Text::same("Noto Sans KR")), (w!("Malgun Gothic"), Text("맑은 고딕", "Malgun Gothic"))];

/// Much more than the font will ever need.
pub const LARGEST: usize = 32 << 20;

#[derive(Clone)]
pub struct Typeface {
    pub family: HSTRING,
    /// Where the family is found.
    pub collection: IDWriteFontCollection,
    /// For people.
    pub name: Text,
    /// There is nothing better to bring here.
    pub is_best: bool,
    /// Keeps the contents of a font that is not one of Windows.
    _own: Option<Arc<EmbeddedFont>>,
}

/// All threads write with the same one. It stays until the program ends or something better has come.
static NOW: Mutex<Option<Typeface>> = Mutex::new(None);

/// Where the font lies after this program has brought it here.
pub fn own_place() -> PathBuf {
    portable::data().join("fonts").join("PretendardVariable.ttf")
}

fn own_font() -> Option<EmbeddedFont> {
    let data = if update::try_install_bundled_font() {
        Arc::new(std::fs::read(own_place()).ok()?)
    } else {
        // It cannot be kept if the folder of a portable copy is write-protected, and has to be unpacked every time then.
        update::unpack_bundled_font().filter(|_| portable::is_on())?
    };
    EmbeddedFont::read(&data, LARGEST).ok()
}

/// Takes the first one that is there. What is installed comes first, because it may be newer.
fn choose(system: &IDWriteFontCollection, is_there: impl Fn(PCWSTR) -> bool, own: impl FnOnce() -> Option<EmbeddedFont>) -> Typeface {
    let installed = |family: PCWSTR, name, is_best| Typeface {
        family: unsafe { family.to_hstring() },
        collection: system.clone(),
        name,
        is_best,
        _own: None,
    };
    if let Some(family) = BEST.into_iter().find(|family| is_there(*family)) {
        return installed(family, Text::same("Pretendard"), true);
    }
    if let Some(own) = own() {
        let (family, collection) = (own.family.clone(), own.collection.clone());
        return Typeface { family, collection, name: Text::same("Pretendard"), is_best: true, _own: Some(Arc::new(own)) };
    }
    // If not even the last one is there, DirectWrite finds something for every letter.
    let (family, name) = OTHERS.into_iter().find(|(family, _)| is_there(*family)).unwrap_or(OTHERS[OTHERS.len() - 1]);
    installed(family, name, false)
}

/// Whether a family is there with the weights for ordinary text and for headings. Somebody may have installed a single one, and then
/// everything would be as thin or as bold as that. DirectWrite makes letters bold by itself then, which does not count.
fn is_whole(collection: &IDWriteFontCollection, family: PCWSTR) -> bool {
    let (mut index, mut found) = (0, Default::default());
    if unsafe { collection.FindFamilyName(family, &mut index, &mut found) }.is_err() || !found.as_bool() {
        return false;
    }
    let has = |weight| unsafe {
        let font = collection.GetFontFamily(index)?.GetFirstMatchingFont(weight, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL)?;
        windows::core::Result::Ok(font.GetWeight() == weight && font.GetSimulations() == DWRITE_FONT_SIMULATIONS_NONE)
    };
    [DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_BOLD].into_iter().all(|weight| has(weight).unwrap_or(false))
}

/// The one to write with. `system` are the fonts of Windows.
pub fn current(system: &IDWriteFontCollection) -> Typeface {
    lock(&NOW).get_or_insert_with(|| {
        // For looking at what others see: names of families with commas between them, and "own" for the one that was brought here.
        #[cfg(debug_assertions)]
        if let Ok(only) = std::env::var("DOBONGZIP_FACE") {
            let has = |name: &str| only.split(',').any(|n| n == name);
            let is_there = |family: PCWSTR| unsafe { family.to_string() }.is_ok_and(|f| has(&f)) && is_whole(system, family);
            return choose(system, is_there, || own_font().filter(|_| has("own")));
        }
        choose(system, |family| is_whole(system, family), own_font)
    })
    .clone()
}

/// Looks for the best one again the next time that somebody writes.
pub fn forget() {
    *lock(&NOW) = None;
}

/// What it is called, and whether there is nothing better.
pub fn about() -> (&'static str, bool) {
    with_fonts(|fonts| Ok((fonts.face.name.get(), fonts.face.is_best))).unwrap_or((OTHERS[OTHERS.len() - 1].1.get(), true))
}

pub const OFFERED: &str = "FontOffered";

/// Whether to offer the better font now. That happens once, and never while nothing can be written down.
pub fn is_to_be_offered() -> bool {
    if registry::FROZEN.load(Ordering::Relaxed) || about().1 || registry::read_u32(KEY, OFFERED).is_some() {
        return false;
    }
    registry::write_u32(KEY, OFFERED, 1);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gfx::{has_family, shutdown, tests::consolas};

    #[test]
    fn the_best_one_that_is_there_is_taken() {
        with_fonts(|fonts| {
            let choose = |there: &[&str], own: bool| {
                let is_there = |family: PCWSTR| there.contains(&unsafe { family.to_string() }.unwrap().as_str());
                // Any other font does for this.
                let face = choose(&fonts.system, is_there, || own.then(|| EmbeddedFont::read(&consolas(), LARGEST).unwrap()));
                (face.family.to_string_lossy(), face.name.get(), face.is_best)
            };
            let all = ["Malgun Gothic", "Noto Sans KR", "Pretendard", "Pretendard Variable"];
            assert_eq!(choose(&all, true), ("Pretendard Variable".into(), "Pretendard", true));
            assert_eq!(choose(&all[..3], true), ("Pretendard".into(), "Pretendard", true));
            assert_eq!(choose(&all[..2], true), ("Consolas".into(), "Pretendard", true));
            assert_eq!(choose(&all[..2], false), ("Noto Sans KR".into(), "Noto Sans KR", false));
            assert_eq!(choose(&all[..1], false), ("Malgun Gothic".into(), "맑은 고딕", false));
            assert_eq!(choose(&[], false), ("Malgun Gothic".into(), "맑은 고딕", false));
            Ok(())
        })
        .unwrap();
        shutdown();
    }

    #[test]
    fn a_family_needs_more_than_one_weight() {
        with_fonts(|fonts| {
            // Both are part of every Windows, and there is only one kind of the second one.
            assert!(is_whole(&fonts.system, w!("Malgun Gothic")));
            assert!(has_family(&fonts.system, w!("Impact")) && !is_whole(&fonts.system, w!("Impact")));
            assert!(!is_whole(&fonts.system, w!("There is no such font")));
            Ok(())
        })
        .unwrap();
        shutdown();
    }
}
