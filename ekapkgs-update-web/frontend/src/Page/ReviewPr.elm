module Page.ReviewPr exposing (Data, decoder, view)

{-| `/review/:owner/:repo/:number`: one of ekapkgs-update's PRs, laid out
like GitHub's (conversation, files changed, checks), with the packages'
state from the database and the review actions
(`GET /api/review/pr/:owner/:repo/:number`). `?tab=files|checks` picks the
tab.
-}

import Api
import Ctx exposing (Ctx)
import Format
import Html exposing (..)
import Html.Attributes exposing (..)
import Html.Events exposing (onClick, onInput)
import Json.Decode as D
import Json.Encode as E
import Msg exposing (Msg(..))
import Page.Review.Shared as Shared exposing (QueueEntry)
import Route
import View



-- DATA


type alias Data =
    { pr : Pr
    , files : List File
    , filesTruncated : Bool
    , timeline : List Event
    , checks : Checks
    , repoName : Maybe String
    , packages : List Package
    , queue : Maybe QueueEntry
    , actions : List Action
    , position : Maybe Int
    , total : Int
    , next : Maybe NextRef
    , permission : Maybe String
    , canReview : Bool
    , mergeMethod : String
    }


type alias GhUser =
    { login : String
    , avatarUrl : Maybe String
    , htmlUrl : Maybe String
    }


type alias Label =
    { name : String
    , color : Maybe String
    }


type alias Pr =
    { owner : String
    , repo : String
    , number : Int
    , title : String
    , htmlUrl : String
    , state : String
    , merged : Bool
    , draft : Bool
    , user : Maybe GhUser
    , bodyHtml : Maybe String
    , createdAt : String
    , mergedAt : Maybe String
    , closedAt : Maybe String
    , headRef : String
    , headSha : String
    , baseRef : String
    , labels : List Label
    , mergeableState : Maybe String
    , commits : Int
    , additions : Int
    , deletions : Int
    , changedFiles : Int
    }


type alias Line =
    { kind : String
    , old : Maybe Int
    , new : Maybe Int
    , text : String
    }


type alias File =
    { filename : String
    , previousFilename : Maybe String
    , status : String
    , additions : Int
    , deletions : Int
    , blobUrl : Maybe String
    , binary : Bool
    , truncated : Bool
    , lines : Maybe (List Line)
    }


type alias InlineComment =
    { path : String
    , line : Maybe Int
    , bodyHtml : Maybe String
    , htmlUrl : String
    }


type alias Event =
    { kind : String
    , user : Maybe GhUser
    , state : Maybe String
    , bodyHtml : Maybe String
    , createdAt : String
    , htmlUrl : String
    , commitId : Maybe String
    , comments : List InlineComment
    }


type alias Check =
    { name : String
    , state : String
    , detail : Maybe String
    , url : Maybe String
    , app : Maybe String
    , startedAt : Maybe String
    , completedAt : Maybe String
    }


type alias Checks =
    { state : String
    , checks : List Check
    , error : Maybe String
    }


type alias Fix =
    { vulnId : String
    , severity : String
    , cvssScore : Maybe Float
    , summary : Maybe String
    }


type alias Package =
    { repoName : String
    , attrPath : String
    , pname : Maybe String
    , status : String
    , currentVersion : Maybe String
    , proposedVersion : Maybe String
    , rebuildCount : Maybe Int
    , failureCount : Int
    , lastError : Maybe String
    , lastFailureCategory : Maybe String
    , groupRoot : Maybe String
    , fixes : List Fix
    }


type alias Action =
    { login : String
    , action : String
    , body : Maybe String
    , createdAt : String
    }


type alias NextRef =
    { owner : String
    , repo : String
    , number : Int
    , title : String
    }


ghUser : D.Decoder GhUser
ghUser =
    D.succeed GhUser
        |> Api.required "login" D.string
        |> optional "avatar_url" D.string
        |> optional "html_url" D.string


{-| A field that may be missing or `null`.
-}
optional : String -> D.Decoder a -> D.Decoder (Maybe a -> b) -> D.Decoder b
optional key d =
    Api.andMap (D.oneOf [ D.field key (D.nullable d), D.succeed Nothing ])


