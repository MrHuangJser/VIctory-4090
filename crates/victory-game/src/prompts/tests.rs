use std::cell::Cell;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use victory_core::pad::{PadControl, VK_BACK, VK_RETURN, fallback_key};
use victory_formats::gfx::{Contour, Edge, Point};

use super::fixtures::{
    DEFINE_SHAPE_3, PLACE_OBJECT_3, SHOW_FRAME, icon_movie, known_icons, mask, parts, picture,
    place, tag,
};
use super::{Glyph, ICONS, Refusal, controls, icon_number, input_labels, key_caps, key_label, label};

#[test]
fn look_prompts_match_the_stock_controls() {
    use PadControl as C;
    let move_right_stick = [C::RightStickUp, C::RightStickLeft];
    assert_eq!(input_labels(&move_right_stick), Some(vec!["I", "J"]));
    assert_eq!(input_labels(&[C::RightStick]), Some(vec!["H"]));
}

/// A square half an em wide on the baseline, clockwise with y up.
fn square(_: char) -> Option<Glyph> {
    Some(Glyph {
        contours: vec![Contour {
            start: [0.0, 0.0],
            edges: [[0.0, 0.5], [0.5, 0.5], [0.5, 0.0], [0.0, 0.0]]
                .map(Edge::Line)
                .to_vec(),
        }],
        advance_ems: 0.6,
    })
}

/// A square glyph for each character of `text`.
fn squares(text: &str) -> HashMap<char, Glyph> {
    text.chars()
        .filter_map(|character| Some((character, square(character)?)))
        .collect()
}

/// `movie` with `tag` as its first tag, after its 13-byte header.
fn with_first_tag(movie: &[u8], tag: &[u8]) -> Vec<u8> {
    let mut bytes = [&movie[..13], tag, &movie[13..]].concat();
    let len = u32::try_from(bytes.len()).unwrap().to_le_bytes();
    bytes[4..8].copy_from_slice(&len);
    bytes
}

/// The tags of a fixture movie (all with long headers) after its
/// 13-byte header: code and body.
fn fixture_tags(movie: &[u8]) -> Vec<(u16, &[u8])> {
    let mut found = Vec::new();
    let mut at = 13;
    while at < movie.len() {
        let code = u16::from_le_bytes([movie[at], movie[at + 1]]) >> 6;
        let len = u32::from_le_bytes(movie[at + 2..at + 6].try_into().unwrap());
        let end = at + 6 + usize::try_from(len).unwrap();
        found.push((code, &movie[at + 6..end]));
        at = end;
    }
    found
}

/// The body of each shape tag of a fixture movie, by the shape's id.
fn shape_bodies(movie: &[u8]) -> Vec<(u16, &[u8])> {
    fixture_tags(movie)
        .into_iter()
        .filter(|&(code, _)| code == DEFINE_SHAPE_3)
        .map(|(_, body)| (u16::from_le_bytes([body[0], body[1]]), body))
        .collect()
}

/// The fill a written shape has, after its id and 7 bytes of bounds.
fn fill(body: &[u8]) -> &[u8] {
    &body[9..17]
}

const WHITE_FILL: [u8; 8] = [1, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0x10];
const BLACK_FILL: [u8; 8] = [1, 0, 0, 0, 0, 0xFF, 0, 0x10];

/// Checks that the shapes `redrawn` names were drawn anew and every
/// other shape kept the fixtures' picture.
fn redrawn_only(movie: &[u8], redrawn: impl Fn(u16) -> bool) {
    for (id, body) in shape_bodies(movie) {
        assert_eq!(body != picture(id), redrawn(id), "{id}");
    }
}

