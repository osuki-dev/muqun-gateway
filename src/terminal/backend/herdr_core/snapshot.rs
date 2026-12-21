//! Normalises `herdr-core`'s `terminal.attach` (`observe: true`) initial VT paint
//! into the line-oriented snapshot format Gateway serves on `read_pane` and
//! `stream_pane`.
//!
//! `terminal.read` strips all ANSI attributes, cursor positions, and trailing
//! spaces from every line, making typed trailing spaces invisible to both the
//! active mobile terminal caret and other viewers watching the SSE stream.
//! An `observe: true` attach never resizes or steals focus, and its initial
//! paint carries scrollback, live screen rows (including trailing spaces and
//! SGR/OSC-8 styling), and the exact 1-based cursor coordinates.
//!
//! Used only by the Unix terminal paths; unused off Unix.
#![cfg_attr(not(unix), allow(dead_code))]

use unicode_width::UnicodeWidthChar;

use crate::terminal::backend::{OutputFormat, OutputSource};

const CLEAR_HOME: &str = "\x1b[H\x1b[2J";

/// Convert raw initial-paint bytes from a `herdr-core` observer attach into a
/// newline-separated snapshot (`OutputFormat::Ansi` or `OutputFormat::Text`).
pub(crate) fn format_observed_paint(
    raw: &[u8],
    format: OutputFormat,
    source: OutputSource,
    max_lines: Option<usize>,
) -> String {
    let keep_ansi = matches!(format, OutputFormat::Ansi);
    let text = String::from_utf8_lossy(raw);
    let sections: Vec<&str> = text.split(CLEAR_HOME).collect();

    let (scrollback_raw, screen_raw) = match sections.as_slice() {
        [] => ("", ""),
        [only] => ("", *only),
        [_, screen] => ("", *screen),
        [_, scrollback, .., screen] => (*scrollback, *screen),
    };

    let mut screen = parse_screen_section(screen_raw, keep_ansi);
    apply_cursor(&mut screen, keep_ansi);

    let mut all = if !screen.alt_screen
        && !matches!(source, OutputSource::Visible)
        && !scrollback_raw.is_empty()
    {
        parse_scrollback_section(scrollback_raw, keep_ansi)
    } else {
        Vec::new()
    };
    all.extend(screen.lines);

    if let Some(limit) = max_lines {
        if all.len() > limit {
            let drop_count = all.len() - limit;
            all.drain(..drop_count);
        }
    }

    all.join("\n")
}

struct ParsedScreen {
    lines: Vec<String>,
    /// 1-based `(row, col)` within the live screen.
    cursor: Option<(usize, usize)>,
    cursor_visible: bool,
    alt_screen: bool,
}

fn parse_scrollback_section(section: &str, keep_ansi: bool) -> Vec<String> {
    // herdr-core terminates each scrollback row with `\r\n` and then appends
    // `rows` bare `\n` feeds to push those lines above the viewport before the
    // second `ESC[H ESC[2J`. Stripping trailing `\n` stops at the final row's
    // `\r`, preserving any blank scrollback rows above it verbatim.
    let without_feeds = section.trim_end_matches('\n');
    let Some(body) = without_feeds.strip_suffix('\r') else {
        return Vec::new();
    };
    body.split("\r\n")
        .map(|row| clean_inline_segment(row, keep_ansi))
        .collect()
}

