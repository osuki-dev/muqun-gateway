//! Pure-Rust 2x HiDPI SVG-to-PNG rasterizer for plugin inline fences and views.
//!
//! Pre-normalizes modern CSS custom properties (`--var: val`, `var(--var, fallback)`),
//! CSS `font: <size>px <family>` shorthands, and SVG 2 `<rect style="rx:...">` declarations
//! so zero-DOM TypeScript libraries like `pele` (Mermaid -> SVG), D3, Vega, and KaTeX
//! render crisply on Rune GPU across Linux, macOS, and Windows with zero native JS addons.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use resvg::{tiny_skia, usvg};

use super::native_media::Picture;

const MAX_SVG_BYTES: usize = 2 * 1024 * 1024;
const MAX_RASTER_DIM: f32 = 2600.0;
const MAX_RASTER_PIXELS: u64 = 8_000_000;
const TARGET_HIDPI_SCALE: f32 = 2.0;

static SYSTEM_FONTS: LazyLock<Mutex<usvg::FontdbResolver>> =
    LazyLock::new(|| Mutex::new(usvg::FontdbResolver::system()));

/// Collect `--custom-prop: value` declarations from `style="..."` attributes and `<style>` blocks.
fn collect_css_variables(svg: &str) -> HashMap<String, String> {
    let mut vars = HashMap::new();

    // 1. Scan `style="..."` and `style='...'` attribute values in document order.
    let bytes = svg.as_bytes();
    let mut idx = 0;
    while idx + 7 < bytes.len() {
        if let Some(rel) = svg[idx..].find("style=") {
            let start = idx + rel + 6;
            let Some(&quote) = bytes.get(start) else {
                break;
            };
            if quote == b'"' || quote == b'\'' {
                if let Some(end_rel) = svg[start + 1..].find(quote as char) {
                    let block = &svg[start + 1..start + 1 + end_rel];
                    harvest_decls(block, &mut vars);
                    idx = start + 1 + end_rel + 1;
                    continue;
                }
            }
            idx = start + 1;
        } else {
            break;
        }
    }

    // 2. Also scan `<style>...</style>` blocks if present.
    let mut s_idx = 0;
    while let Some(open_rel) = svg[s_idx..].find("<style") {
        let open = s_idx + open_rel;
        let Some(gt_rel) = svg[open..].find('>') else {
            break;
        };
        let body_start = open + gt_rel + 1;
        let Some(close_rel) = svg[body_start..].find("</style>") else {
            break;
        };
        let css = &svg[body_start..body_start + close_rel];
        for piece in css.split(['{', '}']) {
            harvest_decls(piece, &mut vars);
        }
        s_idx = body_start + close_rel + 8;
    }

    vars
}

fn harvest_decls(decl_list: &str, vars: &mut HashMap<String, String>) {
    for raw in decl_list.split(';') {
        let trimmed = raw.trim();
        if let Some(rest) = trimmed.strip_prefix("--") {
            if let Some((name, val)) = rest.split_once(':') {
                let key = format!("--{}", name.trim());
                let val = val.trim();
                if !val.is_empty()
                    && key
                        .bytes()
                        .skip(2)
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                {
                    vars.insert(key, val.to_owned());
                }
            }
        }
    }
}

/// Expand `var(--name)` and `var(--name, fallback)` with balanced-parenthesis scanning.
fn expand_var_once(input: &str, vars: &HashMap<String, String>) -> (String, bool) {
    let Some(first) = input.find("var(--") else {
        return (input.to_owned(), false);
    };
    let mut out = String::with_capacity(input.len());
    out.push_str(&input[..first]);
    let mut cursor = first;
    let mut changed = false;
    let bytes = input.as_bytes();

    while cursor < bytes.len() {
        let Some(rel) = input[cursor..].find("var(--") else {
            out.push_str(&input[cursor..]);
            break;
        };
        let call_start = cursor + rel;
        out.push_str(&input[cursor..call_start]);

        let inner_start = call_start + 4; // right after `var(`
        let mut depth = 1usize;
        let mut split_comma: Option<usize> = None;
        let mut pos = inner_start;
        while pos < bytes.len() && depth > 0 {
            match bytes[pos] {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                b',' if depth == 1 && split_comma.is_none() => {
                    split_comma = Some(pos);
                }
                _ => {}
            }
            pos += 1;
        }

        if depth != 0 {
            // Unclosed `var(`, copy verbatim.
            out.push_str(&input[call_start..]);
            break;
        }

        let call_end = pos; // index of closing `)`
        let (name_slice, fallback_slice) = match split_comma {
            Some(comma) => (
                input[inner_start..comma].trim(),
                Some(input[comma + 1..call_end].trim()),
            ),
            None => (input[inner_start..call_end].trim(), None),
        };

        if let Some(resolved) = vars.get(name_slice) {
            out.push_str(resolved);
            changed = true;
        } else if let Some(fb) = fallback_slice {
            out.push_str(fb);
            changed = true;
        } else {
            out.push_str(&input[call_start..=call_end]);
        }
        cursor = call_end + 1;
    }

    (out, changed)
}

