//! A single line of editable text.

#[derive(Clone, Debug, Default)]
pub struct Line {
    pub text: String,
    /// Byte offset of the caret.
    pub caret: usize,
    /// Text an input method is still composing, shown at the caret.
    pub preedit: String,
}

impl Line {
    pub fn new(text: impl Into<String>) -> Line {
        let text = text.into();
        Line { caret: text.len(), text, preedit: String::new() }
    }

    pub fn set(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.caret = self.text.len();
    }

    pub fn insert(&mut self, s: &str) {
        let s: String = s.chars().filter(|c| !c.is_control()).collect();
        self.text.insert_str(self.caret, &s);
        self.caret += s.len();
    }

    fn before(&self) -> usize {
        self.text[..self.caret].char_indices().next_back().map_or(0, |(i, _)| i)
    }

    fn after(&self) -> usize {
        self.text[self.caret..].chars().next().map_or(self.caret, |c| self.caret + c.len_utf8())
    }

    pub fn left(&mut self) {
        self.caret = self.before();
    }

    pub fn right(&mut self) {
        self.caret = self.after();
    }

    pub fn home(&mut self) {
        self.caret = 0;
    }

    pub fn end(&mut self) {
        self.caret = self.text.len();
    }

    fn cut_back_to(&mut self, start: usize) {
        self.text.replace_range(start..self.caret, "");
        self.caret = start;
    }

    pub fn backspace(&mut self) {
        self.cut_back_to(self.before());
    }

    pub fn delete(&mut self) {
        self.text.replace_range(self.caret..self.after(), "");
    }

    pub fn delete_to_start(&mut self) {
        self.cut_back_to(0);
    }

    pub fn delete_to_end(&mut self) {
        self.text.truncate(self.caret);
    }

    pub fn delete_word(&mut self) {
        let head = self.text[..self.caret].trim_end_matches([' ', '/']);
        self.cut_back_to(head.rfind([' ', '/']).map_or(0, |i| i + 1));
    }

    /// Deletes what an input method asks for, in bytes around the caret.
    pub fn delete_around(&mut self, before: usize, after: usize) {
        let start = self.caret.saturating_sub(before);
        let end = (self.caret + after).min(self.text.len());
        if self.text.is_char_boundary(start) && self.text.is_char_boundary(end) {
            self.text.replace_range(start..end, "");
            self.caret = start;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_multibyte_text() {
        let mut l = Line::new("日本 go");
        l.delete_word();
        assert_eq!(l.text, "日本 ");
        l.left();
        l.backspace();
        l.insert("x\n");
        assert_eq!((l.text.as_str(), l.caret), ("日x ", 4));
        l.home();
        l.delete();
        assert_eq!(l.text, "x ");
    }
}
