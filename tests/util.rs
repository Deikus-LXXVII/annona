use annona::util::{
    finite_float, format_utc_timestamp, parse_iso_timestamp, round_to, safe_int, scrub_text, truthy,
};
use serde_json::{json, Value};

fn parse(value: Value) -> Option<f64> {
    parse_iso_timestamp(Some(&value))
}

#[test]
fn iso_timestamps_with_zone_designators() {
    assert_eq!(parse(json!("2026-12-14T08:00:00Z")), Some(1_797_235_200.0));
    assert_eq!(parse(json!("2026-12-14T08:00:00+00:00")), Some(1_797_235_200.0));
    assert_eq!(parse(json!("2026-12-14T10:00:00+02:00")), Some(1_797_235_200.0));
    assert_eq!(parse(json!("2026-12-14T03:00:00-05:00")), Some(1_797_235_200.0));
    assert_eq!(parse(json!("2026-12-14 08:00:00Z")), Some(1_797_235_200.0));
    assert_eq!(parse(json!("20261214T080000Z")), Some(1_797_235_200.0));
    assert_eq!(parse(json!("2026-12-14T08:00Z")), Some(1_797_235_200.0));
    let fractional = parse(json!("2026-12-14T08:00:00.500Z")).unwrap();
    assert!((fractional - 1_797_235_200.5).abs() < 1e-6);
}

#[test]
fn naive_timestamps_use_local_time_like_the_reference() {
    let naive = parse(json!("2026-12-14T08:00:00")).unwrap();
    let date_only = parse(json!("2026-12-14")).unwrap();
    assert!((naive - date_only - 8.0 * 3600.0).abs() < 1.0);
    assert!((naive - 1_797_235_200.0).abs() <= 14.0 * 3600.0);
}

#[test]
fn numeric_timestamps_detect_milliseconds() {
    assert_eq!(parse(json!(1_797_235_200)), Some(1_797_235_200.0));
    assert_eq!(parse(json!(1_797_235_200_000_i64)), Some(1_797_235_200.0));
    assert_eq!(parse(json!(0)), None);
    assert_eq!(parse(json!(-5)), None);
}

#[test]
fn invalid_timestamps_are_rejected() {
    for bad in [json!(""), json!("tomorrow"), json!("2026-13-01T00:00:00Z"), json!("2026-12-14T25:00:00Z"), json!(true), json!(null), json!([1]), json!("1970-01-01T00:00:00Z"), json!("2026-12-14T08:00:00+99:99x")] {
        assert_eq!(parse(bad.clone()), None, "{bad}");
    }
    assert_eq!(parse_iso_timestamp(None), None);
}

#[test]
fn float_parsing_matches_reference_leniency() {
    assert_eq!(finite_float(Some(&json!(12.5))), Some(12.5));
    assert_eq!(finite_float(Some(&json!(" 12.5 "))), Some(12.5));
    assert_eq!(finite_float(Some(&json!("nan"))), None);
    assert_eq!(finite_float(Some(&json!("sk-ant-api03-badvalue"))), None);
    assert_eq!(finite_float(Some(&json!(true))), None);
    assert_eq!(finite_float(Some(&json!(null))), None);
    assert_eq!(finite_float(None), None);
    assert_eq!(safe_int(Some(&json!("oops")), 7), 7);
    assert_eq!(safe_int(Some(&json!(2.5)), 0), 2);
    assert_eq!(safe_int(Some(&json!(3.5)), 0), 4);
}

#[test]
fn rounding_uses_exact_decimal_value_like_the_reference() {
    assert_eq!(round_to(2.675, 2), 2.67);
    assert_eq!(round_to(1.005, 2), 1.0);
    assert_eq!(round_to(0.125, 2), 0.12);
    assert_eq!(round_to(-0.001, 2), -0.0);
    assert_eq!(round_to(123.456, 1), 123.5);
    assert!(round_to(f64::NAN, 2).is_nan());
}

#[test]
fn truthiness_matches_reference() {
    assert!(!truthy(&json!(0)));
    assert!(!truthy(&json!(0.0)));
    assert!(!truthy(&json!("")));
    assert!(!truthy(&json!([])));
    assert!(!truthy(&json!({})));
    assert!(!truthy(&json!(null)));
    assert!(truthy(&json!("x")));
    assert!(truthy(&json!(1)));
}

#[test]
fn scrubber_redacts_every_secret_shape() {
    let dirty = "Bearer secret_token_1234567890 user@example.com ya29.abcdefghijklmnopqrstuv github_pat_1234567890abcdefghij AKIAIOSFODNN7EXAMPLE";
    let clean = scrub_text(dirty);
    for leak in ["secret_token_1234567890", "user@example.com", "ya29.abcdef", "github_pat_", "AKIAIOSFODNN7EXAMPLE"] {
        assert!(!clean.contains(leak), "{leak} leaked in {clean}");
    }
    assert!(clean.contains("[REDACTED]"));

    let samples = [
        "sk-ant-api03-verysecretvalue12345",
        "sk-proj-abcdefghijklmnop1234",
        "ghp_abcdefghijklmnopqrstuvwx",
        "gho_abcdefghijklmnopqrstuvwx",
        "ghs_abcdefghijklmnopqrstuvwx",
        "hf_abcdefghijklmnopqrstuvwx",
        "ASIAIOSFODNN7EXAMPLE",
        "bearer abcdefghijklmnop",
    ];
    for sample in samples {
        let cleaned = scrub_text(&format!("token={sample} end"));
        assert!(!cleaned.contains(sample), "{sample} leaked: {cleaned}");
        assert!(cleaned.contains("[REDACTED]"));
    }
    assert_eq!(scrub_text("plain text"), "plain text");
    assert_eq!(scrub_text(&"x".repeat(1000)).chars().count(), 400);
}

#[test]
fn utc_timestamp_formatting_roundtrips() {
    assert_eq!(format_utc_timestamp(1_797_235_200.0), "2026-12-14T08:00:00Z");
}