#[test]
fn every_known_icon_becomes_a_white_cap_under_a_black_label() {
    let mut icons = known_icons();
    // An icon whose number is not a gamepad control keeps its picture.
    icons.push((3, vec![1, 2]));
    let original = icon_movie(&icons);

    let redrawn = key_caps(&original, &square).unwrap();

    let bodies = shape_bodies(&redrawn);
    assert_eq!(bodies.len(), 3 * ICONS.len() + 2);
    for (id, body) in bodies {
        let empty = [
            &id.to_le_bytes()[..],
            &[0x08, 0x00, 1, 0, 0, 0, 0, 0xFF, 0, 0x10, 0x00],
        ]
        .concat();
        match (id < 100, id % 100) {
            (true, _) => assert_eq!(body, picture(id), "{id}"),
            (false, 0) => assert_eq!(fill(body), WHITE_FILL, "{id}"),
            (false, 1) => assert_eq!(fill(body), BLACK_FILL, "{id}"),
            (false, _) => assert_eq!(body, empty, "{id}"),
        }
    }
    assert_eq!(
        redrawn[4..8],
        u32::try_from(redrawn.len()).unwrap().to_le_bytes()
    );
    // Sprites, classes and the end tag are as they were.
    let others = |movie| {
        fixture_tags(movie)
            .into_iter()
            .filter(|&(code, _)| code != DEFINE_SHAPE_3)
            .map(|(code, body)| (code, body.to_vec()))
            .collect::<Vec<_>>()
    };
    assert_eq!(others(&redrawn), others(&original));
}

#[test]
fn a_movie_with_few_known_icons_is_not_the_icon_movie() {
    // 19 known numbers, the face buttons among them.
    let mut icons = known_icons();
    icons.retain(|&(number, _)| number >= 21);
    icons.truncate(19);
    icons.push((3, vec![1, 2]));

    assert_eq!(
        key_caps(&icon_movie(&icons), &square),
        Err(Refusal::NotIconMovie)
    );
    assert_eq!(key_caps(b"GFX", &square), Err(Refusal::NotIconMovie));
}

#[test]
fn a_movie_with_few_icons_of_two_shapes_is_not_the_icon_movie() {
    // Every number is known, but each icon is a single shape.
    let icons: Vec<(u32, Vec<u16>)> = known_icons()
        .into_iter()
        .map(|(number, shapes)| (number, shapes[..1].to_vec()))
        .collect();

    assert_eq!(
        key_caps(&icon_movie(&icons), &square),
        Err(Refusal::NotIconMovie)
    );
}

#[test]
fn a_movie_with_a_button_leaves_its_icons_alone() {
    // A button's records name characters too.
    let button = tag(34, &[1, 0, 0, 0, 0, 0]);
    let movie = with_first_tag(&icon_movie(&known_icons()), &button);

    assert_eq!(key_caps(&movie, &square), Err(Refusal::Unreadable));
}

#[test]
fn a_movie_without_the_face_buttons_is_not_the_icon_movie() {
    let mut icons = known_icons();
    icons.retain(|&(number, _)| number != 33);

    assert_eq!(
        key_caps(&icon_movie(&icons), &square),
        Err(Refusal::NotIconMovie)
    );
}

#[test]
fn a_movie_where_no_icon_can_be_drawn_is_left_alone() {
    assert_eq!(
        key_caps(&icon_movie(&known_icons()), &|_| None),
        Err(Refusal::NothingDrawn)
    );
}

