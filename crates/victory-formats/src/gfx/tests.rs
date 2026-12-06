use std::collections::HashMap;

use super::{
    Change, Contour, DEFINE_SHAPE_3, DEFINE_SPRITE, Depth, END, Edge, Movie, PLACE_OBJECT_2,
    PLACE_OBJECT_3, Placement, Point, REMOVE_OBJECT_2, SHOW_FRAME, SYMBOL_CLASS, ShapeBody,
    Sprite, Tag, names_movie, shape, tags,
};

fn tag(code: u16, body: &[u8]) -> Vec<u8> {
    let mut bytes = ((code << 6) | u16::try_from(body.len()).unwrap())
        .to_le_bytes()
        .to_vec();
    bytes.extend(body);
    bytes
}

fn long_tag(code: u16, body: &[u8]) -> Vec<u8> {
    let mut bytes = ((code << 6) | 0x3F).to_le_bytes().to_vec();
    bytes.extend(u32::try_from(body.len()).unwrap().to_le_bytes());
    bytes.extend(body);
    bytes
}

/// A movie: the magic, a version, the length, a frame rectangle of
/// 11-bit fields (7 bytes), a rate and a frame count, then the tags.
fn movie(tags: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = b"GFX\x0b\0\0\0\0".to_vec();
    bytes.extend([11 << 3, 0, 0, 0, 0, 0, 0]);
    bytes.extend([0, 30, 1, 0]);
    bytes.extend(tags.concat());
    let len = u32::try_from(bytes.len()).unwrap().to_le_bytes();
    bytes[4..8].copy_from_slice(&len);
    bytes
}

fn body(id: u16, bytes: &[u8]) -> ShapeBody {
    ShapeBody {
        id,
        bytes: bytes.to_vec(),
    }
}

fn point(x: i32, y: i32) -> Point {
    Point { x, y }
}

fn lines(start: Point, to: &[Point]) -> Contour {
    Contour {
        start,
        edges: to.iter().map(|&to| Edge::Line(to)).collect(),
    }
}

/// The flags of each style change record of a written shape, decoded
/// apart from the writer: after the id, the bounds (`bounds_bytes` of
/// them) and 8 bytes of styles, records of one fill bit and no line
/// bits.
fn record_flags(body: &ShapeBody, bounds_bytes: usize) -> Vec<u32> {
    let bytes = &body.bytes;
    let mut at = (2 + bounds_bytes + 8) * 8;
    let mut take = |count: usize| {
        let mut value = 0;
        for _ in 0..count {
            value = (value << 1) | u32::from(bytes[at / 8] >> (7 - at % 8) & 1);
            at += 1;
        }
        value
    };
    let mut found = Vec::new();
    loop {
        if take(1) == 0 {
            let flags = take(5);
            if flags == 0 {
                return found;
            }
            found.push(flags);
            if flags & 1 != 0 {
                let width = take(5) as usize;
                take(2 * width);
            }
            take(usize::from(flags & 2 != 0) + usize::from(flags & 4 != 0));
        } else if take(1) == 1 {
            let width = take(4) as usize + 2;
            let both = take(1) == 1;
            take(if both { 2 * width } else { 1 + width });
        } else {
            let width = take(4) as usize + 2;
            take(4 * width);
        }
    }
}

#[test]
fn tags_with_short_and_long_headers_are_listed_up_to_the_end_tag() {
    let movie = movie(&[
        tag(DEFINE_SPRITE, &[1, 2, 3, 4]),
        long_tag(DEFINE_SHAPE_3, &[4, 5]),
        tag(END, &[]),
        tag(DEFINE_SPRITE, &[9]),
    ]);

    let parsed = Movie::parse(&movie).unwrap();

    // The first tag starts after 8 header bytes, 7 of the rectangle and 4
    // of the rate and the frame count.
    assert_eq!(parsed.first, 19);
    assert_eq!(
        parsed.tags,
        [
            Tag {
                code: DEFINE_SPRITE,
                start: 19,
                body: 21..25
            },
            Tag {
                code: DEFINE_SHAPE_3,
                start: 25,
                body: 31..33
            },
            Tag {
                code: END,
                start: 33,
                body: 35..35
            },
        ]
    );
}

