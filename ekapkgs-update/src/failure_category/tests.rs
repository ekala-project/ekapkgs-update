use super::*;

const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// A nix-build failure of `name` (a drv name) whose tail is `lines`, the
/// way current nix prints it.
fn build_log(name: &str, lines: &[&str]) -> String {
    let mut log = format!(
        "error: Cannot build '/nix/store/{HASH}-{name}.drv'.\n       \
         Reason: builder failed with exit code 1.\n       \
         Output paths:\n         /nix/store/{HASH}-{name}\n       \
         Last {} log lines:\n",
        lines.len()
    );
    for line in lines {
        log.push_str("       > ");
        log.push_str(line);
        log.push('\n');
    }
    log
}

/// The package's own build failing with `lines`.
fn own(lines: &[&str]) -> String {
    format!(
        "Package build failed after update with no reversed patches detected.\n{}",
        build_log("python3.14-foo-1.1", lines)
    )
}

struct Case {
    name: &'static str,
    log: String,
    error_type: Option<&'static str>,
    phase: Option<&'static str>,
    category: FailureCategory,
    detail: Option<&'static str>,
    dependency: bool,
}

fn case(name: &'static str, log: impl Into<String>, category: FailureCategory) -> Case {
    Case {
        name,
        log: log.into(),
        error_type: None,
        phase: None,
        category,
        detail: None,
        dependency: false,
    }
}

impl Case {
    fn detail(mut self, detail: &'static str) -> Self {
        self.detail = Some(detail);
        self
    }

    fn error_type(mut self, error_type: &'static str) -> Self {
        self.error_type = Some(error_type);
        self
    }

    fn phase(mut self, phase: &'static str) -> Self {
        self.phase = Some(phase);
        self
    }

    fn dependency(mut self) -> Self {
        self.dependency = true;
        self
    }
}

fn classify_case(c: &Case) -> Classification {
    classify(&FailureInput {
        log: &c.log,
        error_type: c.error_type,
        phase: c.phase,
        attr_path: "python3Packages.foo",
        pname: Some("foo"),
        drv_path: Some(&format!("/nix/store/{HASH}-python3.14-foo-1.0.drv")),
        new_version: Some("1.1"),
    })
}

