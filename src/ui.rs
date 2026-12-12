//! Turns the app's state into horizontal strips, and strips into pixels. Only strips whose
//! description changed since a buffer was last used get painted again.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::Ordering::Relaxed;

use crate::app::{App, Mode, Prompt};
use crate::i18n::fill;
use crate::listing::{Kind, SortKey};
use crate::loc::{Loc, home};
use crate::ops::{Action, local_time};
use crate::text::{Text, printable};

pub struct Theme {
    bg: u32,
    bar: u32,
    fg: u32,
    dim: u32,
    dir: u32,
    link: u32,
    error: u32,
    accent: u32,
    cursor: u32,
    selected: u32,
    selected_cursor: u32,
    found: u32,
}

pub static DARK: Theme = Theme {
    bg: 0x15171b,
    bar: 0x1f2228,
    fg: 0xdcdfe4,
    dim: 0x858c99,
    dir: 0x7cb7ff,
    link: 0x6fd3c7,
    error: 0xff7b72,
    accent: 0xf2b63c,
    cursor: 0x323844,
    selected: 0x3a3220,
    selected_cursor: 0x574a2a,
    found: 0x5a4a12,
};

pub static LIGHT: Theme = Theme {
    bg: 0xffffff,
    bar: 0xeef0f3,
    fg: 0x1d2026,
    dim: 0x666d7a,
    dir: 0x0b57c2,
    link: 0x0a7568,
    error: 0xc0281e,
    accent: 0xc77700,
    cursor: 0xd5dfee,
    selected: 0xfff0cc,
    selected_cursor: 0xf6dc9c,
    found: 0xffe27a,
};

#[derive(Hash)]
enum Item {
    Text { x: i32, right: i32, align: Align, color: u32, text: String, found: Option<(usize, usize, u32)> },
    Rect { x: i32, y: i32, w: i32, h: i32, color: u32 },
}

#[derive(Hash, PartialEq)]
enum Align {
    Left,
    Right,
    /// Keeps the end visible instead of the start, for paths.
    End,
}

#[derive(Hash)]
pub struct Strip {
    pub y: i32,
    pub h: i32,
    bg: u32,
    items: Vec<Item>,
}

impl Strip {
    fn new(y: i32, h: i32, bg: u32) -> Strip {
        Strip { y, h, bg, items: vec![] }
    }

    fn text(&mut self, x: i32, right: i32, align: Align, color: u32, text: impl Into<String>) {
        self.items.push(Item::Text { x, right, align, color, text: text.into(), found: None });
    }

    pub fn digest(&self) -> u64 {
        let mut h = DefaultHasher::new();
        self.hash(&mut h);
        h.finish()
    }
}

/// Sizes in pixels, for one scale and font.
#[derive(Clone, Copy)]
pub struct Metrics {
    pub width: i32,
    pub height: i32,
    pub row: i32,
    pad: i32,
    size_w: i32,
    time_w: i32,
    unit: i32,
}

impl Metrics {
    pub fn new(width: i32, height: i32, scale: f32, text: &mut Text) -> Metrics {
        let row = ((text.ascent + text.descent) * 1.3).round().max(8.0) as i32;
        let measure = |t: &mut Text, s: &str| t.line(s).width.ceil() as i32;
        Metrics {
            width,
            height,
            row,
            pad: (10.0 * scale).round() as i32,
            size_w: measure(text, "8888.8M"),
            time_w: measure(text, "8888-88-88 88:88"),
            unit: scale.round().max(1.0) as i32,
        }
    }

    fn list_top(&self) -> i32 {
        self.row
    }

    pub fn rows(&self) -> usize {
        ((self.height - 2 * self.row) / self.row).max(1) as usize
    }

    pub fn row_at(&self, y: f64) -> Option<usize> {
        let y = y as i32 - self.list_top();
        (y >= 0 && y / self.row < self.rows() as i32).then(|| (y / self.row) as usize)
    }
}

