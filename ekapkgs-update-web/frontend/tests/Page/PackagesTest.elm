module Page.PackagesTest exposing (suite)

import Api
import Expect
import Json.Decode as D
import Page.Packages as Packages
import Table exposing (cases)
import Test exposing (Test, describe, test)


{-| A `/api/packages` row as the server sends it.
-}
json : String
json =
    """
    { "repo_name": "", "attr_path": "python3Packages.requests", "status": "failed",
      "current_version": "2.31.0", "latest_upstream_version": "2.32.0",
      "proposed_version": null, "baseline_version": null, "failed_version": "2.32.0",
      "failure_count": 2, "last_error": "BuildError: hash mismatch",
      "last_failure_category": "hash_mismatch", "last_session_id": null,
      "last_checked": null, "last_attempted": null, "next_attempt": null,
      "pr_url": null, "pr_number": null, "rebuild_count": null,
      "cve_resolved_count": 0, "cve_introduced_count": 0, "pname": "requests",
      "description": null, "homepage": null, "upstream_type": "pypi",
      "upstream_key": "requests", "upstream_instance": null, "semver_strategy": null,
      "pr_open": false, "is_backlog": false, "cve_scanned_at": null,
      "cve_scanned_version": null, "cve_scan_error": null }
    """


suite : Test
suite =
    describe "Page.Packages"
        [ case D.decodeString Api.package json of
            Err e ->
                test "decodes a package row" (\_ -> Expect.fail (D.errorToString e))

            Ok p ->
                describe "failureCategory"
                    [ test "decodes last_failure_category" <|
                        \_ -> Expect.equal (Just "hash_mismatch") p.lastFailureCategory
                    , cases "is shown only while the package is failing"
                        (\( status, category ) ->
                            Packages.failureCategory { p | status = status, lastFailureCategory = category }
                        )
                        [ ( ( "failed", Just "hash_mismatch" ), Just "hash_mismatch" )
                        , ( ( "failed", Just "" ), Nothing )
                        , ( ( "failed", Nothing ), Nothing )
                        , ( ( "up_to_date", Just "compile" ), Nothing )
                        , ( ( "outdated", Just "compile" ), Nothing )
                        ]
                    ]
        ]
