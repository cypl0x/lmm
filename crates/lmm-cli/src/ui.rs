//! Terminal presentation.
//!
//! Two rules shape everything here:
//!
//! 1. **Colour is an enhancement, never the message.** Every line must read
//!    correctly through `| cat`, in a pipe, or on a dumb terminal. Colour is
//!    suppressed when stdout is not a TTY, and when `NO_COLOR` is set.
//! 2. **Alignment is computed, not guessed.** Column widths come from the data,
//!    and are measured in display width rather than bytes, so a peer label with
//!    CJK characters or an emoji does not shear the table.

use std::fmt::Write as _;
use std::io::IsTerminal;

/// ANSI styling, resolved once against the actual output stream.
#[derive(Debug, Clone, Copy)]
pub struct Style {
    enabled: bool,
}

impl Style {
    /// Decide whether to colour, honouring the surrounding environment.
    pub fn detect() -> Self {
        // NO_COLOR is a cross-tool convention: any value means "do not".
        if std::env::var_os("NO_COLOR").is_some() {
            return Self { enabled: false };
        }
        if std::env::var("TERM").map(|t| t == "dumb").unwrap_or(false) {
            return Self { enabled: false };
        }
        Self {
            enabled: std::io::stdout().is_terminal(),
        }
    }

    pub fn plain() -> Self {
        Self { enabled: false }
    }

    fn wrap(&self, code: &str, s: &str) -> String {
        if self.enabled {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }

    pub fn bold(&self, s: &str) -> String {
        self.wrap("1", s)
    }
    pub fn dim(&self, s: &str) -> String {
        self.wrap("2", s)
    }
    pub fn green(&self, s: &str) -> String {
        self.wrap("32", s)
    }
    pub fn yellow(&self, s: &str) -> String {
        self.wrap("33", s)
    }
    pub fn red(&self, s: &str) -> String {
        self.wrap("31", s)
    }
    pub fn cyan(&self, s: &str) -> String {
        self.wrap("36", s)
    }
}

/// Display width of a string, ignoring ANSI escapes.
///
/// Table alignment must be computed on what the terminal will actually show:
/// counting bytes breaks on any non-ASCII text, and counting `chars()` breaks
/// on wide CJK glyphs and emoji.
pub fn display_width(s: &str) -> usize {
    let mut width = 0usize;
    let mut chars = s.chars().peekable();

    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // Skip a CSI sequence: ESC [ ... final-byte.
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        width += char_width(c);
    }
    width
}

