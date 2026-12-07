// Build-time choice of the commit string baked into the binary, included by
// build.rs and pinned by an integration test; the values are the
// CORVETTE_BUILD_COMMIT variable and git output, never a path or user input.

pub fn choose_build_commit(from_env: Option<&str>, from_git: Option<&str>) -> String {
    from_env
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| from_git.map(str::trim).filter(|value| !value.is_empty()))
        .unwrap_or("unknown")
        .to_owned()
}
