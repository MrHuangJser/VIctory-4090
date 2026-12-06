use super::ICONS;

pub(crate) const END: u16 = 0;
pub(crate) const SHOW_FRAME: u16 = 1;
pub(crate) const PLACE_OBJECT_2: u16 = 26;
pub(crate) const DEFINE_SHAPE_3: u16 = 32;
pub(crate) const DEFINE_SPRITE: u16 = 39;
pub(crate) const PLACE_OBJECT_3: u16 = 70;
pub(crate) const SYMBOL_CLASS: u16 = 76;

/// The first sprite id the fixtures give.
pub(crate) const FIRST_SPRITE: u16 = 60_000;

pub(crate) fn tag(code: u16, body: &[u8]) -> Vec<u8> {
    let mut bytes = ((code << 6) | 0x3F).to_le_bytes().to_vec();
    bytes.extend(u32::try_from(body.len()).unwrap().to_le_bytes());
    bytes.extend(body);
    bytes
}

/// A placement of `shape` at `depth`, with a matrix.
pub(crate) fn place(depth: u16, shape: u16) -> Vec<u8> {
    let mut body = vec![0b110];
    body.extend(depth.to_le_bytes());
    body.extend(shape.to_le_bytes());
    tag(PLACE_OBJECT_2, &body)
}

/// A placement of `shape` at `depth` as a mask over deeper ones.
pub(crate) fn mask(depth: u16, shape: u16) -> Vec<u8> {
    let mut body = vec![0x46];
    body.extend(depth.to_le_bytes());
    body.extend(shape.to_le_bytes());
    tag(PLACE_OBJECT_2, &body)
}

/// The body a hand-built movie gives the shape `id`.
pub(crate) fn picture(id: u16) -> Vec<u8> {
    [id.to_le_bytes(), [0xAB, 0xCD]].concat()
}

/// A movie of `shapes`, then sprites of their own tags, then a class
/// table naming characters.
pub(crate) fn movie(
    shapes: &[u16],
    sprites: &[(u16, Vec<Vec<u8>>)],
    classes: &[(u16, String)],
) -> Vec<u8> {
    let mut bytes = b"GFX\x0b\0\0\0\0\0\0\x1e\x01\0".to_vec();
    for &shape in shapes {
        bytes.extend(tag(DEFINE_SHAPE_3, &picture(shape)));
    }
    for (id, own) in sprites {
        let mut body = [id.to_le_bytes(), [0, 0]].concat();
        body.extend(own.concat());
        body.extend(tag(END, &[]));
        bytes.extend(tag(DEFINE_SPRITE, &body));
    }
    let mut table = u16::try_from(classes.len()).unwrap().to_le_bytes().to_vec();
    for (id, name) in classes {
        table.extend(id.to_le_bytes());
        table.extend(name.bytes());
        table.push(0);
    }
    bytes.extend(tag(SYMBOL_CLASS, &table));
    bytes.extend(tag(END, &[]));
    let len = u32::try_from(bytes.len()).unwrap().to_le_bytes();
    bytes[4..8].copy_from_slice(&len);
    bytes
}

/// Every known icon with three shapes of its own, placed back to
/// front: 100 times its number, and the two after it.
pub(crate) fn known_icons() -> Vec<(u32, Vec<u16>)> {
    ICONS
        .iter()
        .map(|&(number, _)| {
            let first = 100 * u16::try_from(number).unwrap();
            (number, vec![first, first + 1, first + 2])
        })
        .collect()
}

/// The parts of a movie, for a test to change before it is built.
pub(crate) struct Parts {
    pub(crate) shapes: Vec<u16>,
    pub(crate) sprites: Vec<(u16, Vec<Vec<u8>>)>,
    pub(crate) classes: Vec<(u16, String)>,
}

impl Parts {
    pub(crate) fn movie(&self) -> Vec<u8> {
        movie(&self.shapes, &self.sprites, &self.classes)
    }
}

/// The parts of a movie of `icons`, each a sprite placing its shapes at
/// depths 1, 2 and so on, with a class named for its number.
pub(crate) fn parts(icons: &[(u32, Vec<u16>)]) -> Parts {
    let mut shapes: Vec<u16> = icons
        .iter()
        .flat_map(|(_, shapes)| shapes.clone())
        .collect();
    shapes.sort_unstable();
    shapes.dedup();
    let sprite = |index: usize| FIRST_SPRITE + u16::try_from(index).unwrap();
    let sprites = icons
        .iter()
        .enumerate()
        .map(|(index, (_, shapes))| {
            let placed = (1..).zip(shapes).map(|(depth, &shape)| place(depth, shape));
            (sprite(index), placed.collect())
        })
        .collect();
    let classes = icons
        .iter()
        .enumerate()
        .map(|(index, (number, _))| (sprite(index), format!("icon_{number}")))
        .collect();
    Parts {
        shapes,
        sprites,
        classes,
    }
}

pub(crate) fn icon_movie(icons: &[(u32, Vec<u16>)]) -> Vec<u8> {
    parts(icons).movie()
}
