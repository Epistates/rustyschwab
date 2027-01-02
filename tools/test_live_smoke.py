"""The live smoke script's helpers, and its MCP client against the real
server in paper mode (no Schwab credentials, nothing leaves the machine)."""

import asyncio
import os
import tempfile
import unittest
from decimal import Decimal
from pathlib import Path

from live_smoke import (
    ROOT,
    McpError,
    McpStdio,
    build_mcp_env,
    compare_tags,
    far_limit_price,
    held,
    load_env_file,
    mask_cli_account,
    open_buys,
    parse_reference_price,
    principal_policy,
    redact,
    risk_limits,
)


class HelperTests(unittest.TestCase):
    def test_far_limit_price_rounds_down_to_a_valid_tick(self):
        self.assertEqual(far_limit_price(Decimal("12.37")), Decimal("6.18"))
        self.assertEqual(far_limit_price(Decimal("2.00")), Decimal("1.00"))
        for bad in (Decimal(0), Decimal("-1"), Decimal("1.99"), Decimal("1.50")):
            with self.assertRaises(ValueError):
                far_limit_price(bad)

    def test_redact_hides_secrets_tokens_and_url_encoded_forms(self):
        self.assertEqual(
            redact("token=abc+def/123 failed", ["abc+def/123"]),
            "token=[redacted] failed",
        )
        self.assertEqual(
            redact("url=abc%2Bdef%2F123", ["abc+def/123"]),
            "url=[redacted]",
        )
        self.assertEqual(
            redact("pin=1234 leaked", ["1234"]),
            "pin=[redacted] leaked",
        )
        self.assertEqual(
            redact("acct ABCDEF123456 failed", [], display_accounts=["ABCDEF123456"]),
            "acct …3456 failed",
        )
        self.assertEqual(
            redact("acct 99 failed", [], display_accounts=["99"]),
            "acct [redacted] failed",
        )
        self.assertEqual(redact("nothing", ["", "zzzz"]), "nothing")

    def test_open_buys_include_children_and_skip_terminal_orders(self):
        buy = {"instruction": "BUY"}
        sell = {"instruction": "SELL"}
        orders = [
            {"status": "WORKING", "orderLegCollection": [buy]},
            {"status": "FILLED", "orderLegCollection": [buy]},
            {
                "status": "FILLED",
                "orderLegCollection": [sell],
                "childOrderStrategies": [{"status": "QUEUED", "orderLegCollection": [buy]}],
            },
            {"status": "WORKING", "orderLegCollection": [sell]},
        ]
        self.assertEqual(len(open_buys(orders)), 2)

    def test_held_sums_long_quantity_for_the_symbol(self):
        account = {
            "securitiesAccount": {
                "positions": [
                    {"instrument": {"symbol": "F"}, "longQuantity": 3},
                    {"instrument": {"symbol": "T"}, "longQuantity": 9},
                ]
            }
        }
        self.assertEqual(held(account, "F"), Decimal(3))
        self.assertEqual(held({}, "F"), Decimal(0))

    def test_compare_tags_reports_what_schwab_kept(self):
        self.assertEqual(compare_tags("rs-1", "rs-1"), "kept")
        with self.assertRaisesRegex(RuntimeError, "API_TOS:TraderAPI"):
            compare_tags("rs-1", "API_TOS:TraderAPI")
        with self.assertRaisesRegex(RuntimeError, "None"):
            compare_tags("rs-1", None)

    def test_limits_admit_one_share_and_no_more(self):
        policy = principal_policy("HASH", Decimal("6.18"))[0]
        self.assertEqual((policy["max_quantity"], policy["max_notional"]), ("1", "7.18"))
        self.assertNotIn("require_approval", policy)
        limits = risk_limits("HASH", Decimal("6.18"), Decimal(3))["HASH"]
        self.assertEqual(limits["max_open_quantity"], "1")
        self.assertEqual(limits["max_position_quantity"], "4")

    def test_load_env_file_handles_quotes_and_inline_comments(self):
        with tempfile.TemporaryDirectory() as directory:
            env_file = Path(directory) / ".env"
            env_file.write_text(
                "\n".join([
                    "# comment",
                    "TEST_LS_PLAIN=abc # inline comment",
                    'TEST_LS_DOUBLE="a # b" # trailing',
                    "TEST_LS_SINGLE='c\"d#e' # trailing",
                    "export TEST_LS_EXPORT=value",
                    'TEST_LS_MISMATCH="abc\'',
                    "TEST_LS_URL=https://example.com#frag",
                    "TEST_LS_EXISTING=from_file",
                ])
            )
            keys = [
                "TEST_LS_PLAIN",
                "TEST_LS_DOUBLE",
                "TEST_LS_SINGLE",
                "TEST_LS_EXPORT",
                "TEST_LS_MISMATCH",
                "TEST_LS_URL",
                "TEST_LS_EXISTING",
            ]
            old = {k: os.environ.get(k) for k in keys}
            try:
                for k in keys:
                    os.environ.pop(k, None)
                os.environ["TEST_LS_EXISTING"] = "kept"
                load_env_file(env_file)
                self.assertEqual(os.environ["TEST_LS_PLAIN"], "abc")
                self.assertEqual(os.environ["TEST_LS_DOUBLE"], "a # b")
                self.assertEqual(os.environ["TEST_LS_SINGLE"], 'c"d#e')
                self.assertEqual(os.environ["TEST_LS_EXPORT"], "value")
                self.assertEqual(os.environ["TEST_LS_MISMATCH"], '"abc\'')
                self.assertEqual(os.environ["TEST_LS_URL"], "https://example.com#frag")
                self.assertEqual(os.environ["TEST_LS_EXISTING"], "kept")
            finally:
                for k, v in old.items():
                    if v is None:
                        os.environ.pop(k, None)
                    else:
                        os.environ[k] = v

    def test_build_mcp_env_sets_allow_cancel_and_strips_conflicts(self):
        env = build_mcp_env(
            {
                "PATH": "/bin",
                "SCHWAB_MCP_PAPER_CONFIG": "paper.json",
                "SCHWAB_METRICS_BIND": "127.0.0.1:9000",
                "SCHWAB_HEALTH_BIND": "127.0.0.1:9001",
                "SCHWAB_MCP_APPROVAL_WEBHOOK": "https://evil",
                "SCHWAB_MCP_IDENTITY_FILE": "/tmp/id",
            },
            policy_file=Path("/tmp/p.json"),
            risk_file=Path("/tmp/r.json"),
            account_hash="HASH",
        )
        self.assertEqual(env["SCHWAB_MCP_ALLOW_CANCEL"], "1")
        self.assertEqual(env["SCHWAB_MCP_ALLOW_TRADING"], "1")
        for forbidden in (
            "SCHWAB_MCP_PAPER_CONFIG",
            "SCHWAB_METRICS_BIND",
            "SCHWAB_HEALTH_BIND",
            "SCHWAB_MCP_APPROVAL_WEBHOOK",
            "SCHWAB_MCP_IDENTITY_FILE",
        ):
            self.assertNotIn(forbidden, env)

    def test_parse_reference_price_rejects_non_finite(self):
        for bad in ("NaN", "Infinity", "-Infinity", 0, -5, None, "abc"):
            self.assertIsNone(parse_reference_price(bad), f"bad={bad!r}")
        self.assertEqual(parse_reference_price("12.34"), Decimal("12.34"))

    def test_mask_cli_account(self):
        self.assertEqual(mask_cli_account("12345678"), "…5678")
        self.assertEqual(mask_cli_account("1234"), "[redacted]")
        self.assertEqual(mask_cli_account("99"), "[redacted]")

    def test_needs_attention_preserves_mcp_log_and_redacts_output(self):
        import io
        from contextlib import redirect_stdout
        from unittest.mock import MagicMock, patch
        import argparse
        import live_smoke

        fake_client = MagicMock()
        fake_client.__aenter__ = lambda self: self._enter()

        async def enter():
            return fake_client

        async def exit_ctx(*args):
            return False

        async def account_numbers():
            return [{"accountNumber": "9988776655", "hashValue": "SECRET_HASH_VALUE"}]

        async def quote(symbol):
            return {"quote": {"bidPrice": "10.00"}}

        async def account(account_hash, include_positions=True):
            return {"securitiesAccount": {"positions": []}}

        async def account_orders(account_hash, params):
            return []

        fake_client.__aenter__.return_value = None
        fake_client._enter = enter
        fake_client.__aexit__ = exit_ctx
        fake_client.account_numbers = account_numbers
        fake_client.quote = quote
        fake_client.account = account
        fake_client.account_orders = account_orders

        async def fake_python_path(client, plan, report):
            report.python.steps.append(live_smoke.Step("ok", True, 0.01))

        async def fake_mcp_path(binary, plan, report, workdir):
            (workdir / "rustyschwab-mcp.log").write_text("mcp diagnostic")
            raise live_smoke.NeedsAttention("leaked SECRET_HASH_VALUE and 9988776655")

        fake_module = MagicMock()
        fake_module.Client.from_env.return_value = fake_client

        buf = io.StringIO()
        with tempfile.TemporaryDirectory() as directory:
            report_path = Path(directory) / "report.json"
            args = argparse.Namespace(
                account="6655",
                symbol="F",
                mcp=Path("/bin/true"),
                skip_mcp=False,
                report=report_path,
                yes=True,
            )
            with patch.dict("sys.modules", {"rustyschwab": fake_module}), \
                    patch("live_smoke.environment_facts", return_value={"tool": "test"}), \
                    patch("live_smoke.python_path", side_effect=fake_python_path), \
                    patch("live_smoke.mcp_path", side_effect=fake_mcp_path), \
                    redirect_stdout(buf):
                rc = asyncio.run(live_smoke.run(args))
            output = buf.getvalue()
            self.assertEqual(rc, 2)
            self.assertIn("server log kept at ", output)
            self.assertNotIn("SECRET_HASH_VALUE", output)
            self.assertNotIn("9988776655", output)
            self.assertIn("[redacted]", output)
            self.assertIn("…6655", output)
            kept_line = next(line for line in output.splitlines() if "server log kept at " in line)
            kept_path = Path(kept_line.split("server log kept at ", 1)[1].strip())
            self.assertTrue(kept_path.exists())
            self.assertEqual(kept_path.read_text(), "mcp diagnostic")
            kept_path.unlink()
            kept_path.parent.rmdir()


