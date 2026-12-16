use super::*;

#[test]
fn run_ids_are_simple_components() {
    for ok in ["a", "run-1", "Run_2", "0abc"] {
        assert!(validate_run_id(ok).is_ok(), "{ok}");
    }
    for bad in [
        "",
        ".",
        "..",
        "../x",
        "a/b",
        ".hidden",
        "-x",
        "a b",
        "a.b",
        &"x".repeat(65),
    ] {
        assert!(validate_run_id(bad).is_err(), "{bad}");
    }
}
