//! User settings, kept in the registry below HKEY_CURRENT_USER, or in a file next to the program if that is portable.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use dz_engine::create::{Kind, Level, Method};
use dz_engine::extract::Marks;
use dz_engine::lang;
use dz_engine::util;
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB};

use crate::portable::{self, Ini};
use crate::registry::{self, Found};
use crate::style::UiStyle;
use crate::window::ThemeChoice;

/// Development builds have settings of their own, so that trying them out does not disturb the installed program.
pub const KEY: &str = if cfg!(all(debug_assertions, not(test))) { r"Software\DobongZip-Trial" } else { r"Software\DobongZip" };

// ---- how settings are stored ----

#[derive(Clone, Debug, PartialEq)]
enum Value {
    Number(u32),
    Text(String),
}

trait Setting: Sized {
    const IS_TEXT: bool = false;

    fn store(&self) -> Value;

    /// `None` for something that a later version may have written, but that means nothing here.
    fn restore(value: Value) -> Option<Self>;
}

impl Setting for u32 {
    fn store(&self) -> Value {
        Value::Number(*self)
    }

    fn restore(value: Value) -> Option<u32> {
        if let Value::Number(number) = value { Some(number) } else { None }
    }
}

impl Setting for bool {
    fn store(&self) -> Value {
        Value::Number(*self as u32)
    }

    fn restore(value: Value) -> Option<bool> {
        u32::restore(value).map(|n| n == 1)
    }
}

impl Setting for String {
    const IS_TEXT: bool = true;

    fn store(&self) -> Value {
        Value::Text(self.clone())
    }

    fn restore(value: Value) -> Option<String> {
        if let Value::Text(text) = value { Some(text) } else { None }
    }
}

impl Setting for Option<PathBuf> {
    const IS_TEXT: bool = true;

    fn store(&self) -> Value {
        Value::Text(self.as_ref().map_or(String::new(), |p| portable::to_text(p)))
    }

    fn restore(value: Value) -> Option<Option<PathBuf>> {
        String::restore(value).map(|text| (!text.is_empty()).then(|| portable::to_path(&text)))
    }
}

/// How wide the columns of the classic design are, by the numbers of [`crate::content::Column`]. 0 stands for the usual width, so whoever
/// has never changed one gets what a later version thinks of it. For the name, which 1.10 has always left at 0, that is the rest of the window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ColumnWidths(pub [u16; 7]);

impl Setting for ColumnWidths {
    const IS_TEXT: bool = true;

    fn store(&self) -> Value {
        Value::Text(self.0.map(|width| width.to_string()).join(","))
    }

    /// What makes no sense there is as wide as usual, and all the others stay as they are.
    fn restore(value: Value) -> Option<ColumnWidths> {
        let text = String::restore(value)?;
        let mut parts = text.split(',');
        Some(ColumnWidths(std::array::from_fn(|_| parts.next().and_then(|part| part.trim().parse().ok()).unwrap_or(0))))
    }
}

/// Alternatives are stored as their place in this list, so new ones have to go to the end of it.
macro_rules! numbered {
    ($($name:ident { $($variant:ident),+ })+) => {$(
        impl $name {
            fn from_number(number: u32) -> Option<$name> {
                [$($name::$variant),+].get(number as usize).copied()
            }
        }

        impl Setting for $name {
            fn store(&self) -> Value {
                Value::Number([$($name::$variant),+].iter().position(|v| v == self).unwrap_or(0) as u32)
            }

            fn restore(value: Value) -> Option<$name> {
                u32::restore(value).and_then($name::from_number)
            }
        }
    )+};
}