/// The caret of a prompt in pixels, for placing input method windows.
pub type Caret = Option<(i32, i32, i32)>;

pub fn compose(app: &App, theme: &Theme, m: &Metrics, text: &mut Text) -> (Vec<Strip>, Caret) {
    let mut strips = vec![header(app, theme, m, text)];
    let top = m.list_top();
    let rows = m.rows();
    match app.mode {
        Mode::Help => {
            table(&mut strips, theme, m, text, app.t.help.iter().map(|(k, d)| (k.to_string(), d.to_string())))
        }
        Mode::Marks if app.marks.is_empty() => note(&mut strips, theme, m, app.t.no_marks),
        Mode::Marks => {
            table(&mut strips, theme, m, text, app.marks.iter().map(|(c, l)| (c.to_string(), short(l))));
        }
        _ if app.view.is_empty() => {
            let t = app.t;
            let label = match (&app.loc, app.complete) {
                (Loc::Smb(_), false) => t.connecting,
                (Loc::Local(_), false) => t.loading,
                _ if !app.filter.is_empty() => t.no_match,
                _ => t.empty,
            };
            note(&mut strips, theme, m, label);
        }
        _ => {
            for row in app.top..(app.top + rows).min(app.view.len()) {
                let y = top + (row - app.top) as i32 * m.row;
                strips.push(entry(app, theme, m, y, row));
            }
        }
    }
    let end = strips.last().map_or(0, |s| s.y + s.h);
    let bottom = m.height - m.row;
    if end < bottom {
        strips.push(Strip::new(end, bottom - end, theme.bg));
    }
    let (status, caret) = status(app, theme, m, text, bottom);
    strips.push(status);
    (strips, caret)
}

fn note(strips: &mut Vec<Strip>, theme: &Theme, m: &Metrics, label: &str) {
    let mut s = Strip::new(m.list_top(), m.row, theme.bg);
    s.text(m.pad, m.width - m.pad, Align::Left, theme.dim, label);
    strips.push(s);
}

fn table(
    strips: &mut Vec<Strip>,
    theme: &Theme,
    m: &Metrics,
    text: &mut Text,
    lines: impl Iterator<Item = (String, String)>,
) {
    let lines: Vec<_> = lines.take(m.rows()).collect();
    let widest = lines.iter().map(|l| text.line(&l.0).width.ceil() as i32).max().unwrap_or(0);
    let left = (m.pad * 3 + widest).min(m.width / 2);
    for (i, (key, what)) in lines.into_iter().enumerate() {
        let mut s = Strip::new(m.list_top() + i as i32 * m.row, m.row, theme.bg);
        s.text(m.pad, left - m.pad, Align::Left, theme.accent, key);
        s.text(left, m.width - m.pad, Align::Left, theme.fg, what);
        strips.push(s);
    }
}

fn short(loc: &Loc) -> String {
    let s = printable(loc.display().as_bytes());
    let home = home().to_string_lossy().into_owned();
    match s.strip_prefix(&home) {
        Some(rest) if home.len() > 1 && (rest.is_empty() || rest.starts_with('/')) => format!("~{rest}"),
        _ => s,
    }
}

fn header(app: &App, theme: &Theme, m: &Metrics, text: &mut Text) -> Strip {
    let t = app.t;
    let mut s = Strip::new(0, m.list_top(), theme.bar);
    let mut info = vec![];
    if !app.filter.is_empty() {
        info.push(format!("{}{}", t.filter, app.filter));
    }
    let sort = match app.sort.key {
        SortKey::Name => t.sort_name,
        SortKey::Size => t.sort_size,
        SortKey::Time => t.sort_time,
        SortKey::Ext => t.sort_ext,
    };
    if app.sort.key != SortKey::Name || app.sort.reverse {
        info.push(format!("{sort} {}", if app.sort.reverse { "↑" } else { "↓" }));
    }
    let info = printable(info.join("   ").as_bytes());
    let width = (text.line(&info).width.ceil() as i32).min(m.width / 2);
    let right = m.width - m.pad;
    let path = match &app.loc {
        Loc::Smb(l) if l.host.is_empty() => t.servers.to_string(),
        l => short(l),
    };
    s.text(m.pad, right - width - if width > 0 { m.pad } else { 0 }, Align::End, theme.fg, path);
    s.text(right - width, right, Align::Right, theme.accent, info);
    s
}

