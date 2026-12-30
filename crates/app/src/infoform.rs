//! What is known about an archive as a whole, in a dialog from which all of it can be copied.

use std::collections::HashSet;

use dz_engine::lang::{many, tr};
use dz_engine::trf;
use dz_engine::util::{format_count, format_size};
use dz_engine::{ArchiveInfo, Item};
use windows::Win32::UI::Input::KeyboardAndMouse::*;

use crate::content::Ratio;
use crate::factsview::{beginning, copy};
use crate::gfx::{Align, Canvas, Color, Rect};
use crate::place::Bundle;
use crate::prompts::HEADING;
use crate::shelf;
use crate::theme::{icon, Theme, SMALL, SMALL_STRONG};
use crate::ui::{id, Look, Ui};

const WIDTH: f32 = 480.0;
/// The heading with the name below it, and the buttons.
const HEAD: f32 = 74.0;
const FOOT: f32 = 66.0;
const LINE: f32 = 18.0;
/// A path or a list of methods gets no higher than that.
const MOST_LINES: u32 = 8;
/// Of longer comments only the beginning is shown. They are copied as a whole.
const LONGEST: usize = 6000;
/// So long the button says that it has worked.
const SECONDS: f64 = 1.6;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Tone {
    Plain,
    Warning,
    Danger,
}

#[derive(Debug)]
struct Fact {
    label: &'static str,
    value: String,
    tone: Tone,
}

pub struct InfoForm {
    name: String,
    facts: Vec<Fact>,
    comment: String,
    /// Height of everything between the heading and the buttons.
    content: f32,
    is_new: bool,
    /// When somebody has copied it, and whether that worked.
    copied: Option<(f64, bool)>,
}

impl InfoForm {
    /// `path` is where the archive is, as somebody would say it.
    pub fn new(bundle: &Bundle, path: String) -> InfoForm {
        InfoForm { name: bundle.info.file_name(), facts: facts(bundle, path), comment: bundle.info.comment.trim().to_string(), content: 0.0, is_new: true, copied: None }
    }

    /// Everything as text.
    pub fn text(&self) -> String {
        let mut lines = vec![self.name.clone(), String::new()];
        lines.extend(self.facts.iter().map(|fact| format!("{}: {}", fact.label, fact.value)));
        if !self.comment.is_empty() {
            lines.extend([String::new(), format!("{}:", tr("설명", "Comment")), self.comment.clone()]);
        }
        lines.join("\n")
    }

    /// True when it is done with.
    pub fn frame(&mut self, ui: &mut Ui) -> bool {
        let key = id("archive-info");
        if std::mem::take(&mut self.is_new) {
            ui.scroll_to(key, 0.0);
        }
        let mut done = false;
        let (c, t) = (ui.c, ui.t);
        let width = WIDTH.min(ui.window().w - 24.0);
        let height = self.rows(c, Rect::new(0.0, 0.0, width - 48.0, 0.0), None);
        ui.dialog("archive-info", width, HEAD + height + FOOT, |ui, card| {
            let mut head = card.inset_xy(24.0, 20.0);
            c.text(head.cut_top(24.0, 2.0), tr("압축파일 정보", "Archive info"), HEADING, Align::Left, t.text);
            c.text(head.cut_top(18.0, 0.0), &self.name, SMALL, Align::Left, t.dim);

            let view = Rect::new(card.x + 1.0, card.y + HEAD, card.w - 2.0, (card.h - HEAD - FOOT).max(0.0));
            for (code, by) in [(VK_UP, -3.0 * LINE), (VK_DOWN, 3.0 * LINE), (VK_PRIOR, -view.h), (VK_NEXT, view.h)] {
                if ui.key(code) {
                    let to = (ui.scroll_offset(key) + by).clamp(0.0, (self.content - view.h).max(0.0));
                    ui.scroll_to(key, to);
                }
            }
            self.content = ui.scroll_area("archive-info", view, self.content, |ui, rows| self.rows(c, rows.inset_xy(23.0, 0.0), Some(ui)));

            let mut row = Rect::new(card.x + 24.0, card.bottom() - 54.0, card.w - 48.0, 38.0);
            let close = tr("닫기", "Close");
            let closed = ui.button("info-close", row.cut_right(ui.button_width(close, false).max(92.0), 8.0), None, close, Look::Primary);
            let [plain, good, bad] = [tr("복사", "Copy"), tr("복사됨", "Copied"), tr("복사하지 못함", "Could not copy")];
            let answer = self.copied.filter(|(then, _)| (0.0..SECONDS).contains(&(ui.s.time - then)));
            let (glyph, label) = match answer {
                None => (icon::COPY, plain),
                Some((_, true)) => (icon::CHECK, good),
                Some((_, false)) => (icon::WARNING, bad),
            };
            // It does not move while it says something else.
            let room = [plain, good, label].iter().map(|label| ui.button_width(label, true)).fold(0.0, f32::max);
            if ui.button("info-copy", row.cut_right(room, 0.0), Some(glyph), label, Look::Normal) || ui.key_with(VK_C, true, false) {
                self.copied = Some((ui.s.time, copy(&self.text())));
                ui.s.animating = true;
            }
            if let Some((then, _)) = answer {
                ui.wake_in((then + SECONDS - ui.s.time).max(0.0));
            }
            // Only now, because Enter belongs to the button that has the keyboard, and not while it is held down from opening this.
            done = closed || ui.key_once(VK_ESCAPE) || ui.key_once(VK_RETURN);
        });
        done
    }