BINARY = ROOT / "target" / "debug" / "rustyschwab-mcp"


@unittest.skipUnless(BINARY.exists(), "build it with cargo build -p rustyschwab-mcp")
class McpClientTests(unittest.TestCase):
    def test_handshake_calls_and_tool_errors_against_paper_mode(self):
        async def scenario(workdir: Path) -> None:
            env = {k: v for k, v in os.environ.items() if not k.startswith("SCHWAB_")}
            env.update(
                SCHWAB_MCP_PAPER_CONFIG=str(ROOT / "ops" / "paper" / "config.json"),
                SCHWAB_MCP_PAPER_STATE=str(workdir / "state" / "paper.sqlite3"),
            )
            # From the temp directory, so the server cannot find a
            # developer's .env and its live credentials.
            async with McpStdio.spawn(
                [str(BINARY)], env, workdir / "server.log", cwd=workdir
            ) as mcp:
                status = await mcp.call("get_server_status", {})
                self.assertEqual(status["mode"], "paper")
                order = await mcp.call(
                    "build_order",
                    {
                        "spec": {
                            "kind": "limit",
                            "price": "6.18",
                            "leg": {
                                "instruction": "BUY",
                                "quantity": "1",
                                "instrument": {"asset_type": "EQUITY", "symbol": "F"},
                            },
                        }
                    },
                )
                self.assertEqual((order["orderType"], order["price"]), ("LIMIT", "6.18"))
                with self.assertRaises(McpError) as refused:
                    await mcp.call(
                        "build_order",
                        {"spec": {"kind": "trigger", "entry": order_spec(), "children": []}},
                    )
                self.assertEqual(refused.exception.code, "invalid_arguments")

        with tempfile.TemporaryDirectory() as workdir:
            # Python falls back to the working directory when no temp
            # directory is usable, and the server reads .env from its
            # directory or any parent: never start it inside the repository.
            if Path(workdir).resolve().is_relative_to(ROOT):
                self.skipTest(f"temporary directory {workdir} is inside the repository")
            try:
                asyncio.run(scenario(Path(workdir)))
            except Exception:
                log = Path(workdir) / "server.log"
                print(log.read_text() if log.exists() else "no server log")
                raise


def order_spec() -> dict:
    return {
        "kind": "limit",
        "price": "6.18",
        "leg": {
            "instruction": "BUY",
            "quantity": "1",
            "instrument": {"asset_type": "EQUITY", "symbol": "F"},
        },
    }


if __name__ == "__main__":
    unittest.main()
