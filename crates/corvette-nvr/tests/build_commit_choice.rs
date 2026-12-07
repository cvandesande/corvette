// Exercises the build script's commit choice: the environment variable wins, git is the fallback, and unknown when neither has a value.
include!("../build_commit.rs");

#[test]
fn the_environment_variable_wins_over_git() {
    assert_eq!(
        choose_build_commit(Some("abcdef123456"), Some("999999999999")),
        "abcdef123456"
    );
}

#[test]
fn git_is_used_when_the_variable_is_unset_or_blank() {
    assert_eq!(
        choose_build_commit(None, Some("1234567890ab")),
        "1234567890ab"
    );
    assert_eq!(
        choose_build_commit(Some("   "), Some("1234567890ab")),
        "1234567890ab"
    );
}

#[test]
fn unknown_when_neither_source_has_a_value() {
    assert_eq!(choose_build_commit(None, None), "unknown");
    assert_eq!(choose_build_commit(Some(""), Some("")), "unknown");
}
