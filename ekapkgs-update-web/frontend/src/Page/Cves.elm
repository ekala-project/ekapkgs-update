module Page.Cves exposing (Data, decoder, view)

{-| `/cves`: packages with known vulnerabilities (OSV.dev) at their
packaged version (`GET /api/cves?q=&repo=&severity=&page=`).
-}

import Api
import Ctx exposing (Ctx)
import Format
import Html exposing (..)
import Html.Attributes exposing (..)
import Json.Decode as D
import Msg exposing (Msg)
import View



-- DATA


type alias Data =
    { packages : List Vulnerable
    , total : Int
    , page : Int
    , perPage : Int
    , severity : String
    , severities : List String
    , severityCounts : List SeverityCount
    , scan : Scan
    , repos : List String
    }


{-| A package with vulnerabilities at its current version
(`VulnerablePackageRow`). `matching` counts those at or above the
requested severity; `fixedByUpdate` and `topIds` only cover those.
-}
type alias Vulnerable =
    { repoName : String
    , attrPath : String
    , pname : Maybe String
    , status : String
    , currentVersion : Maybe String
    , latestUpstreamVersion : Maybe String
    , prUrl : Maybe String
    , prNumber : Maybe Int
    , prOpen : Bool
    , critical : Int
    , high : Int
    , medium : Int
    , low : Int
    , matching : Int
    , fixedByUpdate : Int
    , maxScore : Maybe Float
    , topIds : List String
    , cveScannedAt : Maybe String
    }


type alias SeverityCount =
    { severity : String
    , vulnerabilities : Int
    , packages : Int
    , fixedByUpdate : Int
    }


type alias Scan =
    { scanned : Int
    , errors : Int
    , lastScan : Maybe String
    }


decoder : D.Decoder Data
decoder =
    D.succeed Data
        |> Api.required "packages" (D.list vulnerableDecoder)
        |> Api.required "total" D.int
        |> Api.required "page" D.int
        |> Api.required "per_page" D.int
        |> Api.required "severity" D.string
        |> Api.required "severities" (D.list D.string)
        |> Api.required "severity_counts"
            (D.list
                (D.succeed SeverityCount
                    |> Api.required "severity" D.string
                    |> Api.required "vulnerabilities" D.int
                    |> Api.required "packages" D.int
                    |> Api.required "fixed_by_update" D.int
                )
            )
        |> Api.required "scan"
            (D.succeed Scan
                |> Api.required "scanned" D.int
                |> Api.required "errors" D.int
                |> Api.nullable "last_scan" D.string
            )
        |> Api.required "repos" (D.list D.string)


vulnerableDecoder : D.Decoder Vulnerable
vulnerableDecoder =
    D.succeed Vulnerable
        |> Api.required "repo_name" D.string
        |> Api.required "attr_path" D.string
        |> Api.nullable "pname" D.string
        |> Api.required "status" D.string
        |> Api.nullable "current_version" D.string
        |> Api.nullable "latest_upstream_version" D.string
        |> Api.nullable "pr_url" D.string
        |> Api.nullable "pr_number" D.int
        |> Api.required "pr_open" D.bool
        |> Api.required "critical" D.int
        |> Api.required "high" D.int
        |> Api.required "medium" D.int
        |> Api.required "low" D.int
        |> Api.required "matching" D.int
        |> Api.required "fixed_by_update" D.int
        |> Api.nullable "max_score" D.float
        |> Api.required "top_ids" (D.list D.string)
        |> Api.nullable "cve_scanned_at" D.string



-- VIEW


view : Ctx -> Data -> Ctx.Page
view ctx data =
    let
        hasFilters =
            List.any (\k -> Ctx.query ctx k /= "") [ "q", "repo", "severity" ]

        showRepo =
            List.length data.repos > 1
    in
    { title = "CVEs"
    , body =
        [ View.pageHead "CVEs" "Known vulnerabilities (OSV.dev) at the packaged version of each tracked package."
        , filterForm ctx data hasFilters
        , summary ctx data
        , View.chips "Minimum severity" (List.map (severityChip ctx data) data.severities)
        , if data.scan.scanned == 0 && data.scan.errors == 0 then
            View.emptyState "No CVE scans yet"
                [ p []
                    [ text "Packages are scanned at the end of "
                    , code [] [ text "ekapkgs-update run" ]
                    , text ", after every "
                    , code [] [ text "watch" ]
                    , text " poll cycle, or with "
                    , code [] [ text "ekapkgs-update cve-scan" ]
                    , text "."
                    ]
                ]

          else if List.isEmpty data.packages then
            View.emptyState "No matching packages"
                [ p []
                    [ text "No scanned package has known vulnerabilities at this severity. "
                    , a [ href "/cves?severity=all" ] [ text "Show every severity" ]
                    , text "."
                    ]
                ]

          else
            table_ ctx showRepo data
        , View.pager ctx { page = data.page, perPage = data.perPage, total = data.total }
        ]
    }