fn parse_screen_section(section: &str, keep_ansi: bool) -> ParsedScreen {
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_trailer = false;
    let mut cursor: Option<(usize, usize)> = None;
    let mut cursor_visible = true;
    let mut alt_screen = false;

    let bytes = section.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            0x18 => {
                // CAN: resets any partial sequence at the start of a stream.
                i += 1;
            }
            b'\r' => {
                if bytes.get(i + 1) == Some(&b'\n') {
                    if !in_trailer {
                        lines.push(std::mem::take(&mut current));
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            b'\n' => {
                if !in_trailer {
                    lines.push(std::mem::take(&mut current));
                }
                i += 1;
            }
            0x1b => {
                let Some(&next) = bytes.get(i + 1) else {
                    break;
                };
                match next {
                    b'[' => {
                        let params_start = i + 2;
                        let mut end = params_start;
                        while end < bytes.len() && (0x20..=0x3f).contains(&bytes[end]) {
                            end += 1;
                        }
                        let Some(&final_byte) = bytes.get(end) else {
                            break;
                        };
                        let params = &section[params_start..end];
                        match final_byte {
                            b'h' if matches!(params, "?1049" | "?1047" | "?47") => {
                                alt_screen = true;
                                lines.clear();
                                current.clear();
                                in_trailer = false;
                                cursor = None;
                            }
                            b'l' if params == "?25" => {
                                cursor_visible = false;
                            }
                            b'h' if params == "?25" => {
                                cursor_visible = true;
                            }
                            b'H' | b'f' => {
                                if params.is_empty() {
                                    // `ESC[H` concludes herdr-core's tab-stop preamble
                                    // immediately before row 1 of the live screen.
                                    lines.clear();
                                    current.clear();
                                    in_trailer = false;
                                    cursor = None;
                                } else if let Some((r, c)) = parse_cursor_pair(params) {
                                    if lines.is_empty() && current.is_empty() && (r, c) == (1, 1) {
                                        // Could be an empty screen's final cursor or a pre-1049h home.
                                        cursor = Some((1, 1));
                                    } else {
                                        cursor = Some((r.max(1), c.max(1)));
                                        in_trailer = true;
                                    }
                                }
                            }
                            b'm' if !in_trailer && keep_ansi => {
                                current.push_str(&section[i..=end]);
                            }
                            _ => {}
                        }
                        i = end + 1;
                    }
                    b']' | b'P' | b'^' | b'_' => {
                        let payload_start = i + 2;
                        let (payload_end, after) = find_string_terminator(bytes, payload_start);
                        if next == b']'
                            && !in_trailer
                            && keep_ansi
                            && section[payload_start..payload_end].starts_with("8;")
                        {
                            current.push_str("\x1b]");
                            current.push_str(&section[payload_start..payload_end]);
                            current.push_str("\x1b\\");
                        }
                        i = after;
                    }
                    b'('..=b'/' => {
                        i = (i + 3).min(bytes.len());
                    }
                    _ => {
                        i += 2;
                    }
                }
            }
            b if b < 0x20 && b != b'\t' => {
                i += 1;
            }
            _ => {
                let ch = section[i..].chars().next().unwrap_or('\u{fffd}');
                if !in_trailer {
                    current.push(ch);
                }
                i += ch.len_utf8();
            }
        }
    }

    if !lines.is_empty() || !current.is_empty() {
        lines.push(current);
    }

    ParsedScreen {
        lines,
        cursor,
        cursor_visible,
        alt_screen,
    }
}

fn apply_cursor(screen: &mut ParsedScreen, keep_ansi: bool) {
    let Some((row_1, col_1)) = screen.cursor else {
        return;
    };
    let cr = row_1.saturating_sub(1);
    let cc = col_1.saturating_sub(1);

    if screen.lines.is_empty() && cr == 0 && cc == 0 {
        if !screen.cursor_visible && keep_ansi {
            screen.lines.push("\x1b[?25l".to_owned());
        }
        return;
    }

    if screen.lines.len() <= cr {
        screen.lines.resize_with(cr + 1, String::new);
    }

    let width = visible_display_width(&screen.lines[cr]);
    if cc > width {
        if keep_ansi && has_active_sgr(&screen.lines[cr]) {
            screen.lines[cr].push_str("\x1b[0m");
        }
        screen.lines[cr].extend(std::iter::repeat_n(' ', cc - width));
    } else if keep_ansi
        && cr > 0
        && cr + 1 == screen.lines.len()
        && screen.lines[cr].is_empty()
        && cc == 0
    {
        // Prevent downstream newline splitters that drop a trailing empty string
        // from collapsing an active empty cursor line back onto the line above.
        screen.lines[cr].push_str("\x1b[0m");
    }

    if !keep_ansi || screen.lines.is_empty() {
        return;
    }

    let last_row = screen.lines.len() - 1;
    let last_width = visible_display_width(&screen.lines[last_row]);
    let needs_up = cr < last_row;
    let needs_col = needs_up || cc != last_width;

    if (needs_up || needs_col || !screen.cursor_visible) && has_active_sgr(&screen.lines[last_row])
    {
        screen.lines[last_row].push_str("\x1b[0m");
    }
    if needs_up {
        screen.lines[last_row].push_str(&format!("\x1b[{}A", last_row - cr));
    }
    if needs_col {
        screen.lines[last_row].push_str(&format!("\x1b[{}G", cc + 1));
    }
    if !screen.cursor_visible {
        screen.lines[last_row].push_str("\x1b[?25l");
    }
}

fn clean_inline_segment(segment: &str, keep_ansi: bool) -> String {
    let mut out = String::with_capacity(segment.len());
    let bytes = segment.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            let Some(&next) = bytes.get(i + 1) else {
                break;
            };
            match next {
                b'[' => {
                    let mut end = i + 2;
                    while end < bytes.len() && (0x20..=0x3f).contains(&bytes[end]) {
                        end += 1;
                    }
                    if let Some(&final_byte) = bytes.get(end) {
                        if final_byte == b'm' && keep_ansi {
                            out.push_str(&segment[i..=end]);
                        }
                        i = end + 1;
                    } else {
                        break;
                    }
                }
                b']' | b'P' | b'^' | b'_' => {
                    let payload_start = i + 2;
                    let (payload_end, after) = find_string_terminator(bytes, payload_start);
                    if next == b']'
                        && keep_ansi
                        && segment[payload_start..payload_end].starts_with("8;")
                    {
                        out.push_str("\x1b]");
                        out.push_str(&segment[payload_start..payload_end]);
                        out.push_str("\x1b\\");
                    }
                    i = after;
                }
                b'('..=b'/' => {
                    i = (i + 3).min(bytes.len());
                }
                _ => {
                    i += 2;
                }
            }
        } else if bytes[i] < 0x20 && bytes[i] != b'\t' {
            i += 1;
        } else {
            let ch = segment[i..].chars().next().unwrap_or('\u{fffd}');
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn find_string_terminator(bytes: &[u8], start: usize) -> (usize, usize) {
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == 0x07 {
            return (i, i + 1);
        }
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
            return (i, i + 2);
        }
        i += 1;
    }
    (bytes.len(), bytes.len())
}

fn parse_cursor_pair(params: &str) -> Option<(usize, usize)> {
    let mut parts = params.split(';');
    let row = parts.next()?.parse::<usize>().ok()?;
    let col = parts.next().unwrap_or("1").parse::<usize>().ok()?;
    Some((row, col))
}

fn visible_display_width(line: &str) -> usize {
    let plain = clean_inline_segment(line, false);
    let mut col = 0usize;
    for ch in plain.chars() {
        if ch == '\t' {
            col = ((col / 8) + 1) * 8;
        } else {
            col += UnicodeWidthChar::width(ch).unwrap_or(0);
        }
    }
    col
}

fn has_active_sgr(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut active = false;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'[') {
            let params_start = i + 2;
            let mut end = params_start;
            while end < bytes.len() && (0x20..=0x3f).contains(&bytes[end]) {
                end += 1;
            }
            if bytes.get(end) == Some(&b'm') {
                let params = &line[params_start..end];
                active = !matches!(params, "" | "0");
            }
            i = (end + 1).min(bytes.len());
        } else {
            i += 1;
        }
    }
    active
}