macro_rules! alternatives {
    ($($(#[$note:meta])* $name:ident { $($(#[$about:meta])* $variant:ident),+ $(,)? })+) => {
        $($(#[$note])* #[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum $name { $($(#[$about])* $variant),+ })+
        numbered! { $($name { $($variant),+ })+ }
    };
}

/// The engine and the window have alternatives of their own.
macro_rules! numbered_elsewhere {
    ($($name:ident { $($variant:ident),+ })+) => {$(
        impl Setting for $name {
            fn store(&self) -> Value {
                Value::Number([$($name::$variant),+].iter().position(|v| v == self).unwrap_or(0) as u32)
            }

            fn restore(value: Value) -> Option<$name> {
                u32::restore(value).and_then(|n| [$($name::$variant),+].get(n as usize).copied())
            }
        }
    )+};
}

numbered_elsewhere! {
    ThemeChoice { System, Light, Dark }
    Kind { Zip, SevenZip }
    Level { Auto, Store, Fast, Normal, High, Best }
    Method { Deflate, Deflate64, Bzip2, Lzma, Lzma2, Ppmd }
    Marks { Risky, All, None }
}

alternatives! {
    /// Shapes and motion of all windows. The colors are another setting.
    Design {
        /// Round, with shadows, and everything glides to its place.
        Default,
        /// Flat, with more in less space, and nothing moves by itself.
        Classic,
    }

    /// What everything is written in.
    Language {
        /// That of Windows.
        System,
        Korean,
        English,
    }

    /// What the progress window does after everything went well.
    After { Close, OpenFolder, Stay }

    ViewMode {
        /// Thumbnails for folders that mostly hold pictures.
        Auto,
        List,
        Gallery,
    }

    PageMode {
        Single,
        /// Like a book: two pages next to each other when there is room for them.
        Comic,
        /// One below the other without a gap.
        Strip,
    }

    /// How the window looks when it is opened for pictures.
    WindowSize { AsBefore, Maximized, FullScreen }

    PhotoSize {
        /// All of it can be seen.
        Window,
        Width,
        /// One pixel of the picture for one of the screen.
        Actual,
    }

    /// What happens to pictures that are smaller than the window.
    SmallPhotos {
        Actual,
        /// As much larger as everything else on this screen.
        Usual,
        Fill,
    }

    Order { Name, Newest, Oldest }

    /// What comes after the last picture.
    AtEnd { Stop, Again, NextFolder }

    Wheel { Pages, Zoom }

    DoubleClick { Zoom, FullScreen, Close, Nothing }

    MiddleClick { Nothing, FullScreen, Actual, Close }

    /// What the mouse does to films and music. Pictures have their own.
    VideoClick { Nothing, PlayPause }

    VideoDoubleClick { FullScreen, PlayPause, Close, Nothing }

    VideoMiddleClick { Nothing, FullScreen, PlayPause, Mute, Close }

    VideoWheel {
        Volume,
        /// As far as the arrow keys go.
        Seek,
    }

    /// How much Tab shows about a picture or a film.
    TabKey {
        /// A few lines, and everything if it is pressed once more.
        Both,
        Full,
        Brief,
    }

    /// When the tools of the viewer come out.
    Controls {
        /// While the mouse is moving.
        Moving,
        /// When the mouse gets close to them.
        Near,
        Always,
    }

    /// The number of the page while the tools are hidden.
    Counter { Briefly, Always, Never }

    Background { Black, Gray, White }

    /// How enlarged pixels look.
    Enlarged {
        /// Smooth at first, and like squares when there is not much else to see any more.
        Auto,
        Smooth,
        Squares,
    }

    Amount { Small, Usual, Large }

    /// How much sharper the lines of faded scans are made.
    Sharpness { None, Small, Usual, Large }

    Speed { Slow, Usual, Fast }

    NextVolume { Ask, AtOnce, Never }

    /// The letters of books.
    BookFont {
        /// Those of the program itself.
        Plain,
        Serif,
        /// Those that come with the book.
        Book,
    }

    /// What books are printed on.
    Paper {
        /// Light or dark like the rest of the program.
        Auto,
        White,
        Cream,
        Dark,
    }

    BookPages {
        /// Two next to each other if there is room for them.
        Auto,
        One,
        Two,
    }

    /// Whether an archive gets a folder of its own.
    NewFolder {
        /// Unless everything in it is in one already.
        Smart,
        Always,
        Never,
    }

    SameNames { Ask, KeepBoth, Overwrite, OverwriteOlder, Skip }

    /// How much is compressed as one piece in 7z files.
    Solid { Auto, Files, Small, Medium, Large, Everything }
}

impl Design {
    pub fn style(self) -> &'static UiStyle {
        match self {
            Design::Default => &UiStyle::DEFAULT,
            Design::Classic => &UiStyle::CLASSIC,
        }
    }
}

impl Language {
    /// Every window is written in it from the next frame on.
    pub fn apply(self) {
        lang::set_english(match self {
            Language::System => !lang::windows_is_korean(),
            Language::Korean => false,
            Language::English => true,
        });
    }
}

/// One line for every setting: what it is called here and in the registry, what it is at first, and what is possible.
macro_rules! settings {
    ($($(#[$note:meta])* $field:ident: $type:ty = $usual:expr, $name:literal $(, $limits:expr)?;)+) => {
        #[derive(Clone, Debug, PartialEq)]
        pub struct Config {
            $($(#[$note])* pub $field: $type),+
        }

        impl Default for Config {
            fn default() -> Self {
                Config { $($field: $usual),+ }
            }
        }

        impl Config {
            /// Takes everything from `get`, which is told a name and whether that is a text.
            #[inline(never)]
            fn read(get: &dyn Fn(&str, bool) -> Option<Value>) -> Config {
                let mut config = Config::default();
                $(if let Some(value) = get($name, <$type as Setting>::IS_TEXT).and_then(<$type as Setting>::restore) {
                    config.$field = value$(.clamp(*$limits.start(), *$limits.end()))?;
                })+
                // Reading a comic page by page is another setting.
                if config.comics == PageMode::Single {
                    config.comics = PageMode::Comic;
                }
                // Until 2.2.0, films went by what was set for pictures.
                if get("VideoMiddleClick", false).is_none() {
                    config.video_middle_click = match config.middle_click {
                        MiddleClick::FullScreen => VideoMiddleClick::FullScreen,
                        MiddleClick::Close => VideoMiddleClick::Close,
                        MiddleClick::Nothing | MiddleClick::Actual => VideoMiddleClick::Nothing,
                    };
                }
                config
            }

            /// Hands over what is different from before.
            #[inline(never)]
            fn write(&self, before: &Config, set: &mut dyn FnMut(&str, Value)) {
                $(if self.$field != before.$field {
                    set($name, self.$field.store());
                })+
                // Films may still go by the old one, see above. Now that it changes, they keep what they have.
                if self.middle_click != before.middle_click && self.video_middle_click == before.video_middle_click {
                    set("VideoMiddleClick", self.video_middle_click.store());
                }
            }
        }
    };
}

settings! {
    theme: ThemeChoice = ThemeChoice::System, "Theme";
    design: Design = Design::Default, "Design";
    language: Language = Language::System, "Language";
    /// Shows every setting there is instead of the most important ones.
    expert: bool = false, "Expert";
    view: ViewMode = ViewMode::Auto, "View";
    /// Smallest width of the pictures in the gallery.
    tile: u32 = 148, "Tile", 88..=320;
    /// Only the list of the classic design has these.
    column_widths: ColumnWidths = ColumnWidths::default(), "ColumnWidths";
    /// One bit for each of the columns that nobody wants to see, by the same numbers.
    hidden_columns: u32 = 0, "HiddenColumns";
    /// Other programs go first while there is something to extract or to compress.
    gentle: bool = false, "Gentle";
    /// Tells with a sound that the work is done.
    sound: bool = false, "Sound";
    /// Looks for a new version once a day. A portable copy only does if that is in its file, see [`Config::usual`].
    updates: bool = true, "Updates";
    /// Nothing is written down about what was opened and how far it was read.
    no_records: bool = false, "NoRecords";

    // ---- looking at pictures ----
    photo_window: WindowSize = WindowSize::AsBefore, "PhotoWindow";
    photos: PageMode = PageMode::Single, "Photos";
    photo_size: PhotoSize = PhotoSize::Window, "PhotoSize";
    small_photos: SmallPhotos = SmallPhotos::Usual, "SmallPhotos";
    /// Pictures like long ribbons are shown one below the other.
    long_strips: bool = true, "LongStrips";
    /// The next picture is as large as the last one and shows the same part.
    keep_zoom: bool = false, "KeepZoom";
    order: Order = Order::Name, "Order";
    at_end: AtEnd = AtEnd::Stop, "AtEnd";
    wheel: Wheel = Wheel::Pages, "Wheel";
    zoom_step: Amount = Amount::Usual, "ZoomStep";
    double_click: DoubleClick = DoubleClick::Zoom, "DoubleClick";
    middle_click: MiddleClick = MiddleClick::Nothing, "MiddleClick";
    /// A click at the side of a photo turns to the next one, like in a book.
    click_sides: bool = false, "ClickSides";
    /// The ✕ of the window and Ctrl+W only close the viewer if there is a page to go back to. Counts for books and films as well.
    close_viewer_only: bool = false, "CloseViewerOnly";
    /// Counts for films as well.
    tab_key: TabKey = TabKey::Both, "TabKey";
    controls: Controls = Controls::Moving, "Controls";
    /// Tenths of a second until they hide.
    controls_time: u32 = 17, "ControlsTime", 5..=100;
    /// Small pictures along the lower edge.
    film: bool = true, "Film";
    /// The same for photos in the classic design. Comics go by the one above in both of them.
    classic_film: bool = false, "ClassicFilm";
    film_size: Amount = Amount::Usual, "FilmSize";
    counter: Counter = Counter::Briefly, "Counter";
    background: Background = Background::Black, "Background";
    /// Shows where a picture is transparent.
    checkerboard: bool = false, "Checkerboard";
    enlarged: Enlarged = Enlarged::Auto, "Enlarged";
    animate: bool = true, "Animate";
    /// How many pictures are kept ready.
    preload: Amount = Amount::Usual, "Preload";
    /// Seconds for every picture when they change by themselves.
    slide_time: u32 = 4, "SlideTime", 1..=600;
    /// They come in a random order then, but only photos that are shown one by one.
    shuffle: bool = false, "SlideShuffle";
    /// Copies of pictures that somebody likes go there. Nobody has been asked yet if there is none.
    favorites: Option<PathBuf> = None, "Favorites";
    ask_delete: bool = true, "AskDelete";

    // ---- comics ----
    comic_window: WindowSize = WindowSize::AsBefore, "ComicWindow";
    /// How comics are shown that have never been opened before.
    comics: PageMode = PageMode::Comic, "Comics";
    /// Japanese comics. Applies to new ones as well; every series remembers its own direction.
    right_to_left: bool = false, "RightToLeft";
    /// Pages turn over like paper.
    flip: bool = true, "Flip";
    flip_speed: Speed = Speed::Usual, "FlipSpeed";
    /// Cuts blank margins off.
    trim: bool = false, "Trim";
    /// What is done to faded scans when somebody wants them to be clearer. Whether that is so belongs to every book.
    contrast: Amount = Amount::Usual, "Contrast";
    sharpness: Sharpness = Sharpness::Usual, "Sharpness";
    /// Never two pages next to each other.
    one_page: bool = false, "OnePage";
    /// The first page of a new comic is a cover and has none next to it.
    cover_alone: bool = true, "CoverAlone";
    /// Opens archives and folders as comics if their names say so.
    recognize: bool = true, "RecognizeComics";
    /// Width of the column in continuous scrolling.
    strip_width: u32 = 820, "StripWidth", 240..=2400;
    /// Space between the pictures there.
    strip_gap: u32 = 0, "StripGap", 0..=200;
    remember_page: bool = true, "RememberPage";
    next_volume: NextVolume = NextVolume::Ask, "NextVolume";
    /// The same two as for photos, because a page is easily disturbed by what lies on top of it.
    comic_controls: Controls = Controls::Moving, "ComicControls";
    comic_counter: Counter = Counter::Briefly, "ComicCounter";

    // ---- books with text ----
    book_window: WindowSize = WindowSize::AsBefore, "BookWindow";
    book_font: BookFont = BookFont::Plain, "BookFont";
    book_size: u32 = 18, "BookSize", 12..=40;
    /// Height of the lines, in hundredths of the size of the letters.
    book_spacing: u32 = 170, "BookSpacing", 120..=240;
    book_margin: Amount = Amount::Usual, "BookMargin";
    paper: Paper = Paper::Auto, "Paper";
    book_pages: BookPages = BookPages::Auto, "BookPages";
    /// Lines end straight on both sides.
    justify: bool = true, "Justify";
    /// The name of the chapter and the number of the page stand in the margins.
    book_notes: bool = true, "BookNotes";
    book_controls: Controls = Controls::Moving, "BookControls";
    /// A double click opens these here instead of in the program that Windows has for them.
    open_texts: bool = true, "OpenTexts";
    open_pdfs: bool = true, "OpenPdfs";

    // ---- films ----
    /// A double click plays them here instead of in the program that Windows has for them.
    open_videos: bool = true, "OpenVideos";
    video_controls: Controls = Controls::Moving, "VideoControls";
    video_volume: u32 = 100, "VideoVolume", 0..=100;
    /// From the beginning again when they are over.
    video_loop: bool = false, "VideoLoop";
    video_subtitles: bool = true, "VideoSubtitles";
    /// Compared with the usual size.
    subtitle_size: u32 = 100, "SubtitleSize", 60..=200;
    /// A dark box behind subtitles; off draws a thin outline instead.
    subtitle_background: bool = false, "SubtitleBackground";
    /// In megabytes. Up to this size, a film that has to be unpacked stays in memory. A larger one goes into a file for as long
    /// as it is watched.
    video_memory: u32 = 1024, "VideoMemory", 64..=65536;
    /// Where the program is that helps with films Windows does not know. If there is none, it is looked for.
    ffmpeg_path: Option<PathBuf> = None, "FfmpegPath";
    /// Films go on where somebody has stopped watching them.
    remember_video: bool = true, "RememberVideo";
    /// If this one and the next one both do something, a click has to wait until it is clear that it stays alone.
    video_click: VideoClick = VideoClick::Nothing, "VideoClick";
    video_double_click: VideoDoubleClick = VideoDoubleClick::FullScreen, "VideoDoubleClick";
    video_middle_click: VideoMiddleClick = VideoMiddleClick::Nothing, "VideoMiddleClick";
    video_wheel: VideoWheel = VideoWheel::Volume, "VideoWheel";

    /// Keys that somebody has chosen for the viewer and the player, see [crate::shortcuts].
    shortcuts: String = String::new(), "Shortcuts";

    // ---- extracting ----
    after: After = After::Close, "After";
    /// Tenths of a second until the window closes by itself.
    after_time: u32 = 24, "AfterTime", 5..=600;
    /// Delete archives for good instead of moving them to the recycle bin.
    delete_for_good: bool = false, "DeleteForGood";
    /// Extract a single top-level folder as it is, whatever the archive is called.
    unwrap_single: bool = false, "UnwrapSingle";
    new_folder: NewFolder = NewFolder::Smart, "NewFolder";
    same_names: SameNames = SameNames::Ask, "SameNames";
    /// Everything goes there instead of next to the archive.
    extract_to: Option<PathBuf> = None, "ExtractTo";
    marks: Marks = Marks::Risky, "Marks";
    keep_times: bool = true, "KeepTimes";
    /// Leaves out what Windows and macOS put into folders for themselves.
    without_junk: bool = false, "WithoutJunk";
    /// For names in ZIP files that do not say how they are written. 0 finds out by itself.
    code_page: u32 = 0, "CodePage";
    /// The box in the question for a password is checked already.
    remember_passwords: bool = false, "RememberPasswords";

    // ---- compressing ----
    format: Kind = Kind::Zip, "Format";
    level: Level = Level::Auto, "Level";
    zip_method: Method = Method::Deflate, "ZipMethod";
    seven_method: Method = Method::Lzma2, "SevenMethod";
    /// In megabytes. 0 goes with the level, and the same is true for the next one.
    dictionary: u32 = 0, "Dictionary", 0..=2048;
    word_size: u32 = 0, "WordSize", 0..=273;
    solid: Solid = Solid::Auto, "Solid";
    /// 0 uses the whole processor.
    threads: u32 = 0, "Threads", 0..=256;
    /// The old encryption of ZIP files, which the Windows Explorer understands.
    weak_encryption: bool = false, "WeakEncryption";
    /// Encrypts the names in 7z files, too.
    hide_names: bool = true, "HideNames";
    all_times: bool = false, "AllTimes";
    pack_junk: bool = true, "PackJunk";
    /// More names that stay out, with spaces or commas between them.
    leave_out: String = String::new(), "LeaveOut";
    date_in_name: bool = false, "DateInName";
    /// Reads every new archive once more.
    verify: bool = false, "Verify";
    delete_sources: bool = false, "DeleteSources";
    /// The same as `delete_for_good`, but for the files in a new archive. Those are of more worth to people.
    delete_sources_for_good: bool = false, "DeleteSourcesForGood";
    /// New archives go there instead of next to the files.
    pack_to: Option<PathBuf> = None, "PackTo";
    /// Folder that was picked last for extracting or compressing.
    last_folder: Option<PathBuf> = None, "LastFolder";
}

/// Samples and tests are drawn with these instead of what someone has set on this computer.
#[cfg(debug_assertions)]
static SAMPLE: std::sync::Mutex<Option<Config>> = std::sync::Mutex::new(None);
#[cfg(debug_assertions)]
static SAMPLE_PROGRESS: std::sync::LazyLock<std::sync::Mutex<HashMap<u64, u8>>> = std::sync::LazyLock::new(Default::default);

#[cfg(debug_assertions)]
pub fn use_sample(config: Config) {
    *dz_engine::streams::lock(&SAMPLE) = Some(config);
}

#[cfg(debug_assertions)]
pub fn is_sample() -> bool {
    dz_engine::streams::lock(&SAMPLE).is_some()
}

#[cfg(debug_assertions)]
pub fn use_sample_progress(progress: HashMap<u64, u8>) {
    *dz_engine::streams::lock(&SAMPLE_PROGRESS) = progress;
}

impl Config {
    /// What everything is at first in this copy. A portable one often runs on the computer of somebody else, so it asks nobody on the
    /// internet unless it was told to.
    pub fn usual() -> Config {
        Config { updates: !portable::is_on(), ..Config::default() }
    }

    pub fn load() -> Config {
        if let Some(own) = portable::current() {
            // The file is only read once for all of them.
            return Config::of(&own.read().unwrap_or_default());
        }
        #[cfg(debug_assertions)]
        if let Some(config) = &*dz_engine::streams::lock(&SAMPLE) {
            return config.clone();
        }
        Config::read(&|name, is_text| {
            if is_text { registry::read_string(KEY, name).map(Value::Text) } else { registry::read_u32(KEY, name).map(Value::Number) }
        })
    }

    /// What is in the file of a portable copy.
    pub fn of(ini: &Ini) -> Config {
        let get = |name: &str, is_text: bool| {
            let value = ini.get(name)?;
            if is_text { Some(Value::Text(value.to_string())) } else { value.parse().ok().map(Value::Number) }
        };
        // Nothing but a clear yes counts.
        Config { updates: get("Updates", false) == Some(Value::Number(1)), ..Config::read(&get) }
    }

    /// Leaves alone what is the same as before, because another window may have changed it meanwhile.
    pub fn save(&self, before: &Config) {
        if let Some(own) = portable::current() {
            own.change(|ini| {
                self.write(before, &mut |name, value| match value {
                    Value::Number(number) => ini.set(name, &number.to_string()),
                    Value::Text(text) => ini.set(name, &text),
                });
            });
            return;
        }
        self.write(before, &mut |name, value| {
            match value {
                Value::Number(number) => registry::write_u32(KEY, name, number),
                Value::Text(text) => registry::write_string(KEY, name, &text),
            };
        });
    }

    /// Changes single settings.
    pub fn update(change: impl FnOnce(&mut Config)) {
        let before = Config::load();
        let mut config = before.clone();
        change(&mut config);
        config.save(&before);
    }

    /// The same as [`is_secret`] for whoever has these settings already.
    pub fn is_secret(&self) -> bool {
        self.no_records || is_private()
    }

    /// How long pages take to turn over, compared with the usual time.
    pub fn flip_time(&self) -> f64 {
        match self.flip_speed {
            Speed::Slow => 1.7,
            Speed::Usual => 1.0,
            Speed::Fast => 0.6,
        }
    }

    /// How much of a film may stay in memory, in bytes.
    pub fn video_room(&self) -> u64 {
        (self.video_memory as u64) << 20
    }

    /// How much larger than a pixel of the screen those of a picture become visible as squares.
    pub fn sharp_from(&self) -> f32 {
        match self.enlarged {
            Enlarged::Auto => 3.0,
            Enlarged::Smooth => f32::INFINITY,
            Enlarged::Squares => 1.01,
        }
    }
}

// ---- choosing a design ----

/// Tests and samples have nothing to do with what is set on this computer.
fn is_apart() -> bool {
    // This one has settings of its own, also in a test.
    if portable::is_on() {
        return false;
    }
    #[cfg(debug_assertions)]
    if is_sample() {
        return true;
    }
    cfg!(test)
}

/// The design that somebody has chosen, maybe in another window.
pub fn saved_design() -> Option<Design> {
    if is_apart() { None } else { design_of(registry::read_u32(KEY, "Design")) }
}

/// A number that means nothing is no answer to the question, so it is asked again.
fn design_of(number: Option<u32>) -> Option<Design> {
    number.and_then(|number| Design::restore(Value::Number(number)))
}

/// Whether nobody has to be asked for a design any more.
pub fn has_saved_design() -> bool {
    is_apart() || saved_design().is_some()
}

/// Other than [`Config::save`], this writes down what is usual as well, because it is an answer to a question.
pub fn save_design(design: Design) {
    if let (false, Value::Number(number)) = (is_apart() || is_private(), design.store()) {
        registry::write_u32(KEY, "Design", number);
    }
}

/// Merges only changed column widths into the latest saved settings so two windows do not overwrite each other.
pub fn save_column_widths(changed: &[(usize, u16)]) {
    if !is_apart() && !changed.is_empty() {
        Config::update(|config| {
            for &(column, width) in changed {
                if let Some(slot) = config.column_widths.0.get_mut(column) {
                    *slot = width;
                }
            }
        });
    }
}

/// Merges a single column's hidden bit into the latest saved settings.
pub fn save_column_hidden(bit: u32, is_hidden: bool) {
    if !is_apart() {
        Config::update(|config| {
            if is_hidden {
                config.hidden_columns |= bit;
            } else {
                config.hidden_columns &= !bit;
            }
        });
    }
}

/// Resets widths and visibility for the listed columns in the latest saved settings.
pub fn reset_columns(columns: &[usize]) {
    if !is_apart() && !columns.is_empty() {
        Config::update(|config| {
            for &column in columns {
                if let Some(slot) = config.column_widths.0.get_mut(column) {
                    *slot = 0;
                }
                config.hidden_columns &= !(1 << column as u32);
            }
        });
    }
}

// ---- leaving no record ----

/// Whether this program was started only for that, whatever is set for all the others.
static PRIVATE: AtomicBool = AtomicBool::new(false);

/// From now on, nothing is written down by any window of this process.
pub fn leave_no_records() {
    PRIVATE.store(true, Ordering::Relaxed);
}

pub fn is_private() -> bool {
    PRIVATE.load(Ordering::Relaxed)
}

/// What is opened now is nobody's business. Passwords are another matter, because for each of them somebody says that it
/// is to be remembered.
pub fn is_secret() -> bool {
    Config::load().is_secret()
}

// ---- window position ----

/// window is the name of the registry value.
pub fn load_place(window: &str) -> Option<([i32; 4], bool)> {
    let data = registry::read_binary(KEY, window)?;
    let numbers: Vec<i32> = data.as_chunks().0.iter().map(|c| i32::from_le_bytes(*c)).collect();
    (numbers.len() == 5).then(|| ([numbers[0], numbers[1], numbers[2], numbers[3]], numbers[4] == 1))
}

pub fn save_place(window: &str, rect: [i32; 4], maximized: bool) {
    let data: Vec<u8> = rect.iter().copied().chain(Some(maximized as i32)).flat_map(i32::to_le_bytes).collect();
    registry::write_binary(KEY, window, &data);
}

// ---- recent archives ----

pub fn recent() -> Vec<PathBuf> {
    registry::read_strings(KEY, "Recent").iter().map(|text| portable::to_path(text)).collect()
}

/// Takes a path out of the list, however it was written there.
fn leave_out(list: &mut Vec<String>, path: &str) {
    list.retain(|text| !portable::to_text(&portable::to_path(text)).eq_ignore_ascii_case(path));
}

/// The changed list, or none if the one before could not be read. Better one line too few than all of them lost.
fn changed(found: Found, change: impl FnOnce(&mut Vec<String>)) -> Option<Vec<String>> {
    let mut list = found.lines()?;
    change(&mut list);
    Some(list)
}

/// Every window may have a process of its own, and each of them reads a list, changes it and writes it back. They take
/// turns, or else what one of them has added gets lost in what the other one writes. Nobody should ever have to wait for
/// long, so that nothing is changed at all if it is never someone's turn.
fn in_turn<T>(key: &str, change: impl FnOnce() -> T) -> Option<T> {
    let since = std::time::Instant::now();
    let _turn = util::Exclusive::take(&lock_name(key), || since.elapsed() < std::time::Duration::from_secs(5))?;
    Some(change())
}

/// The same in every process that uses the same settings.
fn lock_name(key: &str) -> String {
    format!("settings-{:x}", util::fnv1a(key.to_lowercase().as_bytes()))
}

fn change_list(name: &str, change: impl FnOnce(&mut Vec<String>)) {
    in_turn(KEY, || {
        if let Some(list) = changed(registry::find_strings(KEY, name), change) {
            registry::write_strings(KEY, name, &list);
        }
    });
}

/// Changes a list of what was opened, unless that is nobody's business. The answer to that has to be as new as the list, or else a
/// file that could not be read for a moment gives a secret away. False if nothing was written down.
fn record(name: &str, change: impl FnOnce(&mut Vec<String>)) -> bool {
    if is_private() {
        return false;
    }
    let write = || match portable::current() {
        Some(own) => own.record(|ini| {
            let mut list = ini.list(name).unwrap_or_default();
            change(&mut list);
            ini.set_list(name, &list);
        }),
        None => !is_secret() && changed(registry::find_strings(KEY, name), change).is_some_and(|list| registry::write_strings(KEY, name, &list)),
    };
    in_turn(KEY, write).unwrap_or(false)
}

pub fn add_recent(path: &Path) {
    let text = portable::to_text(path);
    record("Recent", |list| {
        leave_out(list, &text);
        list.insert(0, text);
        list.truncate(8);
    });
}

pub fn forget_recent(path: &Path) {
    if is_apart() {
        return;
    }
    let text = portable::to_text(path);
    change_list("Recent", |list| leave_out(list, &text));
}

pub fn clear_recent() {
    if is_apart() {
        return;
    }
    in_turn(KEY, || registry::delete_value(KEY, "Recent"));
}

/// The folder that was picked last for extracting or compressing.
pub fn remember_folder(folder: &Path) {
    match portable::current() {
        _ if is_private() => {}
        Some(own) => drop(own.record(|ini| ini.set("LastFolder", &portable::to_text(folder)))),
        None if is_secret() => {}
        None => Config::update(|c| c.last_folder = Some(folder.to_path_buf())),
    }
}

// ---- bookmarks ----

/// Where reading stopped, and how it was read. Books are only known by numbers, see [`crate::comic::Keys`].
#[derive(Clone, Debug, PartialEq)]
pub struct Book {
    pub own: u64,
    pub series: u64,
    pub page: usize,
    pub mode: PageMode,
    pub right_to_left: bool,
    /// Pages that stand alone next to an empty side.
    pub alone: Vec<usize>,
    /// How much of it has been read. 100 stays until somebody begins anew, although the page is the first one again then.
    /// Older versions did not write this and the next one down, and do not mind them.
    pub percent: Option<u8>,
    /// Faded pages are made clearer, see [`crate::polish`].
    pub is_clear: bool,
    /// Whether somebody wants the first page to stand alone, if they have said so. It may do so without that, when it is
    /// as wide as two.
    pub cover: Option<bool>,
    /// Version 1.5 or an older one has written it down. Pages that are hardly wider than high stand alone there.
    pub is_old: bool,
    /// What is in the file, see [`crate::comic::print_in`]. Folders have none, and version 1.6.0 and older ones did not
    /// write it down.
    pub print: Option<u64>,
}

/// There is always something, because more may follow.
fn percent_text(percent: Option<u8>) -> String {
    percent.map_or("-".to_string(), |n| n.to_string())
}

fn parse_percent(text: Option<&str>) -> Option<u8> {
    text?.parse().ok().filter(|n| (1..=100).contains(n))
}

fn print_text(print: Option<u64>) -> String {
    print.map_or("-".to_string(), |n| format!("{n:x}"))
}

fn parse_print(text: Option<&str>) -> Option<u64> {
    u64::from_str_radix(text?, 16).ok()
}

/// Which of these records belongs to a book. Another one may have the same name and length, and then only what is in it
/// tells them apart. Without such a print, a record is as good as it was in older versions.
fn find_record(records: impl Iterator<Item = Option<(u64, Option<u64>)>>, own: u64, print: Option<u64>) -> Option<usize> {
    let mut unclear = None;
    for (at, record) in records.enumerate() {
        match record.filter(|(number, _)| *number == own) {
            Some((_, known)) if known == print => return Some(at),
            Some((_, None)) => unclear = unclear.or(Some(at)),
            _ => {}
        }
    }
    unclear
}

impl Book {
    fn line(&self) -> String {
        let alone: Vec<String> = self.alone.iter().map(usize::to_string).collect();
        let (mode, direction, clear) = (self.mode as u32, self.right_to_left as u32, self.is_clear as u32);
        let (percent, cover) = (percent_text(self.percent), self.cover.map_or("-", |c| if c { "1" } else { "0" }));
        let print = print_text(self.print);
        format!("{:x} {:x} {} {mode} {direction} {} {percent} {clear} {cover} {print}", self.own, self.series, self.page, alone.join(","))
    }

    fn parse(line: &str) -> Option<Book> {
        let mut parts = line.split(' ');
        let mut next = || parts.next();
        let mut book = Book {
            own: u64::from_str_radix(next()?, 16).ok()?,
            series: u64::from_str_radix(next()?, 16).ok()?,
            page: next()?.parse().ok()?,
            mode: PageMode::from_number(next()?.parse().ok()?)?,
            right_to_left: next()? == "1",
            alone: next()?.split(',').filter_map(|n| n.parse().ok()).collect(),
            percent: parse_percent(next()),
            is_clear: next() == Some("1"),
            cover: None,
            is_old: false,
            print: None,
        };
        match next() {
            Some(cover) => book.cover = ["0", "1"].iter().position(|c| *c == cover).map(|c| c == 1),
            // The first page stood alone unless somebody did not want it to.
            None => (book.cover, book.is_old) = ((!book.alone.contains(&0)).then_some(false), true),
        }
        book.print = parse_print(next());
        Some(book)
    }
}

/// The one that was read last comes first.
pub fn books() -> Vec<Book> {
    registry::read_strings(KEY, "Books").iter().filter_map(|l| Book::parse(l)).collect()
}

/// What is known about a book, by its number and what is in it.
pub fn find_book(books: &[Book], own: u64, print: Option<u64>) -> Option<&Book> {
    find_record(books.iter().map(|b| Some((b.own, b.print))), own, print).map(|at| &books[at])
}

pub fn remember_book(book: Book) {
    record("Books", |list| add_book(list, &book));
}

fn add_book(list: &mut Vec<String>, book: &Book) {
    list.retain(|l| Book::parse(l).is_some());
    if let Some(at) = find_record(list.iter().map(|l| Book::parse(l).map(|b| (b.own, b.print))), book.own, book.print) {
        list.remove(at);
    }
    list.insert(0, book.line());
    list.truncate(400);
}

/// How many books there are to go on with, comics and those with text.
pub fn count_books() -> usize {
    books().len() + registry::read_strings(KEY, "Reading").len()
}

pub fn forget_books() {
    in_turn(KEY, || {
        registry::delete_value(KEY, "Books");
        registry::delete_value(KEY, "Reading");
    });
}

/// Where somebody has stopped watching a film, in seconds. Films are only known by numbers, like books. Where that is nobody's
/// business, what was written down before is not told either.
pub fn film_place(film: u64) -> Option<u32> {
    if is_secret() {
        return None;
    }
    find_film(&registry::read_strings(KEY, "Films"), film)
}

/// `None` if there is nothing to go on with any more.
pub fn remember_film(film: u64, seconds: Option<u32>) {
    record("Films", |list| set_film(list, film, seconds));
}

fn parse_film(line: &str) -> Option<(u64, u32)> {
    let (film, seconds) = line.split_once(' ')?;
    Some((u64::from_str_radix(film, 16).ok()?, seconds.parse().ok()?))
}

fn find_film(list: &[String], film: u64) -> Option<u32> {
    list.iter().filter_map(|line| parse_film(line)).find(|(own, _)| *own == film).map(|(_, seconds)| seconds)
}

/// The one that was watched last comes first.
fn set_film(list: &mut Vec<String>, film: u64, seconds: Option<u32>) {
    list.retain(|line| parse_film(line).is_some_and(|(own, _)| own != film));
    if let Some(seconds) = seconds {
        list.insert(0, format!("{film:x} {seconds}"));
    }
    list.truncate(400);
}

/// How many films there are to go on with.
pub fn count_films() -> usize {
    registry::read_strings(KEY, "Films").iter().filter(|line| parse_film(line).is_some()).count()
}

pub fn forget_films() {
    in_turn(KEY, || registry::delete_value(KEY, "Films"));
}

/// Where reading a book with text stopped, and what is marked in it. Places are a chapter and a position in its text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading {
    pub own: u64,
    pub place: (u32, u32),
    pub marks: Vec<(u32, u32)>,
    /// The same as for [`Book`].
    pub percent: Option<u8>,
    /// Version 1.4 or an older one has written it down, see [`crate::epub::Chapter::place_now`].
    pub is_old: bool,
    /// The same as for [`Book`].
    pub print: Option<u64>,
}

impl Reading {
    fn line(&self) -> String {
        let marks: Vec<String> = self.marks.iter().map(|(chapter, at)| format!("{chapter}:{at}")).collect();
        // There is always something at the end, which older versions do not mind and did not write.
        let (percent, print) = (percent_text(self.percent), print_text(self.print));
        format!("{:x} {}:{} {} {percent} {print}", self.own, self.place.0, self.place.1, marks.join(","))
    }

    fn parse(line: &str) -> Option<Reading> {
        let place = |text: &str| text.split_once(':').and_then(|(chapter, at)| Some((chapter.parse().ok()?, at.parse().ok()?)));
        let mut parts = line.split(' ');
        let mut reading = Reading {
            own: u64::from_str_radix(parts.next()?, 16).ok()?,
            place: place(parts.next()?)?,
            marks: parts.next()?.split(',').filter_map(place).collect(),
            ..Default::default()
        };
        let percent = parts.next();
        (reading.percent, reading.is_old) = (parse_percent(percent), percent.is_none());
        reading.print = parse_print(parts.next());
        Some(reading)
    }
}

/// Everything about a book that was read before.
pub fn reading(own: u64, print: Option<u64>) -> Option<Reading> {
    let list = registry::read_strings(KEY, "Reading");
    find_reading(&list, own, print).and_then(|at| Reading::parse(&list[at]))
}

fn find_reading(list: &[String], own: u64, print: Option<u64>) -> Option<usize> {
    find_record(list.iter().map(|l| Reading::parse(l).map(|r| (r.own, r.print))), own, print)
}

/// Writes down what `renew` makes of what is kept of a book by now, which another window may have changed since it was
/// opened. Gives it back, or nothing if it could not be written down.
pub fn change_reading(own: u64, print: Option<u64>, renew: impl FnOnce(Option<Reading>) -> Reading) -> Option<Reading> {
    let mut reading = None;
    let is_written = record("Reading", |list| reading = Some(renew_reading(list, own, print, renew)));
    reading.filter(|_| is_written)
}

fn renew_reading(list: &mut Vec<String>, own: u64, print: Option<u64>, renew: impl FnOnce(Option<Reading>) -> Reading) -> Reading {
    list.retain(|l| Reading::parse(l).is_some());
    let latest = find_reading(list, own, print).and_then(|at| Reading::parse(&list.remove(at)));
    let reading = Reading { own, print, ..renew(latest) };
    list.insert(0, reading.line());
    list.truncate(400);
    reading
}

/// How much of every book has been read, by its number. Listings do not look into the files, so there is nothing for two
/// books that have the same one.
pub fn progress() -> HashMap<u64, u8> {
    #[cfg(debug_assertions)]
    if is_sample() {
        return dz_engine::streams::lock(&SAMPLE_PROGRESS).clone();
    }
    progress_in(&registry::read_strings(KEY, "Books"), &registry::read_strings(KEY, "Reading"))
}

fn progress_in(books: &[String], readings: &[String]) -> HashMap<u64, u8> {
    fn clear(records: impl Iterator<Item = (u64, Option<u8>)>) -> HashMap<u64, u8> {
        let mut found: HashMap<u64, Option<u8>> = HashMap::new();
        for (own, percent) in records {
            found.entry(own).and_modify(|known| *known = known.filter(|k| Some(*k) == percent)).or_insert(percent);
        }
        found.into_iter().filter_map(|(own, percent)| Some((own, percent?))).collect()
    }
    let mut all = clear(books.iter().filter_map(|l| Book::parse(l)).map(|b| (b.own, b.percent)));
    all.extend(clear(readings.iter().filter_map(|l| Reading::parse(l)).map(|r| (r.own, r.percent))));
    all
}

/// What is kept of a book when it is closed. `now` is where somebody is in it, from 0 to 100, and `known` what was kept the
/// last time.
pub fn percent_read(now: f32, known: Option<u8>) -> Option<u8> {
    match now.clamp(0.0, 100.0) as u8 {
        // Having a look at the beginning of a book that was finished long ago is not reading it again.
        0 => known.filter(|n| *n == 100),
        n => Some(n),
    }
}

// ---- remembered passwords ----

/// Encrypts with a key only this Windows account has.
fn protect(data: &[u8], seal: bool) -> Option<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        let result = if seal {
            CryptProtectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output)
        } else {
            CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut output)
        };
        result.ok()?;
        // Nothing may have been made out of nothing.
        if output.pbData.is_null() {
            return Some(Vec::new());
        }
        let copy = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        std::ptr::write_bytes(output.pbData, 0, output.cbData as usize);
        LocalFree(Some(HLOCAL(output.pbData as _)));
        Some(copy)
    }
}

/// Passwords that somebody wanted to keep, and how they are written down. Whoever takes a portable copy from one computer to the
/// next has a part for each account there, and only that account can read it. After the password of Windows was reset, nobody can
/// read what was there before.
#[derive(Debug, Default, PartialEq)]
struct Sealed {
    /// The most recently used one comes first.
    own: Vec<String>,
    /// What cannot be read here. It is of no use to this account, but it is not for this account to throw it away either.
    others: Vec<String>,
}

impl Sealed {
    /// All of them are tried one after the other.
    const MOST: usize = 50;

    fn read<'a>(parts: impl Iterator<Item = &'a str>) -> Sealed {
        let mut sealed = Sealed::default();
        for part in parts.filter(|part| !part.is_empty()) {
            let (list, new) = match registry::from_hex(part).and_then(|data| protect(&data, false)) {
                Some(data) => (&mut sealed.own, String::from_utf8(data).unwrap_or_default().split('\0').map(str::to_string).collect()),
                None => (&mut sealed.others, vec![part.to_string()]),
            };
            for text in new {
                if !text.is_empty() && !list.contains(&text) {
                    list.push(text);
                }
            }
        }
        // Several parts may have more than one alone.
        sealed.own.truncate(Self::MOST);
        sealed
    }

    fn add(&mut self, password: &str) {
        self.own.retain(|p| p != password);
        self.own.insert(0, password.to_string());
        self.own.truncate(Self::MOST);
    }

    fn seal(&self) -> Option<Vec<u8>> {
        protect(self.own.join("\0").as_bytes(), true)
    }
}

const PASSWORDS: &str = "Passwords";
/// In the registry, what could not be read moves there before anything else takes its place.
const UNREADABLE: &str = "PasswordsKept";

/// In a file, all of them are in one setting with commas in between.
fn sealed_in(ini: &Ini) -> Sealed {
    Sealed::read(ini.get(PASSWORDS).unwrap_or_default().split(','))
}

/// Together with what is in [`UNREADABLE`]. `None` if one of the two could not be read at all.
fn sealed_below(key: &str) -> Option<(Sealed, Vec<String>)> {
    let last = match registry::find_binary(key, PASSWORDS) {
        Found::Value(data) => registry::to_hex(&data),
        Found::Missing => String::new(),
        Found::Error => return None,
    };
    let kept = registry::find_strings(key, UNREADABLE).lines()?;
    Some((Sealed::read(std::iter::once(&last).chain(&kept).map(String::as_str)), kept))
}

pub fn passwords() -> Vec<String> {
    let sealed = match portable::current() {
        Some(own) => own.read().map(|ini| sealed_in(&ini)),
        None => sealed_below(KEY).map(|(sealed, _)| sealed),
    };
    sealed.unwrap_or_default().own
}

/// The most recently used password is tried first.
pub fn remember_password(password: &str) {
    if password.is_empty() || password.contains('\0') {
        return;
    }
    let Some(own) = portable::current() else { return remember_below(KEY, password) };
    own.change(|ini| {
        let mut sealed = sealed_in(ini);
        sealed.add(password);
        if let Some(data) = sealed.seal() {
            let parts: Vec<String> = std::iter::once(registry::to_hex(&data)).chain(sealed.others).collect();
            ini.set(PASSWORDS, &parts.join(","));
        }
    });
}

fn remember_below(key: &str, password: &str) {
    remember_with(key, password, |data| registry::write_binary(key, PASSWORDS, data));
}

/// Whatever fails in between, every password that was there is still in one of the two values.
fn remember_with(key: &str, password: &str, write: impl FnOnce(&[u8]) -> bool) {
    in_turn(key, || {
        let Some((mut sealed, mut kept)) = sealed_below(key) else { return };
        sealed.add(password);
        let Some(data) = sealed.seal() else { return };
        // First of all, what is going to be replaced. What can be read again stays as well, because it is nowhere else yet.
        let new: Vec<String> = sealed.others.iter().filter(|part| !kept.contains(part)).cloned().collect();
        if !new.is_empty() {
            kept.extend(new);
            if !registry::write_strings(key, UNREADABLE, &kept) {
                return;
            }
        }
        if !write(&data) {
            return;
        }
        // From here on, that is with all the others. Otherwise it would come back after newer ones have taken its place.
        if sealed.others.is_empty() && !kept.is_empty() {
            registry::delete_value(key, UNREADABLE);
        } else if kept.iter().any(|part| !sealed.others.contains(part)) {
            registry::write_strings(key, UNREADABLE, &sealed.others);
        }
    });
}
/// Those of this account. In a portable copy, there may be others.
pub fn forget_passwords() {
    let Some(own) = portable::current() else { return forget_below(KEY) };
    own.change(|ini| {
        let others = sealed_in(ini).others;
        if others.is_empty() { ini.remove(PASSWORDS) } else { ini.set(PASSWORDS, &others.join(",")) }
    });
}

fn forget_below(key: &str) {
    in_turn(key, || {
        registry::delete_value(key, PASSWORDS);
        // If that did not work, nothing has been forgotten, and then nothing is lost either.
        if registry::find_binary(key, PASSWORDS) == Found::Missing {
            registry::delete_value(key, UNREADABLE);
        }
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// All of them different from what they are at first.
    pub fn all_changed() -> Config {
        Config {
            theme: ThemeChoice::Dark,
            design: Design::Classic,
            language: Language::English,
            expert: true,
            view: ViewMode::Gallery,
            tile: 200,
            column_widths: ColumnWidths([0, 90, 0, 70, 130, 0, 100]),
            hidden_columns: 0b0100100,
            gentle: true,
            sound: true,
            updates: false,
            no_records: true,
            photo_window: WindowSize::FullScreen,
            photos: PageMode::Strip,
            photo_size: PhotoSize::Actual,
            small_photos: SmallPhotos::Fill,
            long_strips: false,
            keep_zoom: true,
            order: Order::Oldest,
            at_end: AtEnd::NextFolder,
            wheel: Wheel::Zoom,
            zoom_step: Amount::Large,
            double_click: DoubleClick::Nothing,
            middle_click: MiddleClick::Close,
            click_sides: true,
            close_viewer_only: true,
            tab_key: TabKey::Brief,
            controls: Controls::Always,
            controls_time: 50,
            film: false,
            classic_film: true,
            film_size: Amount::Small,
            counter: Counter::Never,
            background: Background::White,
            checkerboard: true,
            enlarged: Enlarged::Squares,
            animate: false,
            preload: Amount::Large,
            slide_time: 30,
            shuffle: true,
            favorites: Some(r"D:\찜".into()),
            ask_delete: false,
            comic_window: WindowSize::Maximized,
            comics: PageMode::Strip,
            right_to_left: true,
            flip: false,
            flip_speed: Speed::Fast,
            trim: true,
            contrast: Amount::Small,
            sharpness: Sharpness::Large,
            one_page: true,
            cover_alone: false,
            recognize: false,
            strip_width: 1000,
            strip_gap: 24,
            remember_page: false,
            next_volume: NextVolume::Never,
            comic_controls: Controls::Near,
            comic_counter: Counter::Always,
            book_window: WindowSize::Maximized,
            book_font: BookFont::Book,
            book_size: 24,
            book_spacing: 200,
            book_margin: Amount::Large,
            paper: Paper::Cream,
            book_pages: BookPages::Two,
            justify: false,
            book_notes: false,
            book_controls: Controls::Near,
            open_texts: false,
            open_pdfs: false,
            open_videos: false,
            video_controls: Controls::Near,
            video_volume: 35,
            video_loop: true,
            video_subtitles: false,
            subtitle_size: 140,
            subtitle_background: true,
            video_memory: 4096,
            ffmpeg_path: Some(r"D:\도구\ffmpeg".into()),
            remember_video: false,
            shortcuts: r"player.mark-clear=\;player.play=K;viewer.keep=Ctrl+[".into(),
            video_click: VideoClick::PlayPause,
            video_double_click: VideoDoubleClick::Nothing,
            video_middle_click: VideoMiddleClick::Mute,
            video_wheel: VideoWheel::Seek,
            after: After::Stay,
            after_time: 100,
            delete_for_good: true,
            unwrap_single: true,
            new_folder: NewFolder::Never,
            same_names: SameNames::Skip,
            extract_to: Some(r"D:\풀린 것".into()),
            marks: Marks::None,
            keep_times: false,
            without_junk: true,
            code_page: 949,
            remember_passwords: true,
            format: Kind::SevenZip,
            level: Level::Best,
            zip_method: Method::Ppmd,
            seven_method: Method::Bzip2,
            dictionary: 256,
            word_size: 128,
            solid: Solid::Everything,
            threads: 4,
            weak_encryption: true,
            hide_names: false,
            all_times: true,
            pack_junk: false,
            leave_out: "*.tmp, node_modules".into(),
            date_in_name: true,
            verify: true,
            delete_sources: true,
            delete_sources_for_good: true,
            pack_to: Some(r"D:\묶음".into()),
            last_folder: Some(r"D:\".into()),
        }
    }

    /// Every setting has a name of its own and comes back as it was.
    #[test]
    fn settings_survive() {
        let usual = Config::default();
        let changed = all_changed();
        let mut stored: HashMap<String, Value> = HashMap::new();
        let mut count = 0;
        changed.write(&usual, &mut |name, value| {
            assert!(stored.insert(name.to_string(), value).is_none(), "{name} is there twice");
            count += 1;
        });
        // A setting that is missing here would have been left out above.
        assert_eq!(count, format!("{changed:?}").matches(": ").count(), "{stored:?}");
        let read = |stored: &HashMap<String, Value>| {
            Config::read(&|name, is_text| stored.get(name).filter(|v| matches!(v, Value::Text(_)) == is_text).cloned())
        };
        assert_eq!(read(&stored), changed);
        assert_eq!(read(&HashMap::new()), usual);

        // Only what has changed is written, and nonsense does no harm.
        let mut names = Vec::new();
        Config { trim: true, last_folder: None, ..usual.clone() }.write(&usual, &mut |name, value| names.push((name.to_string(), value)));
        assert_eq!(names, [("Trim".to_string(), Value::Number(1))]);
        let odd = HashMap::from([("Theme", 77), ("Design", 9), ("Tile", 5), ("Comics", 0), ("Flip", 9), ("After", 2)].map(|(name, n)| (name.to_string(), Value::Number(n))));
        assert_eq!(read(&odd), Config { tile: 88, flip: false, after: After::Stay, ..usual });
        // More than fits into 32 bits.
        assert_eq!([Config::default().video_room(), changed.video_room()], [1 << 30, 4 << 30]);
    }

    /// The numbers must never change, and at first everything is as it was before there was a choice.
    #[test]
    fn the_mouse_does_to_films_what_it_always_did() {
        let usual = Config::default();
        let mouse = |c: &Config| (c.video_click, c.video_double_click, c.video_middle_click, c.video_wheel);
        assert_eq!(mouse(&usual), (VideoClick::Nothing, VideoDoubleClick::FullScreen, VideoMiddleClick::Nothing, VideoWheel::Volume));
        let config = |name: &'static str, number| Config::read(&move |n, _| (n == name).then_some(Value::Number(number)));
        assert_eq!([0, 1, 2].map(|n| config("VideoClick", n).video_click), [VideoClick::Nothing, VideoClick::PlayPause, VideoClick::Nothing]);
        let doubles = [VideoDoubleClick::FullScreen, VideoDoubleClick::PlayPause, VideoDoubleClick::Close, VideoDoubleClick::Nothing];
        assert_eq!([0, 1, 2, 3].map(|n| config("VideoDoubleClick", n).video_double_click), doubles);
        let middles = [VideoMiddleClick::Nothing, VideoMiddleClick::FullScreen, VideoMiddleClick::PlayPause, VideoMiddleClick::Mute, VideoMiddleClick::Close];
        assert_eq!([0, 1, 2, 3, 4].map(|n| config("VideoMiddleClick", n).video_middle_click), middles);
        assert_eq!([0, 1].map(|n| config("VideoWheel", n).video_wheel), [VideoWheel::Volume, VideoWheel::Seek]);
    }

    /// Older versions had one setting for the wheel button, which counted for both of them.
    #[test]
    fn films_keep_the_middle_click_that_they_had_from_pictures() {
        let read = |stored: &HashMap<String, Value>| Config::read(&|name, _| stored.get(name).cloned());
        let old = [0, 1, 2, 3].map(|n| read(&HashMap::from([("MiddleClick".to_string(), Value::Number(n))])).video_middle_click);
        assert_eq!(old, [VideoMiddleClick::Nothing, VideoMiddleClick::FullScreen, VideoMiddleClick::Nothing, VideoMiddleClick::Close]);

        // From the first change on, neither of them follows the other.
        for (stored, middle_click, kept) in [(None, MiddleClick::Close, VideoMiddleClick::Nothing), (Some(1), MiddleClick::Nothing, VideoMiddleClick::FullScreen)] {
            let mut stored: HashMap<String, Value> = stored.map(|n| ("MiddleClick".to_string(), Value::Number(n))).into_iter().collect();
            let before = read(&stored);
            let wanted = Config { middle_click, ..before.clone() };
            wanted.write(&before, &mut |name, value| drop(stored.insert(name.to_string(), value)));
            assert_eq!((&read(&stored), read(&stored).video_middle_click), (&wanted, kept));
            // Nothing is an answer as well.
            let none = Config { video_middle_click: VideoMiddleClick::Nothing, middle_click: MiddleClick::FullScreen, ..wanted.clone() };
            none.write(&wanted, &mut |name, value| drop(stored.insert(name.to_string(), value)));
            assert_eq!(read(&stored), none);
        }
    }

    #[test]
    fn widths_of_columns_survive_whatever_is_written_there() {
        let widths = |text: &str| Config::read(&|name, is_text| (name == "ColumnWidths" && is_text).then(|| Value::Text(text.into()))).column_widths.0;
        assert_eq!(all_changed().column_widths.store(), Value::Text("0,90,0,70,130,0,100".into()));
        assert_eq!(widths("0,90,0,70,130,0,100"), all_changed().column_widths.0);
        for (text, expected) in [("", [0; 7]), ("0,90", [0, 90, 0, 0, 0, 0, 0]), ("0,x,-5,70000, 80", [0, 0, 0, 0, 80, 0, 0]), ("1,2,3,4,5,6,7,8", [1, 2, 3, 4, 5, 6, 7])] {
            assert_eq!(widths(text), expected, "{text}");
        }
        // The name has a width of its own as well.
        let named = ColumnWidths([320, 90, 0, 0, 0, 0, 0]);
        assert_eq!((named.store(), widths("320,90,0,0,0,0,0")), (Value::Text("320,90,0,0,0,0,0".into()), named.0));
        // A portable copy keeps them in a file.
        let mut ini = Ini::default();
        all_changed().write(&Config::default(), &mut |name, value| match value {
            Value::Number(number) => ini.set(name, &number.to_string()),
            Value::Text(text) => ini.set(name, &text),
        });
        let read = Config::of(&ini);
        assert_eq!((read.column_widths, read.hidden_columns), (all_changed().column_widths, all_changed().hidden_columns));
    }

    /// People have these numbers in their registries.
    #[test]
    fn old_settings_keep_their_meaning() {
        let config = |name: &'static str, number| Config::read(&move |n, _| (n == name).then_some(Value::Number(number)));
        assert_eq!(config("Theme", 1).theme, ThemeChoice::Light);
        // Whoever comes from a version without designs keeps the one there was, with the small pictures as they were set.
        let old = config("Film", 0);
        assert_eq!((old.design, old.film, old.classic_film), (Design::Default, false, false));
        assert_eq!([0, 1, 2].map(|n| config("Design", n).design), [Design::Default, Design::Classic, Design::Default]);
        assert_eq!((config("After", 1).after, config("After", 2).after), (After::OpenFolder, After::Stay));
        assert_eq!((config("View", 1).view, config("View", 2).view), (ViewMode::List, ViewMode::Gallery));
        assert_eq!((config("Comics", 1).comics, config("Comics", 2).comics), (PageMode::Comic, PageMode::Strip));
        assert!(!config("Flip", 0).flip && config("OnePage", 1).one_page && config("DeleteForGood", 1).delete_for_good);
        assert_eq!([0, 1, 2].map(|n| config("BookFont", n).book_font), [BookFont::Plain, BookFont::Serif, BookFont::Book]);
        assert_eq!((PageMode::Single as u32, PageMode::Comic as u32, PageMode::Strip as u32), (0, 1, 2));
    }

    /// Otherwise a question would come up in the middle of tests and samples.
    #[test]
    fn nobody_asks_a_test_for_a_design() {
        assert!(has_saved_design() && saved_design().is_none());
        // This must not reach the registry either.
        save_design(Design::Classic);
        assert!(saved_design().is_none());
        assert!(!Design::Default.style().static_mode && Design::Classic.style().static_mode);
    }

    #[test]
    fn a_design_that_does_not_exist_was_not_chosen_by_anybody() {
        assert_eq!([Some(0), Some(1)].map(design_of), [Some(Design::Default), Some(Design::Classic)]);
        assert_eq!([None, Some(2), Some(9), Some(u32::MAX)].map(design_of), [None; 4]);
    }

    #[test]
    fn bookmarks_survive_as_text() {
        let (alone, percent) = (vec![0, 13], Some(42));
        let book = Book {
            own: u64::MAX - 5,
            series: 7,
            page: 57,
            mode: PageMode::Comic,
            right_to_left: true,
            alone,
            percent,
            is_clear: true,
            cover: None,
            is_old: false,
            print: None,
        };
        let strip = Book { mode: PageMode::Strip, right_to_left: false, alone: Vec::new(), ..book.clone() };
        for cover in [None, Some(false), Some(true)] {
            for book in [&book, &strip].map(|b| Book { cover, ..b.clone() }) {
                assert_eq!(Book::parse(&book.line()), Some(book));
            }
        }
        // What is in the file comes last, and version 1.6.0 did not write it.
        let printed = Book { print: Some(0xBEEF), ..book.clone() };
        assert_eq!((printed.line().ends_with(" 42 1 - beef"), Book::parse(&printed.line())), (true, Some(printed.clone())));
        assert_eq!(Book::parse(printed.line().strip_suffix(" beef").unwrap()), Some(book.clone()));
        // Lines of older versions end with the pages that stand alone, or soon after them, and nonsense at the end does no
        // harm. Without a cover of its own, a book does not get one in this version either.
        for (line, whole, cover) in [(book.line(), book, None), (strip.line(), strip, Some(false))] {
            let old = line.strip_suffix(" 42 1 - -").unwrap();
            let plain = Book { percent: None, is_clear: false, cover, is_old: true, ..whole.clone() };
            assert_eq!(Book { cover: None, ..plain.clone() }.line(), format!("{old} - 0 - -"));
            for rest in ["", " - 0", " 101 x"] {
                assert_eq!(Book::parse(&format!("{old}{rest}")), Some(plain.clone()), "{rest}");
            }
            assert_eq!(Book::parse(&format!("{old} 42 1")), Some(Book { cover, is_old: true, ..whole.clone() }));
            assert_eq!(Book::parse(&format!("{old} 42 1 x y")), Some(whole));
        }
        for wrong in ["", "x", "1 2 3 9 0 ", "1 2"] {
            assert_eq!(Book::parse(wrong), None);
        }
        let reading = Reading { own: 0xABC, place: (12, 34567), marks: vec![(0, 5), (12, 8)], percent: None, is_old: false, print: None };
        assert_eq!(reading.line(), "abc 12:34567 0:5,12:8 - -");
        assert_eq!(Reading::parse(&reading.line()), Some(reading.clone()));
        let printed = Reading { print: Some(0xBEEF), ..reading.clone() };
        assert_eq!((printed.line().as_str(), Reading::parse(&printed.line())), ("abc 12:34567 0:5,12:8 - beef", Some(printed.clone())));
        // What version 1.6.0 has written.
        assert_eq!(Reading::parse("abc 12:34567 0:5,12:8 -"), Some(reading.clone()));
        let reading_of = |percent| Reading { percent, ..reading.clone() };
        let finished = reading_of(Some(100));
        assert_eq!(finished.line(), "abc 12:34567 0:5,12:8 100 -");
        assert_eq!(Reading::parse(&finished.line()), Some(finished));
        // What version 1.4 has written.
        assert_eq!(Reading::parse("abc 12:34567 0:5,12:8"), Some(Reading { is_old: true, ..reading_of(None) }));
        let unmarked = Reading { own: 1, ..Default::default() };
        assert_eq!(Reading::parse(&unmarked.line()), Some(unmarked));
        for wrong in ["", "1", "1 2 ", "1 a:b ", "x 1:2 "] {
            assert_eq!(Reading::parse(wrong), None);
        }
    }

    #[test]
    fn films_go_on_where_they_were() {
        let mut list = vec!["nonsense".to_string(), "abc 12".to_string()];
        set_film(&mut list, 0xDEF, Some(323));
        assert_eq!(list, ["def 323", "abc 12"]);
        // Each of them is there once, and the last one comes first.
        set_film(&mut list, 0xABC, Some(99));
        assert_eq!((list.as_slice(), find_film(&list, 0xABC), find_film(&list, 1)), (&["abc 99".to_string(), "def 323".to_string()][..], Some(99), None));
        set_film(&mut list, 0xABC, None);
        assert_eq!((list.len(), find_film(&list, 0xABC), find_film(&list, 0xDEF)), (1, None, Some(323)));
        // The oldest ones make room for others.
        (0..500).for_each(|film| set_film(&mut list, film, Some(60)));
        assert_eq!((list.len(), find_film(&list, 499), find_film(&list, 99)), (400, Some(60), None));
        assert!(["", "abc", "xyz 5", "abc -5", "abc 5 6"].iter().all(|wrong| parse_film(wrong).is_none()));
    }

    #[test]
    fn readings_are_renewed_from_what_is_there_by_now() {
        let reading = |own, at| Reading { own, place: (0, at), ..Default::default() };
        let mut list = vec![reading(1, 5).line(), reading(2, 6).line(), "nonsense".to_string()];
        let renewed = renew_reading(&mut list, 2, None, |latest| {
            let latest = latest.unwrap();
            assert_eq!(latest, reading(2, 6));
            Reading { marks: vec![(0, 9)], ..latest }
        });
        assert_eq!(list, [renewed.line(), reading(1, 5).line()]);
        // All records have been deleted in the meantime.
        let mut nothing = Vec::new();
        renew_reading(&mut nothing, 2, None, |latest| {
            assert_eq!(latest, None);
            reading(2, 7)
        });
        assert_eq!(nothing, [reading(2, 7).line()]);
    }

    /// Their names and lengths are the same, so that their numbers are, too.
    #[test]
    fn different_books_have_records_of_their_own() {
        let reading = |at, print| Reading { own: 7, place: (0, at), print, ..Default::default() };
        let (one, other) = (Some(0xA), Some(0xB));
        // A record of version 1.6.0 belongs to whoever comes first, and from then on to nobody else.
        let mut list = vec![reading(5, None).line()];
        assert_eq!(find_reading(&list, 7, one), Some(0));
        renew_reading(&mut list, 7, one, |latest| latest.unwrap());
        assert_eq!((list.clone(), find_reading(&list, 7, other)), (vec![reading(5, one).line()], None));
        renew_reading(&mut list, 7, other, |latest| {
            assert_eq!(latest, None);
            reading(90, None)
        });
        assert_eq!(list, [reading(90, other).line(), reading(5, one).line()]);
        // A second window with the first book goes on from what is there.
        renew_reading(&mut list, 7, one, |latest| Reading { marks: vec![(0, 1)], ..latest.unwrap() });
        assert_eq!(list, [Reading { marks: vec![(0, 1)], ..reading(5, one) }.line(), reading(90, other).line()]);

        let book = |page, print| Book { page, print, ..Book::parse("7 1 0 1 0  42 0 -").unwrap() };
        let mut list = vec![book(3, None).line()];
        add_book(&mut list, &book(4, one));
        add_book(&mut list, &book(8, other));
        add_book(&mut list, &book(5, one));
        let books: Vec<Book> = list.iter().filter_map(|l| Book::parse(l)).collect();
        assert_eq!(books, [book(5, one), book(8, other)]);
        assert_eq!([one, other, Some(0xC), None].map(|print| find_book(&books, 7, print).map(|b| b.page)), [Some(5), Some(8), None, None]);
    }

    #[test]
    fn progress_is_found_by_number() {
        let lines = |lines: &[&str]| lines.iter().map(|l| l.to_string()).collect::<Vec<_>>();
        let found = progress_in(&lines(&["a 1 5 1 0 0,3 17", "b 1 5 1 0 ", "nonsense"]), &lines(&["c 1:2  100", "d 1:2 0:1"]));
        assert_eq!(found, HashMap::from([(0xA, 17), (0xC, 100)]));
        // Two books with the same number may agree. Otherwise nobody knows which of them it is.
        let found = progress_in(&[], &lines(&["c 1:2  100 a", "c 1:2  100 b", "d 1:2  100 a", "d 1:2  30 b", "e 1:2  - a", "e 1:2  30 b"]));
        assert_eq!(found, HashMap::from([(0xC, 100)]));
        // A finished book stays finished until somebody reads on.
        assert_eq!([percent_read(0.0, None), percent_read(0.0, Some(100)), percent_read(0.0, Some(30))], [None, Some(100), None]);
        assert_eq!([percent_read(3.7, Some(100)), percent_read(100.0, None)], [Some(3), Some(100)]);
    }

    #[test]
    fn passwords_are_sealed() {
        let sealed = protect("비밀번호 123".as_bytes(), true).unwrap();
        assert!(!sealed.windows(3).any(|w| w == b"123"));
        assert_eq!(protect(&sealed, false).unwrap(), "비밀번호 123".as_bytes());
        assert!(protect(b"garbage", false).is_none());
        let nothing = protect(b"", true).unwrap();
        assert_eq!(protect(&nothing, false), Some(Vec::new()));
    }

    /// Without the registry, but with everything else that is done to change a list there.
    #[test]
    fn windows_change_lists_one_after_the_other() {
        let key = format!(r"Software\DobongZip-Test-{}", util::unique_id());
        assert_eq!(lock_name(&key), lock_name(&key.to_uppercase()));
        assert_ne!(lock_name(&key), lock_name(KEY));
        let stored = std::sync::Mutex::new(Vec::<String>::new());
        std::thread::scope(|scope| {
            for window in 0..8 {
                let (stored, key) = (&stored, &key);
                scope.spawn(move || {
                    for number in 0..20 {
                        in_turn(key, || {
                            let mut list = stored.lock().unwrap().clone();
                            // Any other one would come in between now.
                            std::thread::yield_now();
                            list.push(format!("{window} {number}"));
                            *stored.lock().unwrap() = list;
                        }).unwrap();
                    }
                });
            }
        });
        assert_eq!(stored.into_inner().unwrap().len(), 8 * 20);
    }

    /// Otherwise the one new line would replace all the others.
    #[test]
    fn lists_that_cannot_be_read_stay_as_they_are() {
        let book = |own, page| Book { page, ..Book::parse(&format!("{own:x} 1 0 1 0  - 0 -")).unwrap() };
        let stored = |books: &[Book]| Found::Value(books.iter().map(Book::line).flat_map(|l| l.encode_utf16().chain([0]).collect::<Vec<_>>()).flat_map(u16::to_le_bytes).collect());
        let add = |found, book: Book| changed(found, |list| add_book(list, &book));
        assert_eq!(add(Found::Error, book(1, 5)), None);
        assert_eq!(add(Found::Missing, book(1, 5)), Some(vec![book(1, 5).line()]));
        assert_eq!(add(stored(&[book(1, 2), book(2, 3)]), book(2, 9)), Some(vec![book(2, 9).line(), book(1, 2).line()]));
    }

    /// Whoever could not unseal them once would otherwise lose all of them with the next password.
    #[test]
    fn passwords_that_cannot_be_unsealed_are_kept() {
        let seal = |text: &str| registry::to_hex(&protect(text.as_bytes(), true).unwrap());
        let (first, second) = (seal("one\0two"), seal("two\0three"));
        let sealed = Sealed::read([first.as_str(), "", "0102", "x", &second, "0102"].into_iter());
        assert_eq!((sealed.own.join(" "), sealed.others.join(" ")), ("one two three".to_string(), "0102 x".to_string()));
        assert_eq!(Sealed::read(std::iter::empty()), Sealed::default());

        crate::setup::tests::with_own_registry(|_| {
            let key = r"Software\DobongZip-Test-Passwords";
            let own = || sealed_below(key).unwrap().0.own;
            let kept = || registry::read_strings(key, UNREADABLE);
            remember_below(key, "one");
            remember_below(key, "two");
            assert_eq!((own().join(" "), kept().len()), ("two one".to_string(), 0));
            // Twice, nobody can read any more what was there before.
            for (times, unreadable) in [(1, "of another time"), (2, "and another one")] {
                registry::write_binary(key, PASSWORDS, unreadable.as_bytes());
                assert!(own().is_empty());
                remember_below(key, "new");
                remember_below(key, "newer");
                assert_eq!((own().join(" "), kept().len()), ("newer new".to_string(), times));
                assert!(kept().contains(&registry::to_hex(unreadable.as_bytes())));
            }
            // It can be read again.
            registry::write_strings(key, UNREADABLE, &[first.clone(), "0102".into()]);
            assert_eq!(own().join(" "), "newer new one two");
            forget_below(key);
            assert_eq!((registry::find_binary(key, PASSWORDS), registry::find_strings(key, UNREADABLE)), (Found::Missing, Found::Missing));
        });
    }

    #[test]
    fn passwords_that_can_be_unsealed_again_are_like_all_others() {
        let seal = |text: &str| registry::to_hex(&protect(text.as_bytes(), true).unwrap());
        let many = |name: &str, count: usize| (0..count).map(|i| format!("{name}{i}")).collect::<Vec<_>>();
        // However many parts there are.
        let read = Sealed::read([seal(&many("a", 40).join("\0")), seal(&many("b", 40).join("\0")), "0102".into()].iter().map(String::as_str));
        assert_eq!((read.own, read.others), ([many("a", 40), many("b", 10)].concat(), vec!["0102".to_string()]));

        crate::setup::tests::with_own_registry(|_| {
            let key = r"Software\DobongZip-Test-Passwords";
            let own = || sealed_below(key).unwrap().0.own;
            let kept = || registry::read_strings(key, UNREADABLE);
            let start = |last: &[u8], kept: &[&str]| {
                registry::write_binary(key, PASSWORDS, last);
                registry::write_strings(key, UNREADABLE, &kept.iter().map(|part| part.to_string()).collect::<Vec<_>>());
            };
            let (sealed_a, sealed_b) = (protect(b"A", true).unwrap(), seal("B"));

            // Newer ones take its place, and it does not come back.
            start(&sealed_a, &[&sealed_b, "0102"]);
            assert_eq!(own(), ["A", "B"]);
            for (i, password) in many("new", 50).iter().enumerate() {
                remember_below(key, password);
                assert_eq!((own().len(), kept()), ((i + 3).min(50), vec!["0102".to_string()]));
            }
            let newest: Vec<String> = many("new", 50).into_iter().rev().collect();
            assert_eq!(own(), newest);
            // Nor does it if it could not be taken away, or if nothing else is kept.
            registry::write_strings(key, UNREADABLE, std::slice::from_ref(&sealed_b));
            assert_eq!(own(), newest);
            remember_below(key, "last");
            assert_eq!((own().len(), own().contains(&"B".to_string())), (50, false));
            assert_eq!(registry::find_strings(key, UNREADABLE), Found::Missing);

            // Only the last value cannot be read, and the new one cannot be written.
            start(b"A of another time", &[&sealed_b]);
            remember_with(key, "new", |_| false);
            assert_eq!(own(), ["B"]);
            let other = registry::to_hex(b"A of another time");
            assert_eq!((registry::find_binary(key, PASSWORDS), kept()), (Found::Value(b"A of another time".to_vec()), vec![sealed_b.clone(), other.clone()]));
            // What was there before is in one of the two at any time.
            remember_with(key, "new", |data| {
                assert_eq!(kept(), [sealed_b.clone(), other.clone()]);
                registry::write_binary(key, PASSWORDS, data)
            });
            assert_eq!((own(), kept()), (vec!["new".to_string(), "B".to_string()], vec![other]));
            forget_below(key);
            assert_eq!((registry::find_binary(key, PASSWORDS), registry::find_strings(key, UNREADABLE)), (Found::Missing, Found::Missing));
        });
    }
}
