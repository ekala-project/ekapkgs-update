use super::*;

#[test]
fn test_from_url_github() {
    let url = "https://github.com/owner/repo";
    let source = UpstreamSource::from_url(url);
    assert!(matches!(
        source,
        Some(UpstreamSource::GitHub { ref owner, ref repo })
            if owner == "owner" && repo == "repo"
    ));
}

#[test]
fn test_from_url_gitlab() {
    let url = "https://gitlab.com/owner/project";
    let source = UpstreamSource::from_url(url);
    assert!(matches!(
        source,
        Some(UpstreamSource::GitLab { ref instance, ref owner, ref project })
            if instance == "gitlab.com" && owner == "owner" && project == "project"
    ));
}

#[test]
fn test_from_url_invalid() {
    let url = "https://example.com/some/path";
    let source = UpstreamSource::from_url(url);
    assert!(source.is_none());
}

#[test]
fn test_from_url_pypi_project() {
    let url = "https://pypi.org/project/requests/";
    let source = UpstreamSource::from_url(url);
    assert!(matches!(
        source,
        Some(UpstreamSource::PyPI { ref pname }) if pname == "requests"
    ));
}

#[test]
fn test_from_url_pypi_python_org() {
    let url = "https://pypi.python.org/project/django/";
    let source = UpstreamSource::from_url(url);
    assert!(matches!(
        source,
        Some(UpstreamSource::PyPI { ref pname }) if pname == "django"
    ));
}

#[test]
fn test_from_url_pypi_files() {
    let url = "https://files.pythonhosted.org/packages/abc/def/requests-2.28.1.tar.gz";
    let source = UpstreamSource::from_url(url);
    assert!(matches!(
        source,
        Some(UpstreamSource::PyPI { ref pname }) if pname == "requests"
    ));
}

#[test]
fn test_from_url_pypi_mirror() {
    let url = "mirror://pypi/a/azure-mgmt-advisor/azure-mgmt-advisor-9.0.0.zip";
    let source = UpstreamSource::from_url(url);
    assert!(matches!(
        source,
        Some(UpstreamSource::PyPI { ref pname }) if pname == "azure-mgmt-advisor"
    ));
}

#[test]
fn test_from_url_pypi_mirror_single_letter() {
    let url = "mirror://pypi/r/requests/requests-2.28.1.tar.gz";
    let source = UpstreamSource::from_url(url);
    assert!(matches!(
        source,
        Some(UpstreamSource::PyPI { ref pname }) if pname == "requests"
    ));
}

#[test]
fn test_from_url_sourceforge_mirror_shapes() {
    for url in [
        "mirror://sourceforge/conspy/conspy-1.16.tar.gz",
        "mirror://sourceforge/project/conspy/conspy-1.16-1/conspy-1.16.tar.gz",
        "mirror://sourceforge/projects/conspy/files/conspy-1.16.tar.gz",
        "mirror://sourceforge//conspy/files/conspy-1.16.tar.gz",
    ] {
        let source = UpstreamSource::from_url(url);
        assert!(
            matches!(
                source,
                Some(UpstreamSource::DirectoryListing { ref base_url, ref pname })
                    if pname == "conspy"
                        && base_url == "https://sourceforge.net/projects/conspy/files/"
            ),
            "{url}: {source:?}"
        );
    }
    assert!(UpstreamSource::from_url("mirror://sourceforge/project/").is_none());
}

#[test]
fn test_description_github() {
    let source = UpstreamSource::GitHub {
        owner: "owner".to_owned(),
        repo: "repo".to_owned(),
    };
    assert_eq!(source.description(), "GitHub repo: owner/repo");
}

#[test]
fn test_description_gitlab() {
    let source = UpstreamSource::GitLab {
        instance: "gitlab.com".to_owned(),
        owner: "owner".to_owned(),
        project: "project".to_owned(),
    };
    assert_eq!(
        source.description(),
        "GitLab project: gitlab.com/owner/project"
    );
}

#[test]
fn test_get_version() {
    let release = Release {
        tag_name: "v1.2.3".to_owned(),
        is_prerelease: false,
    };
    assert_eq!(release.version(), "1.2.3");
}

// SemverStrategy tests
#[test]
fn test_semver_strategy_from_str() {
    assert_eq!(
        SemverStrategy::from_str("latest").unwrap(),
        SemverStrategy::Latest
    );
    assert_eq!(
        SemverStrategy::from_str("major").unwrap(),
        SemverStrategy::Major
    );
    assert_eq!(
        SemverStrategy::from_str("minor").unwrap(),
        SemverStrategy::Minor
    );
    assert_eq!(
        SemverStrategy::from_str("patch").unwrap(),
        SemverStrategy::Patch
    );

    // Test case insensitivity
    assert_eq!(
        SemverStrategy::from_str("LATEST").unwrap(),
        SemverStrategy::Latest
    );
    assert_eq!(
        SemverStrategy::from_str("MaJoR").unwrap(),
        SemverStrategy::Major
    );

    // Test invalid
    assert!(SemverStrategy::from_str("invalid").is_err());
}

// is_version_acceptable tests - Latest strategy
#[test]
fn test_version_acceptable_latest() {
    // Latest accepts any newer version
    assert!(is_version_acceptable(
        "1.0.0",
        "2.0.0",
        SemverStrategy::Latest
    ));
    assert!(is_version_acceptable(
        "1.0.0",
        "1.1.0",
        SemverStrategy::Latest
    ));
    assert!(is_version_acceptable(
        "1.0.0",
        "1.0.1",
        SemverStrategy::Latest
    ));

    // Doesn't accept same or older
    assert!(!is_version_acceptable(
        "1.0.0",
        "1.0.0",
        SemverStrategy::Latest
    ));
    assert!(!is_version_acceptable(
        "2.0.0",
        "1.0.0",
        SemverStrategy::Latest
    ));
}

