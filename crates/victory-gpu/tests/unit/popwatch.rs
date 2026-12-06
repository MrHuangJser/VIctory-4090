use super::*;

fn picture(color: u8) -> Vec<u8> {
    vec![color; WIDE * HIGH * 3]
}

fn patch(p: &mut [u8], bx: usize, by: usize, color: u8) {
    for y in by * BLOCK..(by + 1) * BLOCK {
        let at = (y * WIDE + bx * BLOCK) * 3;
        p[at..at + BLOCK * 3].fill(color);
    }
}

#[test]
fn one_frame_otherwise_is_a_blip_and_a_lasting_change_a_step() {
    let (a, mut b) = (picture(100), picture(100));
    patch(&mut b, 3, 4, 0);
    let quiet = vec![0.0; (WIDE / BLOCK) * (HIGH / BLOCK)];
    assert_eq!(judge(&a, &b, &a, &quiet), (1, Some(0)));
    assert_eq!(judge(&a, &b, &b, &quiet), (0, Some(1)));
    assert_eq!(judge(&a, &a, &a, &quiet), (0, Some(0)));
    // All of it changes: a cut, no step.
    assert_eq!(judge(&a, &picture(0), &picture(0), &quiet), (0, None));
    // What moved just before is no step either.
    assert_eq!(judge(&a, &b, &b, &vec![9.0; quiet.len()]), (0, Some(0)));
}

#[test]
fn a_block_one_frame_alone_shows_is_found_while_the_camera_moves() {
    // A picture of noise, moved by 6 pixels a frame.
    let at = |shift: usize| -> Vec<u8> {
        (0..HIGH)
            .flat_map(|y| (0..WIDE).map(move |x| ((x + shift) / 8 * 37 + y / 8 * 91) as u8))
            .flat_map(|v| [v, v.wrapping_mul(3), 255 - v])
            .collect()
    };
    let (a, mut b, c) = (at(0), at(8), at(16));
    assert!(lone(&half(&a), &half(&b), &half(&c)).is_empty());
    patch(&mut b, 20, 10, 128);
    assert_eq!(lone(&half(&a), &half(&b), &half(&c)), vec![10 * (WIDE / BLOCK) + 20]);
}

#[test]
fn times_are_read_and_pictures_made_small() {
    assert_eq!(parse("10-20, 30.5-40"), vec![(10.0, 20.0), (30.5, 40.0)]);
    assert!(parse("x").is_empty());
    let rows: Vec<u8> = [1u8, 2, 3, 255].repeat(1280 * 720);
    let out = small(&rows, 1280, 720, 1280 * 4, true);
    assert_eq!((out.len(), &out[..3]), (WIDE * HIGH * 3, &[3u8, 2, 1][..]));
}