filterForm : Ctx -> Data -> Bool -> Html Msg
filterForm ctx data hasFilters =
    View.filters ctx
        [ "q", "repo" ]
        [ View.textField ctx { key = "q", label = "Search", placeholder = "attribute path or pname" }
        , View.selectField ctx
            { key = "repo", label = "Repository" }
            (( "", "All repos" ) :: List.map (\r -> ( Format.repoLabel r, Format.repoLabel r )) data.repos)
        , View.filterActions hasFilters "/cves"
        ]


{-| One tile per severity (affected packages), plus scan coverage.
-}
summary : Ctx -> Data -> Html msg
summary ctx data =
    let
        countOf s =
            List.filter (\c -> c.severity == s) data.severityCounts
                |> List.head
                |> Maybe.withDefault { severity = s, vulnerabilities = 0, packages = 0, fixedByUpdate = 0 }

        severityTile s =
            let
                c =
                    countOf s

                badge =
                    Format.severityBadge s
            in
            div [ class "tile" ]
                [ a [ class "tile-link", href (View.queryHref ctx [ ( "severity", s ) ]) ]
                    [ span [ class "tile-label" ]
                        [ span [ class ("dot tone-" ++ badge.tone), attribute "aria-hidden" "true" ] []
                        , text (Format.humanize s)
                        ]
                    , span [ class "tile-value" ] [ text (Format.thousands c.packages) ]
                    ]
                , span [ class "tile-note" ]
                    [ text
                        (plural c.vulnerabilities "vulnerability" "vulnerabilities"
                            ++ (if c.fixedByUpdate > 0 then
                                    " · " ++ Format.thousands c.fixedByUpdate ++ " fixed by update"

                                else
                                    ""
                               )
                        )
                    ]
                ]

        scanTile =
            div [ class "tile" ]
                [ span [ class "tile-label" ] [ text "Scanned" ]
                , span [ class "tile-value" ] [ text (Format.thousands data.scan.scanned) ]
                , span [ class "tile-note" ]
                    (List.concat
                        [ [ text "last ", View.ts ctx.now data.scan.lastScan ]
                        , if data.scan.errors > 0 then
                            [ text " · "
                            , span [ class "tone-text-critical" ] [ text (plural data.scan.errors "error" "errors") ]
                            ]

                          else
                            []
                        ]
                    )
                ]
    in
    div [ class "tiles tiles-compact" ]
        (List.map severityTile [ "critical", "high", "medium", "low" ] ++ [ scanTile ])


plural : Int -> String -> String -> String
plural n one many =
    Format.thousands n
        ++ " "
        ++ (if n == 1 then
                one

            else
                many
           )


severityChip : Ctx -> Data -> String -> View.Chip
severityChip ctx data s =
    View.chip
        (case s of
            "all" ->
                "All severities"

            "low" ->
                "Low and above"

            "critical" ->
                "Critical"

            other ->
                Format.humanize other ++ " and above"
        )
        (if s == data.severity then
            Just data.total

         else
            Nothing
        )
        (View.queryHref ctx
            [ ( "severity"
              , if s == "high" then
                    ""

                else
                    s
              )
            ]
        )
        (s == data.severity)
        (if s == "all" then
            "neutral"

         else
            (Format.severityBadge s).tone
        )


