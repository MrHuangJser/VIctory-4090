    use super::*;

    const XML: &str = r#"<?xml version="1.0"?>
<Game configVersion="1">
  <ShellVisualsExtra Square44x44Logo="no.png"/>
  <ShellVisuals DefaultDisplayName="A > B" Square44x44Logo="Assets/small.png"
     Square150x150Logo='Assets\mid.png' Square480x480Logo="big.png"
     StoreLogo="store.png" SplashScreenImage="splash.png"/>
</Game>"#;

    #[test]
    fn reads_shell_visuals_attributes() {
        let a = element_attributes(XML, "ShellVisuals");
        assert!(a.iter().any(|(k, v)| k == "DefaultDisplayName" && v == "A > B"));
        assert_eq!(
            logos_from_manifest(XML),
            vec![
                (44, "Assets/small.png".to_owned()),
                (150, "Assets\\mid.png".to_owned()),
                (480, "big.png".to_owned())
            ]
        );
    }

    #[test]
    fn store_logo_only_as_a_last_resort() {
        let xml = r#"<ShellVisuals StoreLogo="s.png" SplashScreenImage="x.png"/>"#;
        assert_eq!(logos_from_manifest(xml), vec![(50, "s.png".to_owned())]);
        assert!(logos_from_manifest("<Game/>").is_empty());
        assert!(logos_from_manifest(r#"<ShellVisuals Square44x44Logo=""/>"#).is_empty());
    }

    #[test]
    fn paths_stay_inside_the_game_folder() {
        assert!(safe_relative("Assets/a.png").is_some());
        assert!(safe_relative("a.png").is_some());
        assert!(safe_relative("../a.png").is_none());
        assert!(safe_relative("Assets\\..\\..\\a.png").is_none());
        assert!(safe_relative("C:\\a.png").is_none());
        assert!(safe_relative("\\\\host\\share\\a.png").is_none());
        assert!(safe_relative("/a.png").is_none());
        assert!(safe_relative("").is_none());
    }

    #[test]
    fn picks_the_nearest_larger_source() {
        let s = [44, 150, 480];
        assert_eq!(pick_source(&s, 16), Some(0));
        assert_eq!(pick_source(&s, 32), Some(0));
        assert_eq!(pick_source(&s, 44), Some(0));
        assert_eq!(pick_source(&s, 48), Some(1));
        assert_eq!(pick_source(&s, 64), Some(1));
        assert_eq!(pick_source(&s, 200), Some(2));
        assert_eq!(pick_source(&s, 900), Some(2));
        assert_eq!(pick_source(&[], 32), None);
    }
