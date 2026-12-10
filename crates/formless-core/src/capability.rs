/// A Capability's family: "fs" for fs:read:/x, "net" for net:host.
pub fn cap_family(cap: &str) -> &str {
    cap.split(':').next().unwrap_or(cap)
}

#[cfg(test)]
mod tests {
    use super::cap_family;

    #[test]
    fn cap_family_matches_cli_and_tui_filtering() {
        let cases = [
            ("fs:read:/tmp/file", "fs"),
            ("net:example.com", "net"),
            ("process", "process"),
            ("env:HOME", "env"),
            ("fs:read:/tmp/a:b:c", "fs"),
            ("unknown:family:with:separators", "unknown"),
            ("FS:READ:/tmp/file", "FS"),
            (" net :host ", " net "),
            ("  process  ", "  process  "),
            ("", ""),
            (":empty", ""),
        ];

        for (capability, family) in cases {
            assert_eq!(cap_family(capability), family, "{capability:?}");
        }
    }
}
