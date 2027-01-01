# GitHub Credentials

`run` and `watch` need GitHub credentials to push update branches and open
pull requests. Release lookups work without them, but at 60 requests per
hour.

There are two ways to provide them:

- **A personal access token** (`GITHUB_TOKEN`): the simplest setup. Commits
  and PRs are made by the account that owns the token.
- **A GitHub App** (`[github_app]`): PRs and commits are made by the app's
  bot (`<slug>[bot]`), tokens are short-lived and minted on demand, and the
  app's webhook lets `watch` react to merges and closed PRs at once.

If both are configured, the app is used for pushes and PRs, and
`GITHUB_TOKEN` for reading releases.

## How pushes work

With `fork` set in a `[[repos]]` entry (or `--fork` on `run`), update
branches are pushed to the fork and the PR is opened against the upstream
repository, from `<fork-owner>:update/<attr>/<version>`. So the credential
needs:

| Repository | Needs |
|------------|-------|
| The fork (`<bot>/<repo>`) | Push (contents write), and workflow write (see below) |
| The upstream (`<org>/<repo>`) | Open pull requests (any account can on a public repository) |

Without a fork (`fork = "origin"`), branches are pushed to the upstream
itself, so the credential needs contents write there.

**Workflow files:** when the fork's default branch is behind an upstream
commit that changed `.github/workflows/`, every update branch carries that
change, and GitHub refuses the push unless the credential may write
workflows. Grant it from the start.

## Personal access token (recommended for a bot account)

Use a **classic** token. Fine-grained tokens are limited to one resource
owner, and GitHub doesn't support them for contributing to public
repositories the account is not a member of, which is exactly the
fork-to-upstream PR flow.

1. Sign in to GitHub **as the account that owns the fork** (the bot
   account, e.g. `ekapkgs-update`), not your personal account. A token of
   another account is refused with `Permission to <bot>/<repo>.git denied
   to <user>` unless that account is a collaborator on the fork.
2. Make sure the fork exists: `watch` creates it on first start when the
   `fork` remote is missing, or create it yourself on GitHub.
