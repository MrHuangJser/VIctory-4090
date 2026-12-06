use victory_core::pad::fallback_key;

use super::super::{ICONS, key_label};
use victory_formats::gfx::{Contour, Edge};

use super::{EM_PIXELS, Fonts, contours};

#[test]
fn the_host_font_outlines_every_label_character_within_its_advance() {
    let fonts = Fonts::open();
    let characters: Vec<char> = ICONS
        .iter()
        .flat_map(|(_, controls)| controls.iter())
        .filter_map(|&control| key_label(fallback_key(control)))
        .flat_map(str::chars)
        .collect();

    for character in characters {
        let glyph = fonts
            .glyph(character)
            .unwrap_or_else(|| panic!("{character}"));
        let advance = glyph.advance_ems;
        assert!(advance > 0.1 && advance < 1.5, "{character} {advance}");
        assert!(!glyph.contours.is_empty(), "{character}");
        // Ems, not the font's design units: the outline stays within
        // the pen's advance and about an em of height.
        for contour in &glyph.contours {
            for [x, y] in contour.points() {
                assert!((-0.1..=advance + 0.1).contains(&x), "{character} x {x}");
                assert!((-0.4..=1.2).contains(&y), "{character} y {y}");
            }
        }
    }
}

fn fixed(pixels: i32) -> [u8; 4] {
    (pixels << 16).to_le_bytes()
}

fn point(x: i32, y: i32) -> Vec<u8> {
    [fixed(x), fixed(y)].concat()
}

#[test]
fn a_polygon_of_a_line_and_a_spline_is_closed_back_to_its_start() {
    let em = EM_PIXELS;
    let mut bytes = Vec::new();
    // One polygon: 16 header bytes, a line record of one point and a
    // spline record of three points.
    bytes.extend(56u32.to_le_bytes());
    bytes.extend(24u32.to_le_bytes());
    bytes.extend(point(0, 0));
    bytes.extend([1, 0, 1, 0]);
    bytes.extend(point(em, 0));
    bytes.extend([2, 0, 3, 0]);
    bytes.extend(point(em, em));
    bytes.extend(point(0, em));
    bytes.extend(point(0, em / 2));

    assert_eq!(
        contours(&bytes),
        Some(vec![Contour {
            start: [0.0, 0.0],
            edges: vec![
                Edge::Line([1.0, 0.0]),
                Edge::Curve {
                    control: [1.0, 1.0],
                    to: [0.5, 1.0]
                },
                Edge::Curve {
                    control: [0.0, 1.0],
                    to: [0.0, 0.5]
                },
                Edge::Line([0.0, 0.0]),
            ],
        }])
    );
}

#[test]
fn a_record_past_the_buffer_is_refused() {
    let mut bytes = Vec::new();
    bytes.extend(64u32.to_le_bytes());
    bytes.extend(24u32.to_le_bytes());
    bytes.extend(point(0, 0));

    assert_eq!(contours(&bytes), None);
}

#[test]
fn a_curve_count_past_its_polygon_is_refused() {
    // The first polygon's line names two points and holds one; the
    // second point would be the next polygon's header.
    let mut bytes = Vec::new();
    bytes.extend(28u32.to_le_bytes());
    bytes.extend(24u32.to_le_bytes());
    bytes.extend(point(0, 0));
    bytes.extend([1, 0, 2, 0]);
    bytes.extend(point(1, 1));
    bytes.extend(16u32.to_le_bytes());
    bytes.extend(24u32.to_le_bytes());
    bytes.extend(point(0, 0));

    assert_eq!(contours(&bytes), None);
}