#[test]
fn a_tag_past_its_range_is_refused() {
    let bytes = tag(DEFINE_SPRITE, &[1, 2, 3]);

    assert_eq!(tags(&bytes, 0..4), None);
    assert_eq!(tags(&bytes, 0..1), None);
    let huge = [0xFF, 0x09, 0xFF, 0xFF, 0xFF, 0xFF];
    assert_eq!(tags(&huge, 0..huge.len()), None);
}

#[test]
fn bytes_that_are_no_movie_are_not_parsed() {
    let good = movie(&[tag(END, &[])]);
    let mut compressed = good.clone();
    compressed[..3].copy_from_slice(b"CFX");
    let mut wrong_length = good.clone();
    wrong_length[4] += 1;

    assert!(Movie::parse(&good).is_some());
    assert!(Movie::parse(&compressed).is_none());
    assert!(Movie::parse(&wrong_length).is_none());
    assert!(Movie::parse(b"GFX").is_none());
    assert!(Movie::parse(&[]).is_none());
}

#[test]
fn replacing_a_shape_keeps_every_other_tag_and_fixes_the_length() {
    let sprite = tag(DEFINE_SPRITE, &[1, 0, 1, 0]);
    let kept = tag(DEFINE_SHAPE_3, &[8, 0, 0xAA]);
    let original = movie(&[
        sprite.clone(),
        tag(DEFINE_SHAPE_3, &[7, 0, 0xAA]),
        kept.clone(),
        tag(END, &[]),
    ]);
    let new = [7, 0, 1, 2, 3, 4, 5];

    let replaced = Movie::parse(&original)
        .unwrap()
        .replace_shapes(&[body(7, &new)])
        .unwrap();

    let expected = movie(&[sprite, long_tag(DEFINE_SHAPE_3, &new), kept, tag(END, &[])]);
    assert_eq!(replaced, expected);
}

#[test]
fn a_body_that_names_no_shape_once_is_refused() {
    let twice = movie(&[
        tag(DEFINE_SHAPE_3, &[7, 0]),
        tag(DEFINE_SHAPE_3, &[7, 0]),
        tag(END, &[]),
    ]);
    let once = movie(&[tag(DEFINE_SHAPE_3, &[7, 0]), tag(END, &[])]);

    let twice = Movie::parse(&twice).unwrap();
    let once = Movie::parse(&once).unwrap();

    assert_eq!(twice.shape_counts(), &HashMap::from([(7, 2)]));
    assert_eq!(twice.replace_shapes(&[body(7, &[7, 0])]), None);
    assert_eq!(once.replace_shapes(&[body(8, &[8, 0])]), None);
    assert_eq!(
        once.replace_shapes(&[body(7, &[7, 0, 1]), body(7, &[7, 0, 2])]),
        None
    );
}

#[test]
fn a_shape_tag_too_short_for_an_id_names_no_shape() {
    // The empty shape's id would otherwise be read from the next tag's
    // header, which reads as 7.
    let movie = movie(&[tag(DEFINE_SHAPE_3, &[]), tag(END, &[0; 7])]);

    let parsed = Movie::parse(&movie).unwrap();

    assert!(parsed.shape_counts().is_empty());
    assert_eq!(parsed.replace_shapes(&[body(7, &[7, 0])]), None);
}