fn entry(app: &App, theme: &Theme, m: &Metrics, y: i32, row: usize) -> Strip {
    let i = app.view[row];
    let e = app.listing.entry(i);
    let selected = app.is_selected(row);
    let bg = match (selected, row == app.cursor) {
        (true, true) => theme.selected_cursor,
        (true, false) => theme.selected,
        (false, true) => theme.cursor,
        (false, false) => theme.bg,
    };
    let mut s = Strip::new(y, m.row, bg);
    if selected {
        s.items.push(Item::Rect { x: 0, y: 0, w: 3 * m.unit, h: m.row, color: theme.accent });
    }
    let mut right = m.width - m.pad;
    // Narrow windows keep the names and drop the rest.
    if m.width > 4 * m.time_w {
        if let Some((_, mtime)) = app.meta(i) {
            let time = local_time(Some(mtime.div_euclid(1_000_000_000)), b"%Y-%m-%d %H:%M\0");
            s.text(right - m.time_w, right, Align::Left, theme.dim, time);
        }
        right -= m.time_w + 2 * m.pad;
    }
    if m.width > 3 * m.size_w && app.loc.holds_files() {
        if let (false, Some((size, _))) = (e.kind.is_dir(), app.meta(i)) {
            s.text(right - m.size_w, right, Align::Right, theme.dim, human(size));
        }
        right -= m.size_w + 2 * m.pad;
    }
    let name = app.listing.name(i);
    let color = match e.kind {
        Kind::Dir => theme.dir,
        Kind::LinkDir | Kind::LinkFile => theme.link,
        Kind::LinkBroken => theme.error,
        Kind::Other => theme.dim,
        Kind::File if e.hidden => theme.dim,
        Kind::File => theme.fg,
    };
    let mut label = printable(name);
    // Byte positions only agree when nothing had to be replaced.
    let found = app
        .search
        .as_ref()
        .filter(|_| label.len() == name.len())
        .and_then(|s| s.find(name).map(|at| (at, at + s.len(), theme.found)));
    if e.kind.is_dir() {
        label.push('/');
    }
    s.items.push(Item::Text { x: m.pad, right, align: Align::Left, color, text: label, found });
    s
}