// is_version_acceptable tests - Major strategy
#[test]
fn test_version_acceptable_major() {
    // Major accepts any newer version (same as latest)
    assert!(is_version_acceptable(
        "1.0.0",
        "2.0.0",
        SemverStrategy::Major
    ));
    assert!(is_version_acceptable(
        "1.0.0",
        "1.1.0",
        SemverStrategy::Major
    ));
    assert!(is_version_acceptable(
        "1.0.0",
        "1.0.1",
        SemverStrategy::Major
    ));

    // Doesn't accept same or older
    assert!(!is_version_acceptable(
        "1.0.0",
        "1.0.0",
        SemverStrategy::Major
    ));
    assert!(!is_version_acceptable(
        "2.0.0",
        "1.0.0",
        SemverStrategy::Major
    ));
}

// is_version_acceptable tests - Minor strategy
#[test]
fn test_version_acceptable_minor() {
    // Minor accepts only same major version
    assert!(is_version_acceptable(
        "1.0.0",
        "1.1.0",
        SemverStrategy::Minor
    ));
    assert!(is_version_acceptable(
        "1.0.0",
        "1.0.1",
        SemverStrategy::Minor
    ));
    assert!(is_version_acceptable(
        "1.5.2",
        "1.9.0",
        SemverStrategy::Minor
    ));

    // Doesn't accept different major version
    assert!(!is_version_acceptable(
        "1.0.0",
        "2.0.0",
        SemverStrategy::Minor
    ));
    assert!(!is_version_acceptable(
        "1.0.0",
        "2.1.0",
        SemverStrategy::Minor
    ));

    // Doesn't accept same or older
    assert!(!is_version_acceptable(
        "1.5.0",
        "1.5.0",
        SemverStrategy::Minor
    ));
    assert!(!is_version_acceptable(
        "1.5.0",
        "1.4.0",
        SemverStrategy::Minor
    ));
}

// is_version_acceptable tests - Patch strategy
#[test]
fn test_version_acceptable_patch() {
    // Patch accepts only same major.minor version
    assert!(is_version_acceptable(
        "1.0.0",
        "1.0.1",
        SemverStrategy::Patch
    ));
    assert!(is_version_acceptable(
        "1.0.0",
        "1.0.9",
        SemverStrategy::Patch
    ));
    assert!(is_version_acceptable(
        "2.3.4",
        "2.3.5",
        SemverStrategy::Patch
    ));

    // Doesn't accept different minor version
    assert!(!is_version_acceptable(
        "1.0.0",
        "1.1.0",
        SemverStrategy::Patch
    ));
    assert!(!is_version_acceptable(
        "1.0.0",
        "1.1.1",
        SemverStrategy::Patch
    ));

    // Doesn't accept different major version
    assert!(!is_version_acceptable(
        "1.0.0",
        "2.0.0",
        SemverStrategy::Patch
    ));
    assert!(!is_version_acceptable(
        "1.0.0",
        "2.0.1",
        SemverStrategy::Patch
    ));

    // Doesn't accept same or older
    assert!(!is_version_acceptable(
        "1.0.5",
        "1.0.5",
        SemverStrategy::Patch
    ));
    assert!(!is_version_acceptable(
        "1.0.5",
        "1.0.4",
        SemverStrategy::Patch
    ));
}

// Test with version prefixes
#[test]
fn test_version_acceptable_with_prefixes() {
    // v prefix
    assert!(is_version_acceptable(
        "v1.0.0",
        "v2.0.0",
        SemverStrategy::Latest
    ));
    assert!(is_version_acceptable(
        "v1.0.0",
        "2.0.0",
        SemverStrategy::Latest
    ));
    assert!(is_version_acceptable(
        "1.0.0",
        "v2.0.0",
        SemverStrategy::Latest
    ));

    // Minor with v prefix
    assert!(is_version_acceptable(
        "v1.0.0",
        "v1.1.0",
        SemverStrategy::Minor
    ));
    assert!(!is_version_acceptable(
        "v1.0.0",
        "v2.0.0",
        SemverStrategy::Minor
    ));
}

// Test non-semver versions
#[test]
fn test_version_acceptable_non_semver() {
    // Latest/Major strategies should fall back to string comparison
    assert!(is_version_acceptable(
        "2024.01.01",
        "2024.12.01",
        SemverStrategy::Latest
    ));
    assert!(is_version_acceptable(
        "2024.01.01",
        "2024.12.01",
        SemverStrategy::Major
    ));

    // Minor/Patch compare the leading numbers (leading zeros allowed)
    assert!(is_version_acceptable(
        "2024.01.01",
        "2024.12.01",
        SemverStrategy::Minor
    ));
    assert!(!is_version_acceptable(
        "2024.01.01",
        "2024.12.01",
        SemverStrategy::Patch
    ));
}

// Test edge case: version 0.x.y
#[test]
fn test_version_acceptable_zero_versions() {
    // 0.x versions
    assert!(is_version_acceptable(
        "0.1.0",
        "0.2.0",
        SemverStrategy::Latest
    ));
    assert!(is_version_acceptable(
        "0.1.0",
        "0.2.0",
        SemverStrategy::Major
    ));
    assert!(is_version_acceptable(
        "0.1.0",
        "0.2.0",
        SemverStrategy::Minor
    ));
    assert!(!is_version_acceptable(
        "0.1.0",
        "0.2.0",
        SemverStrategy::Patch
    ));

    assert!(is_version_acceptable(
        "0.1.0",
        "0.1.1",
        SemverStrategy::Patch
    ));
}

