module Page.Review exposing (Data, decoder, view)

{-| `/review`: ekapkgs-update's open PRs in review order and the merge queue
(`GET /api/review?repo=`). Reviewing starts at the first PR; each decision
on a PR's page moves on to the next.
-}

import Api
import Ctx exposing (Ctx)
import Format
import Html exposing (..)
import Html.Attributes exposing (..)
import Json.Decode as D
import Msg exposing (Msg)
import Page.Review.Shared as Shared exposing (QueueEntry)
import Route
import View



-- DATA


type alias Data =
    { user : Api.User
    , total : Int
    , prs : List Item
    , queue : List QueueEntry
    , repos : List String
    , mergeMethod : String
    , mergeWaitHours : Int
    }


{-| One PR to review (`review/order.rs` `ReviewItem`).
-}
type alias Item =
    { owner : String
    , repo : String
    , number : Int
    , repoName : String
    , url : String
    , title : String
    , packages : List ItemPackage
    , severity : Maybe String
    , maxScore : Maybe Float
    , fixes : Int
    , proposedAt : Maybe String
    , rebuildCount : Maybe Int
    , attention : Maybe Attention
    , skipped : Bool
    }


type alias ItemPackage =
    { attrPath : String
    , currentVersion : Maybe String
    , proposedVersion : String
    }


type alias Attention =
    { kind : String
    , by : String
    , detail : Maybe String
    , at : String
    }


decoder : D.Decoder Data
decoder =
    D.succeed Data
        |> Api.required "user" Api.user
        |> Api.required "total" D.int
        |> Api.required "prs" (D.list itemDecoder)
        |> Api.required "queue" (D.list Shared.queueEntry)
        |> Api.required "repos" (D.list D.string)
        |> Api.required "merge_method" D.string
        |> Api.required "merge_wait_hours" D.int


itemDecoder : D.Decoder Item
itemDecoder =
    D.succeed Item
        |> Api.required "owner" D.string
        |> Api.required "repo" D.string
        |> Api.required "number" D.int
        |> Api.required "repo_name" D.string
        |> Api.required "url" D.string
        |> Api.required "title" D.string
        |> Api.required "packages"
            (D.list
                (D.succeed ItemPackage
                    |> Api.required "attr_path" D.string
                    |> Api.nullable "current_version" D.string
                    |> Api.required "proposed_version" D.string
                )
            )
        |> Api.nullable "severity" D.string
        |> Api.nullable "max_score" D.float
        |> Api.required "fixes" D.int
        |> Api.nullable "proposed_at" D.string
        |> Api.nullable "rebuild_count" D.int
        |> Api.nullable "attention"
            (D.succeed Attention
                |> Api.required "kind" D.string
                |> Api.required "by" D.string
                |> Api.nullable "detail" D.string
                |> Api.required "at" D.string
            )
        |> Api.required "skipped" D.bool



-- VIEW


view : Ctx -> Data -> Ctx.Page
view ctx data =
    { title = "Review"
    , body =
        [ View.pageHead "Review"
            ("ekapkgs-update's open pull requests, security fixes first, then the oldest. Merge approves a PR as you and queues it; the queue merges it ("
                ++ data.mergeMethod
                ++ ") once its checks pass, or puts it back here with the reason."
            )
        , start data
        , if List.length data.repos > 1 then
            View.chips "Repository" (repoChip ctx "" "All" :: List.map (\r -> repoChip ctx (Format.repoLabel r) (Format.repoLabel r)) data.repos)

          else
            text ""
        , div [ class "review-overview" ]
            [ div [ class "stack" ]
                [ if List.isEmpty data.prs then
                    View.emptyState "Nothing to review"
                        [ p [] [ text "Every open ekapkgs-update PR is queued, merged or closed. New PRs appear here as they are opened." ] ]

                  else
                    prTable ctx (List.length data.repos > 1) data.prs
                ]
            , Shared.queuePanel ctx data.queue
            ]
        ]
    }