fn status(app: &App, theme: &Theme, m: &Metrics, text: &mut Text, y: i32) -> (Strip, Caret) {
    let t = app.t;
    let mut s = Strip::new(y, m.row, theme.bar);
    let right = m.width - m.pad;
    if let Mode::Prompt(prompt, line) = &app.mode {
        let label = match prompt {
            Prompt::Command => ":".into(),
            Prompt::Search { forward: true, .. } => "/".into(),
            Prompt::Search { .. } => "?".into(),
            Prompt::Filter => t.filter.into(),
            Prompt::Rename(_) => t.rename.into(),
            Prompt::Create => t.create.into(),
            Prompt::User(at) => fill(t.user, &[&at.host]),
            Prompt::Password(..) => t.password.to_string(),
        };
        let secret = matches!(prompt, Prompt::Password(..));
        let show = |s: &str| if secret { "•".repeat(s.chars().count()) } else { printable(s.as_bytes()) };
        let (before, after) = line.text.split_at(line.caret);
        let (before, after) = (show(before), show(after));
        let start = format!("{before}{}", line.preedit);
        let left = m.pad + text.line(&label).width.ceil() as i32;
        let width = |text: &mut Text, s: &str| text.line(s).width.round() as i32;
        // Measured as part of the whole, because neighbours can change each other's shape.
        let caret = width(text, &start);
        let scrolled = (left + caret + m.pad - right).max(0);
        s.text(left - scrolled, right, Align::Left, theme.fg, format!("{start}{after}"));
        if !line.preedit.is_empty() {
            let from = width(text, &before);
            let (x, w) = (left - scrolled + from, caret - from);
            s.items.push(Item::Rect { x, y: m.row - 2 * m.unit, w, h: m.unit, color: theme.accent });
        }
        let x = left - scrolled + caret;
        s.items.push(Item::Rect { x, y: m.row / 8, w: m.unit.max(2), h: m.row - m.row / 4, color: theme.accent });
        if scrolled > 0 {
            s.items.push(Item::Rect { x: 0, y: 0, w: left, h: m.row, color: theme.bar });
        }
        s.text(m.pad, right, Align::Left, theme.accent, label);
        if let Some((message, true)) = &app.message {
            s.text(x + m.pad, right, Align::Right, theme.error, message.as_str());
        }
        return (s, Some((x, y, m.row)));
    }
    let mut info = vec![];
    if !app.pending.is_empty() {
        info.push(app.pending.clone());
    }
    let selected = app.select_count();
    if selected > 0 {
        info.push(fill(t.selected, &[&selected.to_string()]));
    }
    if !app.complete && !app.view.is_empty() {
        info.push(t.loading.into());
    }
    if !app.view.is_empty() {
        info.push(format!("{}/{}", app.cursor + 1, app.view.len()));
    }
    let info = info.join("   ");
    let width = text.line(&info).width.ceil() as i32;
    s.text(right - width, right, Align::Right, theme.dim, info);
    let (color, label) = if let Mode::Confirm(locs) = &app.mode {
        let what = match locs.as_slice() {
            [one] => format!("“{}”", printable(&one.name())),
            many => fill(t.items, &[&many.len().to_string()]),
        };
        (theme.error, fill(t.confirm_delete, &[&what]))
    } else if let Some((message, error)) = &app.message {
        (if *error { theme.error } else { theme.fg }, printable(message.as_bytes()))
    } else if let Some(job) = app.jobs.iter().find(|j| !j.finished.load(Relaxed)) {
        let label = match job.action {
            Action::Copy => t.copying,
            Action::Move => t.moving,
            Action::Trash => t.trashing,
            Action::Delete => t.deleting,
        };
        let mut s = format!("{label}  {}/{}", job.files.load(Relaxed), job.total_files.load(Relaxed));
        let (done, total) = (job.bytes.load(Relaxed), job.total_bytes.load(Relaxed));
        if total > 0 {
            s.push_str(&format!("  {} / {}  {}%", human(done), human(total), (done * 100 / total).min(100)));
        }
        (theme.accent, s)
    } else if app.visual.is_some() {
        (theme.accent, t.visual.to_string())
    } else {
        (theme.dim, String::new())
    };
    s.text(m.pad, right - width - m.pad, Align::Left, color, label);
    (s, None)
}

fn human(n: u64) -> String {
    if n < 1024 {
        return n.to_string();
    }
    let mut v = n as f64;
    for unit in ["K", "M", "G", "T", "P"] {
        v /= 1024.0;
        if v < 999.95 {
            return if v < 99.95 { format!("{v:.1}{unit}") } else { format!("{v:.0}{unit}") };
        }
    }
    format!("{:.0}E", v / 1024.0)
}

// ---- pixels ----

/// The part of a buffer one strip covers.
struct Canvas<'a> {
    px: &'a mut [u32],
    width: i32,
    height: i32,
}

