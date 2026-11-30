import unittest

import bench_ui_cost


def fixture() -> dict:
    return {
        "cases": 100,
        "engine_order": {"top1": 70, "top5": 90, "found": 95},
        "ui_order": {"first_page_hits": 80},
        "grid": {"first_screen_hits": 92},
        "typing": {"successful_cases": 99, "selection_keys": 100, "page_keys": 50},
    }


class UiCostTests(unittest.TestCase):
    def test_equal_metrics_pass(self):
        actual = fixture()
        payload = {
            "schema": bench_ui_cost.BASELINE_SCHEMA,
            "metrics": bench_ui_cost.metrics(actual),
        }
        self.assertEqual([], bench_ui_cost.compare(actual, payload))

    def test_kyss_and_top5_regressions_fail(self):
        base = fixture()
        payload = {
            "schema": bench_ui_cost.BASELINE_SCHEMA,
            "metrics": bench_ui_cost.metrics(base),
        }
        actual = fixture()
        actual["typing"]["page_keys"] = 80
        actual["engine_order"]["top5"] = 60
        errors = bench_ui_cost.compare(actual, payload)
        self.assertTrue(any("KySS" in error for error in errors), errors)
        self.assertTrue(any("top5" in error for error in errors), errors)


if __name__ == "__main__":
    unittest.main()