start : Data -> Html msg
start data =
    case data.prs of
        first :: _ ->
            div [ class "review-start" ]
                [ a [ class "button primary", href (Route.reviewHref first.owner first.repo first.number) ]
                    [ text "Start reviewing →" ]
                , span [ class "muted" ]
                    [ text
                        (String.fromInt data.total
                            ++ (if data.total == 1 then
                                    " pull request"

                                else
                                    " pull requests"
                               )
                            ++ " to review"
                        )
                    ]
                ]

        [] ->
            text ""


repoChip : Ctx -> String -> String -> View.Chip
repoChip ctx value label =
    View.chip label Nothing (View.queryHref ctx [ ( "repo", value ) ]) (Ctx.query ctx "repo" == value) "neutral"


prTable : Ctx -> Bool -> List Item -> Html msg
prTable ctx showRepo items =
    div [ class "table-wrap panel table-panel" ]
        [ table [ class "table" ]
            [ thead []
                [ tr []
                    (List.concat
                        [ [ th [ scope "col" ] [ text "Pull request" ] ]
                        , if showRepo then
                            [ th [ scope "col" ] [ text "Repo" ] ]

                          else
                            []
                        , [ th [ scope "col" ] [ text "Versions" ]
                          , th [ scope "col" ] [ text "Fixes" ]
                          , th [ scope "col", class "num" ] [ text "Rebuilds" ]
                          , th [ scope "col" ] [ text "Proposed" ]
                          , th [ scope "col" ] [ text "Note" ]
                          ]
                        ]
                    )
                ]
            , tbody [] (List.map (row ctx showRepo) items)
            ]
        ]


row : Ctx -> Bool -> Item -> Html msg
row ctx showRepo item =
    tr
        (if item.skipped then
            [ class "row-muted" ]

         else
            []
        )
        (List.concat
            [ [ td []
                    [ a [ href (Route.reviewHref item.owner item.repo item.number) ]
                        [ span [ class "muted" ] [ text ("#" ++ String.fromInt item.number ++ " ") ]
                        , text item.title
                        ]
                    ]
              ]
            , if showRepo then
                [ td [ class "small" ] [ text (Format.repoLabel item.repoName) ] ]

              else
                []
            , [ td [ class "versions small" ]
                    (List.intersperse (br [] [])
                        (List.map
                            (\p ->
                                span []
                                    (if List.length item.packages > 1 then
                                        [ span [ class "attr" ] [ text p.attrPath ], text " ", View.ver p.currentVersion, text " → ", View.ver (Just p.proposedVersion) ]

                                     else
                                        [ View.ver p.currentVersion, text " → ", View.ver (Just p.proposedVersion) ]
                                    )
                            )
                            item.packages
                        )
                    )
              , td [] [ Shared.severityTag item.severity item.fixes ]
              , td [ class "num" ]
                    [ case item.rebuildCount of
                        Just n ->
                            text (Format.thousands n)

                        Nothing ->
                            span [ class "muted" ] [ text Format.dash ]
                    ]
              , td [] [ View.ts ctx.now item.proposedAt ]
              , td [ class "small" ] [ note item ]
              ]
            ]
        )


note : Item -> Html msg
note item =
    case item.attention of
        Just att ->
            span [ class "tone-text-serious", title (Maybe.withDefault "" att.detail) ]
                [ text
                    (case att.kind of
                        "changes_requested" ->
                            "changes requested by " ++ att.by

                        "merge_failed" ->
                            "not merged: " ++ Format.truncate 80 (Maybe.withDefault "" att.detail)

                        "cancelled" ->
                            "taken off the queue by " ++ att.by

                        other ->
                            Format.humanize other
                    )
                ]

        Nothing ->
            if item.skipped then
                span [ class "muted" ] [ text "skipped" ]

            else
                text ""