impl Canvas<'_> {
    fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32) {
        let (x0, x1) = (x.clamp(0, self.width), (x + w).clamp(0, self.width));
        for y in y.max(0)..(y + h).min(self.height) {
            let row = (y * self.width) as usize;
            self.px[row + x0 as usize..row + x1 as usize].fill(color | 0xff00_0000);
        }
    }

    /// Draws a line of text between `left` and `right`.
    #[allow(clippy::too_many_arguments)]
    fn line(&mut self, text: &mut Text, s: &str, x: i32, base: i32, left: i32, right: i32, color: u32) {
        let line = text.line(s);
        for g in line.glyphs.iter().filter(|g| x as f32 + g.end >= left as f32 && x as f32 + g.start <= right as f32) {
            let Some(image) = text.glyph(g) else { continue };
            let (gx, gy) = (x + g.x + image.left, base + g.y - image.top);
            let (x0, x1) = (gx.max(left.max(0)), (gx + image.width).min(right.min(self.width)));
            for y in gy.max(0)..(gy + image.height).min(self.height) {
                let source = ((y - gy) * image.width) as usize;
                let row = (y * self.width) as usize;
                for x in x0..x1 {
                    let px = &mut self.px[row + x as usize];
                    let at = source + (x - gx) as usize;
                    if image.color {
                        let c = &image.data[at * 4..at * 4 + 4];
                        *px = blend(*px, u32::from_be_bytes([0, c[0], c[1], c[2]]), c[3]);
                    } else {
                        *px = blend(*px, color, image.data[at]);
                    }
                }
            }
        }
    }
}

fn blend(under: u32, over: u32, alpha: u8) -> u32 {
    match alpha {
        0 => under,
        255 => over | 0xff00_0000,
        a => {
            let a = a as u32 + (a as u32 >> 7);
            let mix = |mask: u32| ((under & mask) * (256 - a) + (over & mask) * a) >> 8 & mask;
            // Red and blue have room between them for the product.
            mix(0x00ff_00ff) | mix(0x0000_ff00) | 0xff00_0000
        }
    }
}

/// Paints a strip into its part of a buffer `width` pixels wide.
pub fn paint(strip: &Strip, px: &mut [u32], width: i32, row: i32, text: &mut Text) {
    let mut c = Canvas { px, width, height: strip.h };
    c.rect(0, 0, width, strip.h, strip.bg);
    let base = strip.h / 2 + ((text.ascent - text.descent) / 2.0).round() as i32;
    for item in &strip.items {
        match item {
            Item::Rect { x, y, w, h, color } => c.rect(*x, *y, *w, *h, *color),
            Item::Text { x, right, align, color, text: s, found } => {
                let room = right - x;
                if s.is_empty() || room <= 0 {
                    continue;
                }
                let line = text.line(s);
                let w = line.width.ceil() as i32;
                let dots = if w > room { text.line("...").width.ceil() as i32 } else { 0 };
                // Cut between characters, not through them.
                let limit = (room - dots) as f32;
                let fits = || line.glyphs.iter().map(|g| g.end).filter(|e| *e <= limit).fold(0.0, f32::max);
                let (start, left, end) = match align {
                    Align::Right => (right - w, *x, *right),
                    Align::End if w > room => (right - w, x + dots, *right),
                    _ if w > room => (*x, *x, x + fits().ceil() as i32),
                    _ => (*x, *x, *right),
                };
                if let Some((from, to, color)) = found
                    && let Some((a, b)) = line.extent(*from, *to)
                {
                    let a = start + a as i32;
                    let b = (start + b.ceil() as i32).min(end);
                    c.rect(a, row / 8, b - a, strip.h - row / 4, *color);
                }
                c.line(text, s, start, base, left, end, *color);
                if dots > 0 {
                    let at = if *align == Align::End { *x } else { end };
                    c.line(text, "...", at, base, at, at + dots, *color);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_stay_short() {
        let cases = [(0, "0"), (1023, "1023"), (1024, "1.0K"), (102_400, "100K"), (1 << 30, "1.0G"), (u64::MAX, "16E")];
        for (n, s) in cases {
            assert_eq!(human(n), s);
        }
    }

    #[test]
    fn blending_ends_are_exact() {
        assert_eq!(blend(0xff10_2030, 0xabcdef, 0), 0xff10_2030);
        assert_eq!(blend(0xff10_2030, 0xabcdef, 255), 0xffab_cdef);
        assert_eq!(blend(0xff00_0000, 0xffffff, 128) & 0xff, 0x80);
    }
}
