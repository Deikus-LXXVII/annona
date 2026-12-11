use annona::updater::parse_version;

#[test]
fn versions_parse_with_optional_prefix() {
    assert_eq!(parse_version("v1.0.0"), Some((1, 0, 0)));
    assert_eq!(parse_version("0.1.0"), Some((0, 1, 0)));
    assert_eq!(parse_version(" v12.34.56 "), Some((12, 34, 56)));
    assert!(parse_version("v1.0.0") > parse_version("v0.9.9"));
    assert!(parse_version("v1.10.0") > parse_version("v1.9.9"));
}

#[test]
fn malformed_versions_are_rejected() {
    for bad in ["", "v1", "1.0", "v1.0.0-bad", "v1.0.0.0", "1.a.0", "v.1.0", "vv1.0.0"] {
        assert_eq!(parse_version(bad), None, "{bad}");
    }
}
