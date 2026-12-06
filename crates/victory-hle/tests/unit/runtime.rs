use super::*;

#[test]
fn a_quoted_angle_bracket_does_not_end_its_tag() {
    let text = "<Game><ShellVisuals DefaultDisplayName=\"A > B\" Description='x>y'/>\
                <TitleId>639AA8DD</TitleId>\
                <PersistentLocalStorage><SizeMB>64</SizeMB></PersistentLocalStorage></Game>";
    let t = Title::from_manifest(text);
    assert_eq!((t.id, t.storage_bytes), (0x639A_A8DD, 64 << 20));
}

#[test]
fn reads_title_id_store_id_and_storage_quota() {
    let text = "\u{feff}<?xml version=\"1.0\"?>\n<Game configVersion=\"1\">\
                <!-- <TitleId>00000000</TitleId> -->\
                <Identity Name=\"x\"/>\n  <TitleId>639AA8DD</TitleId>\n\
                <![CDATA[ <TitleId>1</TitleId> ]]>                    <StoreId>9&amp;C</StoreId><Other><SizeMB>7</SizeMB></Other>\
                <PersistentLocalStorage>\n  <SizeMB>1024</SizeMB> <!-- c -->\n\
                </PersistentLocalStorage></Game>";
    let t = Title::from_manifest(text);
    assert_eq!((t.id, t.storage_bytes), (0x639A_A8DD, 1024 << 20));
    assert_eq!(t.store_id, "9&C");
    assert_eq!(Title::from_manifest("").storage_bytes, 0);
}

#[test]
fn storage_quota_conversion_saturates_instead_of_wrapping() {
    let text = format!(
        "<Game><PersistentLocalStorage><SizeMB>{}</SizeMB></PersistentLocalStorage></Game>",
        u64::MAX
    );
    assert_eq!(Title::from_manifest(&text).storage_bytes, u64::MAX);
}

#[test]
fn inline_comments_do_not_truncate_a_field() {
    let text = "<Game>\
        <TitleId><!-- generated -->639AA8DD</TitleId>\
        <StoreId>9&amp;<!-- keep -->C</StoreId>\
        <PersistentLocalStorage><SizeMB><!-- n -->1024</SizeMB></PersistentLocalStorage>\
        </Game>";
    let t = Title::from_manifest(text);
    assert_eq!(t.id, 0x639A_A8DD);
    assert_eq!(t.store_id, "9&C");
    assert_eq!(t.storage_bytes, 1024 << 20);
}