// Test two-component version comparison (the libdeflate 1.25 vs 1.9 issue)
#[test]
fn test_version_acceptable_two_components() {
    // This is the key test case: 1.25 should be considered newer than 1.9
    assert!(!is_version_acceptable(
        "1.25",
        "1.9",
        SemverStrategy::Latest
    ));
    assert!(is_version_acceptable("1.9", "1.25", SemverStrategy::Latest));

    // More two-component version tests
    assert!(is_version_acceptable("1.0", "1.1", SemverStrategy::Latest));
    assert!(is_version_acceptable("1.9", "1.10", SemverStrategy::Latest));
    assert!(is_version_acceptable("2.0", "2.1", SemverStrategy::Latest));

    // Two-component with Minor strategy
    assert!(is_version_acceptable("1.9", "1.25", SemverStrategy::Minor));
    assert!(!is_version_acceptable("1.9", "2.0", SemverStrategy::Minor));

    // Two-component with Patch strategy (should upgrade minor version)
    assert!(!is_version_acceptable("1.9", "1.25", SemverStrategy::Patch));
    assert!(is_version_acceptable("1.9", "1.9.1", SemverStrategy::Patch));
}

// Test mixed component version comparison
#[test]
fn test_version_acceptable_mixed_components() {
    // Two-component current, three-component new
    assert!(is_version_acceptable(
        "1.9",
        "1.25.0",
        SemverStrategy::Latest
    ));
    assert!(is_version_acceptable(
        "1.9",
        "1.9.1",
        SemverStrategy::Latest
    ));

    // Three-component current, two-component new
    assert!(is_version_acceptable(
        "1.9.0",
        "1.25",
        SemverStrategy::Latest
    ));
    assert!(!is_version_acceptable(
        "1.25.0",
        "1.9",
        SemverStrategy::Latest
    ));
}

// Test that single-component versions are rejected
#[test]
fn test_version_acceptable_scheme_change_rejected() {
    // Single-component versions should be rejected (no major.minor)
    // Date-like version (the ninja 120715 case)
    assert!(!is_version_acceptable(
        "1.13.1",
        "120715",
        SemverStrategy::Latest
    ));
    assert!(!is_version_acceptable(
        "1.13.1",
        "120715",
        SemverStrategy::Minor
    ));

    // A dotted version never moves to a dot-less one
    assert!(!is_version_acceptable("1.0.0", "2", SemverStrategy::Latest));

    // With v prefix
    assert!(!is_version_acceptable(
        "v1.0.0",
        "v2",
        SemverStrategy::Latest
    ));

    // Two-component versions should still work
    assert!(is_version_acceptable(
        "1.13",
        "1.14",
        SemverStrategy::Latest
    ));
    assert!(is_version_acceptable(
        "1.13.1",
        "1.13.2",
        SemverStrategy::Latest
    ));
}

// Regression tests: version downgrades that were previously accepted
#[test]
fn test_version_acceptable_four_component_downgrade() {
    // oniguruma: 6.9.10 -> 6.9.7.1 is a downgrade (4-component version)
    assert!(!is_version_acceptable(
        "6.9.10",
        "6.9.7.1",
        SemverStrategy::Latest
    ));

    // pkginfo: 1.12.1.2 -> 1.9.6 is a downgrade
    assert!(!is_version_acceptable(
        "1.12.1.2",
        "1.9.6",
        SemverStrategy::Latest
    ));

    // lz4: 1.10.0 -> 1.8.1.2 is a downgrade
    assert!(!is_version_acceptable(
        "1.10.0",
        "1.8.1.2",
        SemverStrategy::Latest
    ));
}

#[test]
fn test_version_acceptable_four_component_upgrade() {
    // 6.9.7.1 -> 6.9.10 is an upgrade
    assert!(is_version_acceptable(
        "6.9.7.1",
        "6.9.10",
        SemverStrategy::Latest
    ));

    // 1.9.6 -> 1.12.1.2 is an upgrade
    assert!(is_version_acceptable(
        "1.9.6",
        "1.12.1.2",
        SemverStrategy::Latest
    ));
}

#[test]
fn test_version_acceptable_embedded_prerelease() {
    // typing-extensions: 4.15.0 -> 4.7.0rc1 is a downgrade AND a prerelease
    assert!(!is_version_acceptable(
        "4.15.0",
        "4.7.0rc1",
        SemverStrategy::Latest
    ));

    // Even if the prerelease were newer, the version comparison should work
    assert!(!is_version_acceptable(
        "5.0.0",
        "4.7.0rc1",
        SemverStrategy::Latest
    ));
}

#[test]
fn test_version_acceptable_mixed_component_counts() {
    // 3-component vs 4-component, both should work correctly
    assert!(is_version_acceptable(
        "1.2.3",
        "1.2.4.1",
        SemverStrategy::Latest
    ));
    assert!(!is_version_acceptable(
        "1.2.4",
        "1.2.3.9",
        SemverStrategy::Latest
    ));
}

