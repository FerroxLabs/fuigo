# Fuigo review action

Reviews a pull request with Fuigo and posts the findings as one GitHub review: inline comments on the changed lines,
with suggested fixes where they fit, and everything else in the review text. It never approves and never requests
changes. A pull request can try to talk the model out of a finding, so treat the review as help, not as a gate.

Runs on Linux and macOS runners on GitHub.com. Windows runners are refused.

A pull request with more than 10 MB of diff or 1 GB of files is refused before the model starts: the job fails with the
reason and posts nothing.

## Pull requests from your own repository

```yaml
name: Fuigo review
on:
  pull_request:
    types: [opened, ready_for_review, labeled]
permissions: {}
concurrency:
  # One review per pull request, the newest wins. Adding another label must not cancel a running one.
  group: fuigo-review-${{ github.event.action == 'labeled' && github.event.label.name != 'fuigo-review' && github.run_id || github.event.pull_request.number }}
  cancel-in-progress: true
jobs:
  review:
    if: github.event.action != 'labeled' || github.event.label.name == 'fuigo-review'
    runs-on: ubuntu-latest
    timeout-minutes: 30
    permissions:
      contents: read
    steps:
      - uses: FerroxLabs/fuigo/github-action/review@v1.0.52
        with:
          mode: review
        env:
          FUIGO_API_KEY: ${{ secrets.FUIGO_API_KEY }}
  post:
    needs: review
    runs-on: ubuntu-latest
    timeout-minutes: 10
    permissions:
      pull-requests: write
    steps:
      - uses: FerroxLabs/fuigo/github-action/review@v1.0.52
        with:
          mode: post
```

- Add the `fuigo-review` label to review a pull request again. The action removes the label when it has posted.
- Pull requests from forks are skipped with a notice, because GitHub gives those runs no secrets.
- Any key name from [Authentication](../../crates/codegen/fuigo-pager/docs/user-guide/02-authentication.md) works in
  place of `FUIGO_API_KEY`. Put the key in `env:` of the `review` job's step only, never in the `post` job or at the top
  of the workflow.
- Do not add an `actions/checkout` step. The action fetches what it needs and leaves no credential on disk.

## Pull requests from forks (opt-in)

This puts a stranger's code next to your model key, so a person decides each time: the review starts only when someone
with triage rights adds the label. Keep both jobs exactly as they are here.

```yaml
name: Fuigo review (forks)
on:
  pull_request_target:
    types: [labeled]
permissions: {}
concurrency:
  # One review per pull request, the newest wins. Adding another label must not cancel a running one.
  group: fuigo-review-${{ github.event.action == 'labeled' && github.event.label.name != 'fuigo-review' && github.run_id || github.event.pull_request.number }}
  cancel-in-progress: true
jobs:
  review:
    if: github.event.label.name == 'fuigo-review'
    runs-on: ubuntu-latest
    timeout-minutes: 30
    permissions:
      contents: read
    steps:
      - uses: FerroxLabs/fuigo/github-action/review@v1.0.52
        with:
          mode: review
        env:
          FUIGO_API_KEY: ${{ secrets.FUIGO_API_KEY }}
  post:
    needs: review
    runs-on: ubuntu-latest
    timeout-minutes: 10
    permissions:
      pull-requests: write
    steps:
      - uses: FerroxLabs/fuigo/github-action/review@v1.0.52
        with:
          mode: post
```

- Use one recipe or the other for a repository; with both, a label on your own pull request starts two reviews.
- Commits pushed after the label are not reviewed until someone adds it again.
- Add no other steps to the `review` job, above all none that check out, build or test the pull request.
- On a self-hosted runner, use ephemeral runners. The model cannot read the home folder, the workspace or the runner's
  own folders, but it can read other files on that machine.
- A self-hosted runner must keep its work folder inside the runner's folder (the default, `_work`). The action stops if
  it finds no `.runner` file there, because it could not keep the runner's credentials from the model.

## Inputs

| Input | Default | Meaning |
|---|---|---|
| `mode` | (required) | `review` or `post` |
| `model` | Fuigo's default | Model id |
| `effort` | `high` | `low`, `medium`, `high`, `xhigh`, `max`, or `quick`, `standard`, `deep` |
| `max-findings` | `10` | A number, or `all` (at most 50 are posted) |
| `fail-on` | `never` | `important` fails the `post` job when there is an Important finding. Set it on the `post` job |
| `fuigo-version` | the action's tag | Required when you pin the action by commit sha |
| `github-token` | the job's token | Used to fetch (`review`) or to post (`post`) |
| `timeout-secs` | `900` | Time limit for the model run |
| `max-turns` | `40` | Turn limit for the model run |
| `label` | `fuigo-review` | The label that starts a review. Set it on both jobs, and in the `if:` |

## Review rules

Put a `REVIEW.md` in the repository root or in any folder to say what to flag, what to skip and how to grade. The action
reads it from the base branch, so a pull request cannot change the rules it is reviewed by.

## What keeps your secrets safe

- The job that runs the model has a read-only token, and the token is gone before the model starts: it is not in the
  model's environment and not on disk. The job that can write has no model key and runs no model.
- If an earlier `actions/checkout` left credentials in the workspace's git config, the action removes them, so later
  steps in that job can no longer use them. It never changes the runner user's own git config: if the job's token is in
  there, the action stops and says so.
- Nothing from the pull request runs. The model gets three read-only tools, no shell and no network tools, and the
  pull request's own skills, hooks, MCP servers and instructions do not load.
- The values of your keys are replaced with `[redacted]` before the findings leave the job.
