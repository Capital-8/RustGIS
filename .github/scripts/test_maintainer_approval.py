"""Checks for maintainer-approval.py against a stand-in for GitHub's API."""

import contextlib
import importlib.util
import io
from pathlib import Path
import subprocess
import unittest
import unittest.mock

SPEC = importlib.util.spec_from_file_location("maintainer_approval", Path(__file__).with_name("maintainer-approval.py"))
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)

SHA = "a399cafb67f422a103bcc7d923d689914eb7f04b"
QUEUE_REF = f"refs/heads/gh-readonly-queue/main/pr-6530-{SHA}"
HOLD = "maintainer-approval"
DOWN = MODULE.Unreadable("HTTP 502")


def pull(*labels, state="open", sha=SHA):
    return {"state": state, "head": {"sha": sha, "ref": "fix", "repo": {"id": 7}}, "labels": [{"name": name} for name in labels]}


class Case(unittest.TestCase):
    def call(self, function, answers, **env):
        """Runs a command on `answers`, one per API call. Returns its exit code, paths, output and waits."""
        out, answers = io.StringIO(), iter(answers)
        paths, waits = [], []

        def gh_api(path, *options):
            paths.append(" ".join([path, *options]))
            answer = next(answers)
            if isinstance(answer, Exception):
                raise answer
            return answer

        with (
            unittest.mock.patch.dict(MODULE.os.environ, {"GITHUB_REPOSITORY": "o/r", **env}, clear=True),
            unittest.mock.patch.object(MODULE, "gh_api", gh_api),
            unittest.mock.patch.object(MODULE.time, "sleep", waits.append),
            contextlib.redirect_stdout(out),
        ):
            code = function()
        self.assertEqual(list(answers), [], "an answer was never asked for")
        return code, paths, out.getvalue(), waits


class Check(Case):
    def on_pull(self, *answers):
        return self.call(MODULE.check, answers, EVENT="pull_request", PR_NUMBER="12", MERGE_GROUP_REF="")

    def in_queue(self, *answers, ref=QUEUE_REF):
        return self.call(MODULE.check, answers, EVENT="merge_group", PR_NUMBER="", MERGE_GROUP_REF=ref)

    def test_the_label_holds_a_pull_request(self):
        code, paths, out, _ = self.on_pull(pull(HOLD))
        self.assertEqual((code, paths), (1, ["repos/o/r/pulls/12"]))
        self.assertIn("::error::#12 has the `maintainer-approval` label", out)

    def test_no_label_passes(self):
        code, _, out, waits = self.on_pull(pull())
        self.assertEqual((code, waits), (0, []))
        self.assertNotIn("::", out)

    def test_the_label_holds_among_others_wherever_it_is(self):
        for labels in ([HOLD, "rust", "ci:full"], ["rust", HOLD, "ci:full"], ["rust", "ci:full", HOLD], ["Maintainer-Approval"]):
            self.assertEqual(self.on_pull(pull(*labels))[0], 1, labels)

    def test_other_labels_pass(self):
        code = self.on_pull(pull("needs-maintainer-approval", "automerge", "ci:full", "maintainer-approval-given"))[0]
        self.assertEqual(code, 0)

    def test_the_merge_queue_reads_the_label_of_the_pull_request_its_ref_names(self):
        code, paths, out, _ = self.in_queue(pull("rust", HOLD))
        self.assertEqual((code, paths), (1, ["repos/o/r/pulls/6530"]))
        self.assertIn("#6530 has the", out)
        self.assertEqual(self.in_queue(pull("rust"))[0], 0)
        # A base branch with a slash, or one named like an entry, doesn't change the number.
        for base in ("release/1.0", f"pr-7-{SHA}"):
            paths = self.in_queue(pull(), ref=f"refs/heads/gh-readonly-queue/{base}/pr-31-{SHA}")[1]
            self.assertEqual(paths, ["repos/o/r/pulls/31"])

    def test_a_merge_queue_ref_without_a_number_fails(self):
        for ref in ("", "refs/heads/main", "refs/heads/gh-readonly-queue/main/pr-x-" + SHA):
            with self.assertRaises(SystemExit) as stopped:
                self.in_queue(ref=ref)
            self.assertIn("::error::", str(stopped.exception.code))

    def test_events_about_no_pull_request_pass_without_a_read(self):
        for event in ("push", "workflow_dispatch", "schedule"):
            self.assertEqual(self.call(MODULE.check, [], EVENT=event, PR_NUMBER="", MERGE_GROUP_REF="")[:2], (0, []))

    def test_a_short_outage_changes_neither_answer(self):
        outage = [DOWN] * len(MODULE.WAITS)
        self.assertEqual(self.on_pull(*outage, pull())[0], 0)
        code, _, _, waits = self.in_queue(*outage, pull(HOLD))
        self.assertEqual((code, waits), (1, MODULE.WAITS))

    def test_labels_that_cannot_be_read_hold(self):
        code, _, out, _ = self.on_pull(*[DOWN] * (len(MODULE.WAITS) + 1))
        self.assertEqual(code, 1)
        self.assertIn("::error::Couldn't read the labels of #12", out)
        # An answer without labels isn't an answer that there are none.
        for answer in (None, [], {}, {"labels": None}, {"labels": ["x"]}, {"labels": [{"name": None}]}):
            self.assertEqual(self.on_pull(*[answer] * (len(MODULE.WAITS) + 1))[0], 1, answer)