#[test]
fn test_version_looks_prerelease() {
    assert!(version_looks_prerelease("6.0.0-Alpha9"));
    assert!(version_looks_prerelease("1.0.0-beta.1"));
    assert!(version_looks_prerelease("4.7.0rc1"));
    assert!(version_looks_prerelease("2.2.2-alpha"));
    assert!(version_looks_prerelease("1.0.0-dev1"));
    assert!(version_looks_prerelease("1.0.0-preview.3"));
    assert!(version_looks_prerelease("3.1.0rc2"));
    assert!(version_looks_prerelease("1.0.0pre4"));
    // PEP 440 short forms
    assert!(version_looks_prerelease("2.0.0a1"));
    assert!(version_looks_prerelease("3.0b2"));
    assert!(version_looks_prerelease("1.0c1"));
    assert!(version_looks_prerelease("6.0a1"));
    // Snapshot / channel / milestone builds
    assert!(version_looks_prerelease("1.0.0-canary.3"));
    assert!(version_looks_prerelease("15.0.0-next.1"));
    assert!(version_looks_prerelease("2.0-SNAPSHOT"));
    assert!(version_looks_prerelease("1.2.0-nightly.20240101"));
    assert!(version_looks_prerelease("5.0-M1"));
    assert!(version_looks_prerelease("1.0.0-insiders"));
    assert!(version_looks_prerelease("21-ea"));
    assert!(version_looks_prerelease("1.0.0-prerelease"));

    // These should NOT be flagged as prerelease
    assert!(!version_looks_prerelease("1.2.3"));
    assert!(!version_looks_prerelease("6.9.10"));
    assert!(!version_looks_prerelease("2.0.0"));
    // "process" contains "pre" but not in a version context
    assert!(!version_looks_prerelease("1.0.0"));
    // Letter releases, post releases and unstable snapshots are not prereleases
    assert!(!version_looks_prerelease("1.1.1w"));
    assert!(!version_looks_prerelease("1.1.1a"));
    assert!(!version_looks_prerelease("2.0.0.post1"));
    assert!(!version_looks_prerelease("0-unstable-2024-02-01"));
    assert!(!version_looks_prerelease("1.2.3-unstable-2024-01-01"));
    assert!(!version_looks_prerelease("9.1m"));

    // Ordering agrees: prereleases rank below their release.
    for pre in [
        "1.0.0-canary.3",
        "1.0.0-SNAPSHOT",
        "1.0c1",
        "1.0-M2",
        "1.0.0-next.1",
    ] {
        assert_eq!(
            compare_version_components(pre, "1.0.0"),
            std::cmp::Ordering::Less,
            "{pre}"
        );
    }
}

#[test]
fn test_compare_version_components() {
    use std::cmp::Ordering;

    // Basic comparisons
    assert_eq!(compare_version_components("1.2.3", "1.2.4"), Ordering::Less);
    assert_eq!(
        compare_version_components("1.2.4", "1.2.3"),
        Ordering::Greater
    );
    assert_eq!(
        compare_version_components("1.2.3", "1.2.3"),
        Ordering::Equal
    );

    // The key regression: numeric vs lexicographic
    assert_eq!(
        compare_version_components("6.9.10", "6.9.7"),
        Ordering::Greater
    );
    assert_eq!(
        compare_version_components("1.12.1", "1.9.6"),
        Ordering::Greater
    );
    assert_eq!(
        compare_version_components("4.15.0", "4.7.0"),
        Ordering::Greater
    );

    // Different component counts
    assert_eq!(
        compare_version_components("1.2.3", "1.2.3.1"),
        Ordering::Less
    );
    assert_eq!(
        compare_version_components("1.2.3.1", "1.2.3"),
        Ordering::Greater
    );
}

#[test]
fn test_script_source_properties() {
    let source = UpstreamSource::Script {
        script_path: "/nix/store/abc-list-versions".to_owned(),
    };
    assert_eq!(source.source_type(), "script");
    assert_eq!(source.source_key(), "/nix/store/abc-list-versions");
    assert_eq!(
        source.description(),
        "Custom script: /nix/store/abc-list-versions"
    );
    assert!(source.instance().is_none());
    assert!(source.feed_urls().is_empty());
}

