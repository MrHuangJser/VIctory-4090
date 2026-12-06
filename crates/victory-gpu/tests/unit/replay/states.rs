use super::*;

fn set(res: u32, sub: u32, after: u32) -> Change {
    Change {
        res,
        sub,
        after,
        promoted: false,
        alias: false,
    }
}

#[test]
fn states_are_followed() {
    let mut s = States::default();
    s.add(1, 4, COPY_DEST, false);
    s.add(2, 1, COMMON, false);
    s.add(3, 2, COMMON, true);
    assert_eq!(s.get(1), Some(vec![COPY_DEST]));
    s.change(&set(1, 2, 0x80));
    assert_eq!(s.get(1), Some(vec![COPY_DEST, COPY_DEST, 0x80, COPY_DEST]));
    for sub in [0, 1, 3] {
        s.change(&set(1, sub, 0x80));
    }
    assert_eq!(s.get(1), Some(vec![0x80]), "equal states are one again");
    // A copy into a texture in the common state leaves it a copy
    // destination; one into a texture in another state changes nothing.
    let copy = |res| Change {
        res,
        sub: ALL,
        after: COPY_DEST,
        promoted: true,
        alias: false,
    };
    s.change(&copy(2));
    s.change(&copy(1));
    s.decay();
    assert_eq!(s.get(2), Some(vec![COPY_DEST]));
    assert_eq!(s.get(1), Some(vec![0x80]));
    // Simultaneous access decays.
    s.change(&set(3, 1, UNORDERED_ACCESS));
    assert_eq!(s.get(3), Some(vec![COMMON, UNORDERED_ACCESS]));
    s.decay();
    assert_eq!(s.get(3), Some(vec![COMMON]));
    s.remove(3);
    assert_eq!(s.get(3), None);
}

#[test]
fn commands_change_states() {
    let mut out = Vec::new();
    let t = |flags| Barrier::Transition {
        flags,
        res: 1,
        sub: 0,
        before: 4,
        after: 8,
    };
    changes(
        &Cmd::Barriers {
            all: vec![
                t(1),
                t(2),
                Barrier::Alias {
                    flags: 0,
                    before: 3,
                    after: 4,
                },
                Barrier::Uav { flags: 0, res: 1 },
            ],
        },
        &mut out,
    );
    assert_eq!(out.len(), 2);
    assert_eq!(out[0], set(1, 0, 8));
    assert!(out[1].alias && out[1].res == 4);
}
