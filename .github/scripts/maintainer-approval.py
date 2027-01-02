"""Fails a pull request while it has the `maintainer-approval` label, so that it can't merge.

`check` is a step of CI's `Tests pass` job, the only check the ruleset requires, and of `Preflight`
in the merge queue, where it stops a labelled entry before its tests run. It reads the labels as
they are now: a merge queue event carries none, and a re-run job sees its first run's event. The
read in the queue's `Tests pass` is the one that counts, since a pull request could join the queue
on a check that passed before the label was added.

`recheck` re-runs that one job for the pull request's head commit after the label is added or
removed (maintainer-approval.yml), so the result follows the label without a push or a new CI run.

Labels that can't be read count as a hold: each read is tried for about two minutes, which a short
outage of GitHub's API doesn't outlast, and then the check fails, because passing would let a
labelled pull request through whenever the API is down. Running the job again settles it.

Only this label holds a pull request. `needs-maintainer-approval` marks a proposal that waits for
an answer and holds nothing (docs/maintaining.md, Labels and approvals).

Limits: anyone with triage access can remove the label, a pull request's own commits can change
this script or its workflow, and a label added after the queue's last read doesn't stop the merge.

Both need GH_TOKEN, GITHUB_REPOSITORY and PR_NUMBER. `check` also takes EVENT and, in the merge
queue, MERGE_GROUP_REF instead of PR_NUMBER; its token only reads. `recheck` needs `actions: write`.
"""

import json
import os
import re
import subprocess
import sys
import time

LABEL = "maintainer-approval"
REQUIRED_JOB = "Tests pass"
QUEUE_REF = re.compile(r"/pr-(\d+)-[0-9a-f]{40}$")
# Seconds to wait before each new attempt at a read.
WAITS = [5, 15, 30, 60]
# How often, and how many times, `recheck` looks at a run that is just finishing.
POLL = 10
POLLS = 60


class Unreadable(Exception):
    """GitHub's API gave no usable answer."""


def gh_api(path, *options):
    """Calls GitHub's REST API once through the gh CLI and returns the JSON, or None if it sent none."""
    try:
        result = subprocess.run(["gh", "api", path, *options], capture_output=True, text=True, timeout=60)
    except OSError as error:
        raise Unreadable(f"{path}: couldn't run gh: {error}") from None
    except subprocess.TimeoutExpired:
        raise Unreadable(f"{path}: no answer in a minute") from None
    if result.returncode:
        raise Unreadable(f"{path}: {result.stderr.strip()}")
    try:
        return json.loads(result.stdout) if result.stdout.strip() else None
    except ValueError:
        raise Unreadable(f"{path}: the answer isn't JSON") from None


def read(path, parse):
    """Reads `path` and returns `parse` of the answer, trying again when either fails."""
    for wait in [*WAITS, None]:
        try:
            try:
                return parse(gh_api(path))
            except (AttributeError, KeyError, TypeError) as error:
                raise Unreadable(f"{path}: unexpected answer ({error!r})") from None
        except Unreadable as error:
            if wait is None:
                raise
            print(f"{escape(str(error))}; trying again in {wait} s", flush=True)
            time.sleep(wait)


def escape(text):
    """Text for a workflow command line: a newline must not start a command of its own."""
    return text.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")


def pr_number(event, number, queue_ref):
    """The pull request an event is about, or None for an event that isn't about one."""
    if event == "pull_request":
        return int(number)
    if event == "merge_group":
        match = QUEUE_REF.search(queue_ref)
        if match is None:
            raise SystemExit(f"::error::The merge queue ref names no pull request: {escape(queue_ref)}")
        return int(match.group(1))
    return None


def is_held(labels):
    """Whether the label is among a pull request's labels. GitHub's label names ignore case."""
    return any([label["name"].casefold() == LABEL for label in labels])