#[tokio::test]
async fn test_fetch_script_releases() {
    use std::io::Write;
    use tempfile::NamedTempFile;

    // Create a temporary script that outputs versions
    let mut script = NamedTempFile::new().unwrap();
    writeln!(
        script,
        "#!/bin/sh\nprintf '3.28.1\\n3.29.0\\n3.29.1\\n3.30.0-rc1\\n'"
    )
    .unwrap();

    // Make it executable
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(script.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Close the file handle (avoids ETXTBSY) while keeping the path alive
    let script_path = script.into_temp_path();
    let path_str = script_path.to_str().unwrap().to_owned();

    let source = UpstreamSource::Script {
        script_path: path_str,
    };

    // Another test forking while this script was still open for writing can
    // make exec fail with ETXTBSY ("Text file busy") for a moment.
    let mut attempts = 0;
    let releases = loop {
        match source.fetch_all_releases().await {
            Err(e) if attempts < 20 && format!("{e:#}").contains("Text file busy") => {
                attempts += 1;
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            },
            result => break result.unwrap(),
        }
    };
    assert_eq!(releases.len(), 4);
    assert_eq!(releases[0].tag_name, "3.28.1");
    assert_eq!(releases[1].tag_name, "3.29.0");
    assert_eq!(releases[2].tag_name, "3.29.1");
    assert_eq!(releases[3].tag_name, "3.30.0-rc1");

    // Non-prerelease versions
    assert!(!releases[0].is_prerelease);
    assert!(!releases[1].is_prerelease);
    assert!(!releases[2].is_prerelease);
    // rc1 should be detected as prerelease
    assert!(releases[3].is_prerelease);
}

#[test]
fn test_git_repo_name() {
    let cases = [
        (
            UpstreamSource::GitHub {
                owner: "HDFGroup".to_owned(),
                repo: "hdf5".to_owned(),
            },
            Some("hdf5"),
        ),
        (
            UpstreamSource::GitLab {
                instance: "gitlab.freedesktop.org".to_owned(),
                owner: "mesa".to_owned(),
                project: "group/sub/drm".to_owned(),
            },
            Some("drm"),
        ),
        (
            UpstreamSource::SourceHut {
                owner: "~sircmpwn".to_owned(),
                repo: "scdoc".to_owned(),
            },
            Some("scdoc"),
        ),
        // PyPI "tags" are bare versions
        (
            UpstreamSource::PyPI {
                pname: "requests".to_owned(),
            },
            None,
        ),
    ];
    for (source, expected) in cases {
        assert_eq!(source.git_repo_name(), expected, "{source:?}");
    }
}

#[test]
fn test_find_explicit_release() {
    let tags = |names: &[&str]| -> Vec<Release> {
        names
            .iter()
            .map(|name| Release {
                tag_name: (*name).to_owned(),
                is_prerelease: false,
            })
            .collect()
    };
    /// (tags, target, version regex, expected tag)
    type Case<'a> = (&'a [&'a str], &'a str, Option<&'a str>, Option<&'a str>);
    let cases: [Case<'_>; 6] = [
        // the version without the tag's prefix
        (&["v1.4.0", "v1.3.0"], "1.4.0", None, Some("v1.4.0")),
        // the tag name itself
        (&["v1.4.0"], "v1.4.0", None, Some("v1.4.0")),
        (&["1.4.0"], "1.4.0", None, Some("1.4.0")),
        // a tag the regex doesn't match is skipped, not an error
        (
            &["vscode-v0.2.0", "release-3.12.6"],
            "3.12.6",
            Some(r"release-(.*)"),
            Some("release-3.12.6"),
        ),
        (&["vscode-v0.2.0"], "3.12.6", Some(r"release-(.*)"), None),
        (&["v1.3.0"], "1.4.0", None, None),
    ];
    for (names, target, regex, expected) in cases {
        let found = find_explicit_release(tags(names), target, regex);
        assert_eq!(
            found.map(|r| r.tag_name).as_deref(),
            expected,
            "{names:?} / {target} / {regex:?}"
        );
    }
}

#[test]
fn test_version_acceptable_table() {
    use SemverStrategy::{Latest, Major, Minor, Patch};
    // (current, new, strategy, accepted)
    let cases = [
        // Dot-less counters and dates update under Latest/Major
        ("137", "138", Latest, true),
        ("1", "2", Latest, true),
        ("137", "138", Major, true),
        ("138", "137", Latest, false),
        ("20240115", "20240201", Latest, true),
        ("2024-01-15", "2024-02-01", Latest, true),
        ("2024-02-01", "2024-01-15", Latest, false),
        // ... but not under Minor/Patch (no minor component)
        ("137", "138", Minor, false),
        ("20240115", "20240201", Patch, false),
        // Never across schemes
        ("137", "20240115", Latest, false),
        ("20240115", "138", Latest, false),
        ("1.13.1", "120715", Latest, false),
        ("120715", "1.13.1", Latest, false),
        ("2024-01-15", "1.2.3", Latest, false),
        // Non-numeric tags
        ("1.2.3", "latest", Latest, false),
        ("137", "nightly", Latest, false),
        // Minor/Patch with more than three components
        ("1.2.3.4", "1.2.3.5", Patch, true),
        ("1.2.3.4", "1.2.4.0", Patch, true),
        ("1.2.3.4", "1.3.0.0", Patch, false),
        ("1.2.3.4", "1.3.0.0", Minor, true),
        ("1.2.3.4", "2.0.0.0", Minor, false),
        ("2024.01.15", "2024.01.20", Patch, true),
        ("2024.01.15", "2024.02.01", Minor, true),
        ("2024.12.15", "2025.01.01", Minor, false),
        // Prereleases rank below their release
        ("3.0.0rc1", "3.0.0", Latest, true),
        ("3.0.0-rc1", "3.0.0", Patch, true),
        ("3.0.0", "3.0.0rc1", Latest, false),
        ("1.0.0rc1", "1.0.0rc2", Latest, true),
        ("1.10", "1.9", Latest, false),
        ("1.9", "1.10", Minor, true),
    ];
    for (current, new, strategy, expected) in cases {
        assert_eq!(
            is_version_acceptable(current, new, strategy),
            expected,
            "{current} -> {new} ({strategy})"
        );
    }
}

#[test]
fn test_find_best_release_order() {
    let tags = |names: &[&str]| -> Vec<Release> {
        names
            .iter()
            .map(|name| Release {
                tag_name: (*name).to_owned(),
                is_prerelease: false,
            })
            .collect()
    };
    /// (tags, current, strategy, version regex, expected tag)
    type Case<'a> = (
        &'a [&'a str],
        &'a str,
        SemverStrategy,
        Option<&'a str>,
        &'a str,
    );
    let cases: [Case<'_>; 10] = [
        (
            &["1.9", "1.10"],
            "1.8",
            SemverStrategy::Latest,
            None,
            "1.10",
        ),
        (
            &["v1.10", "v1.9"],
            "1.8",
            SemverStrategy::Latest,
            None,
            "v1.10",
        ),
        (
            &["1.9.5", "2.0"],
            "1.0",
            SemverStrategy::Latest,
            None,
            "2.0",
        ),
        (
            &["2.0", "1.9.5"],
            "1.0",
            SemverStrategy::Minor,
            None,
            "1.9.5",
        ),
        (
            &["6.9.7.1", "6.9.10", "6.9.8"],
            "6.9.6",
            SemverStrategy::Latest,
            None,
            "6.9.10",
        ),
        (
            &["137", "140", "139"],
            "136",
            SemverStrategy::Latest,
            None,
            "140",
        ),
        // The sort key is the regex-captured version
        (
            &["v1.9-release", "v1.10-release"],
            "1.8",
            SemverStrategy::Latest,
            Some(r"v(.*)-release"),
            "v1.10-release",
        ),
        // Underscore tags compare like the dotted version packages write.
        (
            &["R_2_5_0", "R_2_7_0", "R_2_6_0"],
            "2.6.0",
            SemverStrategy::Minor,
            None,
            "R_2_7_0",
        ),
        (
            &["OpenSSL_1_1_1v", "OpenSSL_1_1_1w"],
            "1.1.1v",
            SemverStrategy::Patch,
            None,
            "OpenSSL_1_1_1w",
        ),
        // grig switched from `GRIG-0_9_1` to plain `0.10.0`.
        (
            &["GRIG-0_9_0", "0.10.0", "GRIG-0_9_1"],
            "0.9.1",
            SemverStrategy::Latest,
            None,
            "0.10.0",
        ),
    ];
    for (names, current, strategy, regex, expected) in cases {
        let policy = VersionPolicy {
            strategy,
            version_regex: regex.map(str::to_owned),
            ..VersionPolicy::default()
        };
        let best = find_best_release(tags(names), current, &policy, None, None)
            .unwrap_or_else(|e| panic!("{names:?}: {e}"));
        assert_eq!(best.tag_name, expected, "{names:?}");
    }
}