decoder : D.Decoder Data
decoder =
    D.succeed Data
        |> Api.required "pr" prDecoder
        |> Api.required "files" (D.list fileDecoder)
        |> Api.required "files_truncated" D.bool
        |> Api.required "timeline" (D.list eventDecoder)
        |> Api.required "checks" checksDecoder
        |> Api.nullable "repo_name" D.string
        |> Api.required "packages" (D.list packageDecoder)
        |> Api.nullable "queue" Shared.queueEntry
        |> Api.required "actions" (D.list actionDecoder)
        |> Api.nullable "position" D.int
        |> Api.required "total" D.int
        |> Api.nullable "next"
            (D.succeed NextRef
                |> Api.required "owner" D.string
                |> Api.required "repo" D.string
                |> Api.required "number" D.int
                |> Api.required "title" D.string
            )
        |> Api.nullable "permission" D.string
        |> Api.required "can_review" D.bool
        |> Api.required "merge_method" D.string


prDecoder : D.Decoder Pr
prDecoder =
    D.succeed Pr
        |> Api.required "owner" D.string
        |> Api.required "repo" D.string
        |> Api.required "number" D.int
        |> Api.required "title" D.string
        |> Api.required "html_url" D.string
        |> Api.required "state" D.string
        |> Api.required "merged" D.bool
        |> Api.required "draft" D.bool
        |> Api.nullable "user" ghUser
        |> Api.nullable "body_html" D.string
        |> Api.required "created_at" D.string
        |> Api.nullable "merged_at" D.string
        |> Api.nullable "closed_at" D.string
        |> Api.required "head_ref" D.string
        |> Api.required "head_sha" D.string
        |> Api.required "base_ref" D.string
        |> Api.required "labels"
            (D.list
                (D.succeed Label
                    |> Api.required "name" D.string
                    |> optional "color" D.string
                )
            )
        |> Api.nullable "mergeable_state" D.string
        |> Api.required "commits" D.int
        |> Api.required "additions" D.int
        |> Api.required "deletions" D.int
        |> Api.required "changed_files" D.int


fileDecoder : D.Decoder File
fileDecoder =
    D.succeed File
        |> Api.required "filename" D.string
        |> Api.nullable "previous_filename" D.string
        |> Api.required "status" D.string
        |> Api.required "additions" D.int
        |> Api.required "deletions" D.int
        |> Api.nullable "blob_url" D.string
        |> Api.required "binary" D.bool
        |> Api.required "truncated" D.bool
        |> Api.nullable "lines"
            (D.list
                (D.succeed Line
                    |> Api.required "kind" D.string
                    |> Api.nullable "old" D.int
                    |> Api.nullable "new" D.int
                    |> Api.required "text" D.string
                )
            )


eventDecoder : D.Decoder Event
eventDecoder =
    D.succeed Event
        |> Api.required "kind" D.string
        |> Api.nullable "user" ghUser
        |> Api.nullable "state" D.string
        |> Api.nullable "body_html" D.string
        |> Api.required "created_at" D.string
        |> Api.required "html_url" D.string
        |> Api.nullable "commit_id" D.string
        |> Api.required "comments"
            (D.list
                (D.succeed InlineComment
                    |> Api.required "path" D.string
                    |> Api.nullable "line" D.int
                    |> Api.nullable "body_html" D.string
                    |> Api.required "html_url" D.string
                )
            )


checksDecoder : D.Decoder Checks
checksDecoder =
    D.succeed Checks
        |> Api.required "state" D.string
        |> Api.required "checks"
            (D.list
                (D.succeed Check
                    |> Api.required "name" D.string
                    |> Api.required "state" D.string
                    |> Api.nullable "detail" D.string
                    |> Api.nullable "url" D.string
                    |> Api.nullable "app" D.string
                    |> Api.nullable "started_at" D.string
                    |> Api.nullable "completed_at" D.string
                )
            )
        |> Api.nullable "error" D.string