table_ : Ctx -> Bool -> Data -> Html msg
table_ ctx showRepo data =
    div [ class "table-wrap" ]
        [ table [ class "table" ]
            [ thead []
                [ tr []
                    (List.concat
                        [ if showRepo then
                            [ th [ scope "col" ] [ text "Repo" ] ]

                          else
                            []
                        , [ th [ scope "col" ] [ text "Attribute" ]
                          , th [ scope "col" ] [ text "Current → latest" ]
                          , th [ scope "col", class "num" ] [ text "Critical" ]
                          , th [ scope "col", class "num" ] [ text "High" ]
                          , th [ scope "col", class "num" ] [ text "Medium" ]
                          , th [ scope "col", class "num" ] [ text "Low" ]
                          , th [ scope "col", class "num" ] [ text "Max CVSS" ]
                          , th [ scope "col" ] [ text "Most severe" ]
                          , th [ scope "col" ] [ text "Fixed by update" ]
                          , th [ scope "col" ] [ text "PR" ]
                          , th [ scope "col" ] [ text "Scanned" ]
                          ]
                        ]
                    )
                ]
            , tbody [] (List.map (row ctx showRepo) data.packages)
            ]
        ]


row : Ctx -> Bool -> Vulnerable -> Html msg
row ctx showRepo v =
    let
        hasUpdate =
            v.latestUpstreamVersion /= Nothing && v.latestUpstreamVersion /= v.currentVersion

        shownIds =
            List.length v.topIds
    in
    tr []
        (List.concat
            [ if showRepo then
                [ td [ class "small" ] [ text (Format.repoLabel v.repoName) ] ]

              else
                []
            , [ td []
                    (a [ class "attr", href (Format.packageHref v.repoName v.attrPath) ] [ text v.attrPath ]
                        :: (case v.pname of
                                Just pname ->
                                    if pname /= "" && pname /= v.attrPath then
                                        [ text " ", span [ class "muted small" ] [ text pname ] ]

                                    else
                                        []

                                Nothing ->
                                    []
                           )
                    )
              , td [ class "versions" ]
                    (View.ver v.currentVersion
                        :: (if hasUpdate then
                                [ text " → ", View.ver v.latestUpstreamVersion ]

                            else
                                []
                           )
                    )
              , td [ class "num" ] [ countCell "critical" v.critical ]
              , td [ class "num" ] [ countCell "serious" v.high ]
              , td [ class "num" ] [ countCell "warn" v.medium ]
              , td [ class "num" ] [ countCell "" v.low ]
              , td [ class "num" ]
                    [ case v.maxScore of
                        Just score ->
                            text (Format.fixed1 score)

                        Nothing ->
                            span [ class "muted" ] [ text Format.dash ]
                    ]
              , td [ class "small" ]
                    (List.intersperse (text ", ")
                        (List.map
                            (\id -> a [ href (Format.osvUrl id), target "_blank", rel "noopener noreferrer" ] [ text id ])
                            v.topIds
                        )
                        ++ (if v.matching > shownIds then
                                [ span [ class "muted" ] [ text (" +" ++ String.fromInt (v.matching - shownIds)) ] ]

                            else
                                []
                           )
                    )
              , td []
                    [ if not hasUpdate then
                        span [ class "muted" ] [ text "no update" ]

                      else if v.fixedByUpdate == v.matching then
                        span [ class "tone-text-good" ] [ text ("all " ++ String.fromInt v.matching) ]

                      else if v.fixedByUpdate == 0 then
                        span [ class "tone-text-critical" ] [ text "none" ]

                      else
                        text (String.fromInt v.fixedByUpdate ++ " of " ++ String.fromInt v.matching)
                    ]
              , td [] [ prLink v ]
              , td [] [ View.ts ctx.now v.cveScannedAt ]
              ]
            ]
        )


countCell : String -> Int -> Html msg
countCell t n =
    if n > 0 then
        if t == "" then
            text (Format.thousands n)

        else
            span [ class ("tone-text-" ++ t) ] [ text (Format.thousands n) ]

    else
        span [ class "muted" ] [ text "0" ]


prLink : Vulnerable -> Html msg
prLink v =
    case Format.safeUrl v.prUrl of
        Just url ->
            let
                state =
                    Format.prState v.prOpen v.status
            in
            span []
                (a [ href url, target "_blank", rel "noopener noreferrer", title (state ++ " PR") ]
                    [ text
                        (case v.prNumber of
                            Just n ->
                                "#" ++ String.fromInt n

                            Nothing ->
                                "PR"
                        )
                    ]
                    :: (if state == "open" then
                            []

                        else
                            [ text " ", span [ class "muted small" ] [ text state ] ]
                       )
                )

        Nothing ->
            span [ class "muted" ] [ text Format.dash ]
