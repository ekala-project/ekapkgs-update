# Allowed Suffixes

The `allowed-suffixes` attribute lists the words a release version may carry
that would otherwise make it skipped as "not a release".

## Syntax

```nix
passthru.ekapkgs-update.allowed-suffixes = [ "lts-lgpl" ];
```

**Type:** list of strings
**Default:** `[ ]`
**Implemented:** ✅ Yes

## Default Behavior

Many projects push tags that are not releases: `v1.10-branchpoint` (an anchor
for `git describe` on the development branch), `v2.0.1-osx` (a platform
build), `v0.16+dfsg1-1` (distribution packaging), `v1.29.0-labs` (a side
channel). By default, a release whose version contains such a word is not an
update candidate:

```nix
# Current version: 1.8.3
# Available tags: v1.10-branchpoint, v1.8.3, v1.8.2
# Accepts: nothing newer
# Rejects: 1.10-branchpoint
```

A word is a run of letters, compared case-insensitively. These words never
make a release skipped:

| Words | Example |
|-------|---------|
| Single letters | `2024b` (tzdata), `3.3a` (tmux), `5.3p3` (bash) |
| `post` | `1.2.3.post1` (PEP 440 post-release) |
| Words of the package's current version | `4.7.3-stable` when the package is at `4.7.2-stable` |

Prerelease markers (`alpha`, `beta`, `rc`, `pre`, `preview`, `dev`,
`nightly`, `snapshot`, `canary`, …) are
governed by [`include-prereleases`](./include-prereleases.md) alone: a
version carrying one is accepted only when prereleases are, whatever
`allowed-suffixes` says.

## Allowing a Suffix

```nix
{
  pname = "qtbase";
  version = "5.15.16-lts-lgpl";
  # ...

  passthru.ekapkgs-update.allowed-suffixes = [ "lts-lgpl" ];
}
```

Every word of an entry is allowed on its own: `"lts-lgpl"` allows `lts` and
`lgpl`, and a leading separator (`"-RELEASE"`) is ignored.

## A Suffix the Version Doesn't Contain

When the suffix is part of the tag but not of the package's `version`
(`tag = "release-${version}-stable"`), use
[`version-regex`](./version-regex.md) to strip it instead. Suffixes are
checked on the extracted version, so nothing else is needed:

```nix
passthru.ekapkgs-update.version-regex = "release-(.*)-stable";
# release-2.1.13-stable -> 2.1.13
```

## Where It Applies

`run`, `watch`, `update` (without an explicit `--version`), mkManyVariants
packages and `passthru.ekapkgs-update.components` (each component takes its
own `allowed-suffixes`). An explicitly requested version is used as given.

## Debugging

```bash
RUST_LOG=debug ekapkgs-update update mypackage 2>&1 | grep allowed-suffixes
```

```
DEBUG Skipping release v1.10-branchpoint - version 1.10-branchpoint has suffix 'branchpoint' (not in allowed-suffixes)
```

## Related

- [Include Prereleases](./include-prereleases.md) - Accept alpha/beta/rc versions
- [Version Regex](./version-regex.md) - Extract the version from custom tag formats
