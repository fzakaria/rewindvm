#!/usr/bin/env python3
"""Inspect a recorded Rewind VM cluster's Chromium browser from outside host
Python using Playwright over a read-only in-memory fork.

The original recorded cluster on disk is never modified. Every byte between
Playwright and guest Chromium (`desktop:9222`) travels through the gRPC
`ClusterService.Tunnel` bidirectional stream via `session.local_proxy(...)`.

Run with `uv`:
    uv run --with grpclib --with protobuf --with playwright \
        python3 examples/cluster/inspect_cdp_playwright.py <cluster_id> --at-ms 5500
"""

import argparse
import asyncio
import json
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO_ROOT / "sdk" / "python"))

from rewind import Cluster


async def inspect_cluster_cdp(cluster_id: str, at_ms: int, cdp_port: int) -> dict:
    from playwright.async_api import async_playwright

    async with Cluster.inspect(cluster_id, at_ms=at_ms) as session:
        async with session.local_proxy("desktop", cdp_port) as cdp:
            async with async_playwright() as p:
                browser = await p.chromium.connect_over_cdp(cdp.url)
                try:
                    pages = [pg for ctx in browser.contexts for pg in ctx.pages]
                    assert pages, "no open pages found in forked Chromium"
                    page = pages[0]
                    result = {
                        "cluster": session.cluster,
                        "at_ms": session.at_ms,
                        "read_only_fork": session.read_only_fork,
                        "page_url": page.url,
                        "page_title": await page.title(),
                        "ready_state": await page.evaluate("document.readyState"),
                        "inputs": await page.evaluate(
                            """() => Array.from(document.querySelectorAll('input')).map(el => ({
                                name: el.name || el.id || null,
                                type: el.type,
                                value: el.type === 'password' ? '*'.repeat(el.value.length) : el.value
                            }))"""
                        ),
                        "headings_and_buttons": await page.evaluate(
                            "() => Array.from(document.querySelectorAll('h1,h2,h3,button')).map(e => e.innerText.trim()).filter(Boolean)"
                        ),
                        "cookie_names": [
                            c["name"] for c in await browser.contexts[0].cookies()
                        ],
                    }
                finally:
                    await browser.close()

    print(json.dumps(result, indent=2))
    return result


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Inspect a recorded Rewind Chromium VM via outside Playwright over CDP in a read-only fork."
    )
    parser.add_argument("cluster", help="Recorded cluster id, prefix, name, or @N.")
    parser.add_argument(
        "--at-ms",
        type=int,
        default=5500,
        help="Virtual timestamp (ms) at which to open the read-only fork (default: 5500).",
    )
    parser.add_argument(
        "--cdp-port",
        type=int,
        default=9222,
        help="Guest Chromium remote debugging port (default: 9222).",
    )
    args = parser.parse_args()
    asyncio.run(inspect_cluster_cdp(args.cluster, args.at_ms, args.cdp_port))


if __name__ == "__main__":
    main()