#[test]
fn test_resolved_version_and_tag_prefixes() {
    // (tag, version regex, resolved version)
    let cases = [
        ("v1.2.3-release", Some(r"v(.*)-release"), "1.2.3"),
        ("v1.2.3-release", None, "1.2.3-release"),
        // A regex capture separated by underscores is written with dots.
        ("NSS_3_135_RTM", Some(r"^NSS_([0-9_]+)_RTM$"), "3.135"),
        ("release_1.2_beta", Some(r"^release_(.*)$"), "1.2_beta"),
        ("lz4-1.9.4", None, "1.9.4"),
        ("gtk4-4.12.0", None, "4.12.0"),
        ("py3_2.0", None, "2.0"),
        ("release-2.3.4", None, "2.3.4"),
        ("myapp-v2.3.4", None, "2.3.4"),
        ("v2-1.0", None, "1.0"),
        ("x264-r3108", None, "3108"),
        ("curl-8_5_0", None, "8.5.0"),
        ("GRIG-0_9_1", None, "0.9.1"),
        ("0.10.0", None, "0.10.0"),
        ("R_2_6_0_RC1", None, "2.6.0_RC1"),
        ("2024_01_15.1", None, "2024_01_15.1"),
        ("1.2.3-rc1", None, "1.2.3-rc1"),
        ("2024-01-15", None, "2024-01-15"),
    ];
    for (tag, regex, expected) in cases {
        let release = Release {
            tag_name: tag.to_owned(),
            is_prerelease: false,
        };
        assert_eq!(
            release.resolved_version(regex, "").unwrap(),
            expected,
            "{tag} / {regex:?}"
        );
    }
}

/// Tags whose name ends in digits glued to letters, followed by an
/// underscore-separated version: the glued digits are the version's major
/// only when the package's version has that many numbers (and not the count
/// without them).
#[test]
fn test_version_like_name_digits_before_underscore_version() {
    // (tag, current version, version for that package)
    let cases = [
        // libnl spells 3.12.0 as `libnl3_12_0`.
        ("libnl3_12_0", "3.11.0", "3.12.0"),
        ("libnl3_2_25", "3.11.0", "3.2.25"),
        // Too few numbers to be a 3.x.y version either way: unchanged.
        ("libnl3_0", "3.11.0", "0"),
        // Hypothetical GTK 2 tag: `gtk2_24_33` is 2.24.33.
        ("gtk2_24_33", "2.24.32", "2.24.33"),
        // `SDL2` is the name: 2.30.0 has three numbers, like `2_30_0`.
        ("SDL2_2_30_0", "2.28.5", "2.30.0"),
        // HDF5's tags: dotted or suffixed versions are never extended.
        ("hdf5_1.14.6", "1.14.5", "1.14.6"),
        ("hdf5_2.1.0", "1.14.6", "2.1.0"),
        ("hdf5_1_10_9-base", "1.10.8", "1.10.9-base"),
        // Ambiguous with the package's own count: the name keeps its digits.
        ("hdf5_1_14_3", "1.14.2", "1.14.3"),
        // Digits not glued to a name, or not behind `_`: unchanged.
        ("curl-8_5_0", "8.4.0", "8.5.0"),
        ("R_2_6_0", "2.5.0", "2.6.0"),
        ("OpenSSL_1_1_1w", "1.1.1v", "1.1.1w"),
        ("icu4c-74_2", "74.1", "74.2"),
        ("libpng16", "1.6.43", "16"),
        ("e2fsprogs-v1.47.0", "1.46.5", "1.47.0"),
        ("python3.12-3.12.1", "3.12.0", "3.12.1"),
        ("x264-r3108", "3107", "3108"),
        ("v8-12.0.1", "12.0.0", "12.0.1"),
    ];
    for (tag, current, expected) in cases {
        let release = Release {
            tag_name: tag.to_owned(),
            is_prerelease: false,
        };
        assert_eq!(
            release.version_like(current),
            expected,
            "{tag} at {current}"
        );
        assert_eq!(
            release.resolved_version(None, current).unwrap(),
            expected,
            "{tag} at {current}"
        );
    }

    // Without a current version the glued digits stay the name's.
    let libnl = Release {
        tag_name: "libnl3_12_0".to_owned(),
        is_prerelease: false,
    };
    assert_eq!(libnl.version(), "12.0");
}

/// The whole selection reads libnl's tags as 3.x.y: the target, its
/// strategy check and the explicit lookup of that target.
#[test]
fn test_libnl_tags_select_the_dotted_version() {
    let tags = |names: &[&str]| -> Vec<Release> {
        names
            .iter()
            .map(|name| Release {
                tag_name: (*name).to_owned(),
                is_prerelease: false,
            })
            .collect()
    };
    let names = [
        "libnl3_2_25",
        "libnl3_10_0",
        "libnl3_12_0",
        "libnl3_11_0",
        "libnl3_0",
    ];
    for strategy in [SemverStrategy::Latest, SemverStrategy::Minor] {
        let policy = VersionPolicy {
            strategy,
            ..VersionPolicy::default()
        };
        let (release, version) = policy
            .best_release(tags(&names), "3.11.0")
            .unwrap_or_else(|| panic!("{strategy}: no release"));
        assert_eq!(release.tag_name, "libnl3_12_0", "{strategy}");
        assert_eq!(version, "3.12.0", "{strategy}");
    }
    let found = find_explicit_release(tags(&names), "3.12.0", None).expect("explicit target");
    assert_eq!(found.tag_name, "libnl3_12_0");
    // Up to date at the newest tag: nothing newer.
    let policy = VersionPolicy::default();
    assert!(policy.best_release(tags(&names), "3.12.0").is_none());
}

