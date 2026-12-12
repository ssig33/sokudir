//! Text: fonts found with fontconfig, shaping with cosmic-text, and caches that make the usual
//! case, text that was on the screen a moment ago, a plain copy of pixels.

use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

use cosmic_text::fontdb::{Database, Source};
use cosmic_text::{
    Attrs, AttrsList, CacheKey, Fallback, Family, FontSystem, Hinting, LayoutGlyph, ShapeLine, Shaping, SwashCache,
    SwashContent, Wrap,
};

use crate::loc::xdg;

/// Fonts loaded at startup. The rest wait until a character needs them.
const FIRST_FONTS: usize = 4;
const MAX_LINES: usize = 8192;
const MAX_GLYPHS: usize = 16384;

pub struct Glyph {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
    pub color: bool,
    /// Coverage, or RGBA if `color`.
    pub data: Vec<u8>,
}

pub struct Placed {
    key: CacheKey,
    /// Position of the glyph's origin from the start of the line.
    pub x: i32,
    pub y: i32,
    /// Right end of the advance.
    pub end: f32,
    /// The bytes of the text it stands for.
    pub bytes: (usize, usize),
    pub start: f32,
}

pub struct Line {
    pub width: f32,
    pub glyphs: Vec<Placed>,
}

impl Line {
    /// The horizontal extent of a byte range.
    pub fn extent(&self, from: usize, to: usize) -> Option<(f32, f32)> {
        self.glyphs
            .iter()
            .filter(|g| g.bytes.0 < to && g.bytes.1 > from)
            .map(|g| (g.start, g.end))
            .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
    }
}

struct FontFile {
    path: String,
    family: &'static str,
    color: bool,
}

/// Families in the order fontconfig prefers them for the user's language.
struct Order(&'static [&'static str]);

impl Fallback for Order {
    fn common_fallback(&self) -> &[&'static str] {
        self.0
    }
    fn forbidden_fallback(&self) -> &[&'static str] {
        &[]
    }
    fn script_fallback(&self, _: unicode_script::Script, _: &str) -> &[&'static str] {
        &[]
    }
}

/// The font files for a pattern, best first.
pub struct Fonts(Vec<FontFile>);

impl Fonts {
    /// Asking fontconfig takes longer than everything else at startup together, so the answer
    /// from last time is used while a new one is fetched for the next start.
    pub fn find(pattern: &str, locale: &str) -> Fonts {
        let lang = locale.split(['.', '_', '@']).next().filter(|l| !l.is_empty() && *l != "C" && *l != "POSIX");
        let pattern = format!("{pattern}:lang={}", lang.unwrap_or("en"));
        let cache = xdg("XDG_CACHE_HOME", ".cache").join("fonts");
        let saved = std::fs::read_to_string(&cache).unwrap_or_default();
        let known = saved.split_once('\n').filter(|(p, _)| *p == pattern).map(|(_, list)| Fonts::parse(list));
        let usable = known.filter(|f| f.0.first().is_some_and(|f| Path::new(&f.path).exists()));
        let refresh = move || {
            let list = Fonts::ask(&pattern);
            let text = format!("{pattern}\n{list}");
            if !list.is_empty() && text != saved {
                // Written aside first: several windows may start at once.
                let new = cache.with_extension(std::process::id().to_string());
                let _ = std::fs::create_dir_all(cache.parent().unwrap());
                let _ = std::fs::write(&new, text).and_then(|_| std::fs::rename(&new, &cache));
            }
            list
        };
        match usable {
            Some(fonts) => {
                std::thread::spawn(refresh);
                fonts
            }
            None => Fonts::parse(&refresh()),
        }
    }

    fn ask(pattern: &str) -> String {
        let run = |plain: bool| {
            let mut c = Command::new("fc-match");
            c.args(["-s", "-f", "%{color}\t%{file}\t%{family[0]}\n", pattern]).stderr(Stdio::null());
            if plain {
                c.env_remove("FONTCONFIG_FILE");
            }
            c.output().ok().filter(|o| !o.stdout.is_empty())
        };
        let out = run(false).or_else(|| run(true)).map(|o| o.stdout).unwrap_or_default();
        String::from_utf8_lossy(&out).into_owned()
    }

    fn parse(list: &str) -> Fonts {
        let file = |l: &str| {
            let (color, rest) = l.split_once('\t')?;
            let (path, family) = rest.split_once('\t')?;
            let color = color == "True" && family.contains("Emoji");
            Some(FontFile { path: path.into(), family: family.to_string().leak(), color })
        };
        Fonts(list.lines().filter_map(file).collect())
    }
}

pub struct Text {
    fonts: FontSystem,
    later: Vec<FontFile>,
    family: &'static str,
    swash: SwashCache,
    size: f32,
    ascii: Vec<Option<LayoutGlyph>>,
    lines: HashMap<Box<str>, Arc<Line>>,
    glyphs: HashMap<CacheKey, Option<Arc<Glyph>>>,
    pub ascent: f32,
    pub descent: f32,
}

