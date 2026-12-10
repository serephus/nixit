# nixit

Declare GitHub repository settings in Nix; `nixit` reconciles GitHub to match.

- **`nixit.lib`** — a small Nix library that validates each repository's
  settings (`nixit.lib.githubRepository`).
- **`nixit`** — a Rust CLI that creates missing repositories and applies every
  declared setting through the GitHub REST API. It can also `--export` the live
  settings of existing repositories back into Nix configuration.

Nix stays the source of truth; all network I/O happens in a testable Rust
program. There is no state file and no daemon: every run reads the live state
and the configuration, reports the difference, and (unless `--dry-run`) makes it
so.

## Quick start

Declare repositories in your flake (see
[Using it from another flake](#using-it-from-another-flake)):

```nix
githubRepositories.myrepo = nixit.lib.githubRepository {
  owner = "serephus";
  description = "My repository";
  features.wiki.enable = false;
  pull.merge.enable = false;
  pull.squash.enable = true;
  pull.rebase.enable = false;
  rulesets.main = {
    enforcement = "active";
    rules = [ { type = "deletion"; } ];
  };
};
```

Then, with `$GITHUB_TOKEN` exported:

```console
$ nix run github:serephus/nixit -- --declared-only --dry-run --flake .#myrepo  # preview
$ nix run github:serephus/nixit -- --declared-only --flake .#myrepo            # apply
```

This example is intentionally partial, so it uses `--declared-only`. Once the
configuration describes the whole repository, drop the flag to let `nixit` reset
everything else to defaults.

## Using it from another flake

```nix
{
  inputs.nixit.url = "github:serephus/nixit";

  outputs = { nixit, ... }: {
    githubRepositories.myrepo = nixit.lib.githubRepository {
      owner = "serephus";
      features.wiki.enable = false;
      pull.squash.enable = true;
    };
  };
}
```

`nixit.lib.githubRepository` validates a repository's settings; assign it to
`githubRepositories.<name>`. It fails evaluation on unknown options or invalid
enum values.

The flake example above is partial; use `--declared-only` for it or extend it to
describe the whole repository.

A complete, runnable downstream flake lives in
[`examples/flake.nix`](examples/flake.nix); [`examples/repos.nix`](examples/repos.nix)
shows every option.

## CLI

```text
nixit [--token <TOKEN>] --flake <REF> [-n|--dry-run] [--declared-only] [-v|--verbose] [-q]
nixit [--token <TOKEN>] --export (--repo <OWNER/NAME>... | --flake <REF>)
```

`nixit` creates missing repositories (empty) and reconciles every setting.
Settings that need a branch are skipped while the repository is empty.
`--dry-run` (`-n`) prints the planned changes without touching GitHub.

By default `nixit` treats the configuration as the complete desired state:
absent options reset to GitHub's defaults and undeclared live state is removed.
`--declared-only` opts into partial reconciliation instead, enforcing only the
settings you declare. See [Reconciliation modes](#reconciliation-modes).

In declared-only mode, `--verbose` (`-v`) also reports live state that the
configuration does not manage (prefixed with `!`); it is left unchanged.
Without `--verbose` that state is not shown.

The flake is given with `--flake <REF>`, e.g. `.#myrepo` (one repository) or `.#`
(every repository in `githubRepositories`). `--export` switches to read-only
mode; see [Exporting existing repositories](#exporting-existing-repositories).

### Authentication

The token is resolved from `--token`, then `$GITHUB_TOKEN`. Prefer the
environment variable: `--token` is visible in the process list and shell
history.

#### Required token permissions

`nixit` needs **admin** access to every repository it manages, so the token
owner must be an administrator of the repository. Rulesets on private
repositories additionally require a paid plan (GitHub Pro/Team/Enterprise); they
are available on public repositories for free.

**Fine-grained personal access token.** Set repository access to **All
repositories** (required to create repositories; a token limited to selected
repositories can still reconcile existing ones) and grant these repository
permissions:

| Permission | Level | Used for |
| --- | --- | --- |
| **Administration** | Read and write | repository settings, topics, Actions permissions, rulesets, and creating repositories |
| **Contents** | Read | checking whether the protected branch exists |
| **Metadata** | Read | reading repositories (included automatically) |

**Classic personal access token.** Grant the **`repo`** scope. It is the only
classic scope that covers repository administration (settings, topics, Actions,
and rulesets) for both public and private repositories.

`nixit` never deletes repositories, pushes commits, or edits workflow files, so
`delete_repo`, `workflow`, and code-write scopes are not needed.

## Exporting existing repositories

The inverse of syncing is **`--export`**: instead of applying declared settings,
it reads every setting `nixit` manages from GitHub and prints a Nix attribute
set shaped like [`examples/repos.nix`](examples/repos.nix). It never writes to
GitHub, and the reconciliation mode has no effect on it.

Point it at one or more repositories directly with a repeatable `--repo`:

```console
$ nixit --export --repo serephus/nixit
$ nixit --export --repo serephus/nixit --repo serephus/hubot > repos.nix
```

Or let a flake choose the repositories: `--flake <REF> --export` uses each
`githubRepositories` entry's key (and `name`/`owner` when set) as the identity
and exports its live state. The declared settings themselves are ignored, which
makes this handy for bootstrapping a config or spotting drift. `--repo` and
`--flake` are mutually exclusive.

```console
$ nixit --export --flake .#myrepo > myrepo.nix
```

The output is a complete snapshot, so it can be applied unchanged after being
pasted into a flake. Values GitHub does not return fall back to the same
defaults the reconciler assumes.

## Reconciliation modes

By default the configuration is the source of truth for the whole repository:
anything not declared is reset to GitHub's defaults or removed. Preview it
first:

```console
$ nixit --dry-run --flake .#myrepo
$ nixit --flake .#myrepo
```

> **Note:** `visibility` must be declared in this mode. `nixit` refuses to
> infer it, because defaulting to public could expose a private repository.
> Pass `--declared-only` if you want to leave it untouched.

In this mode:

- `visibility` must be declared (`public` or `private`); it is never inferred.
- `description` and `homepage` reset to empty, and `topics` reset to none.
- `features` default to wiki/issues/projects on and discussions off; the
  remaining repository flags (`is_template`, `is_archived`, `allow_forking`)
  reset to their defaults.
- Pull requests are enabled, all three merge methods are enabled, auto-merge,
  branch deletion, branch updates, and signoff requirements are off, and commit
  text uses GitHub's defaults (`MERGE_MESSAGE` / `PR_TITLE` for merge commits,
  `COMMIT_OR_PR_TITLE` / `COMMIT_MESSAGES` for squash merges).
- Actions are enabled with policy `all`, token permissions `read`, and PR
  approval off. When the policy is `selected`, the allow-list defaults to
  GitHub-owned actions only with no custom patterns.
- Every live repository ruleset that is not declared is **deleted**. Within a
  declared ruleset, `target` defaults to `branch`, `enforcement` to `active`,
  conditions to `~DEFAULT_BRANCH` for branch rulesets (or `~ALL` for tag
  rulesets) with an empty exclude list, and `rules` and `bypass_actors` to
  empty lists. Push rulesets do not get invented conditions.

`nixit` still never deletes the repository itself; `name` and `owner` remain
identity, not settings. Nothing is considered unmanaged in the default mode, so
the `--verbose` notices do not apply.

### Declared-only mode

`--declared-only` opts into partial reconciliation instead: only settings
present in the configuration are enforced, and absent options together with
undeclared live state are left alone. This is useful for adopting `nixit`
incrementally or when several people manage the repository.

```console
$ nixit --declared-only --dry-run --flake .#myrepo
$ nixit --declared-only --flake .#myrepo
```

In this mode `--verbose` reports the live settings that are left alone.

## Configuration

Every option is optional. By default, an absent option resets to GitHub's
default and undeclared live state is removed. With
[declared-only mode](#declared-only-mode), an absent option instead means
"leave it alone"; `nixit` only enforces what you declare.

| Group | Options |
| --- | --- |
| Repository | `name`, `owner`, `description`, `homepage`, `topics`, `visibility` (`public` \| `private`) |
| Features | `features.{wiki,issues,projects,discussions}.enable` |
| State | `is_template`, `is_archived`, `allow_forking` |
| Pull requests | `pull.enable`, `pull.creation_policy` (`all` \| `collaborators_only`), `pull.{merge,squash}.{enable,commit_title,commit_message}`, `pull.rebase.enable`, `pull.auto_merge`, `pull.delete_branch_on_merge`, `pull.update_branch`, `pull.web_commit_signoff_required` |
| Actions | `actions.enable`, `actions.policy` (`all` \| `local_only` \| `selected`), `actions.selected`, `actions.default_token_permissions` (`read` \| `write`), `actions.allow_pr_approval` |
| Rulesets | `rulesets.<key>.{name,target,enforcement,conditions,bypass_actors,rules}` (see below) |

Constraints: when pull requests are enabled, at least one of
`pull.{merge,squash,rebase}.enable` must be true, and `pull.auto_merge = true`
requires `pull.merge.enable` or `pull.squash.enable`. `pull.auto_merge = true`
also requires `pull.enable` not to be false. `actions.policy = "selected"`
requires `actions.selected`.

Commit text is declared per merge method. `pull.merge.commit_title` is one of
`pr_title` or `merge_message`, and `pull.merge.commit_message` is one of
`pr_body`, `pr_title`, or `blank`. `pull.squash.commit_title` is one of
`pr_title` or `commit_or_pr_title`, and `pull.squash.commit_message` is one of
`pr_body`, `commit_messages`, or `blank`. `pull.rebase` has no commit text
options. `allow_forking` only applies to public repositories.

`name` sets the GitHub repository name and defaults to the
`githubRepositories.<name>` attribute key.

### Rulesets

```nix
rulesets.main = {
  enforcement = "active"; # active | disabled | evaluate
  target = "branch"; # branch | tag | push

  conditions.ref_name = {
    include = [ "~DEFAULT_BRANCH" ];
    exclude = [ ];
  };

  bypass_actors = [
    {
      actor_id = 5; # omit for organization_admin and deploy_key
      actor_type = "repository_role"; # integration | organization_admin | repository_role | team | deploy_key | user
      bypass_mode = "always"; # always | pull_request | exempt
    }
  ];

  rules = [
    { type = "deletion"; }
    { type = "non_fast_forward"; }
    { type = "required_linear_history"; }
    { type = "required_signatures"; }
    {
      type = "pull_request";
      parameters = {
        required_approving_review_count = 1;
        dismiss_stale_reviews_on_push = true;
        require_code_owner_review = false;
        require_last_push_approval = false;
        required_review_thread_resolution = true;
      };
    }
    {
      type = "required_status_checks";
      parameters = {
        strict_required_status_checks_policy = true;
        required_status_checks = [ { context = "build"; } ];
      };
    }
  ];
};
```

Rulesets are matched to GitHub by `name`, which defaults to the configuration
attribute key. When a ruleset is declared, `rules` and `bypass_actors` replace
the live lists while `name`, `target`, `enforcement`, and `conditions` are
merged over the live ruleset; undeclared fields and rulesets are left alone.
With `--verbose`, undeclared live rulesets and undeclared rules, bypass actors,
and `ref_name` lists are reported as informational notices (prefixed with `!`)
but are never changed.
Rule `parameters` are passed through to the GitHub API unchanged.

`rules[].type` must be one of GitHub's rule types (`creation`, `update`,
`deletion`, `required_linear_history`, `merge_queue`, `required_deployments`,
`required_signatures`, `pull_request`, `required_status_checks`,
`non_fast_forward`, `commit_message_pattern`, `commit_author_email_pattern`,
`committer_email_pattern`, `branch_name_pattern`, `tag_name_pattern`,
`workflows`, `code_scanning`, `code_quality`, `code_coverage`,
`copilot_code_review`, `license_compliance_scanning`, `file_path_restriction`,
`max_file_path_length`, `file_extension_restriction`, `max_file_size`).
`conditions.ref_name.include` also accepts `~DEFAULT_BRANCH` and `~ALL`.

## Empty repositories

Repositories are always created **empty** (no initial commit); push the first
commit yourself. Rulesets and other settings are applied on the next run.

## Development

```console
$ nix develop          # rust toolchain + rust-analyzer
$ cargo test           # unit + wiremock HTTP tests
$ cargo clippy --all-targets -- -D warnings
$ cargo fmt --check
$ nix flake check
$ nix build
```

The HTTP layer is tested against [`wiremock`](https://docs.rs/wiremock) and the
reconciliation logic is covered by unit tests, so the suite runs without a
GitHub token.

## License

GLWTPL
