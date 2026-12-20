//! Kitty's branch drawing characters are terminal graphics, not Nerd Font icons.
//! Render them in cell coordinates, including on viewers without local fonts.
//! Character definitions: https://github.com/kovidgoyal/kitty/pull/7681 and /7805.

use rune::{canvas_with, Color, El, LineCap, Path, Shape};
use std::f32::consts::TAU;

pub(super) fn glyph(text: &str, fg: Color) -> Option<El> {
    let mut chars = text.chars();
    let cp = chars.next()? as u32;
    if chars.next().is_some() || !(0xf5d0..=0xf60d).contains(&cp) {
        return None;
    }
    Some(
        canvas_with(move |[w, h], _| shape(cp, w, h, fg))
            .w_full()
            .h_full(),
    )
}

fn shape(cp: u32, w: f32, h: f32, fg: Color) -> Shape {
    let mut out = Shape::new();
    if w <= 0.0 || h <= 0.0 {
        return out;
    }
    let (cx, cy) = (w / 2.0, h / 2.0);
    let stroke = (w / 8.0).max(0.75).min(w.min(h) / 4.0);
    if cp >= 0xf5ee {
        // Node pairs are filled (merge) then hollow (commit). Edge masks use
        // U/R/D/L bits; their encoding follows the branch character set.
        let edges =
            [0, 2, 8, 10, 4, 1, 5, 6, 12, 3, 9, 7, 13, 14, 11, 15][((cp - 0xf5ee) / 2) as usize];
        let r = w.min(h) * 0.4;
        for (bit, edge, rim) in [
            (1, [cx, 0.0], [cx, cy - r]),
            (2, [w, cy], [cx + r, cy]),
            (4, [cx, h], [cx, cy + r]),
            (8, [0.0, cy], [cx - r, cy]),
        ] {
            if edges & bit != 0 {
                out = out.segment(edge, rim, stroke, LineCap::Butt, fg);
            }
        }
        let circle = Path::arc([cx, cy], r, 0.0, TAU).close();
        return if cp.is_multiple_of(2) {
            out.fill_path(&circle, fg)
        } else {
            out.stroke_path(&circle, stroke, LineCap::Butt, fg)
        };
    }
    if (0xf5d2..=0xf5d5).contains(&cp) {
        let vertical = cp >= 0xf5d4;
        let length = if vertical { h } else { w };
        let steps = length.ceil() as usize;
        for i in 0..steps {
            let a = i as f32 * length / steps as f32;
            let b = (i + 1) as f32 * length / steps as f32;
            let t = (i as f32 + 0.5) / steps as f32;
            let alpha = if cp.is_multiple_of(2) { 1.0 - t } else { t };
            let rect = if vertical {
                [cx - stroke / 2.0, a, stroke, b - a]
            } else {
                [a, cy - stroke / 2.0, b - a, stroke]
            };
            out = out.rect(rect, fg.alpha(fg.a * alpha));
        }
        return out;
    }
    // Straight strokes and rounded corner arms: H/V/UR/UL/DR/DL.
    let parts = match cp {
        0xf5d0 => 1,
        0xf5d1 => 2,
        0xf5d6 => 16,
        0xf5d7 => 32,
        0xf5d8 => 4,
        0xf5d9 => 8,
        0xf5da => 2 | 4,
        0xf5db => 2 | 16,
        0xf5dc => 4 | 16,
        0xf5dd => 2 | 8,
        0xf5de => 2 | 32,
        0xf5df => 8 | 32,
        0xf5e0 => 1 | 32,
        0xf5e1 => 1 | 16,
        0xf5e2 => 16 | 32,
        0xf5e3 => 1 | 8,
        0xf5e4 => 1 | 4,
        0xf5e5 => 4 | 8,
        0xf5e6 => 2 | 4 | 8,
        0xf5e7 => 2 | 16 | 32,
        0xf5e8 => 1 | 8 | 32,
        0xf5e9 => 1 | 4 | 16,
        0xf5ea => 2 | 8 | 16,
        0xf5eb => 2 | 4 | 32,
        0xf5ec => 1 | 8 | 16,
        0xf5ed => 1 | 4 | 32,
        _ => return out,
    };
    if parts & 1 != 0 {
        out = out.segment([0.0, cy], [w, cy], stroke, LineCap::Butt, fg);
    }
    if parts & 2 != 0 {
        out = out.segment([cx, 0.0], [cx, h], stroke, LineCap::Butt, fg);
    }
    for (bit, dx, dy) in [
        (4, 1.0, -1.0),
        (8, -1.0, -1.0),
        (16, 1.0, 1.0),
        (32, -1.0, 1.0),
    ] {
        if parts & bit == 0 {
            continue;
        }
        let r = cx.min(cy);
        let path = Path::new()
            .move_to([cx, cy + dy * cy])
            .line_to([cx, cy + dy * r])
            .quad_to([cx, cy], [cx + dx * r, cy])
            .line_to([cx + dx * cx, cy]);
        out = out.stroke_path(&path, stroke, LineCap::Butt, fg);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::{
        engine::{Colors, Engine, Size},
        grid::Rgb,
    };
    use rune::shape::Op;

    #[test]
    fn lazygit_graph_survives_emulation_and_renders_without_font_glyphs() {
        let mut engine = Engine::new(
            Size {
                cols: 80,
                rows: 4,
                cell_w: 8,
                cell_h: 18,
            },
            Colors {
                fg: Rgb(30, 30, 30),
                bg: Rgb(250, 250, 250),
                cursor: Rgb(30, 30, 30),
                selection: Rgb(100, 100, 100),
                ansi: [Rgb(30, 30, 30); 16],
            },
        )
        .unwrap();
        let graph: String = (0xf5d0..=0xf60d).filter_map(char::from_u32).collect();
        let line = format!("ry {graph} end");
        engine.feed(line.as_bytes());
        let frame = engine.frame().unwrap().unwrap();
        assert_eq!(frame.grid[0].plain_text().trim_end(), line);
        let runs: Vec<_> = frame.grid[0]
            .runs
            .iter()
            .filter(|r| glyph(&r.text, Color::WHITE).is_some())
            .collect();
        assert_eq!(
            runs.len(),
            graph.chars().count(),
            "each branch cell must reach the graphic renderer independently"
        );
        for (i, run) in runs.iter().enumerate() {
            assert_eq!((run.col, run.cells), (3 + i as u16, 1));
            for (w, h) in [(8.0, 18.0), (10.5, 23.0)] {
                assert!(
                    !shape(run.text.chars().next().unwrap() as u32, w, h, Color::WHITE).is_empty()
                );
            }
        }
        assert!(glyph("ry", Color::WHITE).is_none());
        assert!(
            glyph("\u{f0718}", Color::WHITE).is_none(),
            "ordinary Nerd icons still use the font"
        );
    }

    #[test]
    fn commit_chain_has_connected_edges_and_hollow_centers() {
        for (cp, up, down) in [
            (0xf5f7, false, true),
            (0xf5fb, true, true),
            (0xf5f9, true, false),
        ] {
            let drawing = shape(cp, 8.0, 18.0, Color::WHITE);
            let ends: Vec<_> = drawing
                .ops
                .iter()
                .filter_map(|op| match op {
                    Op::Segment { a, .. } => Some(*a),
                    _ => None,
                })
                .collect();
            assert_eq!(ends.contains(&[4.0, 0.0]), up);
            assert_eq!(ends.contains(&[4.0, 18.0]), down);
            assert!(drawing
                .ops
                .iter()
                .any(|op| matches!(op, Op::Stroke { closed: true, .. })));
            assert!(!drawing
                .ops
                .iter()
                .any(|op| matches!(op, Op::Fill { .. } | Op::FillCompound { .. })));
        }
        let merge = shape(0xf60c, 8.0, 18.0, Color::WHITE);
        assert_eq!(
            merge
                .ops
                .iter()
                .filter(|op| matches!(op, Op::Segment { .. }))
                .count(),
            4
        );
        assert!(merge
            .ops
            .iter()
            .any(|op| matches!(op, Op::Fill { .. } | Op::FillCompound { .. })));
    }
}