class Api(unittest.TestCase):
    def call(self, **result):
        done = subprocess.CompletedProcess([], **{"returncode": 0, "stdout": "", "stderr": "", **result})
        with unittest.mock.patch.object(MODULE.subprocess, "run", return_value=done):
            return MODULE.gh_api("x")

    def test_a_failed_call_or_an_answer_that_is_not_json_is_unreadable(self):
        self.assertEqual(self.call(stdout='{"a": 1}'), {"a": 1})
        self.assertIsNone(self.call())
        for result in ({"returncode": 1, "stdout": '{"message": "Bad gateway"}'}, {"stdout": "<html>"}):
            with self.assertRaises(MODULE.Unreadable):
                self.call(**result)
        for error in (subprocess.TimeoutExpired("gh", 60), FileNotFoundError("gh")):
            with unittest.mock.patch.object(MODULE.subprocess, "run", side_effect=error):
                with self.assertRaises(MODULE.Unreadable):
                    MODULE.gh_api("x")


def runs(*found, named=(), branch="fix", repository=7):
    source = {"pull_requests": [{"number": n} for n in named], "head_branch": branch, "head_repository": {"id": repository}}
    return {"workflow_runs": [{"run_number": n, "id": n * 100, "status": status, **source} for n, status in found]}


def jobs(status):
    others = [{"id": 1, "name": "Preflight", "status": "completed"}]
    return {"jobs": others + ([{"id": 9, "name": "Tests pass", "status": status}] if status else [])}


class Recheck(Case):
    RERUN = "repos/o/r/actions/jobs/9/rerun --method POST"

    def recheck(self, *answers):
        return self.call(MODULE.recheck, answers, PR_NUMBER="12")

    def test_the_required_job_of_the_newest_finished_run_runs_again(self):
        code, paths, _, _ = self.recheck(pull(), runs((3, "completed"), (5, "completed"), (4, "completed")), jobs("completed"), None)
        self.assertEqual((code, paths[-1]), (0, self.RERUN))
        self.assertIn(f"head_sha={SHA}", paths[1])
        self.assertIn("/runs/500/jobs", paths[2])

    def test_a_job_still_to_come_reads_the_label_itself(self):
        for answers in ([runs()], [runs((1, "in_progress")), jobs(None)], [runs((1, "in_progress")), jobs("queued")], [runs((1, "completed")), jobs(None)]):
            code, paths, _, _ = self.recheck(pull(), *answers)
            self.assertEqual(code, 0)
            self.assertNotIn(self.RERUN, paths)

    def test_a_job_that_may_have_read_the_old_label_runs_again_after_its_run_ends(self):
        busy = [runs((1, "in_progress")), jobs("in_progress")]
        ending = [runs((1, "in_progress")), jobs("completed")]
        code, paths, _, waits = self.recheck(pull(), *busy, pull(), *ending, pull(), runs((1, "completed")), jobs("completed"), None)
        self.assertEqual((code, paths[-1], len(waits)), (0, self.RERUN, 2))

    def test_a_refused_rerun_is_tried_again_and_never_passes_for_done(self):
        finished = [runs((1, "completed")), jobs("completed")]
        self.assertEqual(self.recheck(pull(), *finished, DOWN, pull(), *finished, None)[0], 0)
        code, _, out, _ = self.recheck(*[pull(), *finished, DOWN] * MODULE.POLLS)
        self.assertEqual(code, 1)
        self.assertIn("::error::Couldn't re-run", out)

    def test_a_push_while_waiting_leaves_the_old_commit_alone(self):
        busy = [runs((1, "in_progress")), jobs("in_progress")]
        code, paths, _, _ = self.recheck(pull(), *busy, pull(sha="b" * 40), runs((2, "in_progress")), jobs(None))
        self.assertEqual(code, 0)
        self.assertIn("head_sha=" + "b" * 40, paths[4])
        self.assertNotIn(self.RERUN, paths)

    def test_a_run_of_another_pull_request_with_the_same_commit_is_left_alone(self):
        own = runs((1, "completed"))
        for other in (runs((2, "completed"), named=[13]), runs((2, "completed"), branch="copy"), runs((2, "completed"), repository=8)):
            both = {"workflow_runs": other["workflow_runs"] + own["workflow_runs"]}
            _, paths, _, _ = self.recheck(pull(), both, jobs("completed"), None)
            self.assertIn("/runs/100/jobs", paths[2])
        named = runs((3, "completed"), named=[13, 12], branch="renamed")
        self.assertIn("/runs/300/jobs", self.recheck(pull(), named, jobs("completed"), None)[1][2])

    def test_a_closed_pull_request_is_left_alone(self):
        self.assertEqual(self.recheck(pull(state="closed"))[0], 0)


if __name__ == "__main__":
    unittest.main()