packageDecoder : D.Decoder Package
packageDecoder =
    D.succeed Package
        |> Api.required "repo_name" D.string
        |> Api.required "attr_path" D.string
        |> Api.nullable "pname" D.string
        |> Api.required "status" D.string
        |> Api.nullable "current_version" D.string
        |> Api.nullable "proposed_version" D.string
        |> Api.nullable "rebuild_count" D.int
        |> Api.required "failure_count" D.int
        |> Api.nullable "last_error" D.string
        |> Api.nullable "last_failure_category" D.string
        |> Api.nullable "group_root" D.string
        |> Api.required "fixes"
            (D.list
                (D.succeed Fix
                    |> Api.required "vuln_id" D.string
                    |> Api.required "severity" D.string
                    |> Api.nullable "cvss_score" D.float
                    |> Api.nullable "summary" D.string
                )
            )


actionDecoder : D.Decoder Action
actionDecoder =
    D.succeed Action
        |> Api.required "login" D.string
        |> Api.required "action" D.string
        |> Api.nullable "body" D.string
        |> Api.required "created_at" D.string



-- VIEW


view : Ctx -> Data -> Ctx.Page
view ctx data =
    let
        pr =
            data.pr

        tab =
            Ctx.query ctx "tab"
    in
    { title = pr.title ++ " · #" ++ String.fromInt pr.number
    , body =
        [ nav [ class "breadcrumb small", attribute "aria-label" "Breadcrumb" ]
            [ a [ href "/review" ] [ text "Review" ]
            , text (" / " ++ pr.owner ++ "/" ++ pr.repo ++ " #" ++ String.fromInt pr.number)
            , case data.position of
                Just p ->
                    span [ class "muted" ] [ text (" · " ++ String.fromInt p ++ " of " ++ String.fromInt data.total) ]

                Nothing ->
                    text ""
            ]
        , header [ class "pr-head" ]
            [ h1 []
                [ text pr.title
                , span [ class "muted pr-number" ] [ text (" #" ++ String.fromInt pr.number) ]
                ]
            , div [ class "pr-meta" ]
                (List.concat
                    [ [ View.badge (stateBadge pr), text " " ]
                    , case pr.user of
                        Just u ->
                            [ View.avatar 20 u.avatarUrl, strong [] [ text (" " ++ u.login) ] ]

                        Nothing ->
                            [ text "ghost" ]
                    , [ text
                            (" wants to merge "
                                ++ plural pr.commits "commit" "commits"
                                ++ " into "
                            )
                      , code [] [ text pr.baseRef ]
                      , text " from "
                      , code [] [ text pr.headRef ]
                      , text " · opened "
                      , View.ts ctx.now (Just pr.createdAt)
                      , text " · "
                      , a [ href pr.htmlUrl, target "_blank", rel "noopener noreferrer" ] [ text "View on GitHub ↗" ]
                      ]
                    ]
                )
            , if List.isEmpty pr.labels then
                text ""

              else
                div [ class "pr-labels" ] (List.map (\l -> span [ class "tag" ] [ text l.name ]) pr.labels)
            ]
        , queueNotice ctx data
        , actionBar ctx data
        , nav [ class "tabs", attribute "aria-label" "Pull request" ]
            [ tabLink ctx "" tab ("Conversation (" ++ String.fromInt (List.length data.timeline) ++ ")")
            , tabLink ctx "files" tab ("Files changed (" ++ String.fromInt pr.changedFiles ++ ")")
            , tabLink ctx "checks" tab ("Checks · " ++ checksLabel data.checks.state)
            ]
        , div [ class "review-layout" ]
            [ div [ class "review-main" ]
                (case tab of
                    "files" ->
                        filesView data

                    "checks" ->
                        [ checksView ctx data.checks ]

                    _ ->
                        conversation ctx data
                )
            , aside [ class "review-side" ] (sidebar ctx data)
            ]
        ]
    }


plural : Int -> String -> String -> String
plural n one many =
    String.fromInt n
        ++ " "
        ++ (if n == 1 then
                one

            else
                many
           )


stateBadge : Pr -> Format.Badge
stateBadge pr =
    if pr.merged then
        Format.badge "Merged" "info"

    else if pr.state /= "open" then
        Format.badge "Closed" "critical"

    else if pr.draft then
        Format.badge "Draft" "neutral"

    else
        Format.badge "Open" "good"


