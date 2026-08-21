#[cfg(any(not(debug_assertions), test))]
pub(crate) fn is_newer(latest: &str, current: &str) -> Option<bool> {
    match (parse_version(latest), parse_version(current)) {
        (Some(ParsedVersion::Semver(l)), Some(ParsedVersion::Semver(c))) => Some(l > c),
        (Some(ParsedVersion::ForkRelease(l)), Some(ParsedVersion::ForkRelease(c))) => Some(l > c),
        _ => None,
    }
}

#[cfg(any(not(debug_assertions), test))]
pub(crate) fn extract_version_from_latest_tag(latest_tag_name: &str) -> anyhow::Result<String> {
    latest_tag_name
        .strip_prefix("rust-v")
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("Failed to parse latest tag name '{latest_tag_name}'"))
}

#[cfg(any(not(debug_assertions), test))]
pub(crate) fn is_source_build_version(version: &str) -> bool {
    parse_version(version) == Some(ParsedVersion::Semver((0, 0, 0)))
}

/// Older daemons treat the preference as unconditional. Source builds have no release order.
pub(crate) fn daemon_supports_search_mcp(client: &str, server: Option<&str>) -> bool {
    let Some(server) = server else {
        return false;
    };
    if client == "0.0.0" {
        return server == client;
    }
    match (
        semver::Version::parse(client),
        semver::Version::parse(server),
    ) {
        (Ok(client), Ok(server)) => server.cmp_precedence(&client).is_ge(),
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ServerVersionNoticeKind {
    Older,
    Different,
}

/// Stable clients compare release precedence. Prerelease clients only order versions
/// within the same release line; local builds and other release lines compare identity.
pub(crate) fn server_version_notice_kind(
    client: &str,
    server: &str,
) -> Option<ServerVersionNoticeKind> {
    match (
        parse_fork_release_version(client),
        parse_fork_release_version(server),
    ) {
        (Some(client), Some(server)) => (client > server).then_some(ServerVersionNoticeKind::Older),
        (Some(_), None) => {
            let server = semver::Version::parse(server).ok()?;
            let server_is_local =
                (server.major, server.minor, server.patch) == (0, 0, 0) || !server.build.is_empty();
            (!server_is_local).then_some(ServerVersionNoticeKind::Different)
        }
        (None, Some(_)) => {
            let _ = semver::Version::parse(client).ok()?;
            Some(ServerVersionNoticeKind::Different)
        }
        (None, None) => {
            let client = semver::Version::parse(client).ok()?;
            let server = semver::Version::parse(server).ok()?;
            let client_release = (client.major, client.minor, client.patch);
            let server_release = (server.major, server.minor, server.patch);
            let client_is_local = client_release == (0, 0, 0) || !client.build.is_empty();
            if client_is_local || (!client.pre.is_empty() && client_release != server_release) {
                return (client != server).then_some(ServerVersionNoticeKind::Different);
            }
            (server.build.is_empty() && server_release != (0, 0, 0) && client > server)
                .then_some(ServerVersionNoticeKind::Older)
        }
    }
}

fn parse_fork_release_version(version: &str) -> Option<u64> {
    (version.len() == 12 && version.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| version.parse().ok())
        .flatten()
}

#[cfg(any(not(debug_assertions), test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParsedVersion {
    Semver((u64, u64, u64)),
    ForkRelease(u64),
}

#[cfg(any(not(debug_assertions), test))]
fn parse_version(v: &str) -> Option<ParsedVersion> {
    let version = v.trim();
    if let Some(fork_release) = parse_fork_release_version(version) {
        return Some(ParsedVersion::ForkRelease(fork_release));
    }

    let mut iter = version.split('.');
    let maj = iter.next()?.parse::<u64>().ok()?;
    let min = iter.next()?.parse::<u64>().ok()?;
    let pat = iter.next()?.parse::<u64>().ok()?;
    Some(ParsedVersion::Semver((maj, min, pat)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn search_mcp_requires_a_compatible_daemon() {
        for (client, server, expected) in [
            ("0.9.0", Some("0.9.0"), true),
            ("0.9.0", Some("0.10.0"), true),
            ("0.10.0", Some("0.9.0"), false),
            ("0.10.0", Some("0.10.0-alpha.1"), false),
            ("0.10.0", Some("unknown"), false),
            ("0.10.0", None, false),
            ("0.0.0", Some("0.0.0"), true),
            ("0.0.0", Some("0.10.0"), false),
        ] {
            assert_eq!(
                daemon_supports_search_mcp(client, server),
                expected,
                "{client} / {server:?}"
            );
        }
    }

    #[test]
    fn extracts_version_from_latest_tag() {
        assert_eq!(
            extract_version_from_latest_tag("rust-v1.5.0").expect("failed to parse version"),
            "1.5.0"
        );
    }

    #[test]
    fn latest_tag_without_prefix_is_invalid() {
        assert!(extract_version_from_latest_tag("v1.5.0").is_err());
    }

    #[test]
    fn prerelease_version_is_not_considered_newer() {
        assert_eq!(is_newer("0.11.0-beta.1", "0.11.0"), None);
        assert_eq!(is_newer("1.0.0-rc.1", "1.0.0"), None);
    }

    #[test]
    fn plain_semver_comparisons_work() {
        assert_eq!(is_newer("0.11.1", "0.11.0"), Some(true));
        assert_eq!(is_newer("0.11.0", "0.11.1"), Some(false));
        assert_eq!(is_newer("1.0.0", "0.9.9"), Some(true));
        assert_eq!(is_newer("0.9.9", "1.0.0"), Some(false));
    }

    #[test]
    fn fork_release_comparisons_work() {
        assert_eq!(is_newer("202608231531", "202608231530"), Some(true));
        assert_eq!(is_newer("202608231530", "202608231531"), Some(false));
        assert_eq!(is_newer("202608231530", "0.145.0"), None);
    }

    #[test]
    fn source_build_version_is_not_checked() {
        assert!(is_source_build_version("0.0.0"));
        assert!(!is_source_build_version("0.1.0"));
    }

    #[test]
    fn whitespace_is_ignored() {
        assert_eq!(
            parse_version(" 1.2.3 \n"),
            Some(ParsedVersion::Semver((1, 2, 3)))
        );
        assert_eq!(is_newer(" 1.2.3 ", "1.2.2"), Some(true));
    }

    #[test]
    fn stable_clients_only_warn_for_older_releases() {
        for (client, server, expected) in [
            ("0.152.1", "0.152.0", Some(ServerVersionNoticeKind::Older)),
            ("0.153.0", "0.152.1", Some(ServerVersionNoticeKind::Older)),
            (
                "0.153.0",
                "0.153.0-alpha.10.1",
                Some(ServerVersionNoticeKind::Older),
            ),
            (
                "0.156.0",
                "0.155.0-alpha.12",
                Some(ServerVersionNoticeKind::Older),
            ),
            ("0.153.0", "0.153.0", None),
            ("0.153.0", "0.154.0", None),
            ("0.153.0", "0.154.0-alpha.1", None),
            ("0.153.0", "0.0.0", None),
            ("0.153.0", "0.0.0-alpha.1", None),
            ("0.153.0", "0.152.0+dev", None),
        ] {
            assert_eq!(server_version_notice_kind(client, server), expected);
        }
    }

    #[test]
    fn prerelease_clients_compare_within_the_same_release_line() {
        for (newer, older) in [
            ("0.155.0-alpha.23", "0.155.0-alpha.22"),
            ("0.155.0-alpha.24", "0.155.0-alpha.23"),
            ("0.153.0-alpha.10", "0.153.0-alpha.9"),
            ("0.153.0-alpha.10.1", "0.153.0-alpha.9.2"),
            ("0.153.0-alpha.10.10", "0.153.0-alpha.10.9"),
            ("0.153.0-alpha.10.1", "0.153.0-alpha.10"),
            ("0.155.0", "0.155.0-alpha.23"),
        ] {
            assert_eq!(
                server_version_notice_kind(newer, older),
                Some(ServerVersionNoticeKind::Older)
            );
            assert_eq!(server_version_notice_kind(older, newer), None);
            assert_eq!(server_version_notice_kind(newer, newer), None);
        }
    }

    #[test]
    fn prerelease_clients_on_other_release_lines_and_local_clients_warn_for_mismatches() {
        for (client, server) in [
            ("0.155.0-alpha.23", "0.156.0"),
            ("0.155.0-alpha.12", "0.154.0"),
            ("0.0.0", "0.153.0"),
            ("0.0.0", "0.153.0-alpha.10"),
            ("0.153.0+dev", "0.153.0"),
            ("0.153.0-alpha.10", "0.0.0"),
        ] {
            assert_eq!(
                server_version_notice_kind(client, server),
                Some(ServerVersionNoticeKind::Different)
            );
            assert_eq!(server_version_notice_kind(client, client), None);
        }
    }

    #[test]
    fn unknown_or_malformed_versions_do_not_produce_notices() {
        for version in [
            "unknown",
            "dev",
            "0.0.0.0",
            "0.153",
            "0.153.0.1",
            " 0.153.0",
            "+0.153.0",
            "0.0153.0",
            "0.153.0-alpha.01",
            "0.153.0-alpha..1",
        ] {
            for release in ["0.153.0", "0.153.0-alpha.10", "0.0.0", "202611211200"] {
                assert_eq!(server_version_notice_kind(version, release), None);
                assert_eq!(server_version_notice_kind(release, version), None);
            }
        }
        assert_eq!(
            server_version_notice_kind("202611211200", " 202611211100"),
            None
        );
        assert_eq!(
            server_version_notice_kind(" 202611211200", "202611211100"),
            None
        );
    }

    #[test]
    fn fork_release_clients_compare_and_detect_release_line_mismatches() {
        for (client, server, expected) in [
            (
                "202611211200",
                "202611211159",
                Some(ServerVersionNoticeKind::Older),
            ),
            ("202611211200", "202611211200", None),
            ("202611211159", "202611211200", None),
            ("202611211200", "0.0.0", None),
            ("202611211200", "0.153.0+dev", None),
            (
                "202611211200",
                "0.153.0",
                Some(ServerVersionNoticeKind::Different),
            ),
            (
                "0.0.0",
                "202611211200",
                Some(ServerVersionNoticeKind::Different),
            ),
            (
                "0.153.0",
                "202611211200",
                Some(ServerVersionNoticeKind::Different),
            ),
            (
                "0.155.0-alpha.1",
                "202611211200",
                Some(ServerVersionNoticeKind::Different),
            ),
        ] {
            assert_eq!(
                server_version_notice_kind(client, server),
                expected,
                "client={client}, server={server}"
            );
        }
    }
}
