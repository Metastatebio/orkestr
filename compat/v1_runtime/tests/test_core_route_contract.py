"""Keep the adapter's Core route allowlist equal to the shared route contract.

Core's `adapter_routes_tests.rs` checks that Core routes every entry of the
same contract, so a route the adapter calls cannot go missing in Core.
"""
import ast
import json
from pathlib import Path
from threading import Lock
from types import SimpleNamespace
import unittest
from unittest.mock import Mock

from v2.compat.v1_runtime import goals_tasks_client, rust_client
from v2.compat.v1_runtime.rust_client import ClientError, RustClient

CONTRACT = json.loads((Path(__file__).resolve().parents[3] / "tests/contracts/whatsapp/v1/adapter-core-routes.json")
                      .read_text(encoding="utf-8"))
SAMPLE = "00000000-0000-4000-8000-000000000009"


def contract_routes(name):
    return {(route["method"], route["path"]) for route in CONTRACT[name]}


def example_path(path):
    return path.replace("{uuid}", SAMPLE).replace("{key}", "sample-key")


def allowlisted_routes():
    """The fixed routes `RustClient._path` accepts, read from its source."""
    tree = ast.parse(Path(rust_client.__file__).read_text(encoding="utf-8"))
    method = next(node for node in ast.walk(tree) if isinstance(node, ast.FunctionDef) and node.name == "_path")
    routes = set()

    def is_path(node):
        return isinstance(node, ast.Attribute) and node.attr == "path" and \
            isinstance(node.value, ast.Name) and node.value.id == "path"

    for node in ast.walk(method):
        if isinstance(node, ast.Assign) and any(isinstance(t, ast.Name) and t.id == "read" for t in node.targets):
            routes |= {("GET", key) for key in ast.literal_eval(node.value).keys()}
        elif isinstance(node, ast.Compare) and is_path(node.left) and len(node.ops) == 1:
            comparator = node.comparators[0]
            if isinstance(node.ops[0], ast.In) and isinstance(comparator, ast.Tuple):
                routes |= {("POST", value) for value in ast.literal_eval(comparator)}
            elif isinstance(node.ops[0], ast.Eq) and isinstance(comparator, ast.Constant):
                routes.add(("POST", comparator.value))
    return routes


class CoreRouteContractTests(unittest.TestCase):
    def test_fixed_routes_equal_the_allowlist(self):
        found = allowlisted_routes()
        self.assertGreater(len(found), 25)
        self.assertEqual(found, contract_routes("routes"))

    def test_the_allowlist_accepts_every_contract_route(self):
        client = SimpleNamespace(prefix=CONTRACT["prefix"].replace("{id}", SAMPLE))
        for method, path in contract_routes("routes") | contract_routes("dynamic_routes"):
            suffix = example_path(path)
            with self.subTest(method=method, path=path):
                self.assertEqual(RustClient._path(client, method, suffix), client.prefix + suffix)

    def test_the_allowlist_refuses_wrong_methods_from_the_shared_contract(self):
        client = SimpleNamespace(prefix=CONTRACT["prefix"].replace("{id}", SAMPLE))
        routes = contract_routes("wrong_method_routes")
        self.assertTrue(routes)
        for method, path in routes:
            with self.subTest(method=method, path=path), self.assertRaisesRegex(ClientError, "^route_refused$"):
                RustClient._path(client, method, example_path(path))

    def test_query_string_contract(self):
        queries = CONTRACT["query_strings"]
        client = SimpleNamespace(prefix=CONTRACT["prefix"].replace("{id}", SAMPLE))
        for kind, routes in queries.items():
            for route in routes:
                suffix = (route["path"] + "?" + route["query"]).replace("{uuid}", SAMPLE)
                method = route["method"]
                with self.subTest(kind=kind, method=method, suffix=suffix):
                    if kind != "adapter_refused":
                        self.assertEqual(RustClient._path(client, method, suffix), client.prefix + suffix)
                    else:
                        with self.assertRaises(ClientError) as error:
                            RustClient._path(client, method, suffix)
                        self.assertEqual(error.exception.code, "query_refused")

    def test_goals_and_tasks_calls_are_in_the_contract(self):
        routes = contract_routes("routes")
        for resource in (goals_tasks_client.GOALS, goals_tasks_client.TASKS):
            self.assertIn(("GET", resource), routes)
            for action in ("/sources", "/commands"):
                self.assertIn(("POST", resource + action), routes)


    def test_malformed_post_body_contract(self):
        rows = CONTRACT["malformed_bodies"]
        self.assertTrue(rows)
        for row in rows:
            with self.subTest(case=row["name"]):
                suffix = row["path"]
                client = SimpleNamespace(
                    _lock=Lock(), prefix=CONTRACT["prefix"].replace("{id}", SAMPLE),
                    ensure_login=Mock(), _wire=Mock(), _scoped_response=Mock(side_effect=lambda body: body),
                )
                client._path = RustClient._path.__get__(client)
                try:
                    body = json.loads(row["body"])
                except json.JSONDecodeError:
                    body = row["body"]
                if row["adapter_refuses_shape"]:
                    with self.assertRaisesRegex(ClientError, "^request_shape_refused$"):
                        RustClient.request(client, "POST", suffix, body)
                    client.ensure_login.assert_not_called()
                    client._wire.assert_not_called()
                else:
                    error = {"code": "invalid_input"}
                    client._wire.return_value = (400, error, {})
                    self.assertEqual(RustClient.request(client, "POST", suffix, body, allowed=(400,)), (400, error))
                    client.ensure_login.assert_called_once_with(mutation=True)
                    client._wire.assert_called_once_with("POST", client.prefix + suffix, body, (400,))


if __name__ == "__main__":
    unittest.main()
