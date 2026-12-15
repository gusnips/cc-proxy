# Publish a cc-proxy release

Use a worktree based on `origin/main`. Don't push commits to `main` directly. Publishing the GitHub release makes the new binary available to `cc-proxy update`; updating the Homebrew tap makes it available to `brew upgrade`. Get approval to release before tagging or merging the tap PR.

## 1. Merge the change

- Check the latest GitHub release, remote tags and open PRs. Agree on the next patch version with any other session preparing a release.
- Update the package version in `Cargo.toml` and `Cargo.lock`. Add user-facing notes at the top of `CHANGELOG.md`.
- Run the checks that cover the change. CI runs `just check-ci` and the Nix check. Run only targeted tests locally; don't run the whole suite.
- Rebase on `origin/main`, push the branch, mark the PR ready and wait for `gh pr checks <number> --watch`. This repo does not auto-merge. After checks pass, squash-merge the PR. Never bypass a failed check.
- If the PR changed the docs, GitHub Pages builds and deploys after the merge. Check `gh run list --workflow docs.yml --branch main`. There is no staging server or database migration.

## 2. Publish the binary

Fetch `origin/main` and get the squash commit from the merged PR. Check that the commit contains the version and changelog you expect and that no other session has pushed the tag. Create the tag on that exact commit, not the worktree tip. For example:

```sh
git tag v0.4.23 <merge-commit>
git push origin refs/tags/v0.4.23
```

Watch the `release.yml` run for the tag with `gh run watch <run-id> --exit-status`. It checks the crate, builds six binaries, checks their versions and publishes the archives and checksums. Wait for success, then use `gh release edit <tag> --notes-file <file>` to copy the matching changelog entry into the GitHub release. If the run fails, stop before touching the tap or updating any install. Don't move an existing tag.

## 3. Update Homebrew

Download the `.sha256` files from that release for `darwin-arm64`, `darwin-amd64`, `linux-arm64` and `linux-amd64`. In `gusnips/homebrew-cc-proxy`, update `Formula/cc-proxy.rb`: the version, all four archive URLs and the checksum next to each URL. Check the Ruby syntax and open a tap PR. Squash-merge it after any checks pass. Don't fetch the tap through Homebrew until that merge is done.

## 4. Verify the local install

```sh
brew update && brew upgrade gusnips/cc-proxy/cc-proxy
cc-proxy update
cc-proxy --version
"$(brew --prefix cc-proxy)/bin/cc-proxy" --version
```

If a standalone binary already owns the executable in `PATH`, Homebrew may install the new keg but fail to link it. Check both binaries. Don't overwrite the standalone link. If the proxy was running before the update, check its `/healthz` for the new version. If the daemon still serves the old version, run `cc-proxy restart`, which keeps routing as it was. Don't run `start` to verify an update: it can turn saved routing back on.

With routing already on, send one harmless request through the proxy and check its completion status and provider in `~/.local/state/cc-proxy/proxy.log`. Don't log prompts, tokens or credentials in the release notes. Then remove only the merged worktrees and branches you created.