/// Columns a single character occupies.
fn char_width(c: char) -> usize {
    let cp = c as u32;
    match cp {
        // Combining marks attach to the previous glyph.
        0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x20D0..=0x20FF | 0xFE00..=0xFE0F => 0,
        // Zero-width joiner and friends.
        0x200B..=0x200F | 0x2060..=0x2064 => 0,
        // Ranges that render double-width in a terminal: CJK, Hangul,
        // fullwidth forms, and most emoji.
        0x1100..=0x115F
        | 0x2E80..=0x303E
        | 0x3041..=0x33FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE6F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1F64F
        | 0x1F900..=0x1F9FF
        | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

/// Pad `s` on the right to `width` display columns.
pub fn pad(s: &str, width: usize) -> String {
    let w = display_width(s);
    let mut out = s.to_string();
    for _ in w..width {
        out.push(' ');
    }
    out
}

/// A column-aligned table.
///
/// Widths are derived from the content, so no caller has to hardcode a number
/// that will be wrong the first time a value gets longer.
pub struct Table {
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
    style: Style,
    /// Column count for a headerless table, which has no headers to count.
    columns: usize,
}

impl Table {
    pub fn new(style: Style, headers: impl IntoIterator<Item = impl Into<String>>) -> Self {
        let headers: Vec<String> = headers.into_iter().map(Into::into).collect();
        Self {
            columns: headers.len(),
            headers,
            rows: Vec::new(),
            style,
        }
    }

    /// A table with no header row, for key/value listings.
    ///
    /// An empty header would still render as a blank line, which reads as a
    /// stray gap rather than as structure.
    pub fn keyvalue(style: Style) -> Self {
        Self {
            headers: Vec::new(),
            rows: Vec::new(),
            style,
            columns: 2,
        }
    }

    pub fn row(&mut self, cells: impl IntoIterator<Item = impl Into<String>>) -> &mut Self {
        self.rows.push(cells.into_iter().map(Into::into).collect());
        self
    }

    pub fn render(&self) -> String {
        let cols = self.columns;
        let mut widths: Vec<usize> = if self.headers.is_empty() {
            vec![0; cols]
        } else {
            self.headers.iter().map(|h| display_width(h)).collect()
        };

        for row in &self.rows {
            for (i, cell) in row.iter().enumerate().take(cols) {
                widths[i] = widths[i].max(display_width(cell));
            }
        }

        let mut out = String::new();

        // Header, dimmed so the data reads as the content. Skipped entirely for
        // key/value tables, where a blank line would look like a stray gap.
        if !self.headers.is_empty() {
            let header: Vec<String> = self
                .headers
                .iter()
                .enumerate()
                .map(|(i, h)| pad(h, widths[i]))
                .collect();
            let _ = writeln!(out, "{}", self.style.dim(header.join("  ").trim_end()));
        }

        for row in &self.rows {
            let cells: Vec<String> = row
                .iter()
                .enumerate()
                .take(cols)
                .map(|(i, c)| {
                    // The final column needs no padding, which keeps trailing
                    // whitespace out of piped output.
                    if i + 1 == cols {
                        c.clone()
                    } else {
                        pad(c, widths[i])
                    }
                })
                .collect();
            let _ = writeln!(out, "{}", cells.join("  ").trim_end());
        }

        out
    }
}

/// Format a byte count for humans.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut value = bytes as f64;
    let mut unit = 0;

    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }

    if unit == 0 {
        format!("{bytes} B")
    } else if value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else if value >= 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

/// Format a duration compactly: `1.2s`, `3m 4s`, `2h 5m`.
pub fn format_duration(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    if secs < 1 {
        return format!("{}ms", d.as_millis());
    }
    if secs < 60 {
        return format!("{:.1}s", d.as_secs_f64());
    }
    if secs < 3600 {
        return format!("{}m {}s", secs / 60, secs % 60);
    }
    format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
}

/// Format an age as "how long ago".
pub fn format_age(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    match secs {
        0..=4 => "just now".to_string(),
        5..=59 => format!("{secs}s ago"),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86399 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styling_is_inert_when_disabled() {
        let s = Style::plain();
        // Piped output must be free of escape codes.
        assert_eq!(s.bold("hello"), "hello");
        assert_eq!(s.red("error"), "error");
        assert!(!s.green("ok").contains('\x1b'));
    }

    #[test]
    fn display_width_ignores_ansi_escapes() {
        let styled = "\x1b[1mhello\x1b[0m";
        assert_eq!(display_width(styled), 5);
        assert_eq!(display_width("plain"), 5);
    }

    #[test]
    fn display_width_accounts_for_wide_glyphs() {
        // Byte length and char count both give the wrong answer here; only
        // display width aligns a table correctly.
        assert_eq!("世界".len(), 6);
        assert_eq!("世界".chars().count(), 2);
        assert_eq!(display_width("世界"), 4);

        assert_eq!(display_width("café"), 4);
    }

    #[test]
    fn tables_align_to_the_widest_cell() {
        let mut t = Table::new(Style::plain(), ["PEER", "SYSTEM"]);
        t.row(["a-very-long-peer-name", "x86_64-linux"]);
        t.row(["short", "aarch64-darwin"]);

        let rendered = t.render();
        let lines: Vec<_> = rendered.lines().collect();

        // The SYSTEM column must start at the same offset on every row.
        let col = lines[0].find("SYSTEM").unwrap();
        assert!(lines[1][col..].starts_with("x86_64-linux"));
        assert!(lines[2][col..].starts_with("aarch64-darwin"));
    }

    #[test]
    fn tables_stay_aligned_with_wide_characters() {
        let mut t = Table::new(Style::plain(), ["LABEL", "STATE"]);
        t.row(["日本語のホスト", "building"]);
        t.row(["ascii-host", "idle"]);

        let rendered = t.render();
        let lines: Vec<_> = rendered.lines().collect();

        // Both data rows must put STATE at the same display column.
        let width_before = |line: &str| {
            let idx = line.rfind("  ").unwrap();
            display_width(&line[..idx])
        };
        assert_eq!(width_before(lines[1]), width_before(lines[2]));
    }

    #[test]
    fn table_output_has_no_trailing_whitespace() {
        // Trailing spaces are noise in a pipe and in a diff.
        let mut t = Table::new(Style::plain(), ["A", "B"]);
        t.row(["long-value", "x"]);
        t.row(["s", "y"]);

        for line in t.render().lines() {
            assert_eq!(line, line.trim_end(), "trailing whitespace in {line:?}");
        }
    }

    #[test]
    fn formats_byte_counts_readably() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.00 KiB");
        assert_eq!(format_bytes(1536), "1.50 KiB");
        assert_eq!(format_bytes(20 << 20), "20.0 MiB");
        assert_eq!(format_bytes(500 << 20), "500 MiB");
        assert_eq!(format_bytes(4u64 << 30), "4.00 GiB");
    }

    #[test]
    fn formats_durations_at_an_appropriate_precision() {
        use std::time::Duration;
        assert_eq!(format_duration(Duration::from_millis(250)), "250ms");
        assert_eq!(format_duration(Duration::from_millis(1200)), "1.2s");
        assert_eq!(format_duration(Duration::from_secs(90)), "1m 30s");
        assert_eq!(format_duration(Duration::from_secs(7500)), "2h 5m");
    }

    #[test]
    fn formats_ages_conversationally() {
        use std::time::Duration;
        assert_eq!(format_age(Duration::from_secs(2)), "just now");
        assert_eq!(format_age(Duration::from_secs(30)), "30s ago");
        assert_eq!(format_age(Duration::from_secs(300)), "5m ago");
        assert_eq!(format_age(Duration::from_secs(7200)), "2h ago");
        assert_eq!(format_age(Duration::from_secs(172800)), "2d ago");
    }

    #[test]
    fn keyvalue_tables_have_no_header_line() {
        // An empty header row would render as a blank line, reading as a
        // stray gap rather than as structure.
        let mut t = Table::keyvalue(Style::plain());
        t.row(["System", "x86_64-linux"]);
        t.row(["Cores", "12"]);

        let rendered = t.render();
        assert!(rendered.starts_with("System"), "got: {rendered:?}");
        assert_eq!(rendered.lines().count(), 2);
    }

    #[test]
    fn padding_uses_display_width_not_byte_length() {
        assert_eq!(display_width(&pad("世界", 6)), 6);
        assert_eq!(display_width(&pad("ab", 6)), 6);
        // Content longer than the target is never truncated.
        assert_eq!(pad("toolong", 3), "toolong");
    }
}