#[tokio::test]
async fn releases_or_tags_falls_back_when_empty_or_failed() {
    let release = |tag: &str| Release {
        tag_name: tag.to_owned(),
        is_prerelease: false,
    };
    let tags = || async { Ok(vec![release("v1.0.0")]) };
    let names = |r: anyhow::Result<Vec<Release>>| -> Vec<String> {
        r.unwrap().into_iter().map(|r| r.tag_name).collect()
    };

    // Releases listed: tags are not fetched.
    let listed = releases_or_tags(Ok(vec![release("v2.0.0")]), || async {
        Err(anyhow::anyhow!(
            "tags fetched although releases were listed"
        ))
    })
    .await;
    assert_eq!(names(listed), vec!["v2.0.0"]);
    // Tags-only project (GitLab answers an empty list): tags.
    assert_eq!(
        names(releases_or_tags(Ok(Vec::new()), tags).await),
        vec!["v1.0.0"]
    );
    // Releases endpoint failed: tags.
    assert_eq!(
        names(releases_or_tags(Err(anyhow::anyhow!("403")), tags).await),
        vec!["v1.0.0"]
    );
    // Both failed: the tags error.
    let err = releases_or_tags(Ok(Vec::new()), || async { anyhow::bail!("tags down") })
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "tags down");
}

#[test]
fn test_regex_capture_does_not_hide_prerelease_suffix() {
    let release = |tag: &str| Release {
        tag_name: tag.to_owned(),
        is_prerelease: false,
    };
    let regex = Some("release-([0-9.]+)");
    let policy = |regex: Option<&str>, include_prereleases| VersionPolicy {
        version_regex: regex.map(str::to_owned),
        include_prereleases,
        ..VersionPolicy::default()
    };
    for (tag, expected) in [
        ("release-2.0.0-rc1", false),
        ("release-2.0.0", true),
        // A package name before the version is not a prerelease marker.
        ("dev-tools-2.0.0", true),
    ] {
        let regex = if tag.starts_with("release-") {
            regex
        } else {
            Some("dev-tools-([0-9.]+)")
        };
        assert_eq!(
            release(tag).matches("1.9.0", &policy(regex, false), None),
            expected,
            "{tag}"
        );
    }
    assert!(release("release-2.0.0-rc1").matches("1.9.0", &policy(regex, true), None));
}

#[test]
fn github_draft_releases_are_left_out() {
    let release = |tag: &str, prerelease, draft| crate::github::GithubRelease {
        tag_name: tag.to_owned(),
        prerelease,
        draft,
    };
    let releases = published_github_releases(vec![
        release("v2.0.0", false, true),
        release("v1.1.0-rc1", true, false),
        release("v1.0.0", false, false),
    ]);
    let tags: Vec<_> = releases
        .iter()
        .map(|r| (r.tag_name.as_str(), r.is_prerelease))
        .collect();
    assert_eq!(tags, [("v1.1.0-rc1", true), ("v1.0.0", false)]);
}

#[test]
fn yanked_and_empty_pypi_releases_are_left_out() {
    let files = |yanked: &[bool]| -> Vec<crate::pypi::PypiArtifact> {
        yanked
            .iter()
            .map(|&yanked| crate::pypi::PypiArtifact { yanked })
            .collect()
    };
    let releases = available_pypi_releases(vec![
        ("2.0.0".to_owned(), files(&[true, true])),
        ("1.9.0".to_owned(), files(&[])),
        ("1.8.0".to_owned(), files(&[true, false])),
        ("1.8.0rc1".to_owned(), files(&[false])),
        ("1.7.0".to_owned(), files(&[false])),
    ]);
    let got: Vec<_> = releases
        .iter()
        .map(|r| (r.tag_name.as_str(), r.is_prerelease))
        .collect();
    assert_eq!(
        got,
        [("1.8.0", false), ("1.8.0rc1", true), ("1.7.0", false)]
    );
}

#[test]
fn pypi_urls_keep_dotted_and_dashed_names() {
    for (url, expected) in [
        (
            "https://files.pythonhosted.org/packages/ab/cd/zope.interface-5.4.0.tar.gz",
            Some("zope.interface"),
        ),
        (
            "https://files.pythonhosted.org/packages/ab/cd/foo-bar-1.0.tar.gz#sha256=00",
            Some("foo-bar"),
        ),
        (
            "https://files.pythonhosted.org/packages/py3/f/foo_bar/foo_bar-1.0-py3-none-any.whl",
            Some("foo_bar"),
        ),
        (
            "https://files.pythonhosted.org/packages/source/z/zope.event/zope.event-5.0.tar.gz",
            Some("zope.event"),
        ),
        (
            "https://files.pythonhosted.org/packages/ab/cd/noversion.tar.gz",
            None,
        ),
    ] {
        assert_eq!(parse_pypi_url(url).as_deref(), expected, "{url}");
    }
}

#[test]
fn github_api_urls_name_the_repo_after_repos() {
    for (url, owner, repo) in [
        (
            "https://api.github.com/repos/owner/repo/tarball/v1.0",
            "owner",
            "repo",
        ),
        (
            "https://codeload.github.com/owner/repo/tar.gz/v1.0",
            "owner",
            "repo",
        ),
        (
            "https://github.com/owner/repo/archive/v1.0.tar.gz",
            "owner",
            "repo",
        ),
    ] {
        let parsed = crate::github::parse_github_url(url).expect(url);
        assert_eq!(
            (parsed.owner.as_str(), parsed.repo.as_str()),
            (owner, repo),
            "{url}"
        );
    }
}