def check():
    """Exits 1 if the event's pull request has the label, or if its labels can't be read."""
    event = os.environ["EVENT"]
    number = pr_number(event, os.environ.get("PR_NUMBER", ""), os.environ.get("MERGE_GROUP_REF", ""))
    if number is None:
        print(f"A {event} run is for no pull request: there is no label to check.")
        return 0
    try:
        # From the pull request itself, which GitHub sends whole: no page of labels can be missed.
        held = read(f"repos/{os.environ['GITHUB_REPOSITORY']}/pulls/{number}", lambda pr: is_held(pr["labels"]))
    except Unreadable as error:
        print(
            f"::error::Couldn't read the labels of #{number}, so it is held in case it has `{LABEL}`. "
            f"Re-run this job, or queue the pull request again, when GitHub's API answers. {escape(str(error))}"
        )
        return 1
    if held:
        print(
            f"::error::#{number} has the `{LABEL}` label, so it can't merge until a maintainer approves the "
            "change and removes the label (docs/maintaining.md, Labels and approvals). The check then runs "
            "again by itself; a pull request the merge queue dropped has to be queued again."
        )
        return 1
    print(f"#{number} doesn't have the `{LABEL}` label.")
    return 0


def head_of(pull):
    """The state, head commit, head branch and head repository of a pull request."""
    return pull["state"], pull["head"]["sha"], pull["head"]["ref"], (pull["head"]["repo"] or {}).get("id")


def runs_of(answer, number, branch, repository):
    """The (number, id, status) of each run that is the pull request's.

    Another pull request can have the same head commit. GitHub names a run's pull requests only when
    they aren't from a fork, so a fork's are told apart by head repository and branch.
    """
    found = []
    for run in answer["workflow_runs"]:
        named = [pull["number"] for pull in run["pull_requests"] or []]
        source = (run["head_branch"], (run["head_repository"] or {}).get("id"))
        if number in named or (not named and source == (branch, repository)):
            found.append((run["run_number"], run["id"], run["status"]))
    return found


def recheck():
    """Re-runs the required job of the newest CI run on the pull request's head commit."""
    repo = f"repos/{os.environ['GITHUB_REPOSITORY']}"
    number = int(os.environ["PR_NUMBER"])
    for _ in range(POLLS):
        # Read each time: re-running the run of a commit that a push has replaced would cancel the
        # new commit's run, which is in the same concurrency group.
        state, sha, branch, repository = read(f"{repo}/pulls/{number}", head_of)
        if state != "open":
            print(f"#{number} is {state}: nothing to re-run.")
            return 0
        runs = read(
            f"{repo}/actions/workflows/ci.yml/runs?event=pull_request&head_sha={sha}&per_page=100",
            lambda answer: runs_of(answer, number, branch, repository),
        )
        if not runs:
            print(f"CI hasn't run on {sha}: it reads the label when it does.")
            return 0
        _, run, run_status = max(runs)
        jobs = read(
            f"{repo}/actions/runs/{run}/jobs?filter=latest&per_page=100",
            lambda answer: [(j["id"], j["status"]) for j in answer["jobs"] if j["name"] == REQUIRED_JOB],
        )
        if not jobs or jobs[0][1] not in ("in_progress", "completed"):
            print(f"`{REQUIRED_JOB}` of run {run} hasn't started: it reads the label when it does.")
            return 0
        # GitHub re-runs a job only once its whole run has ended. This one may have read the label
        # before it changed, so wait for the end.
        if run_status == "completed":
            try:
                gh_api(f"{repo}/actions/jobs/{jobs[0][0]}/rerun", "--method", "POST")
                print(f"Re-running `{REQUIRED_JOB}` of run {run}.")
                return 0
            except Unreadable as error:
                print(f"{escape(str(error))}; trying again", flush=True)
        time.sleep(POLL)
    print(
        f"::error::Couldn't re-run `{REQUIRED_JOB}` of run {run}, so its result may not match the label. Re-run "
        "that job by hand, or push again if GitHub no longer allows it. The merge queue reads the label anyway."
    )
    return 1


if __name__ == "__main__":
    sys.exit({"check": check, "recheck": recheck}[sys.argv[1]]())
