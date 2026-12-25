# Troubleshooting

> **Note:** This chapter is under construction.

## Common Issues

### Rate Limiting

If you see "rate limit exceeded" errors:

```bash
# Set GitHub token
export GITHUB_TOKEN="ghp_..."
```

### Pushes Rejected for Workflow Changes

If PR creation fails with `refusing to allow a Personal Access Token to
create or update workflow ... without workflow scope`, the fork's default
branch is behind an upstream commit that changed `.github/workflows/`, and
the token may not write workflows: every branch based on upstream carries
that change. The updater holds such versions back for 6 hours as skipped
updates instead of failing them. Fix it once by syncing the fork:

```bash
gh repo sync <bot>/<repo>
```

and durably by granting the token the `workflow` scope (a GitHub App: the
Workflows permission), so later workflow changes upstream don't block
pushes again.

### Debug Logging

Enable detailed logging:

```bash
RUST_LOG=debug ekapkgs-update update mypackage
```

### Passthru Attributes Not Working

Verify the attribute exists:

```bash
nix-instantiate --eval -E 'with import ./default.nix {}; myapp.passthru.ekapkgs-update'
```

See individual passthru attribute pages for specific troubleshooting:
- [Skip](./passthru-attributes/skip.md#troubleshooting)
- [Semver Strategy](./passthru-attributes/semver-strategy.md#troubleshooting)
- [Include Prereleases](./passthru-attributes/include-prereleases.md#troubleshooting)
- [Version Regex](./passthru-attributes/version-regex.md#troubleshooting)