#[test]
fn version_prefix_matches_whole_components() {
    for (version, prefix, expected) in [
        ("1.2.5", "1.2", true),
        ("1.2", "1.2", true),
        ("1.20.0", "1.2", false),
        ("1.2.5", "1", true),
        ("10.0", "1", false),
        ("1.3.0", "1.2", false),
    ] {
        assert_eq!(
            matches_version_prefix(version, prefix),
            expected,
            "{version} in {prefix}"
        );
    }
}

#[test]
fn revision_number_versions_are_compared() {
    assert!(is_version_acceptable(
        "r3100",
        "r3108",
        SemverStrategy::Latest
    ));
    assert!(is_version_acceptable(
        "r3100",
        "3108",
        SemverStrategy::Latest
    ));
    assert!(!is_version_acceptable(
        "r3108",
        "r3100",
        SemverStrategy::Latest
    ));
    // A word starting with `r` is not a revision number.
    assert!(!is_version_acceptable(
        "1.0",
        "release",
        SemverStrategy::Latest
    ));
}

#[test]
fn test_disallowed_suffix() {
    /// (version, current version, include prereleases, allowed suffixes, expected word)
    type Case<'a> = (&'a str, &'a str, bool, &'a [&'a str], Option<&'a str>);
    let cases: [Case<'_>; 24] = [
        ("1.2.3", "1.2.2", false, &[], None),
        // tags anchoring `git describe`, platform builds, distro packaging
        ("1.10-branchpoint", "1.8.3", false, &[], Some("branchpoint")),
        ("2.0.1-osx", "2.0.1", false, &[], Some("osx")),
        ("27.04.0ubuntu", "25.10.3", false, &[], Some("ubuntu")),
        ("0.16+dfsg1-1", "0.16", false, &[], Some("dfsg")),
        ("4.2.6-267-g41319eef9", "4.2.6", false, &[], Some("eef")),
        // allowed, case-insensitively, by word, with or without separators
        ("1.10-branchpoint", "1.8.3", false, &["branchpoint"], None),
        ("1.10-BranchPoint", "1.8.3", false, &["branchpoint"], None),
        ("6.4.3-RELEASE", "6.4.2", false, &["-release"], None),
        ("5.15.17-lts-lgpl", "5.15.16", false, &["lts-lgpl"], None),
        ("5.15.17-lts-lgpl", "5.15.16", false, &["lts"], Some("lgpl")),
        // single letters: tzdata, tmux, bash patch levels, OpenSSL letters
        ("2024b", "2024a", false, &[], None),
        ("3.3a", "3.3", false, &[], None),
        ("5.3p3", "5.3p2", false, &[], None),
        ("1_1_1w", "1_1_1v", false, &[], None),
        // PEP 440 post-releases
        ("1.2.3.post1", "1.2.3", false, &[], None),
        // words the current version already carries
        ("4.7.3-stable", "4.7.2-stable", false, &[], None),
        ("0.29.0.gfm.14", "0.29.0.gfm.13", false, &[], None),
        (
            "4.7.3-stable-linux",
            "4.7.2-stable",
            false,
            &[],
            Some("linux"),
        ),
        // prerelease markers follow include-prereleases, even unseparated
        ("2.0.0-beta.2", "1.0.0", true, &[], None),
        ("1.0_rc1", "0.9", false, &[], Some("rc")),
        ("1.0_rc1", "0.9", true, &[], None),
        // ... and neither the current version nor allowed-suffixes allows them
        ("1.0_rc2", "1.0_rc1", false, &[], Some("rc")),
        ("1.0_rc2", "0.9", false, &["rc"], Some("rc")),
    ];
    for (version, current, include_prereleases, allowed, expected) in cases {
        let policy = VersionPolicy {
            include_prereleases,
            allowed_suffixes: allowed.iter().map(|s| (*s).to_owned()).collect(),
            ..VersionPolicy::default()
        };
        assert_eq!(
            policy.disallowed_suffix(version, current).as_deref(),
            expected,
            "{version} (current {current}, prereleases {include_prereleases}, allowed {allowed:?})"
        );
    }
}

#[test]
fn test_best_release_skips_disallowed_suffixes() {
    let releases = |names: &[&str]| -> Vec<Release> {
        names
            .iter()
            .map(|name| Release {
                tag_name: (*name).to_owned(),
                is_prerelease: false,
            })
            .collect()
    };
    let best = |policy: &VersionPolicy, names: &[&str], current: &str| {
        policy
            .best_release(releases(names), current)
            .map(|(_, version)| version)
    };

    // libunwind: `v1.10-branchpoint` only anchors `git describe` on master.
    let tags = ["v1.10-branchpoint", "v1.8.3", "v1.8.2"];
    let mut policy = VersionPolicy::default();
    assert_eq!(best(&policy, &tags, "1.8.2").as_deref(), Some("1.8.3"));
    assert_eq!(best(&policy, &tags, "1.8.3"), None);

    policy.allowed_suffixes = vec!["branchpoint".to_owned()];
    assert_eq!(
        best(&policy, &tags, "1.8.3").as_deref(),
        Some("1.10-branchpoint")
    );

    // A suffix the version regex strips is not a suffix.
    let policy = VersionPolicy {
        version_regex: Some(r"release-(.*)-stable".to_owned()),
        ..VersionPolicy::default()
    };
    assert_eq!(
        best(
            &policy,
            &["release-2.1.13-stable", "release-2.1.12-stable"],
            "2.1.12"
        )
        .as_deref(),
        Some("2.1.13")
    );

    // An explicit version is taken as given.
    let found = find_best_release(
        releases(&tags),
        "1.8.3",
        &VersionPolicy::default(),
        None,
        Some("1.10-branchpoint"),
    );
    assert_eq!(found.unwrap().tag_name, "v1.10-branchpoint");
}