fn cases() -> Vec<Case> {
    use FailureCategory::*;
    vec![
        // ── Structured: the tool's own messages ──
        case(
            "api 404",
            "GitHub tags API request failed with status: 404 Not Found",
            SourceNotFound,
        )
        .detail("GitHub tags API request failed with status: 404 Not Found"),
        case(
            "source 404 from the fetcher",
            format!(
                "Could not extract correct hash from build error:\n{}",
                build_log(
                    "foo-1.1.tar.gz",
                    &[
                        "trying https://files.example/foo-1.1.tar.gz",
                        "curl: (22) The requested URL returned error: 404",
                        "Warning: Problem (retrying all errors). Retrying in 4 seconds.",
                        "curl: (22) The requested URL returned error: 404",
                        "error: cannot download foo-1.1.tar.gz from any mirror",
                    ]
                )
            ),
            SourceNotFound,
        )
        .detail("foo-1.1.tar.gz"),
        case(
            "git ref not found",
            build_log(
                "source",
                &["fatal: couldn't find remote ref refs/tags/v1.1"],
            ),
            SourceNotFound,
        )
        .detail("refs/tags/v1.1"),
        case(
            "network: resolve host",
            build_log(
                "foo-1.1.tar.gz",
                &["curl: (6) Could not resolve host: files.example"],
            ),
            Network,
        ),
        case(
            "network: mirror without 404",
            build_log(
                "foo-1.1.tar.gz",
                &[
                    "curl: (28) Operation timed out",
                    "error: cannot download foo-1.1.tar.gz from any mirror",
                ],
            ),
            Network,
        )
        .detail("foo-1.1.tar.gz"),
        case(
            "network: tool request",
            "error sending request for url (https://api.github.com/repos/o/r/releases)",
            Network,
        ),
        case(
            "upstream api: rate limit",
            "GitHub tags API request failed with status: 403 Forbidden",
            UpstreamApi,
        )
        .detail("GitHub tags API request failed with status: 403 Forbidden"),
        case(
            "upstream api: no release",
            "No compatible releases found for foo",
            UpstreamApi,
        ),
        case(
            "hash mismatch of a FOD",
            "error: hash mismatch in fixed-output derivation \
             '/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo-1.1-vendor.drv':\n  \
             specified: sha256-AAAA\n     got:    sha256-BBBB",
            HashMismatch,
        )
        .detail("foo-1.1-vendor"),
        case(
            "hash out of date in the block",
            own(&[
                "Running phase: buildPhase",
                "ERROR: cargoHash or cargoSha256 is out of date",
            ]),
            HashMismatch,
        )
        .detail("cargoHash"),
        case(
            "eval: undefined variable",
            "Could not extract correct hash from build error:\n\
             error:\n       … while evaluating the attribute 'src'\n\n       \
             error: undefined variable 'finalAttrs'\n       at /x/default.nix:12:5:",
            Eval,
        )
        .detail("undefined variable 'finalAttrs'"),
        case(
            "eval: metadata error type",
            "nix-instantiate failed",
            Eval,
        )
        .error_type("MetadataError"),
        case("rewrite", "Attribute 'version' not found", Rewrite).detail("version"),
        case(
            "fetcher static",
            "The source of foo did not change with the version: its fetcher does not follow the version",
            FetcherStatic,
        ),
        case(
            "hash not located",
            "Fixed-output derivation foo-vendor: hash could not be located: sha256-AAAA does not appear in pkgs/foo",
            HashNotLocated,
        ),
        case(
            "hash not discovered, nothing else known",
            "Could not extract correct hash from build error:\nsomething unexpected",
            HashNotLocated,
        ),
        case(
            "no sdist",
            "PyPI release foo 1.1 has no sdist (wheel-only release)",
            NoSdist,
        ),
        case(
            "git: nothing staged",
            "git commit failed: nothing staged to commit",
            GitPr,
        ),
        case("git: error type", "push rejected", GitPr).error_type("GitError"),
        case(
            "outside repo",
            "Package file /nix/store/x-source/default.nix is outside repository /repo",
            OutsideRepo,
        )
        .detail("/nix/store/x-source/default.nix"),
        case(
            "infrastructure: rebuild limit",
            "Rebuild count 1200 exceeds threshold 500",
            Infrastructure,
        ),
        case(
            "infrastructure: disk full",
            own(&["Running phase: buildPhase", "error: No space left on device"]),
            Infrastructure,
        )
        .detail("No space left on device"),
        case("infrastructure: agent fix", "claude exited", Infrastructure).phase("agent_fix"),
        // ── Rules over the block ──
        case(
            "patch: hunk failed, file from applying",
            own(&[
                "Running phase: patchPhase",
                "applying patch /nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-fix-numpy.patch",
                "patching file foo/core.py",
                "Hunk #1 FAILED at 816.",
                "1 out of 1 hunk FAILED -- saving rejects to file foo/core.py.rej",
            ]),
            Patch,
        )
        .detail("fix-numpy.patch"),
        case(
            "patch: substituteStream pattern",
            own(&[
                "Running phase: patchPhase",
                "substituteStream() in derivation python3.14-foo-1.1: ERROR: pattern \
                 meson-python>=0.13 doesn't match anything in file 'pyproject.toml'",
            ]),
            Patch,
        )
        .detail("pyproject.toml"),
        case(
            "source layout: substitute file missing",
            own(&[
                "Running phase: buildPhase",
                "substitute(): ERROR: file 'foo_c/Makefile' does not exist",
            ]),
            SourceLayout,
        )
        .detail("foo_c/Makefile"),
        case(
            "source layout: setup.py missing",
            own(&[
                "Running phase: buildPhase",
                "FileNotFoundError: [Errno 2] No such file or directory: 'setup.py'",
            ]),
            SourceLayout,
        )
        .detail("setup.py"),
        case(
            "missing dependency: runtime deps check",
            own(&[
                "Running phase: pythonRuntimeDepsCheckHook",
                "Checking runtime dependencies for foo-1.1-py3-none-any.whl",
                "  - tibs not installed",
            ]),
            MissingDependency,
        )
        .detail("tibs"),
        case(
            "missing dependency: unmet build dependency",
            own(&[
                "Running phase: buildPhase",
                "ERROR Unmet dependencies:",
                "   hatch-vcs>=0.4",
                "         wanted: >=0.4",
                "          found: not installed",
            ]),
            MissingDependency,
        )
        .detail("hatch-vcs>=0.4"),
        case(
            "missing dependency: backend",
            own(&[
                "Running phase: buildPhase",
                "ERROR Backend 'hatchling.build' is not available.",
            ]),
            MissingDependency,
        )
        .detail("hatchling.build"),
        case(
            "missing dependency: command",
            own(&["Running phase: buildPhase", "/bin/sh: jupyter: not found"]),
            MissingDependency,
        )
        .detail("jupyter"),
        case(
            "missing dependency: module",
            own(&[
                "Running phase: pytestCheckPhase",
                "ModuleNotFoundError: No module named 'attrs'",
            ]),
            MissingDependency,
        )
        .detail("attrs"),
        case(
            "dependency version: runtime deps check",
            own(&[
                "Running phase: pythonRuntimeDepsCheckHook",
                "  - numpy<2 not satisfied by version 2.3.1",
            ]),
            DependencyVersion,
        )
        .detail("numpy<2 not satisfied by version 2.3.1"),
        case(
            "dependency version: unmet with a version found",
            own(&[
                "Running phase: buildPhase",
                "ERROR Unmet dependencies:",
                "   setuptools>=80",
                "         wanted: >=80",
                "          found: 78.1.0",
            ]),
            DependencyVersion,
        )
        .detail("setuptools>=80"),
        // ── Toolchain older than the new source requires ──
        case(
            "toolchain: go.mod go directive (vendor FOD)",
            format!(
                "Could not extract correct vendorHash from build error:\n{}",
                build_log(
                    "foo-1.1-go-modules",
                    &[
                        "Running phase: configurePhase",
                        "Running phase: buildPhase",
                        "go: go.mod requires go >= 1.27.3 (running go 1.27.1; GOTOOLCHAIN=local)",
                    ]
                )
            ),
            DependencyVersion,
        )
        .detail("go >= 1.27.3 (have 1.27.1)"),
        case(
            "toolchain: go after a failed narinfo lookup",
            format!(
                "error: unable to download 'https://cache.example/{HASH}.narinfo': HTTP error 502\n\
                 building '/nix/store/{HASH}-foo-1.1-go-modules.drv'...\n{}",
                build_log(
                    "foo-1.1-go-modules",
                    &[
                        "Running phase: buildPhase",
                        "go: go.mod requires go >= 1.27.5 (running go 1.26.8; GOTOOLCHAIN=local)",
                    ]
                )
            ),
            DependencyVersion,
        )
        .detail("go >= 1.27.5 (have 1.26.8)"),
        case(
            "toolchain: go module requirement",
            own(&[
                "Running phase: buildPhase",
                "go: example.com/bar@v1.4.0 requires go >= 1.28 (running go 1.27.1; GOTOOLCHAIN=local)",
            ]),
            DependencyVersion,
        )
        .detail("go >= 1.28 (have 1.27.1)"),
        case(
            "toolchain: rustc too old",
            own(&[
                "Running phase: buildPhase",
                "error: package `bar v2.0.0` cannot be built because it requires rustc 1.90 or newer, while the currently active rustc version is 1.88.0",
                "Either upgrade to rustc 1.90 or newer, or use",
                "cargo update bar@2.0.0 --precise ver",
            ]),
            DependencyVersion,
        )
        .detail("rustc >= 1.90 (have 1.88.0)"),
        case(
            "toolchain: rust-version (newer cargo)",
            own(&[
                "Running phase: buildPhase",
                "error: rustc 1.88.0 is not supported by the following package:",
                "  foo@1.1.0 requires rustc 1.91",
            ]),
            DependencyVersion,
        )
        .detail("rustc >= 1.91 (have 1.88.0)"),
        case(
            "toolchain: cmake_minimum_required",
            own(&[
                "Running phase: configurePhase",
                "CMake Error at CMakeLists.txt:1 (cmake_minimum_required):",
                "  CMake 3.30 or higher is required.  You are running version 3.29.6",
                "-- Configuring incomplete, errors occurred!",
            ]),
            DependencyVersion,
        )
        .detail("cmake >= 3.30 (have 3.29.6)"),
        case(
            "configure: cmake too new is no toolchain-too-old",
            own(&[
                "Running phase: configurePhase",
                "CMake Error at CMakeLists.txt:1 (cmake_minimum_required):",
                "  Compatibility with CMake < 3.5 has been removed from CMake.",
            ]),
            Configure,
        )
        .detail("CMakeLists.txt:1"),
        case(
            "toolchain: meson_version",
            own(&[
                "Running phase: configurePhase",
                "meson.build:1:0: ERROR: Meson version is 1.5.1 but project requires >= 1.6.0",
            ]),
            DependencyVersion,
        )
        .detail("meson >= 1.6.0 (have 1.5.1)"),
        case(
            "toolchain: requires-python",
            own(&[
                "Running phase: pipInstallPhase",
                "ERROR: Package 'foo' requires a different Python: 3.11.9 not in '>=3.12'",
            ]),
            DependencyVersion,
        )
        .detail("python >=3.12 (have 3.11.9)"),
        case(
            "configure: cmake",
            own(&[
                "Running phase: configurePhase",
                "CMake Error at CMakeLists.txt:42 (message):",
                "  something is off",
            ]),
            Configure,
        )
        .detail("CMakeLists.txt:42"),
        case(
            "compile: rust",
            own(&[
                "Running phase: buildPhase",
                "error[E0425]: cannot find value `x` in this scope",
                "error: could not compile `foo` (lib) due to 1 previous error",
            ]),
            Compile,
        )
        .detail("E0425"),
        case(
            "compile: C",
            own(&[
                "Running phase: buildPhase",
                "foo.c:10:5: error: implicit declaration of function 'bar'",
            ]),
            Compile,
        )
        .detail("implicit declaration of function 'bar'"),
        case(
            "link",
            own(&[
                "Running phase: buildPhase",
                "/usr/bin/ld: main.o: undefined reference to `bar_init'",
                "collect2: error: ld returned 1 exit status",
            ]),
            Link,
        )
        .detail("bar_init"),
        case(
            "test: pytest",
            own(&[
                "Running phase: pytestCheckPhase",
                "FAILED tests/test_core.py::test_parse - AssertionError",
                "========== 1 failed, 200 passed in 3.2s ==========",
            ]),
            Test,
        )
        .detail("tests/test_core.py::test_parse"),
        case(
            "test: go",
            own(&["Running phase: checkPhase", "--- FAIL: TestParse (0.00s)"]),
            Test,
        )
        .detail("TestParse"),
        case(
            "import check",
            own(&[
                "Running phase: pythonImportsCheckPhase",
                "Executing pythonImportsCheckPhase",
                "Check whether the following modules can be imported: foo foo.core",
                "Traceback (most recent call last):",
            ]),
            ImportCheck,
        )
        .detail("foo foo.core"),
        case(
            "install: broken symlinks",
            own(&[
                "Running phase: fixupPhase",
                "ERROR: noBrokenSymlinks: the symlink /nix/store/x/bin/foo points to a missing target",
            ]),
            Install,
        ),
        case(
            "crash",
            own(&["Running phase: checkPhase", "Fatal Python error: Segmentation fault"]),
            Crash,
        ),
        case(
            "timeout",
            "error: building of '/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-foo-1.1.drv' timed out after 36000 seconds of silence",
            Timeout,
        ),
        case(
            "oom: killed",
            own(&[
                "Running phase: buildPhase",
                "c++: fatal error: Killed signal terminated program cc1plus",
            ]),
            Oom,
        )
        .detail("cc1plus"),
        case(
            "oom: exit 137",
            own(&["Running phase: buildPhase"]).replace("exit code 1.", "exit code 137."),
            Oom,
        ),
        // ── Phase, dependency and fallbacks ──
        case(
            "phase only",
            own(&["Running phase: installPhase", "something went wrong"]),
            Install,
        ),
        case(
            "group member failed",
            "group aws-crt-cpp failed: aws-c-io (build)",
            DependencyFailed,
        )
        .detail("aws-c-io")
        .dependency(),
        case(
            "dependency failed, nothing known",
            format!(
                "{}error: Cannot build '/nix/store/{HASH}-python3.14-foo-1.1.drv'.\n       \
                 Reason: 1 dependency failed.",
                build_log("python3.14-bar-2.0", &["no useful output"])
            ),
            DependencyFailed,
        )
        .detail("python3.14-bar-2.0")
        .dependency(),
        case(
            "dependency's compile error keeps its category",
            build_log(
                "python3.14-bar-2.0",
                &["Running phase: buildPhase", "bar.c:1:2: error: expected ';'"],
            ),
            Compile,
        )
        .detail("expected ';'")
        .dependency(),
        case(
            "monorepo source named with the new version is the package's own",
            build_log(
                "monorepo-for-python-1.1-github-source",
                &["curl: (22) The requested URL returned error: 404"],
            ),
            SourceNotFound,
        ),
        case("nothing known", own(&["no useful output"]), Other),
        // ── Noise ──
        case(
            "substituter warnings are not network errors",
            format!(
                "warning: unable to download 'https://cache.example/nix-cache-info': HTTP error 401\n\
                 warning: error: unable to download 'https://cache.example/x.narinfo': HTTP error 401\n{}",
                own(&[
                    "Running phase: buildPhase",
                    "Warning: something harmless",
                    "foo.c:1:2: error: expected ';'",
                ])
            ),
            Compile,
        )
        .detail("expected ';'"),
        case(
            "chunk is no hunk",
            own(&[
                "Running phase: buildPhase",
                "processing chunk 3 of 7 failed",
            ]),
            Compile,
        ),
        case(
            "legacy builder for",
            format!(
                "error: builder for '/nix/store/{HASH}-python3.14-foo-1.1.drv' failed with exit code 1;\n       \
                 last 3 log lines:\n       \
                 > Running phase: patchPhase\n       \
                 > patching file a.c\n       \
                 > Hunk #1 FAILED at 10.\n       \
                 For full logs, run 'nix log /nix/store/{HASH}-python3.14-foo-1.1.drv'."
            ),
            Patch,
        ),
    ]
}