checksLabel : String -> String
checksLabel state =
    case state of
        "success" ->
            "passing"

        "failure" ->
            "failing"

        "pending" ->
            "running"

        "none" ->
            "none"

        _ ->
            "unavailable"


checksTone : String -> String
checksTone state =
    case state of
        "success" ->
            "good"

        "failure" ->
            "critical"

        "pending" ->
            "warn"

        _ ->
            "neutral"


tabLink : Ctx -> String -> String -> String -> Html msg
tabLink ctx value current label =
    a
        (href (View.queryHref ctx [ ( "tab", value ) ])
            :: (if value == current || (value == "" && not (List.member current [ "files", "checks" ])) then
                    [ attribute "aria-current" "page" ]

                else
                    []
               )
        )
        [ text label ]



-- QUEUE AND ACTIONS


queueNotice : Ctx -> Data -> Html Msg
queueNotice ctx data =
    case data.queue of
        Just e ->
            if Shared.isLive e then
                div [ class "notice tone-info", attribute "role" "status" ]
                    [ strong [] [ text "In the merge queue" ]
                    , text (" (queued by " ++ e.requestedBy ++ " ")
                    , View.ts ctx.now (Just e.queuedAt)
                    , text ("): " ++ Maybe.withDefault e.status e.detail)
                    ]

            else if e.status == "failed" && e.headSha == data.pr.headSha && data.pr.state == "open" then
                div [ class "notice tone-critical" ]
                    [ strong [] [ text "Not merged: " ]
                    , text (Maybe.withDefault "" e.detail)
                    , text (" (queued by " ++ e.requestedBy ++ ")")
                    ]

            else
                text ""

        Nothing ->
            text ""


post : Data -> String -> List ( String, E.Value ) -> String -> Bool -> Msg
post data action fields label stay =
    Post
        { path =
            "/api/review/pr/"
                ++ data.pr.owner
                ++ "/"
                ++ data.pr.repo
                ++ "/"
                ++ String.fromInt data.pr.number
                ++ "/"
                ++ action
        , body = E.object fields
        , label = label
        , stay = stay
        }


actionBar : Ctx -> Data -> Html Msg
actionBar ctx data =
    let
        pr =
            data.pr

        busy =
            Shared.pending ctx

        isOpen =
            pr.state == "open" && not pr.merged

        queued =
            Maybe.map Shared.isLive data.queue |> Maybe.withDefault False

        canAct =
            data.canReview && isOpen && not busy

        body =
            Ctx.field ctx "review-body"

        hasBody =
            String.trim body /= ""

        confirmingClose =
            Ctx.field ctx "confirm" == "close"

        sha =
            ( "head_sha", E.string pr.headSha )

        busyLabel label default =
            if ctx.pending == Just label then
                default ++ "…"

            else
                default

        btn cls enabled msg label =
            button [ class ("button " ++ cls), type_ "button", disabled (not enabled), onClick msg ] [ text label ]
    in
    section [ class "panel action-bar" ]
        [ if not isOpen then
            p [ class "muted" ]
                [ text
                    (if pr.merged then
                        "This pull request is merged."

                     else
                        "This pull request is closed."
                    )
                ]

          else if not data.canReview then
            p [ class "notice tone-warn" ]
                [ text
                    ("You need write access to "
                        ++ pr.owner
                        ++ "/"
                        ++ pr.repo
                        ++ " to review here"
                        ++ (case data.permission of
                                Just p ->
                                    " (yours: " ++ p ++ ")."

                                Nothing ->
                                    " (it could not be checked)."
                           )
                    )
                ]

          else
            text ""
        , div [ class "action-row" ]
            [ btn "primary"
                (canAct && not queued && not pr.draft)
                (post data "merge" [ sha ] "merge" False)
                (busyLabel "merge"
                    (if queued then
                        "Queued"

                     else
                        "Approve & merge (" ++ data.mergeMethod ++ ")"
                    )
                )
            , btn "" (not busy) (post data "skip" [] "skip" False) (busyLabel "skip" "Skip")
            , case data.next of
                Just n ->
                    a [ class "button", href (Route.reviewHref n.owner n.repo n.number), title n.title ] [ text "Next →" ]

                Nothing ->
                    text ""
            ]
        , if isOpen && data.canReview then
            div [ class "review-compose" ]
                [ label [ class "field" ]
                    [ span [] [ text "Comment, requested changes or reason for closing (Markdown)" ]
                    , textarea [ rows 3, value body, onInput (Draft "review-body") ] []
                    ]
                , div [ class "action-row" ]
                    (if confirmingClose then
                        [ span [] [ text "Close this pull request? The version backs off before it is proposed again." ]
                        , btn "danger" canAct (post data "close" [ ( "reason", E.string body ) ] "close" False) (busyLabel "close" "Yes, close it")
                        , btn "" True (Draft "confirm" "") "Cancel"
                        ]

                     else
                        [ btn "" (canAct && hasBody) (post data "review" [ ( "event", E.string "COMMENT" ), ( "body", E.string body ), sha ] "comment" True) (busyLabel "comment" "Comment")
                        , btn "" (canAct && hasBody) (post data "review" [ ( "event", E.string "REQUEST_CHANGES" ), ( "body", E.string body ), sha ] "request_changes" False) (busyLabel "request_changes" "Request changes")
                        , btn "danger" (canAct && not queued) (Draft "confirm" "close") "Close PR…"
                        ]
                    )
                ]

          else
            text ""
        ]