#[test]
fn a_sprite_lists_what_each_placement_does_frame_by_frame() {
    let own = [
        // Places character 0x0102 at depth 1, with a matrix.
        tag(PLACE_OBJECT_2, &[0b110, 1, 0, 2, 1, 0]),
        // Replaces the character at depth 1 with 0x0003.
        tag(PLACE_OBJECT_2, &[0b011, 1, 0, 3, 0]),
        // Places character 9 at depth 2 as a mask.
        tag(PLACE_OBJECT_2, &[0x46, 2, 0, 9, 0]),
        tag(SHOW_FRAME, &[]),
        // Moves the character at depth 1.
        tag(PLACE_OBJECT_2, &[0b101, 1, 0, 0]),
        tag(REMOVE_OBJECT_2, &[1, 0]),
        tag(PLACE_OBJECT_3, &[0, 0, 4, 0]),
        tag(END, &[]),
    ]
    .concat();
    let sprite = [&[5, 0, 2, 0][..], &own].concat();
    let movie = movie(&[tag(DEFINE_SPRITE, &sprite), tag(END, &[])]);

    let sprites = Movie::parse(&movie).unwrap().sprites();

    let at = |frame, depth, change| Placement {
        frame,
        depth: Depth(depth),
        change,
    };
    assert_eq!(
        sprites,
        Some(vec![Sprite {
            id: 5,
            placements: vec![
                at(0, 1, Change::Place(0x0102)),
                at(0, 1, Change::Replace(3)),
                at(0, 2, Change::Mask(9)),
                at(1, 1, Change::Modify),
                at(1, 1, Change::Remove),
                at(1, 4, Change::Unread),
            ],
        }])
    );
}

#[test]
fn a_placement_too_short_for_its_fields_is_refused() {
    // Names a character, but its body ends after the depth.
    let own = [tag(PLACE_OBJECT_2, &[0b10, 1, 0]), tag(END, &[])].concat();
    let sprite = [&[5, 0, 1, 0][..], &own].concat();
    let movie = movie(&[
        tag(DEFINE_SPRITE, &sprite),
        tag(PLACE_OBJECT_2, &[0b10, 1]),
        tag(END, &[]),
    ]);

    let parsed = Movie::parse(&movie).unwrap();

    assert_eq!(parsed.sprites(), None);
    assert_eq!(parsed.timeline(), None);
}

#[test]
fn classes_are_read_name_by_name_and_a_cut_table_is_refused() {
    let table = [&[2, 0, 5, 0][..], b"first\0", &[6, 0], b"second\0"].concat();
    let good = movie(&[tag(SYMBOL_CLASS, &table), tag(END, &[])]);
    let cut = movie(&[tag(SYMBOL_CLASS, &table[..table.len() - 1]), tag(END, &[])]);

    assert_eq!(
        Movie::parse(&good).unwrap().classes(),
        Some(vec![(5, &b"first"[..]), (6, &b"second"[..])])
    );
    assert_eq!(Movie::parse(&cut).unwrap().classes(), None);
}

#[test]
fn a_clockwise_triangle_is_filled_with_style_zero() {
    let triangle = lines(point(0, 0), &[point(20, 0), point(0, 20), point(0, 0)]);

    let body = shape(7, [0xFF; 4], &[triangle]).unwrap();

    assert_eq!(body.id, 7);
    assert_eq!(
        body.bytes,
        [
            0x07, 0x00, // the id
            0x30, 0x0A, 0x00, 0xA0, // bounds 0..20 by 0..20 in 6-bit fields
            0x01, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0x00,
            0x10, // one solid fill, one fill bit
            0x0C, 0x27, 0x4A, 0x80, 0x69, 0xB1, 0x4D, 0x20, 0x58,
            0x00, // move, three lines, end
        ]
    );
}