/// Normalize `style="..."` declarations for `usvg` (strip `--*` definitions, expand CSS `font:`
/// shorthand into `font-size`/`font-weight`/`font-style`, and lift `rx`/`ry` onto `<rect>`).
fn normalize_element_styles(svg: &str) -> String {
    let mut out = String::with_capacity(svg.len() + 64);
    let mut cursor = 0usize;

    while let Some(lt_rel) = svg[cursor..].find('<') {
        let tag_start = cursor + lt_rel;
        out.push_str(&svg[cursor..tag_start]);

        // Skip comments / CDATA / closing tags quickly.
        if svg[tag_start..].starts_with("<!--") {
            if let Some(end_rel) = svg[tag_start..].find("-->") {
                let end = tag_start + end_rel + 3;
                out.push_str(&svg[tag_start..end]);
                cursor = end;
                continue;
            }
        }
        let Some(gt_rel) = find_tag_end(&svg[tag_start..]) else {
            out.push_str(&svg[tag_start..]);
            return out;
        };
        let tag_end = tag_start + gt_rel + 1;
        let tag = &svg[tag_start..tag_end];
        out.push_str(&rewrite_tag_style(tag));
        cursor = tag_end;
    }
    out.push_str(&svg[cursor..]);
    out
}

fn find_tag_end(s: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (i, &b) in s.as_bytes().iter().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
    }
    None
}

fn rewrite_tag_style(tag: &str) -> String {
    let Some(style_rel) = tag.find("style=") else {
        return tag.to_owned();
    };
    let val_start = style_rel + 6;
    let Some(&quote) = tag.as_bytes().get(val_start) else {
        return tag.to_owned();
    };
    if quote != b'"' && quote != b'\'' {
        return tag.to_owned();
    }
    let Some(end_rel) = tag[val_start + 1..].find(quote as char) else {
        return tag.to_owned();
    };
    let style_body = &tag[val_start + 1..val_start + 1 + end_rel];
    let is_rect =
        tag.starts_with("<rect ") || tag.starts_with("<rect\t") || tag.starts_with("<rect\n");
    let has_rx_attr = tag.contains(" rx=");
    let has_ry_attr = tag.contains(" ry=");

    let mut lifted_rx: Option<String> = None;
    let mut lifted_ry: Option<String> = None;
    let mut kept_decls: Vec<String> = Vec::new();

    for decl in style_body.split(';') {
        let d = decl.trim();
        if d.is_empty() || d.starts_with("--") {
            continue;
        }
        let Some((prop, val)) = d.split_once(':') else {
            continue;
        };
        let prop_lower = prop.trim().to_ascii_lowercase();
        let val_trimmed = val.trim();
        if val_trimmed.is_empty() {
            continue;
        }
        match prop_lower.as_str() {
            "max-width" | "height" | "width"
                if val_trimmed.ends_with('%') || val_trimmed == "auto" =>
            {
                // Browser responsive CSS sizing properties are not SVG presentation styles.
                continue;
            }
            "rx" if is_rect => {
                let num = val_trimmed.trim_end_matches("px").trim();
                if !has_rx_attr && num.parse::<f32>().is_ok() {
                    lifted_rx = Some(num.to_owned());
                }
            }
            "ry" if is_rect => {
                let num = val_trimmed.trim_end_matches("px").trim();
                if !has_ry_attr && num.parse::<f32>().is_ok() {
                    lifted_ry = Some(num.to_owned());
                }
            }
            "font" => {
                // Expand CSS `font: [style] [weight] <size>px[/lh] <family>` shorthand for `usvg`.
                for token in val_trimmed.split_whitespace() {
                    let size_part = token.split('/').next().unwrap_or(token);
                    if let Some(px) = size_part.strip_suffix("px") {
                        if px.parse::<f32>().is_ok() {
                            kept_decls.push(format!("font-size:{px}px"));
                        }
                    } else if token.eq_ignore_ascii_case("bold") {
                        kept_decls.push("font-weight:bold".into());
                    } else if token.eq_ignore_ascii_case("italic") {
                        kept_decls.push("font-style:italic".into());
                    }
                }
            }
            _ => {
                kept_decls.push(format!("{}:{}", prop.trim(), val_trimmed));
            }
        }
    }

    let mut rebuilt = String::with_capacity(tag.len() + 24);
    rebuilt.push_str(&tag[..style_rel]);
    if let Some(rx) = lifted_rx {
        rebuilt.push_str(&format!("rx=\"{rx}\" "));
    }
    if let Some(ry) = lifted_ry {
        rebuilt.push_str(&format!("ry=\"{ry}\" "));
    }
    if !kept_decls.is_empty() {
        let q = quote as char;
        rebuilt.push_str("style=");
        rebuilt.push(q);
        rebuilt.push_str(&kept_decls.join(";"));
        rebuilt.push(q);
    }
    rebuilt.push_str(&tag[val_start + 1 + end_rel + 1..]);
    rebuilt
}

