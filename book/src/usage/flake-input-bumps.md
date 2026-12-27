# Flake Input Bumps

`ekapkgs-update flake-update` bumps the inputs of a flake (`nix flake update`)
and proposes the new `flake.lock` as a pull request on the upstream
repository, through the same fork, credentials (GitHub App or
`GITHUB_TOKEN`) and PR machinery as package updates. It is meant to run on a
schedule.

## On NixOS

Each entry of `services.ekapkgs-update.flakeUpdates` becomes a oneshot
service (`ekapkgs-update-flake-<name>.service`) with a timer firing on its
`schedule` (a systemd calendar expression). Missed runs are caught up at
boot.

```nix
services.ekapkgs-update = {
  watch.repos = [
    {
      name = "ekapkgs";
      upstream = "github.com/ekala-project/ekapkgs";
      path = "/var/lib/ekapkgs-update/repos/ekapkgs";
      fork = "fork";
    }
  ];

  flakeUpdates = {
    # A watched repository: its checkout, upstream and fork are reused.
    ekapkgs-corepkgs = {
      repo = "ekapkgs";
      inputs = [ "corepkgs" ];   # empty (the default): every input
      schedule = "daily";
    };

    # Any other GitHub repository, cloned under the state directory.
    infra = {
      upstream = "github.com/example/infra";
      schedule = "Mon *-*-* 04:00:00";
      randomizedDelay = "1h";
      flakeCheck = true;                         # `nix flake check` first
      build = [ ".#nixosConfigurations.host.config.system.build.toplevel" ];
      labels = [ "dependencies" ];
    };
  };
};
```

| Option | Default | Meaning |
| --- | --- | --- |
| `repo` | — | A `watch.repos` entry (set this or `upstream`) |
| `upstream` | — | GitHub repository (`owner/repo` or URL) |
| `path` | `/var/lib/<stateDirectory>/flake-repos/<name>` | Checkout used with `upstream` (cloned when missing) |
| `fork` | `origin` | Remote pushed to, with `upstream` (created as a fork when missing) |
| `base` | upstream's default branch | PR base branch |
| `inputs` | `[ ]` (all) | Inputs to update |
| `flakeDir` | `.` | Directory of `flake.nix` in the repository |
| `schedule` | `weekly` | systemd `OnCalendar=` expression |
| `randomizedDelay` | `0` | systemd `RandomizedDelaySec=` |
| `build` | `[ ]` | Installables built before proposing |
| `flakeCheck` | `false` | Run `nix flake check` before proposing |
| `labels` | `[ ]` | Labels added to the PR |
| `extraArgs` | `[ ]` | Extra `flake-update` arguments (e.g. `--dry-run`) |

Run a job by hand with `systemctl start ekapkgs-update-flake-<name>`; its
output is in the journal.

## From the command line

```bash
# A [[repos]] entry of the config file
ekapkgs-update flake-update --repo ekapkgs corepkgs

# Any GitHub repository, cloned into --path when missing
ekapkgs-update flake-update --upstream example/infra --path ~/src/infra

# The checkout in the current directory, PR to its upstream remote
ekapkgs-update flake-update --upstream upstream --fork origin --dry-run
```

`--dry-run` prints the change and the PR it would open, pushing nothing.

## What a run does

1. Fetches the upstream's base branch into a private ref and creates a
   detached worktree there. The checkout itself is never touched, so this is
   safe next to a running watch daemon.
2. Runs `nix flake update [inputs…]`. Inputs that are not inputs of the
   flake, or that `follows` another input, are refused with a list of the
   flake's inputs. Private inputs and GitHub API limits use the configured
   GitHub token (passed through `NIX_CONFIG`).
3. Stops when nothing changed. Otherwise runs `--flake-check` / `--build`;
   a failure proposes nothing and fails the run (the unit shows as failed).
4. Commits `flake.lock` alone, with nix's own `Flake lock file updates:`
   summary as the message body.
5. Force-pushes the branch `update/flake/<inputs>` (`all` for every input) to
   the fork and opens a PR, or refreshes the title and body of the open PR
   from that branch. The PR lists every changed input (including inputs of
   inputs, like `ekapkgs/corepkgs`) with commit and compare links.

A run leaves the open PR alone when it already proposes the same lock file
on an unchanged base lock file (so a daily schedule does not re-run CI for
the same bump), and when someone pushed commits to it beyond the bump: merge
or close that PR to resume the updates.