#[test]
fn classifies_table() {
    let mut failures = Vec::new();
    for c in cases() {
        let got = classify_case(&c);
        let detail_ok = c.detail.is_none_or(|d| got.detail.as_deref() == Some(d));
        if got.category != c.category || !detail_ok || got.dependency_failed != c.dependency {
            failures.push(format!(
                "{}: expected {} {:?} dep={}, got {} {:?} dep={} ({:?})",
                c.name,
                c.category,
                c.detail,
                c.dependency,
                got.category,
                got.detail,
                got.dependency_failed,
                got.source
            ));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[test]
fn every_category_is_reachable() {
    let seen: Vec<FailureCategory> = cases().iter().map(|c| classify_case(c).category).collect();
    for category in FailureCategory::ALL {
        assert!(seen.contains(&category), "{category} is not covered");
    }
}

#[test]
fn sources_and_phases() {
    for (log, source, phase) in [
        (
            "Attribute 'version' not found".to_owned(),
            CategorySource::Structured,
            None,
        ),
        (
            own(&["Running phase: checkPhase", "--- FAIL: TestX (0.00s)"]),
            CategorySource::Rule,
            Some("checkPhase"),
        ),
        (
            own(&["Running phase: configurePhase", "huh"]),
            CategorySource::Phase,
            Some("configurePhase"),
        ),
        (own(&["huh"]), CategorySource::Fallback, None),
    ] {
        let c = classify(&FailureInput {
            log: &log,
            attr_path: "foo",
            ..FailureInput::default()
        });
        assert_eq!(c.source, source, "{log}");
        assert_eq!(c.phase.as_deref(), phase, "{log}");
    }
}

#[test]
fn records_the_failed_drv() {
    let log = own(&["Running phase: buildPhase", "x.c:1:1: error: boom"]);
    let c = classify(&FailureInput {
        log: &log,
        attr_path: "python3Packages.foo",
        ..FailureInput::default()
    });
    assert_eq!(
        c.failed_drv.as_deref(),
        Some(format!("/nix/store/{HASH}-python3.14-foo-1.1.drv").as_str())
    );
    assert!(!c.dependency_failed, "named after the attr path");
}

#[test]
fn category_names_round_trip() {
    for category in FailureCategory::ALL {
        assert_eq!(FailureCategory::parse(category.as_str()), Some(category));
        assert_eq!(
            category.as_str().parse::<FailureCategory>().ok(),
            Some(category)
        );
        assert!(!category.description().is_empty());
    }
    for source in CategorySource::ALL {
        assert_eq!(CategorySource::parse(source.as_str()), Some(source));
    }
    assert_eq!(FailureCategory::parse("bogus"), None);
}

#[test]
fn strip_warnings_drops_nix_and_curl_warnings() {
    let log = "warning: a\n  > Warning: b\nWARNING: c\nkeep\n> keep too";
    assert_eq!(strip_warnings(log), "keep\n> keep too");
}

#[test]
fn build_failure_detection() {
    assert!(is_build_failure(&own(&["x"])));
    assert!(is_build_failure(&format!(
        "error: builder for '/nix/store/{HASH}-foo.drv' failed with exit code 2"
    )));
    assert!(!is_build_failure("error sending request"));
}

#[test]
fn llm_window_keeps_short_blocks() {
    let log = own(&[
        "Running phase: buildPhase",
        "",
        "warning: noise",
        "  % Total    % Received % Xferd",
        "[3/10] Compiling foo.c",
        "boom",
    ]);
    assert_eq!(llm_window(&log), "Running phase: buildPhase\nboom");
}

#[test]
fn llm_window_caps_long_logs() {
    let mut lines: Vec<String> = vec!["Running phase: buildPhase".to_owned()];
    lines.extend((0..100).map(|i| format!("line {i}")));
    lines.push("error: first problem".to_owned());
    lines.extend((0..300).map(|i| format!("tail {i}")));
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let window = llm_window(&own(&refs));
    let out: Vec<&str> = window.lines().collect();
    let gaps = out.iter().filter(|l| **l == "…").count();
    assert_eq!(out.len() - gaps, LLM_WINDOW_LINES);
    assert_eq!(out[0], "Running phase: buildPhase");
    assert_eq!(out[1], "…");
    assert_eq!(out[2], "line 90");
    assert!(out.contains(&"error: first problem"));
    assert!(out.contains(&"tail 9"));
    assert!(!out.contains(&"tail 10"));
    assert_eq!(out.last(), Some(&"tail 299"));
    assert!(!out.contains(&"line 89"));
}

#[test]
fn llm_window_without_block_uses_the_log() {
    assert_eq!(
        llm_window("warning: x\nerror: something\nmore"),
        "error: something\nmore"
    );
}

#[test]
fn llm_messages_list_every_category() {
    let messages = llm_messages("foo", "boom");
    assert_eq!(messages.len(), 2);
    let system = serde_json::to_string(&messages[0]).unwrap();
    for category in FailureCategory::ALL {
        assert!(system.contains(category.as_str()), "{category}");
    }
    assert!(
        serde_json::to_string(&messages[1])
            .unwrap()
            .contains("boom")
    );
}

#[test]
fn validates_llm_answers() {
    let window = "Running phase: buildPhase\nfoo.c:1: error: expected ';'";
    for (answer, expected) in [
        (
            r#"{"category": "compile", "evidence": "error: expected ';'"}"#,
            Some((FailureCategory::Compile, "error: expected ';'")),
        ),
        (
            "Sure! ```json\n{\"category\": \"compile\", \"evidence\": \"expected ';'\"}\n```",
            Some((FailureCategory::Compile, "expected ';'")),
        ),
        // Not in the enum.
        (
            r#"{"category": "syntax", "evidence": "expected ';'"}"#,
            None,
        ),
        // Evidence not copied verbatim.
        (
            r#"{"category": "compile", "evidence": "missing semicolon"}"#,
            None,
        ),
        // Reasoning with braces before the answer.
        (
            "<think>The log says {expected ';'}, so {compile}.</think>\n\
             {\"category\": \"compile\", \"evidence\": \"expected ';'\"}",
            Some((FailureCategory::Compile, "expected ';'")),
        ),
        // Too short to be evidence.
        (r#"{"category": "compile", "evidence": "e"}"#, None),
        // Not JSON.
        ("compile", None),
        (r#"{"category": "compile"}"#, None),
    ] {
        let got = validate_llm_answer(answer, window);
        assert_eq!(
            got.as_ref().map(|(c, e)| (*c, e.as_str())),
            expected,
            "{answer}"
        );
    }
}

#[test]
fn llm_is_asked_about_weak_results_only() {
    let weak = classify(&FailureInput {
        log: &own(&["Running phase: configurePhase", "huh"]),
        attr_path: "foo",
        ..FailureInput::default()
    });
    assert!(wants_llm(&weak));
    let strong = classify(&FailureInput {
        log: "Attribute 'version' not found",
        attr_path: "foo",
        ..FailureInput::default()
    });
    assert!(!wants_llm(&strong));
}

#[test]
fn maps_onto_build_failure_causes() {
    use crate::commands::update::errors::BuildFailureCause;
    let c = classify(&FailureInput {
        log: &own(&[
            "Running phase: buildPhase",
            "main.o: undefined reference to `bar'",
        ]),
        attr_path: "foo",
        ..FailureInput::default()
    });
    assert!(matches!(
        build_failure_cause(&c),
        Some(BuildFailureCause::LinkError { missing_symbol }) if missing_symbol == "bar"
    ));
    let c = classify(&FailureInput {
        log: "Attribute 'version' not found",
        attr_path: "foo",
        ..FailureInput::default()
    });
    assert!(build_failure_cause(&c).is_none());
}