#[test]
fn many_classes_and_sprites_are_looked_up_once_each() {
    // Classes that each named every sprite would take minutes here.
    let mut parts = parts(&known_icons());
    for id in 1..=59_999u16 {
        parts.classes.push((id, "extra_4".to_owned()));
        parts.sprites.push((id, Vec::new()));
    }

    let movie = parts.movie();

    let started = Instant::now();
    let redrawn = key_caps(&movie, &square);

    assert!(redrawn.is_ok());
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn an_icon_that_shares_a_shape_with_any_sprite_keeps_its_picture() {
    let mut parts = parts(&known_icons());
    // A sprite with no class draws icon 4's back shape too.
    parts.sprites.push((100, vec![place(1, 400)]));

    let redrawn = key_caps(&parts.movie(), &square).unwrap();

    redrawn_only(&redrawn, |id| id / 100 != 4);
}

#[test]
fn an_icon_placing_something_other_than_a_shape_keeps_its_picture() {
    let mut parts = parts(&known_icons());
    // Icon 4's label is no shape of the movie.
    parts.shapes.retain(|&shape| shape != 401);

    let redrawn = key_caps(&parts.movie(), &square).unwrap();

    redrawn_only(&redrawn, |id| id / 100 != 4);
}

#[test]
fn an_icon_whose_shape_is_defined_twice_keeps_its_picture() {
    let mut parts = parts(&known_icons());
    parts.shapes.push(400);

    let redrawn = key_caps(&parts.movie(), &square).unwrap();

    redrawn_only(&redrawn, |id| id / 100 != 4);
}

#[test]
fn an_icon_with_a_mask_keeps_its_picture() {
    let mut parts = parts(&known_icons());
    parts.sprites[0].1[2] = mask(3, 402);

    let redrawn = key_caps(&parts.movie(), &square).unwrap();

    redrawn_only(&redrawn, |id| id / 100 != 4);
}

#[test]
fn the_back_shape_is_found_by_depth_not_by_tag_order_or_id() {
    let icons = known_icons();
    let mut parts = parts(&icons);
    // Every icon places its shapes in id order, at depths 3, 2 and 1.
    for ((_, own), (_, shapes)) in parts.sprites.iter_mut().zip(&icons) {
        *own = (1..=3)
            .rev()
            .zip(shapes)
            .map(|(depth, &shape)| place(depth, shape))
            .collect();
    }

    let redrawn = key_caps(&parts.movie(), &square).unwrap();

    for (id, body) in shape_bodies(&redrawn) {
        match id % 100 {
            2 => assert_eq!(fill(body), WHITE_FILL, "{id}"),
            1 => assert_eq!(fill(body), BLACK_FILL, "{id}"),
            _ => assert_eq!(body.len(), 13, "{id}"),
        }
    }
}

#[test]
fn an_icon_that_changes_over_frames_keeps_its_picture() {
    let mut parts = parts(&known_icons());
    // Icon 4 places its last shape in a second frame.
    parts.sprites[0].1.insert(2, tag(SHOW_FRAME, &[]));

    let redrawn = key_caps(&parts.movie(), &square).unwrap();

    redrawn_only(&redrawn, |id| id / 100 != 4);
}

#[test]
fn a_placement_that_cannot_be_read_leaves_the_movie_alone() {
    let mut parts = parts(&known_icons());
    parts
        .sprites
        .push((100, vec![tag(PLACE_OBJECT_3, &[0, 0, 1, 0])]));

    assert_eq!(key_caps(&parts.movie(), &square), Err(Refusal::Unreadable));
}

#[test]
fn a_second_icon_with_a_number_keeps_its_picture() {
    let mut icons = known_icons();
    icons.push((30, vec![1, 2]));

    let redrawn = key_caps(&icon_movie(&icons), &square).unwrap();

    redrawn_only(&redrawn, |id| id >= 100);
}

#[test]
fn an_icon_whose_key_has_no_glyph_keeps_its_picture() {
    let no_arrows = |character: char| {
        if ('\u{2190}'..='\u{2193}').contains(&character) {
            None
        } else {
            square(character)
        }
    };

    let redrawn = key_caps(&icon_movie(&known_icons()), &no_arrows).unwrap();

    // Icons 4 to 11 are the direction pad's, on the arrow keys.
    redrawn_only(&redrawn, |id| !(4..=11).contains(&(id / 100)));
}

#[test]
fn the_enter_key_labels_the_a_button_and_backspace_the_b_button() {
    let only = |wanted: char| {
        move |character: char| {
            if character == wanted {
                square(character)
            } else {
                None
            }
        }
    };

    let enter = key_caps(&icon_movie(&known_icons()), &only('\u{21B5}')).unwrap();
    let backspace = key_caps(&icon_movie(&known_icons()), &only('\u{232B}')).unwrap();

    redrawn_only(&enter, |id| id / 100 == 30);
    redrawn_only(&backspace, |id| id / 100 == 31);
    assert_eq!(key_label(VK_RETURN), Some("\u{21B5}"));
    assert_eq!(key_label(VK_BACK), Some("\u{232B}"));
    assert_eq!(controls(30), Some(&[PadControl::A][..]));
    assert_eq!(controls(31), Some(&[PadControl::B][..]));
}

#[test]
fn each_character_is_asked_for_once() {
    let asked = Cell::new(0);
    let counting = |character| {
        asked.set(asked.get() + 1);
        square(character)
    };

    key_caps(&icon_movie(&known_icons()), &counting).unwrap();

    // Arrows 4, letters 16, "Esc" and "Tab" 5 more, Enter and Backspace 2.
    assert_eq!(asked.get(), 27);
}

#[test]
fn every_key_of_the_stand_in_pad_has_a_label() {
    for control in ICONS.iter().flat_map(|(_, controls)| controls.iter()) {
        assert!(key_label(fallback_key(*control)).is_some(), "{control:?}");
    }
    assert_eq!(key_label(0x1B), Some("Esc"));
    assert_eq!(key_label(b'Q'), Some("Q"));
    assert_eq!(key_label(0x70), None);
}

fn line(x: i32, y: i32) -> Edge {
    Edge::Line(Point { x, y })
}

#[test]
fn one_character_is_centred_at_the_tallest_size() {
    // Half an em drawn 640 twips tall, around the middle of a 1280-twip
    // cell.
    assert_eq!(
        label(&["A"], &squares("A")),
        Some(vec![Contour {
            start: Point { x: 320, y: 960 },
            edges: vec![
                line(320, 320),
                line(960, 320),
                line(960, 960),
                line(320, 960)
            ],
        }])
    );
}

#[test]
fn four_keys_are_set_in_two_rows_inside_the_margin() {
    let contours = label(&["A", "B", "C", "D"], &squares("ABCD")).unwrap();

    // 1.55 ems of height fill the 780 twips between the margins.
    let starts: Vec<Point> = contours.iter().map(|contour| contour.start).collect();
    assert_eq!(
        starts,
        [
            Point { x: 363, y: 502 },
            Point { x: 665, y: 502 },
            Point { x: 363, y: 1030 },
            Point { x: 665, y: 1030 },
        ]
    );
    assert_eq!(
        contours[0].edges,
        [
            line(363, 250),
            line(615, 250),
            line(615, 502),
            line(363, 502)
        ]
    );
}

#[test]
fn two_keys_of_four_characters_stay_in_one_row() {
    let contours = label(&["Esc", "\u{21B5}"], &squares("Esc\u{21B5}")).unwrap();

    assert_eq!(contours.len(), 4);
    assert!(
        contours
            .iter()
            .all(|contour| contour.start.y == contours[0].start.y)
    );
}

#[test]
fn a_label_with_a_character_without_a_glyph_is_not_drawn() {
    assert_eq!(label(&["A", "B"], &squares("A")), None);
    assert_eq!(label(&[], &squares("A")), None);
}

#[test]
fn a_class_name_gives_the_number_after_its_last_underscore() {
    assert_eq!(icon_number(b"icon_12"), Some(12));
    assert_eq!(icon_number(b"a_b_7"), Some(7));
    assert_eq!(icon_number(b"7"), None);
    assert_eq!(icon_number(b"icon_"), None);
    assert_eq!(icon_number(b"icon_1a"), None);
    assert_eq!(icon_number(b""), None);
    assert_eq!(icon_number(b"icon_99999999999"), None);
}