-- CONVERSATION


conversation : Ctx -> Data -> List (Html msg)
conversation ctx data =
    let
        pr =
            data.pr
    in
    eventCard ctx
        { kind = "comment"
        , user = pr.user
        , state = Nothing
        , bodyHtml = pr.bodyHtml
        , createdAt = pr.createdAt
        , htmlUrl = pr.htmlUrl
        , commitId = Nothing
        , comments = []
        }
        :: List.map (eventCard ctx) data.timeline


reviewBadge : String -> Format.Badge
reviewBadge state =
    case state of
        "APPROVED" ->
            Format.badge "approved" "good"

        "CHANGES_REQUESTED" ->
            Format.badge "changes requested" "critical"

        "DISMISSED" ->
            Format.badge "dismissed" "neutral"

        _ ->
            Format.badge "reviewed" "neutral"


eventCard : Ctx -> Event -> Html msg
eventCard ctx e =
    let
        login =
            Maybe.map .login e.user |> Maybe.withDefault "ghost"
    in
    article [ class "event" ]
        [ div [ class "event-head" ]
            (List.concat
                [ [ View.avatar 24 (Maybe.andThen .avatarUrl e.user)
                  , strong [] [ text login ]
                  ]
                , case e.state of
                    Just s ->
                        [ View.badge (reviewBadge s) ]

                    Nothing ->
                        [ span [ class "muted" ] [ text "commented" ] ]
                , [ a [ class "muted", href e.htmlUrl, target "_blank", rel "noopener noreferrer" ] [ View.ts ctx.now (Just e.createdAt) ] ]
                , case e.commitId of
                    Just c ->
                        [ code [ class "muted small" ] [ text (Format.shortSha c) ] ]

                    Nothing ->
                        []
                ]
            )
        , case Maybe.map String.trim e.bodyHtml of
            Just html ->
                if html == "" then
                    text ""

                else
                    div [ class "event-body" ] [ View.githubHtml html ]

            Nothing ->
                if e.kind == "comment" && e.state == Nothing && List.isEmpty e.comments then
                    div [ class "event-body muted" ] [ text "No description provided." ]

                else
                    text ""
        , if List.isEmpty e.comments then
            text ""

          else
            ul [ class "inline-comments" ]
                (List.map
                    (\c ->
                        li []
                            [ a [ class "small mono", href c.htmlUrl, target "_blank", rel "noopener noreferrer" ]
                                [ text
                                    (c.path
                                        ++ (case c.line of
                                                Just l ->
                                                    ":" ++ String.fromInt l

                                                Nothing ->
                                                    ""
                                           )
                                    )
                                ]
                            , View.githubHtml (Maybe.withDefault "" c.bodyHtml)
                            ]
                    )
                    e.comments
                )
        ]



