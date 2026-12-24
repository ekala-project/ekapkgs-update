module Page.Review.Shared exposing
    ( QueueEntry
    , isLive
    , pending
    , queueEntry
    , queuePanel
    , queueStatusBadge
    , severityTag
    )

{-| Pieces shared by the review overview (`/review`) and the review page of
a PR (`/review/:owner/:repo/:number`): the merge queue (`review_queue`
rows) and small badges.
-}

import Api
import Ctx exposing (Ctx)
import Format
import Html exposing (..)
import Html.Attributes exposing (..)
import Html.Events exposing (onClick)
import Json.Decode as D
import Json.Encode as E
import Msg exposing (Msg(..))
import Route
import View


{-| A merge queue entry (`review/store.rs` `QueueEntry`).
-}
type alias QueueEntry =
    { id : Int
    , repoName : String
    , owner : String
    , repo : String
    , prNumber : Int
    , title : String
    , headSha : String
    , requestedBy : String
    , status : String
    , detail : Maybe String
    , queuedAt : String
    , updatedAt : String
    , nextCheckAt : Maybe String
    , finishedAt : Maybe String
    , mergeSha : Maybe String
    }


queueEntry : D.Decoder QueueEntry
queueEntry =
    D.succeed QueueEntry
        |> Api.required "id" D.int
        |> Api.required "repo_name" D.string
        |> Api.required "owner" D.string
        |> Api.required "repo" D.string
        |> Api.required "pr_number" D.int
        |> Api.required "title" D.string
        |> Api.required "head_sha" D.string
        |> Api.required "requested_by" D.string
        |> Api.required "status" D.string
        |> Api.nullable "detail" D.string
        |> Api.required "queued_at" D.string
        |> Api.required "updated_at" D.string
        |> Api.nullable "next_check_at" D.string
        |> Api.nullable "finished_at" D.string
        |> Api.nullable "merge_sha" D.string


{-| Still to be merged (or being merged).
-}
isLive : QueueEntry -> Bool
isLive e =
    List.member e.status [ "queued", "waiting", "merging" ]


queueStatusBadge : String -> Format.Badge
queueStatusBadge status =
    case status of
        "queued" ->
            Format.badge "queued" "info"

        "waiting" ->
            Format.badge "waiting" "info"

        "merging" ->
            Format.badge "merging" "info"

        "merged" ->
            Format.badge "merged" "good"

        "failed" ->
            Format.badge "not merged" "critical"

        "cancelled" ->
            Format.badge "removed" "neutral"

        other ->
            Format.statusBadge other


{-| The highest severity a PR fixes, with the number of fixes.
-}
severityTag : Maybe String -> Int -> Html msg
severityTag severity fixes =
    case severity of
        Just s ->
            span [ class "severity-tag" ]
                [ View.badge (Format.severityBadge s)
                , if fixes > 1 then
                    span [ class "muted small" ] [ text (" " ++ String.fromInt fixes ++ " fixes") ]

                  else
                    text ""
                ]

        Nothing ->
            span [ class "muted" ] [ text Format.dash ]


{-| Whether a review action is in flight (buttons wait for it).
-}
pending : Ctx -> Bool
pending ctx =
    ctx.pending /= Nothing


{-| The merge queue: live entries, then recently finished ones.
-}
queuePanel : Ctx -> List QueueEntry -> Html Msg
queuePanel ctx entries =
    let
        live =
            List.filter isLive entries

        finished =
            List.filter (not << isLive) entries
    in
    section [ class "panel" ]
        [ div [ class "panel-head" ]
            [ h2 [] [ text "Merge queue" ]
            , span [ class "muted small" ]
                [ text
                    (if List.isEmpty live then
                        "empty"

                     else
                        String.fromInt (List.length live) ++ " waiting"
                    )
                ]
            ]
        , if List.isEmpty entries then
            p [ class "muted" ] [ text "Nothing queued yet. Merge a PR to queue it; it merges once its checks pass." ]

          else
            ul [ class "queue-list" ] (List.map (queueItem ctx) (live ++ finished))
        ]


queueItem : Ctx -> QueueEntry -> Html Msg
queueItem ctx e =
    let
        prHref =
            Route.reviewHref e.owner e.repo e.prNumber

        removable =
            e.status == "queued" || e.status == "waiting"
    in
    li [ class "queue-item" ]
        [ div [ class "queue-head" ]
            [ View.badge (queueStatusBadge e.status)
            , a [ href prHref, class "queue-title" ] [ text ("#" ++ String.fromInt e.prNumber ++ " " ++ e.title) ]
            , if removable then
                button
                    [ class "button small-button"
                    , type_ "button"
                    , disabled (pending ctx)
                    , onClick
                        (Post
                            { path = "/api/review/queue/" ++ String.fromInt e.id ++ "/cancel"
                            , body = E.object []
                            , label = "remove"
                            , stay = True
                            }
                        )
                    ]
                    [ text "Remove" ]

              else
                text ""
            ]
        , div [ class "queue-meta small muted" ]
            (List.concat
                [ [ text (e.owner ++ "/" ++ e.repo ++ " · by " ++ e.requestedBy ++ " · queued ")
                  , View.ts ctx.now (Just e.queuedAt)
                  ]
                , case e.finishedAt of
                    Just at ->
                        [ text " · finished ", View.ts ctx.now (Just at) ]

                    Nothing ->
                        []
                ]
            )
        , case e.detail of
            Just d ->
                if d == "" || e.status == "merging" then
                    text ""

                else
                    div
                        [ class
                            ("queue-detail small"
                                ++ (if e.status == "failed" then
                                        " tone-text-critical"

                                    else
                                        ""
                                   )
                            )
                        ]
                        [ text d ]

            Nothing ->
                text ""
        ]