#[test]
fn a_curve_is_written_as_a_control_and_an_anchor_delta() {
    let leaf = Contour {
        start: point(10, 10),
        edges: vec![
            Edge::Curve {
                control: point(30, 10),
                to: point(30, 30),
            },
            Edge::Line(point(10, 10)),
        ],
    };

    let body = shape(1, [0, 0, 0, 0xFF], &[leaf]).unwrap();

    assert_eq!(
        body.bytes,
        [
            0x01, 0x00, // the id
            0x31, 0x4F, 0x14, 0xF0, // bounds 10..30 by 10..30 in 6-bit fields
            0x01, 0x00, 0x00, 0x00, 0x00, 0xFF, 0x00,
            0x10, // one solid fill, one fill bit
            0x0C, 0xAA, 0x56, 0x45, 0x00, 0x01, 0x4D, 0x36, 0x58,
            0x00, // move, a curve, a line, end
        ]
    );
}

#[test]
fn only_the_first_contour_sets_the_fill_and_every_contour_moves() {
    let triangle = lines(point(0, 0), &[point(0, 20), point(20, 0), point(0, 0)]);
    let outer = lines(
        point(0, 0),
        &[point(0, 40), point(40, 40), point(40, 0), point(0, 0)],
    );
    let hole = lines(
        point(10, 10),
        &[point(30, 10), point(30, 30), point(10, 30), point(10, 10)],
    );

    let triangle = shape(1, [0; 4], &[triangle]).unwrap();
    let ring = shape(2, [0; 4], &[hole, outer]).unwrap();

    // Bounds of 6-bit fields take 4 bytes, of 7-bit fields 5.
    assert_eq!(record_flags(&triangle, 4), [0b00011]);
    assert_eq!(record_flags(&ring, 5), [0b00011, 0b00001]);
}

#[test]
fn a_movie_with_a_button_says_so() {
    let plain = movie(&[tag(END, &[])]);
    let with_button = movie(&[tag(34, &[1, 0, 0, 0, 0, 0]), tag(END, &[])]);

    assert!(!Movie::parse(&plain).unwrap().defines_buttons());
    assert!(Movie::parse(&with_button).unwrap().defines_buttons());
}

#[test]
fn an_outline_moves_into_other_points() {
    let contour = lines(point(1, 2), &[point(3, 4), point(1, 2)]);

    let moved = contour.map(|p| [f64::from(p.x) / 2.0, f64::from(p.y)]);

    assert_eq!(moved.start, [0.5, 2.0]);
    assert_eq!(
        moved.edges,
        [Edge::Line([1.5, 4.0]), Edge::Line([0.5, 2.0])]
    );
    assert_eq!(
        moved.points().collect::<Vec<_>>(),
        [[0.5, 2.0], [1.5, 4.0], [1.5, 4.0], [0.5, 2.0], [0.5, 2.0]]
    );
}

#[test]
fn a_shape_without_contours_is_empty() {
    let body = shape(0x0102, [0, 0, 0, 0xFF], &[]).unwrap();

    assert_eq!(
        body.bytes,
        [
            0x02, 0x01, 0x08, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0xFF, 0x00, 0x10, 0x00
        ]
    );
}

#[test]
fn an_edge_too_long_for_its_record_is_refused() {
    let long = lines(point(0, 0), &[point(1 << 16, 0), point(0, 0)]);
    let far = lines(
        point(i32::MAX, 0),
        &[point(i32::MIN, 0), point(i32::MAX, 0)],
    );

    assert_eq!(shape(1, [0; 4], &[long]), None);
    assert_eq!(shape(1, [0; 4], &[far]), None);
}

#[test]
fn a_contour_that_does_not_end_where_it_starts_is_refused() {
    let open = lines(point(0, 0), &[point(20, 0), point(0, 20)]);
    let empty = lines(point(0, 0), &[]);

    assert_eq!(shape(1, [0; 4], &[open]), None);
    assert_eq!(shape(1, [0; 4], &[empty]), None);
}

#[test]
fn a_header_names_a_movie_of_its_own_length() {
    let header = *b"GFX\x0b\x20\0\0\0";

    assert!(names_movie(&header, 32));
    assert!(!names_movie(&header, 31));
    assert!(!names_movie(b"CFX\x0b\x20\0\0\0", 32));
}
