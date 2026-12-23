"""#851 class: the prod image and the bench image `sys-dev-prod` (what the bench sees) must differ only by the dev
console. `kernel-sys-dev-prod` is built from the same slot bundle and the same kernel crate; a user feature that exists in
one and not the other (a Wi-Fi scan switched on by `sys-dev`, an entry the table carries only in the bench image, a core app
linked in one image alone) is a bug that the bench hides. This reads the two build.sh functions and the kernel's feature
graph (no build) and fails when they drift.

Adding to ALLOWED_DEV needs a reason in the commit: it is a feature the bench image has and a user's image does not."""
import pathlib
import re
import tomllib
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
# Features only the bench image enables (the closure of `sys-dev` minus prod's own): the console words and nothing a user
# needs. `lichen-link-host?/wifi-scan` is already in prod through `c6-link`, so it is not a difference.
ALLOWED_DEV = {"sys-dev", "dev-p4up", "dev-screen"}
# #909: the bench network image adds the credentials feature and the C6 and Wi-Fi console words instead of the update words
ALLOWED_NET = {"sys-dev", "wifi-bench", "dev-c6up", "dev-wifi", "dev-pkgapp", "dev-screen"}


def function_body(text, name):
    m = re.search(r"^  %s\(\) \{\n(.*?)^  \}\n" % re.escape(name), text, re.S | re.M)
    assert m, f"build.sh has no function {name}"
    return m.group(1)


def slinks(body):
    """The shared services and core apps an image function links, in order: its `shared <crate> ..` line (the places
    are `shared`'s own, one table for both images)."""
    return [" ".join(m.split()) for m in re.findall(r"^\s*(shared .*?)(?:\s+#.*)?$", body, re.M)]


def kernel_call(body):
    m = re.search(r"^\s*(?:KERNEL_CARGO_CFG=.*\\\n\s*)?kernel (\S+) (\S+) (\S+)", body, re.M)
    assert m, "no `kernel <profile> <features> <name>` call"
    return m.group(1), m.group(2).split(","), m.group(3)


def table_args(body):
    return re.findall(r"sysbundle\.py (table|pack) (\S+)", body)


def closure(features, table):
    """Every feature switched on by `features` (own features only: `dep:` and `crate/feature` items are not followed)."""
    seen, todo = set(), list(features)
    while todo:
        f = todo.pop()
        if f in seen:
            continue
        seen.add(f)
        todo += [i for i in table.get(f, []) if "/" not in i and not i.startswith("dep:")]
    return seen


class ProdParity(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        text = (ROOT / "build.sh").read_text()
        cls.prod = function_body(text, "prod_image")
        cls.dev = function_body(text, "sys_dev_prod")
        cls.net = function_body(text, "sys_dev_net")
        cls.table = tomllib.loads((ROOT / "kernel/Cargo.toml").read_text())["features"]

    def test_the_two_images_link_the_same_services_and_core_apps_in_the_same_places(self):
        self.assertTrue(slinks(self.prod), "the scan found no shared line in prod_image")
        self.assertEqual(slinks(self.prod), slinks(self.dev))
        self.assertEqual(slinks(self.prod), slinks(self.net))

    def test_the_two_images_pack_the_same_service_table(self):
        self.assertEqual(table_args(self.prod), [("table", "apps/sys-prod.json"), ("pack", "apps/sys-prod.json")])
        self.assertEqual(table_args(self.prod), table_args(self.dev))
        self.assertEqual(table_args(self.prod), table_args(self.net))

    def test_the_bench_kernel_adds_only_the_dev_console_to_prods_features(self):
        _, prod, _ = kernel_call(self.prod)
        _, dev, _ = kernel_call(self.dev)
        have, want = closure(prod, self.table), closure(dev, self.table)
        self.assertEqual(have - want, set(), "prod has features the bench image lacks")
        self.assertEqual(want - have, ALLOWED_DEV)
        _, net, _ = kernel_call(self.net)
        have, want = closure(prod, self.table), closure(net, self.table)
        self.assertEqual(have - want, set(), "prod has features the network image lacks")
        self.assertEqual(want - have, ALLOWED_NET)

    def test_prod_has_no_dev_console_feature(self):
        _, prod, _ = kernel_call(self.prod)
        self.assertFalse(closure(prod, self.table) & (ALLOWED_DEV | ALLOWED_NET))

    def test_the_scan_sees_what_it_is_about(self):
        self.assertEqual(kernel_call(self.prod)[0], "prod")
        self.assertEqual(kernel_call(self.dev)[0], "sys-dev-prod")
        self.assertEqual(kernel_call(self.net)[0], "sys-dev-net")
        self.assertIn("lichen-home-app", " ".join(slinks(self.prod)))


if __name__ == "__main__":
    unittest.main()