fn build(mut db: Database, files: &[FontFile], families: &[&'static str], locale: String) -> FontSystem {
    let mut loaded: Vec<&str> = vec![];
    for f in files {
        if !loaded.contains(&f.path.as_str()) {
            loaded.push(&f.path);
            db.load_font_source(Source::File(Path::new(&f.path).into()));
        }
    }
    FontSystem::new_with_locale_and_db_and_fallback(locale, db, Order(families.to_vec().leak()))
}

impl Text {
    pub fn new(fonts: Fonts, locale: &str) -> Text {
        let mut first = fonts.0;
        // Several weights and styles of one family follow each other.
        let mut seen: Vec<&str> = vec![];
        let mut cut = first.len();
        for (i, f) in first.iter().enumerate() {
            if !seen.contains(&f.family) {
                if seen.len() == FIRST_FONTS {
                    cut = i;
                    break;
                }
                seen.push(f.family);
            }
        }
        let later = first.split_off(cut);
        let mut db = Database::new();
        if first.is_empty() {
            eprintln!("sokudir: fc-match found no fonts, reading all of them");
            db.load_system_fonts();
        }
        let locale = locale.split('.').next().unwrap_or("").replace('_', "-");
        let families = seen.clone();
        let fonts = build(db, &first, &families, if locale.is_empty() { "en-US".into() } else { locale });
        Text {
            fonts,
            later,
            family: families.first().copied().unwrap_or("sans-serif"),
            swash: SwashCache::new(),
            size: 0.0,
            ascii: vec![],
            lines: HashMap::new(),
            glyphs: HashMap::new(),
            ascent: 0.0,
            descent: 0.0,
        }
    }

    /// Sets the font size in pixels.
    pub fn set_size(&mut self, size: f32) {
        if size == self.size {
            return;
        }
        self.size = size;
        self.lines.clear();
        self.glyphs.clear();
        self.ascii = (0..128u8)
            .map(|b| {
                let mut s = [0; 4];
                let (glyphs, _, _) = self.shape((b as char).encode_utf8(&mut s));
                glyphs.into_iter().next().filter(|g| (32..127).contains(&b) && g.glyph_id != 0)
            })
            .collect();
        (_, self.ascent, self.descent) = self.shape("Ag国");
    }

    fn shape(&mut self, text: &str) -> (Vec<LayoutGlyph>, f32, f32) {
        let attrs = AttrsList::new(&Attrs::new().family(Family::Name(self.family)));
        let line = ShapeLine::new(&mut self.fonts, text, &attrs, Shaping::Advanced, 8);
        let lines = line.layout(self.size, None, Wrap::None, None, None, Hinting::Disabled);
        lines.into_iter().next().map_or((vec![], 0.0, 0.0), |l| (l.glyphs, l.max_ascent, l.max_descent))
    }

    /// Lays out one line. Control characters must have been replaced.
    pub fn line(&mut self, text: &str) -> Arc<Line> {
        if let Some(l) = self.lines.get(text) {
            return l.clone();
        }
        let mut glyphs = Vec::with_capacity(text.len());
        let mut width = 0.0;
        if text.bytes().all(|b| self.ascii.get(b as usize).is_some_and(Option::is_some)) {
            for (i, b) in text.bytes().enumerate() {
                let g = self.ascii[b as usize].as_ref().unwrap();
                glyphs.push(place(g, width, (i, i + 1)));
                width += g.w;
            }
        } else {
            let mut shaped = self.shape(text).0;
            if !self.later.is_empty() && shaped.iter().any(|g| g.glyph_id == 0) {
                self.load_the_rest();
                shaped = self.shape(text).0;
            }
            for g in &shaped {
                glyphs.push(place(g, 0.0, (g.start, g.end)));
                width = f32::max(width, g.x + g.w);
            }
        }
        if self.lines.len() >= MAX_LINES {
            self.lines.clear();
        }
        let line = Arc::new(Line { width, glyphs });
        self.lines.insert(text.into(), line.clone());
        line
    }

    fn load_the_rest(&mut self) {
        let files = std::mem::take(&mut self.later);
        let mut families: Vec<&'static str> = vec![self.family];
        let empty = FontSystem::new_with_locale_and_db(String::new(), Database::new());
        let (locale, db) = std::mem::replace(&mut self.fonts, empty).into_locale_and_db();
        for face in db.faces() {
            families.extend(face.families.first().map(|f| &*f.0.clone().leak()));
        }
        families.extend(files.iter().map(|f| f.family));
        // Emoji in colour, even when another font has them in black and white.
        let color = |f: &str| files.iter().any(|file| file.color && file.family == f);
        families[1..].sort_by_key(|f| !color(f));
        let mut unique: Vec<&'static str> = vec![];
        for f in families {
            if !unique.contains(&f) {
                unique.push(f);
            }
        }
        self.fonts = build(db, &files, &unique, locale);
        self.lines.clear();
    }

    pub fn glyph(&mut self, g: &Placed) -> Option<Arc<Glyph>> {
        if let Some(image) = self.glyphs.get(&g.key) {
            return image.clone();
        }
        if self.glyphs.len() >= MAX_GLYPHS {
            self.glyphs.clear();
        }
        let image = self.swash.get_image_uncached(&mut self.fonts, g.key).map(|i| {
            Arc::new(Glyph {
                left: i.placement.left,
                top: i.placement.top,
                width: i.placement.width as i32,
                height: i.placement.height as i32,
                color: i.content == SwashContent::Color,
                data: i.data,
            })
        });
        self.glyphs.insert(g.key, image.clone());
        image
    }
}

fn place(g: &LayoutGlyph, x: f32, bytes: (usize, usize)) -> Placed {
    let p = g.physical((x, 0.0), 1.0);
    Placed { key: p.cache_key, x: p.x, y: p.y, start: x + g.x, end: x + g.x + g.w, bytes }
}

/// Makes a file name printable: one line of valid text without control characters.
pub fn printable(name: &[u8]) -> String {
    let s = String::from_utf8_lossy(name);
    if s.chars().any(odd) { s.chars().map(|c| if odd(c) { '\u{fffd}' } else { c }).collect() } else { s.into() }
}

fn odd(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
}