    /// Draws everything from the top of `area`, or only finds out where it ends.
    fn rows(&self, c: &Canvas, area: Rect, paint: Option<&Ui>) -> f32 {
        let color = |wanted: fn(&Theme) -> Color| paint.map_or(Color::CLEAR, |ui| wanted(&ui.t));
        let labels = self.facts.iter().map(|fact| c.text_width(fact.label, SMALL)).fold(0.0, f32::max).ceil() + 1.0;
        let mut y = area.y + 4.0;
        for fact in &self.facts {
            let tone = match fact.tone {
                Tone::Plain => color(|t| t.text),
                Tone::Warning => color(|t| t.warn),
                Tone::Danger => color(|t| t.danger),
            };
            let value = Rect::new(area.x + labels + 18.0, y, area.w - labels - 18.0, LINE);
            let height = c.paragraph(value, &fact.value, SMALL, Align::Left, tone, LINE, MOST_LINES);
            c.paragraph(Rect { x: area.x, w: labels, ..value }, fact.label, SMALL, Align::Left, color(|t| t.dim), LINE, 1);
            y += height.max(LINE) + 7.0;
        }
        if !self.comment.is_empty() {
            y += 5.0;
            c.paragraph(Rect::new(area.x, y, area.w, LINE), tr("설명", "Comment"), SMALL_STRONG, Align::Left, color(|t| t.accent), LINE, 1);
            y += LINE + 6.0;
            let text = beginning(&self.comment, LONGEST);
            let height = c.paragraph_height(area.w - 20.0, &text, SMALL, LINE, 400);
            let frame = Rect::new(area.x, y, area.w, height + 16.0);
            if let Some(ui) = paint {
                c.fill(frame, ui.style.control, ui.t.field);
                c.border(frame, ui.style.control, ui.t.card_line, ui.style.edge(c));
            }
            c.paragraph(frame.inset_xy(10.0, 8.0), &text, SMALL, Align::Left, color(|t| t.text), LINE, 400);
            y = frame.bottom() + 7.0;
        }
        y
    }
}

