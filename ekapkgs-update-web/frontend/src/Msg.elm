module Msg exposing (LiveState, Msg(..), PostRequest)

{-| Messages, in their own module so page views (which emit them) and
`Main` (which handles them) do not import each other.
-}

import Api
import Browser
import Json.Decode as D
import Json.Encode as E
import Time
import Url


type alias LiveState =
    { state : String
    , label : String
    }


{-| A review portal action: POST `body` (JSON) to the API `path`. `label`
names it while it runs. Afterwards the reviewer `stay`s on the page (which
reloads), or moves on to the next PR the server names.
-}
type alias PostRequest =
    { path : String
    , body : E.Value
    , label : String
    , stay : Bool
    }


type Msg
    = LinkClicked Browser.UrlRequest
    | UrlChanged Url.Url
      -- Response to the request with this sequence number.
    | GotData Int (Result Api.Error D.Value)
    | Tick Time.Posix
    | Refresh
    | LiveStatus LiveState
    | LiveUpdate String
      -- Filter forms: edit a field, then submit the fields as the query
      -- string of a path.
    | Draft String String
    | Submit String (List String)
      -- Review portal: who is logged in, actions and their outcome.
    | GotMe (Result Api.Error D.Value)
    | Post PostRequest
    | Posted PostRequest (Result Api.Error D.Value)
    | DismissFlash
    | NoOp
