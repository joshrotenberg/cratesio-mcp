"""Guards the runner labels the release workflow builds on.

Run with: python3 -m unittest discover -s scripts -p 'test_*.py' -v

The v0.5.0 release produced no GitHub release, no binaries and no Homebrew
update because one matrix leg asked for `macos-14`, which GitHub had retired
four weeks earlier (#192). The job never got a runner, so it had no log and no
error: it queued for 18 minutes and was cancelled, which skipped `host`.

Nothing in the repository stated which runners a release needs, because dist
chose them. These tests make that choice explicit and checkable: dist-workspace
names a label for every target, and no label is one that is known to be gone.
"""

import datetime
import tomllib
import unittest
from pathlib import Path

CONFIG = Path(__file__).resolve().parent.parent / "dist-workspace.toml"

# GitHub runner labels that have been retired, with the date each one went away.
# A label here is not a prediction; it is something that has already happened
# and that a release must not ask for. Add to it when GitHub announces another.
RETIRED_LABELS = {
    "macos-11": "2024-06-28",
    "macos-12": "2024-12-03",
    "macos-13": "2025-12-04",
    "macos-14": "2026-11-02",
    "macos-14-large": "2026-11-02",
    "macos-14-xlarge": "2026-11-02",
    "ubuntu-18.04": "2023-04-03",
    "ubuntu-20.04": "2025-04-15",
    "windows-2019": "2025-06-30",
}


def load_dist_config():
    with CONFIG.open("rb") as handle:
        return tomllib.load(handle)["dist"]


class DistRunnerLabels(unittest.TestCase):
    def setUp(self):
        self.dist = load_dist_config()
        self.targets = set(self.dist["targets"])
        self.runners = self.dist["github-custom-runners"]

    def test_every_target_names_a_runner(self):
        """A target without a label builds on whatever dist defaults to.

        That default is what broke v0.5.0: it was `macos-14` long after the
        label stopped existing, and no file in the repository said so.
        """
        missing = sorted(self.targets - set(self.runners))
        self.assertEqual(
            missing,
            [],
            f"targets with no runner label in [dist.github-custom-runners]: {missing}",
        )

    def test_no_runner_label_is_orphaned(self):
        """A label for a target that is no longer built is stale config."""
        orphaned = sorted(set(self.runners) - self.targets)
        self.assertEqual(
            orphaned,
            [],
            f"runner labels for targets that are not built: {orphaned}",
        )

    def test_no_runner_label_has_been_retired(self):
        """The check that would have caught #192 before the tag was pushed."""
        retired = {
            target: (label, RETIRED_LABELS[label])
            for target, label in self.runners.items()
            if label in RETIRED_LABELS
        }
        self.assertEqual(
            retired,
            {},
            "release builds on runner labels GitHub has retired "
            f"(target: (label, retired on)): {retired}",
        )

    def test_retired_dates_are_in_the_past(self):
        """Keeps RETIRED_LABELS a record of what happened, not a schedule.

        A label GitHub has announced but not yet removed still works, and
        failing a release for it would be this file inventing an outage.
        """
        today = datetime.date.today()
        future = {
            label: date
            for label, date in RETIRED_LABELS.items()
            if datetime.date.fromisoformat(date) > today
        }
        self.assertEqual(
            future,
            {},
            f"labels listed as retired on a future date: {future}",
        )


class DistRunnerConfigShape(unittest.TestCase):
    """Fails loudly if the keys these tests read are renamed or dropped."""

    def setUp(self):
        self.dist = load_dist_config()

    def test_the_keys_this_file_depends_on_exist(self):
        for key in ("targets", "github-custom-runners", "cargo-dist-version"):
            with self.subTest(key=key):
                self.assertIn(key, self.dist)

    def test_targets_is_not_empty(self):
        self.assertNotEqual(self.dist["targets"], [])


if __name__ == "__main__":
    unittest.main()