-- FILES


filesView : Data -> List (Html msg)
filesView data =
    p [ class "muted small" ]
        [ text (plural data.pr.changedFiles "file" "files" ++ " changed, ")
        , span [ class "tone-text-good" ] [ text ("+" ++ String.fromInt data.pr.additions) ]
        , text " "
        , span [ class "tone-text-critical" ] [ text ("−" ++ String.fromInt data.pr.deletions) ]
        , if data.filesTruncated then
            text " · not every file is shown; see GitHub for the rest"

          else
            text ""
        ]
        :: List.indexedMap fileView data.files


fileView : Int -> File -> Html msg
fileView index f =
    details
        (class "diff-file"
            :: (if index < 50 then
                    [ attribute "open" "" ]

                else
                    []
               )
        )
        [ summary [ class "diff-file-head" ]
            [ span [ class "tag" ] [ text f.status ]
            , span [ class "mono diff-name" ]
                [ text
                    (case f.previousFilename of
                        Just old ->
                            old ++ " → " ++ f.filename

                        Nothing ->
                            f.filename
                    )
                ]
            , span [ class "small" ]
                [ span [ class "tone-text-good" ] [ text ("+" ++ String.fromInt f.additions) ]
                , text " "
                , span [ class "tone-text-critical" ] [ text ("−" ++ String.fromInt f.deletions) ]
                ]
            ]
        , case f.lines of
            Just lines ->
                div [ class "diff-wrap" ]
                    [ table [ class "diff" ] [ tbody [] (List.map lineView lines) ]
                    , if f.truncated then
                        p [ class "muted small diff-note" ] [ text "Diff truncated; see GitHub for the rest." ]

                      else
                        text ""
                    ]

            Nothing ->
                p [ class "muted small diff-note" ]
                    [ text
                        (if f.binary then
                            "Binary or very large file; diff not shown."

                         else
                            "Diff not shown (too large); see GitHub."
                        )
                    ]
        ]


lineView : Line -> Html msg
lineView l =
    let
        num n =
            td [ class "diff-num" ] [ text (Maybe.map String.fromInt n |> Maybe.withDefault "") ]

        marker =
            case l.kind of
                "add" ->
                    "+"

                "del" ->
                    "-"

                _ ->
                    " "
    in
    if l.kind == "hunk" || l.kind == "note" then
        tr [ class ("diff-" ++ l.kind) ] [ td [ class "diff-num", colspan 2 ] [], td [ class "diff-text" ] [ text l.text ] ]

    else
        tr [ class ("diff-" ++ l.kind) ] [ num l.old, num l.new, td [ class "diff-text" ] [ text (marker ++ l.text) ] ]



-- CHECKS


checksView : Ctx -> Checks -> Html msg
checksView ctx c =
    section [ class "panel" ]
        [ div [ class "panel-head" ]
            [ h2 [] [ text "Checks" ]
            , View.badge (Format.badge (checksLabel c.state) (checksTone c.state))
            ]
        , case c.error of
            Just err ->
                p [ class "notice tone-warn" ] [ text err ]

            Nothing ->
                text ""
        , if List.isEmpty c.checks then
            p [ class "muted" ] [ text "No checks reported for the head commit." ]

          else
            ul [ class "check-list" ] (List.map (checkItem ctx) c.checks)
        ]


checkItem : Ctx -> Check -> Html msg
checkItem ctx c =
    li [ class "check-item" ]
        [ View.badge (Format.badge (Format.humanize c.state) (checksTone c.state))
        , span [ class "check-name" ]
            [ text c.name
            , case c.app of
                Just appName ->
                    span [ class "muted small" ] [ text (" · " ++ appName) ]

                Nothing ->
                    text ""
            ]
        , span [ class "muted small" ] [ text (Maybe.withDefault "" c.detail) ]
        , case c.completedAt of
            Just at ->
                span [ class "muted small" ] [ View.ts ctx.now (Just at) ]

            Nothing ->
                text ""
        , case Format.safeUrl c.url of
            Just u ->
                a [ class "small", href u, target "_blank", rel "noopener noreferrer" ] [ text "Details" ]

            Nothing ->
                text ""
        ]



