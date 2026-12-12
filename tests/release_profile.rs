//! Pins the unwinding release profile `mtui-mcp`'s panic containment needs.

#[test]
fn no_profile_aborts_on_panic() {
    let manifest = include_str!("../Cargo.toml");
    let aborting: Vec<&str> = manifest
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter(|line| line.starts_with("panic") && line.contains("abort"))
        .collect();
    assert!(
        aborting.is_empty(),
        "a `panic = \"abort\"` profile makes one panicking MCP tool call end the \
         server: {aborting:?}"
    );
}