/// Pre-normalize CSS variables and SVG 2 style shorthands so `usvg` renders them cleanly.
pub(super) fn normalize_svg_for_usvg(raw_svg: &str) -> String {
    let trimmed = raw_svg.trim();
    let vars = collect_css_variables(trimmed);
    let mut current = trimmed.to_owned();
    for _ in 0..8 {
        let (next, changed) = expand_var_once(&current, &vars);
        current = next;
        if !changed {
            break;
        }
    }
    normalize_element_styles(&current)
}

/// Rasterize an SVG document directly to a 2x HiDPI straight-alpha RGBA8 [`Picture`]
/// (zero PNG compression/decompression round-trip).
pub(super) fn rasterize_svg_to_picture(raw_svg: &str) -> Result<Picture, String> {
    let trimmed = raw_svg.trim();
    if trimmed.is_empty() {
        return Err("SVG document is empty".into());
    }
    if trimmed.len() > MAX_SVG_BYTES {
        return Err("SVG document exceeds 2 MiB size limit".into());
    }

    let normalized = normalize_svg_for_usvg(trimmed);
    let opt = usvg::Options {
        font_family: "sans-serif".to_owned(),
        font_size: 16.0,
        ..usvg::Options::default()
    };

    let tree = {
        let font_guard = SYSTEM_FONTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let resolvers = usvg::Resolvers {
            font: &*font_guard,
            ..usvg::Resolvers::default()
        };
        usvg::Tree::from_str(&normalized, &opt, &resolvers)
            .map_err(|e| format!("Failed to parse SVG diagram: {e}"))?
    };

    let size = tree.size();
    let logical_w = size.width().ceil().clamp(1.0, MAX_RASTER_DIM) as u32;
    let logical_h = size.height().ceil().clamp(1.0, MAX_RASTER_DIM) as u32;

    let max_scale_w = MAX_RASTER_DIM / size.width().max(1.0);
    let max_scale_h = MAX_RASTER_DIM / size.height().max(1.0);
    let max_scale_area =
        ((MAX_RASTER_PIXELS as f32) / (size.width().max(1.0) * size.height().max(1.0))).sqrt();
    let scale = TARGET_HIDPI_SCALE
        .min(max_scale_w)
        .min(max_scale_h)
        .min(max_scale_area)
        .max(0.25);

    let px_w = (size.width() * scale).ceil().max(1.0) as u32;
    let px_h = (size.height() * scale).ceil().max(1.0) as u32;

    let mut pixmap = tiny_skia::Pixmap::new(px_w, px_h)
        .ok_or_else(|| "Failed to allocate SVG raster buffer".to_string())?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );

    // Convert `tiny_skia` premultiplied RGBA8 pixels to straight-alpha RGBA8 for direct GPU upload.
    let mut rgba = Vec::with_capacity((px_w as usize) * (px_h as usize) * 4);
    for px in pixmap.pixels() {
        let c = px.demultiply();
        rgba.extend_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
    }

    Ok(Picture::from_pixels(
        px_w,
        px_h,
        rgba.into(),
        logical_w,
        logical_h,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_rasterizes_pele_css_variable_svg_at_hidpi() {
        let pele_svg = r##"<svg xmlns="http://www.w3.org/2000/svg" class="pele pele-flowchart" viewBox="0 0 629 121" width="629" height="121" style="--pele-bg:transparent;--pele-fg:#eee;--pele-surface:#234;--pele-border:#3bf;--pele-line:#9ab;--pele-radius:6px;max-width:100%;height:auto;--_bg:var(--pele-bg,#fff);--_fg:var(--pele-fg,#222);--_l:var(--pele-line,#222);--_s:var(--pele-surface,#eee);--_b:var(--pele-border,#888);color:var(--_fg);--_r:var(--pele-radius,4px);font:16px sans-serif;font-family:var(--pele-font,sans-serif)" fill="var(--_fg)"><g class="pele-edges" fill="none" stroke="var(--_l)" stroke-linecap="round"><path d="M133.79,60.4L174.79,60.4"/></g><g class="pele-nodes"><g transform="translate(70.9,60.4)"><rect x="-62.9" y="-24" width="125.79" height="48" fill="var(--_s)" stroke="var(--_b)" style="rx:var(--_r)"/><text x="0" y="5.6" text-anchor="middle">User Prompt</text></g></g></svg>"##;

        let normalized = normalize_svg_for_usvg(pele_svg);
        assert!(
            !normalized.contains("var(--"),
            "all CSS variables must be resolved: {normalized}"
        );
        assert!(
            normalized.contains("rx=\"6\""),
            "SVG 2 style rx must lift to rect attribute: {normalized}"
        );
        assert!(
            normalized.contains("font-size:16px"),
            "CSS font shorthand must expand to font-size: {normalized}"
        );

        let pic = rasterize_svg_to_picture(pele_svg).expect("pele SVG should rasterize");
        assert_eq!(pic.width, 629);
        assert_eq!(pic.height, 121);
        assert_eq!(pic.byte_len, (629 * 2) * (121 * 2) * 4);
    }
}