fn facts(bundle: &Bundle, path: String) -> Vec<Fact> {
    let (info, tree) = (&*bundle.info, &bundle.tree);
    let mut facts = Vec::new();
    let mut add = |label: &'static str, value: String, tone: Tone| facts.push(Fact { label, value, tone });
    add(tr("경로", "Path"), path, Tone::Plain);
    // The most important thing about a broken archive is that it is broken.
    for problem in info.defects() {
        let is_whole = info.missing_volume.is_none() && !info.damaged;
        add(tr("주의", "Warning"), problem.reason, if is_whole { Tone::Warning } else { Tone::Danger });
    }
    if info.volumes_unsure {
        let text = tr("분할 파일들이 이름으로만 이어져 있어, 모두 한 압축파일의 것인지 확실하지 않음", "Only the names say that the volumes belong together, so one of them may be something else");
        add(tr("주의", "Warning"), text.into(), Tone::Warning);
    }
    add(tr("형식", "Format"), format_name(&info.format), Tone::Plain);
    if info.is_split() {
        let count = info.volumes.len();
        add(tr("분할", "Volumes"), trf!("{count}개 · 합계 {}", "{count} · {} in total", format_size(info.packed_size)), Tone::Plain);
    }
    let files = tree.get(0).files as u64;
    let folders = tree.nodes.iter().skip(1).filter(|node| node.is_dir()).count() as u64;
    let contents = trf!("파일 {}개 · 폴더 {}개", format_count(files), format_count(folders); "{} · {}", many(files, "file"), many(folders, "folder"));
    add(tr("내용", "Contents"), contents, Tone::Plain);

    let size = info.unpacked_size();
    let is_known = info.items.iter().all(|item| item.is_dir || item.size.is_some());
    let original = match (is_known, size) {
        (true, _) => exact_size(size),
        (false, 0) => tr("알 수 없음", "Unknown").into(),
        (false, _) => trf!("{} 이상", "At least {}", format_size(size)),
    };
    add(tr("원본 크기", "Original size"), original, Tone::Plain);
    add(tr("압축파일 크기", "Archive size"), exact_size(info.packed_size), Tone::Plain);
    // A part of the archive says nothing about how well all of it is compressed.
    let is_whole = is_known && info.missing_volume.is_none() && !info.damaged;
    if let Some(ratio) = Ratio::of(info.packed_size, size).filter(|_| is_whole) {
        add(tr("압축률", "Ratio"), trf!("원본의 {}%", "{}% of the original", ratio.percent()), Tone::Plain);
    }
    let methods = methods(&info.items);
    if !methods.is_empty() {
        add(tr("압축 방식", "Method"), methods.join(", "), Tone::Plain);
    }
    add(tr("솔리드", "Solid"), solid(info), Tone::Plain);
    add(tr("암호", "Encryption"), encryption(info), Tone::Plain);
    if let Some(code_page) = bundle.code_page.or(info.code_page) {
        let name = shelf::encoding(code_page).map_or_else(|| trf!("코드페이지 {code_page}", "Code page {code_page}"), str::to_string);
        let name = if bundle.code_page.is_some() { trf!("{name} (직접 고름)", "{name} (chosen by you)") } else { name };
        add(tr("이름 인코딩", "Name encoding"), name, Tone::Plain);
    }
    facts
}

/// Other than in the list, there is room to tell the two kinds of RAR apart.
fn format_name(format: &str) -> String {
    if format == "Rar5" { "RAR5".into() } else { shelf::format_label(format) }
}

/// "14.2 MB (14,912,345바이트)"
fn exact_size(bytes: u64) -> String {
    let short = format_size(bytes);
    if bytes < 1024 { short } else { trf!("{short} ({}바이트)", format_count(bytes); "{short} ({})", many(bytes, "byte")) }
}

/// Every method there is, in the order in which they come. A file may have gone through several of them.
fn methods(items: &[Item]) -> Vec<String> {
    // Many thousands of files may share a few of them.
    let mut seen = HashSet::new();
    let mut names: Vec<String> = Vec::new();
    for method in items.iter().filter(|item| !item.is_dir).map(|item| &*item.method).filter(|method| seen.insert(*method)) {
        for name in method.split_whitespace().map(plain_method) {
            if !names.iter().any(|known| known == name) {
                names.push(name.to_string());
            }
        }
    }
    names
}

/// "LZMA2:24" says how large the dictionary is, which may differ from block to block. The names of RAR, like "v5:m3:128M", mean nothing
/// without that.
fn plain_method(method: &str) -> &str {
    let name = method.split(':').next().unwrap_or(method);
    let is_number = |rest: &str| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    if name.strip_prefix(['v', 'm']).is_some_and(is_number) { method } else { name }
}