-- SIDEBAR


sidebar : Ctx -> Data -> List (Html msg)
sidebar ctx data =
    [ section [ class "panel" ]
        (div [ class "panel-head" ] [ h2 [] [ text "Packages" ] ]
            :: List.map packageView data.packages
        )
    , section [ class "panel" ]
        [ div [ class "panel-head" ]
            [ h2 [] [ text "Checks" ]
            , a [ href (View.queryHref ctx [ ( "tab", "checks" ) ]) ] [ View.badge (Format.badge (checksLabel data.checks.state) (checksTone data.checks.state)) ]
            ]
        , p [ class "small muted" ]
            [ text
                ("Mergeability: "
                    ++ (Maybe.map Format.humanize data.pr.mergeableState |> Maybe.withDefault "unknown")
                )
            ]
        ]
    , if List.isEmpty data.actions then
        text ""

      else
        section [ class "panel" ]
            [ div [ class "panel-head" ] [ h2 [] [ text "Review portal activity" ] ]
            , ul [ class "activity-list small" ]
                (List.map
                    (\act ->
                        li []
                            [ strong [] [ text act.login ]
                            , text (" " ++ actionLabel act.action ++ " ")
                            , View.ts ctx.now (Just act.createdAt)
                            , case act.body of
                                Just b ->
                                    div [ class "muted" ] [ text (Format.truncate 200 b) ]

                                Nothing ->
                                    text ""
                            ]
                    )
                    data.actions
                )
            ]
    ]


actionLabel : String -> String
actionLabel action =
    case action of
        "merge" ->
            "approved and queued it"

        "request_changes" ->
            "requested changes"

        "comment" ->
            "commented"

        "close" ->
            "closed it"

        "cancel" ->
            "took it off the queue"

        other ->
            Format.humanize other


packageView : Package -> Html msg
packageView p =
    div [ class "pkg" ]
        [ div []
            [ a [ class "attr", href (Format.packageHref p.repoName p.attrPath) ] [ text p.attrPath ]
            , text " "
            , View.statusBadge p.status
            ]
        , div [ class "versions small" ]
            [ View.ver p.currentVersion
            , text " → "
            , View.ver p.proposedVersion
            ]
        , dl [ class "facts facts-inline" ]
            (List.concat
                [ case p.rebuildCount of
                    Just n ->
                        [ div [] [ dt [] [ text "Rebuilds" ], dd [] [ text (Format.thousands n) ] ] ]

                    Nothing ->
                        []
                , case p.groupRoot of
                    Just root ->
                        [ div [] [ dt [] [ text "Group" ], dd [] [ text root ] ] ]

                    Nothing ->
                        []
                , if p.failureCount > 0 then
                    [ div [] [ dt [] [ text "Failures" ], dd [] [ text (String.fromInt p.failureCount) ] ] ]

                  else
                    []
                ]
            )
        , if List.isEmpty p.fixes then
            text ""

          else
            div [ class "pkg-fixes" ]
                (span [ class "small" ] [ text "Fixes " ]
                    :: List.map
                        (\f ->
                            a [ class "fix", href (Format.osvUrl f.vulnId), target "_blank", rel "noopener noreferrer", title (Maybe.withDefault "" f.summary) ]
                                [ View.badge
                                    (Format.badge
                                        (f.vulnId
                                            ++ (case f.cvssScore of
                                                    Just s ->
                                                        " " ++ Format.fixed1 s

                                                    Nothing ->
                                                        ""
                                               )
                                        )
                                        (Format.severityBadge f.severity).tone
                                    )
                                ]
                        )
                        p.fixes
                )
        , case ( p.lastFailureCategory, p.lastError ) of
            ( Just cat, Just err ) ->
                if p.failureCount > 0 then
                    div [ class "small" ] [ View.badge (Format.categoryBadge cat), text " ", span [ class "muted" ] [ text (Format.truncate 120 err) ] ]

                else
                    text ""

            _ ->
                text ""
        ]
