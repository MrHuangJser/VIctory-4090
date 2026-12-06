use super::*;

fn level(level: Option<u32>) -> Tdr {
    Tdr {
        level,
        ..Tdr::default()
    }
}

#[test]
fn off_and_bugcheck_warn() {
    assert!(level(Some(0)).warning().unwrap().contains("freezes"));
    assert!(level(Some(1)).warning().unwrap().contains("blue screen"));
}

#[test]
fn recovery_and_the_default_do_not_warn() {
    for l in [None, Some(2), Some(3)] {
        assert_eq!(level(l).warning(), None, "TdrLevel {l:?}");
    }
}

#[test]
fn delay_alone_does_not_warn() {
    let tdr = Tdr {
        level: Some(3),
        delay: Some(60),
        ddi_delay: Some(60),
    };
    assert_eq!(tdr.warning(), None);
}

#[test]
fn a_missing_value_reads_as_the_default() {
    assert_eq!(dword("VictoryTestNoSuchValue"), None);
}

#[test]
fn shown_names_the_default() {
    assert_eq!(shown(None), "default");
    assert_eq!(shown(Some(60)), "60");
}