3. Open **Settings → Developer settings → Personal access tokens → Tokens
   (classic) → Generate new token (classic)**
   (<https://github.com/settings/tokens/new>).
4. Select the scopes:
   - `public_repo`: push to the fork, create the fork, open PRs. Use `repo`
     instead when the repositories are private.
   - `workflow`: push branches that carry `.github/workflows/` changes.
5. Pick an expiration. An expired token fails every push with `Invalid
   username or token` (HTTP 401), so note the date and rotate before it.
6. Copy the token (`ghp_…`) and install it (below).

### Installing it on NixOS

Put it in the file given as `services.ekapkgs-update.environmentFile`
(managed by sops-nix, agenix or similar, readable by root only):

```
GITHUB_TOKEN=ghp_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx
```

Keep `git.githubTokenCredentialHelper = true` (the default): it installs a
git credential helper that answers github.com HTTPS requests with
`GITHUB_TOKEN`, so `git push` uses the token. Then restart the services:

```bash
systemctl restart ekapkgs-update-watch.service
```

The environment file is only read at service start, so a rotated token is
not picked up until the restart.

### Installing it elsewhere

Export `GITHUB_TOKEN` for the API calls, and give git a credential helper for
the push (or use `gh auth setup-git`):

```bash
export GITHUB_TOKEN=ghp_...
git config --global credential.https://github.com.helper \
  '!f() { test "$1" = get && echo username=x-access-token && echo "password=$GITHUB_TOKEN"; }; f'
```

## GitHub App

1. Create the app (**Settings → Developer settings → GitHub Apps → New
   GitHub App**, under the organization that owns the upstream).
2. Repository permissions: **Contents** read & write, **Pull requests** read
   & write, **Workflows** read & write. Subscribe to the **Push** and **Pull
   request** events if you use the webhook (`watch --webhook-listen`), and
   set the webhook secret.
3. Generate a private key and note the client ID.
4. Install the app on **every repository it pushes to**: the upstream, and
   the fork when you use one. An app can only be installed on another
   account when it is public, so with an app it is usually simpler to drop
   the fork and push to the upstream directly (`fork = "origin"`).
5. Configure it:

   ```toml
   [github_app]
   client_id = "Iv23li..."
   private_key_file = "/run/secrets/ekapkgs-update-github-app.pem"
   webhook_secret_file = "/run/secrets/ekapkgs-update-webhook-secret"
   ```

   or, on NixOS, `services.ekapkgs-update.githubApp.{clientId,privateKeyFile,webhookSecretFile}`.
   `git.githubTokenCredentialHelper` is then not needed: pushes get an
   installation token through their own credential helper.

A push to a repository the app is not installed on fails with `is the GitHub
App installed on <owner>/<repo>?`.

## Verifying a token

Start with `ekapkgs-update preflight`. It runs the checks `watch` runs
before each poll cycle: the credentials resolve, the push remote is the
upstream or a fork of it, a dry-run push is allowed, the token may open
PRs, and it warns when the token may not write workflows. Nothing is
pushed. To test a new token before installing it, pass it in a file (never
as an argument):

```bash
ekapkgs-update --config-file /path/to/config.toml preflight --token-file ./new-token
```

On the server, run it as the service (see `as_service` in step 2) to check
the installed credentials, and add `--record` to store the result where
`watch` and the dashboard read it. The `--config-file` to pass is the one
in the unit's `ExecStart` script (`systemctl cat ekapkgs-update-watch.service`).

If a check fails, or it passes but pushes still fail, work through the
steps below. Each one checks one link of the chain, so the first that fails
names the problem (see [Errors](#errors)).

### 1. The token's account and scopes

On any machine, with the token in `GITHUB_TOKEN`:

```bash
curl -sS -o /dev/null -D - -H "Authorization: Bearer $GITHUB_TOKEN" \
  https://api.github.com/user | grep -i -E '^(HTTP|x-oauth-scopes|github-authentication-token-expiration)'
curl -sS -H "Authorization: Bearer $GITHUB_TOKEN" https://api.github.com/user | jq -r .login
```

Expect:

- `HTTP/2 200` (401: the token is wrong, expired or revoked);
- `x-oauth-scopes` listing `public_repo` (or `repo`) **and** `workflow`. No
  `x-oauth-scopes` header at all means a fine-grained token: replace it with
  a classic one;
- the login of the account that owns the fork.

### 2. The service sees the token

The remaining steps run in the service's own environment: its user, its
environment file, and its `GIT_CONFIG_SYSTEM` (credential helper) and
`PATH`. Set up a shell function on the server that runs a command that way:

```bash
unit=ekapkgs-update-watch.service        # or ekapkgs-update.service for run
as_service() {
  sudo systemd-run --pipe --wait --collect --quiet \
    -p User="$(systemctl show -P User $unit)" \
    -p EnvironmentFile="$(systemctl show -P EnvironmentFiles $unit | awk '{print $1}')" \
    $(systemctl show -P Environment $unit | tr ' ' '\n' | sed 's/^/-E /') \
    -- "$@"
}

as_service sh -c 'test -n "$GITHUB_TOKEN" && echo "GITHUB_TOKEN is set" || echo "GITHUB_TOKEN is MISSING"'
```

If it is missing, check `services.ekapkgs-update.environmentFile` and the
`GITHUB_TOKEN=` line in it.

### 3. git gets the token

```bash
repo=/var/lib/ekapkgs-update/repos/<name>   # the [[repos]] path

as_service git -C "$repo" remote -v
printf 'protocol=https\nhost=github.com\n\n' \
  | as_service git credential fill | sed 's/^password=.*/password=<redacted>/'
```

Expect:

- the fork remote (the `[[repos]]` `fork` name) pointing at
  `https://github.com/<bot>/<repo>.git`. An `ssh://` or `git@github.com:`
  URL never consults the credential helper; change it with
  `git remote set-url`;
- `username=x-access-token` and a `password=` line. Without them, the
  credential helper is disabled (`git.githubTokenCredentialHelper`) or a
  `~/.gitconfig` in the state directory overrides it.

### 4. A real push to the fork

`git push --dry-run` (what `preflight` runs) only proves that git can
authenticate: the pack is never sent, so GitHub never checks it against the
`workflow` scope. Push a real, throwaway branch instead, made from the
upstream base branch (replace `fork`, `origin` and `master` with your fork
remote, upstream remote and base branch), and delete it again:

```bash
as_service git -C "$repo" fetch origin master
as_service git -C "$repo" push fork +refs/remotes/origin/master:refs/heads/ekapkgs-update-auth-check
as_service git -C "$repo" push fork :refs/heads/ekapkgs-update-auth-check
```

The branch carries every upstream commit the fork lacks, including
`.github/workflows/` changes, just like an update branch would, so a token
without `workflow` is refused here rather than in the middle of an update.

### 5. Restart and watch the next push

```bash
sudo systemctl restart $unit
journalctl -u $unit -f | grep -i -E 'push|pull request|PR #'
```

The next update that builds should log its pushed branch and pull request.
A failure names the cause; match it against [Errors](#errors).

The service reads the environment file only at start, so restart it after
every token change.

## Errors

| Error | Cause |
|-------|-------|
| `Permission to <bot>/<repo>.git denied to <bot>` (HTTP 403) | The token authenticates, but may not push: a classic token without `public_repo`/`repo`, or a fine-grained token without contents write on the fork. Generate a classic token as above. |
| `Permission to <bot>/<repo>.git denied to <someone-else>` | The token belongs to another account. Generate it while signed in as the fork's owner. |
| `Invalid username or token` / HTTP 401 | Expired or revoked token. |
| `could not read Username for 'https://github.com'` | No credentials reached git: `GITHUB_TOKEN` is unset or blank in the service, or the credential helper is disabled. |
| `refusing to allow a Personal Access Token to create or update workflow … without workflow scope` | The token lacks `workflow` (an app: the Workflows permission). See [Troubleshooting](./troubleshooting.md#pushes-rejected-for-workflow-changes). |
| `is the GitHub App installed on <owner>/<repo>?` | The app is not installed on the repository pushed to. |