fn solid(info: &ArchiveInfo) -> String {
    if !info.solid {
        return tr("아니요", "No").into();
    }
    let blocks: HashSet<u32> = info.items.iter().filter(|item| !item.is_dir).filter_map(|item| item.block).collect();
    // RAR does not say how many there are.
    if blocks.is_empty() { tr("예", "Yes").into() } else { trf!("예 · 블록 {}개", format_count(blocks.len() as u64); "Yes · {}", many(blocks.len() as u64, "block")) }
}

fn encryption(info: &ArchiveInfo) -> String {
    if info.headers_encrypted {
        return tr("파일 이름과 내용 모두 암호화", "File names and contents encrypted").into();
    }
    if !info.encrypted {
        return tr("없음", "None").into();
    }
    let files = || info.items.iter().filter(|item| !item.is_dir);
    let (all, locked) = (files().count(), files().filter(|item| item.encrypted).count());
    if locked == 0 || locked == all {
        return tr("파일 암호화", "Files encrypted").into();
    }
    trf!("파일 {}개 중 {}개 암호화", format_count(all as u64), format_count(locked as u64); "{} of {} encrypted", format_count(locked as u64), many(all as u64, "file"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::Arc;

    use dz_engine::create::{CreateOptions, Kind, Level};
    use dz_engine::{Archive, OpenOptions};

    use crate::gfx;
    use crate::store::Store;
    use crate::stream::tests::{film, Folder};
    use crate::theme::DARK;
    use crate::tree::Tree;
    use crate::ui::{Key, State};

    fn bundle(path: &Path, password: Option<&str>) -> Bundle {
        let info = Archive::open(path, &OpenOptions { password: password.map(str::to_string), ..Default::default() }).unwrap().info.clone();
        let (tree, store) = (Arc::new(Tree::build(&info)), Arc::new(Store::files(Vec::new())));
        Bundle { info, tree, store, password: password.map(str::to_string), code_page: None, way: Vec::new(), inside: None, book: None }
    }

    fn form(bundle: &Bundle) -> InfoForm {
        InfoForm::new(bundle, bundle.info.path.display().to_string())
    }

    fn value<'a>(form: &'a InfoForm, label: &str) -> Option<&'a str> {
        form.facts.iter().find(|fact| fact.label == label).map(|fact| fact.value.as_str())
    }

    fn sample(dir: &Folder, name: &str, kind: Kind, change: impl FnOnce(&mut CreateOptions)) -> Bundle {
        dir.write("자료/글.txt", "가".repeat(4000));
        dir.write("자료/속/둘.txt", "나".repeat(4000));
        bundle(&dir.pack(&[dir.0.join("자료")], name, kind, change), None)
    }

    #[test]
    fn it_tells_what_kind_of_archive_it_is() {
        let dir = Folder::new("info-kinds");
        let zip = form(&sample(&dir, "a.zip", Kind::Zip, |_| {}));
        assert_eq!((value(&zip, "형식"), value(&zip, "내용")), (Some("ZIP"), Some("파일 2개 · 폴더 2개")));
        assert_eq!((value(&zip, "압축 방식"), value(&zip, "솔리드"), value(&zip, "암호")), (Some("Deflate"), Some("아니요"), Some("없음")));
        assert_eq!(value(&zip, "원본 크기"), Some("23.4 KB (24,000바이트)"));
        assert!(value(&zip, "압축률").unwrap().starts_with("원본의 "));
        assert!(value(&zip, "분할").is_none() && value(&zip, "주의").is_none() && zip.comment.is_empty());

        let seven = form(&sample(&dir, "b.7z", Kind::SevenZip, |options| options.solid = Some(u64::MAX)));
        assert_eq!((value(&seven, "형식"), value(&seven, "솔리드")), (Some("7Z"), Some("예 · 블록 1개")));
        assert!(value(&seven, "압축 방식").unwrap().contains("LZMA2") && !value(&seven, "압축 방식").unwrap().contains(':'));
    }

    #[test]
    fn volumes_and_passwords_are_mentioned() {
        let dir = Folder::new("info-volumes");
        let big = dir.write("큰 것.bin", film(300_000));
        let split = bundle(&dir.pack(&[big], "c.zip", Kind::Zip, |o| (o.level, o.volume_size) = (Level::Store, Some(100_000))), None);
        let count = split.info.volumes.len();
        assert!(count > 1);
        assert_eq!(value(&form(&split), "분할"), Some(format!("{count}개 · 합계 {}", format_size(split.info.packed_size)).as_str()));

        let locked = sample(&dir, "d.zip", Kind::Zip, |o| o.password = Some("secret".into()));
        assert_eq!(value(&form(&locked), "암호"), Some("파일 암호화"));
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../engine/tests/data");
        let partly = form(&bundle(&data.join("rar4-partly-encrypted.rar"), None));
        assert!(value(&partly, "암호").unwrap().contains("개 중"), "{:?}", value(&partly, "암호"));
        assert_eq!([value(&partly, "형식"), Some(format_name("Rar5").as_str())], [Some("RAR"), Some("RAR5")]);
        assert_eq!(value(&form(&bundle(&data.join("rar5-links.rar"), None)), "형식"), Some("RAR5"));
    }

    #[test]
    fn what_is_missing_comes_before_everything_else() {
        let dir = Folder::new("info-missing");
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../engine/tests/data");
        for part in ["volumes.part01.rar", "volumes.part02.rar"] {
            std::fs::copy(data.join(part), dir.0.join(part)).unwrap();
        }
        let form = form(&bundle(&dir.0.join("volumes.part01.rar"), None));
        assert_eq!((form.facts[1].label, form.facts[1].tone), ("주의", Tone::Danger));
        assert!(form.facts[1].value.contains("volumes.part03.rar"), "{:?}", form.facts[1]);
        // Half of an archive would look twice as small as it is.
        assert!(value(&form, "압축률").is_none());
    }

    #[test]
    fn methods_are_named_once_and_without_their_numbers() {
        let names = ["LZMA2:24", "LZMA2:12", "BCJ LZMA2:24", "PPMD:o8:mem24", "Deflate", "AES-256 Deflate", "", "v5:m3:128M", "m3:20"].map(plain_of);
        fn plain_of(method: &str) -> String {
            method.split_whitespace().map(plain_method).collect::<Vec<_>>().join(" ")
        }
        assert_eq!(names, ["LZMA2", "LZMA2", "BCJ LZMA2", "PPMD", "Deflate", "AES-256 Deflate", "", "v5:m3:128M", "m3:20"]);
    }

    #[test]
    fn all_of_it_can_be_copied() {
        let dir = Folder::new("info-copy");
        let mut form = form(&sample(&dir, "a.zip", Kind::Zip, |_| {}));
        let text = form.text();
        assert!(text.starts_with("a.zip\n\n경로: ") && text.contains("\n형식: ZIP\n") && !text.contains("설명"), "{text}");
        form.comment = "긴 설명\n".repeat(3000);
        // Only what is shown is shortened.
        assert!(form.text().ends_with(&format!("\n\n설명:\n{}", form.comment)));
    }

    /// Whatever opened it may still be held down, and a small window has to do for all of it.
    #[test]
    fn it_closes_with_enter_and_escape() {
        let dir = Folder::new("info-keys");
        let mut form = form(&sample(&dir, "a.zip", Kind::Zip, |_| {}));
        form.comment = "설명\n".repeat(200);
        let c = Canvas::offscreen(420.0, 320.0, 1.0).unwrap();
        let mut state = State::default();
        let mut press = |form: &mut InfoForm, key: Option<(VIRTUAL_KEY, bool, bool)>| {
            state.input.keys = key.map(|(code, alt, again)| Key { code: code.0, ctrl: false, shift: false, alt, again }).into_iter().collect();
            let mut ui = Ui::begin(&c, DARK, &mut state);
            let result = (form.frame(&mut ui), ui.scroll_offset(id("archive-info")));
            ui.end();
            result
        };
        assert_eq!(press(&mut form, None), (false, 0.0));
        assert!(!press(&mut form, Some((VK_RETURN, true, true))).0 && !press(&mut form, Some((VK_RETURN, false, true))).0);
        assert!(press(&mut form, Some((VK_DOWN, false, false))).1 > 0.0);
        assert!(press(&mut form, Some((VK_RETURN, false, false))).0 && press(&mut form, Some((VK_ESCAPE, false, false))).0);
        assert!(form.copied.is_none());
        drop(c);
        gfx::shutdown();
    }
}
