"""Opt-in live checks. Run e.g. python3 tests/live_plugins.py labi huban:仙逆.

Starts an isolated loopback Rust server. Uses the default search deadlines and
an empty cache. Never prints share addresses or extraction codes. Only public
sources are suitable here. No account state is loaded from the running service.
"""

import argparse
from collections import Counter
import json
import os
from pathlib import Path
import re
import time
from urllib.parse import parse_qs, urlsplit

from http_contract import request, server


BTIH = re.compile(r"urn:btih:(?:[0-9a-f]{40}|[a-z2-7]{32})", re.I)
# The isolated server uses pansou-core's default PLUGIN_TIMEOUT. Failed empty
# searches are not cached, so polling past that limit starts another generation.
PLUGIN_TIMEOUT = 6
POLL_INTERVAL = 0.35


class VerificationError(ValueError):
    """Only locally generated messages without upstream payloads are safe to display."""


def post(port, path, payload):
    status, _, result = request(port, "POST", path, json.dumps(payload).encode(),
                                {"Content-Type": "application/json"})
    if status != 200 or result.get("code", 0) != 0:
        raise VerificationError(f"HTTP {status}")
    return result


def search(port, name, keyword):
    return search_batch(port, [name], keyword)


def search_batch(port, names, keyword):
    body = dict(kw=keyword, src="plugin", res="all", plugins=names, refresh=True)
    start = time.monotonic()
    first = None
    generation = None
    while True:
        data = post(port, "/api/search", body)["data"]
        source = data["sources"]["plugin"]
        elapsed = time.monotonic() - start
        if first is None:
            generation = source["generation"]
            first = len(data.get("results") or [])
        if source["generation"] != generation:
            raise VerificationError(f"search generation changed after {elapsed:.2f}s, original batch incomplete")
        if source["state"] != "running":
            return data, source, first, elapsed
        if elapsed + POLL_INTERVAL >= PLUGIN_TIMEOUT:
            raise VerificationError(f"search incomplete at {elapsed:.2f}s, no time for another poll")
        body["refresh"] = False
        time.sleep(POLL_INTERVAL)
        if time.monotonic() - start >= PLUGIN_TIMEOUT:
            raise VerificationError("search deadline reached before next poll")


def matches(data, name, keyword, shared=None):
    # A combined response retains just one winner for a shared address. Only
    # credit another contributor if its original row has the exact same link.
    merged = shared if shared is not None else {
        (kind, item["url"], item.get("password", ""))
        for kind, items in (data.get("merged_by_type") or {}).items()
        for item in items if item.get("source") == f"plugin:{name}"}
    unique = {}
    rows = total = 0
    for row in data.get("results") or []:
        if (row.get("channel") or not row["unique_id"].startswith(name + "-")
                or keyword.casefold() not in row["title"].casefold()):
            continue
        matched = False
        for link in row.get("links") or []:
            kind, url = link["type"], link["url"]
            if (kind, url, link.get("password", "")) not in merged:
                continue
            parsed = urlsplit(url)
            query = parse_qs(parsed.query)
            if kind == "magnet":
                if parsed.scheme != "magnet" or not BTIH.fullmatch(query.get("xt", [""])[0]):
                    continue
            elif (parsed.scheme not in ("https", "http") or not parsed.hostname
                  or parsed.username is not None or parsed.port is not None):
                continue
            if query.get("pwd") and query["pwd"][0] != link.get("password"):
                raise VerificationError("missing or incorrect extraction code")
            matched = True
            total += 1
            if url not in unique or link.get("password"):
                unique[url] = dict(disk_type=kind, url=url, password=link.get("password", ""))
        rows += int(matched)
    return rows, total, list(unique.values())


def checked(port, batch):
    results = post(port, "/api/check/links", {"items": batch})["results"]
    if len(results) != len(batch):
        raise VerificationError("incomplete link checks")
    for item, result in zip(batch, results):
        if item["url"] != result["url"] or item["disk_type"] != result["disk_type"]:
            raise VerificationError("mismatched check result")
    return results


def check_magnets(port, name, keyword, generation, items):
    # Obtain eligibility for these exact addresses from the same cached generation.
    body = dict(kw=keyword, src="plugin", res="merge", plugins=[name], refresh=False,
                validity="valid_or_unknown")
    view = post(port, "/api/search", body)["data"]
    progress = view["sources"]["plugin"]
    if progress["generation"] != generation:
        raise VerificationError("generation changed before activity check")
    if not completed(progress):
        raise VerificationError("incomplete merged search before activity check")
    source = f"plugin:{name}"
    eligible = {row["url"] for row in (view.get("merged_by_type") or {}).get("magnet", [])
                if row.get("source") == source}
    if any(item["url"] not in eligible for item in items):
        raise VerificationError("magnet or source missing in merged view")
    targets = [dict(item, source=source, magnet_activity="public", magnet_details=True)
               for item in items]
    statuses = post(port, "/api/check/status", {"items": targets})["results"]
    if len(statuses) != len(items):
        raise VerificationError("incomplete magnet status response")
    activity = Counter()
    pending = []

    def record(result, validity):
        state = (result.get("activity") or {}).get("status", "unknown")
        if state == "seeded" and validity["status"] != "valid":
            state = "unknown"
        activity[state] += 1

    for target, status in zip(targets, statuses):
        if status.get("activity_plan"):
            pending.append(dict(target, activity_plan=status["activity_plan"]))
        else:
            record(status, status)
    if pending:
        for result in checked(port, pending):
            record(result, result["validity"])
    return activity


def sample_shares(items, limit):
    # Sample one address per provider before taking a second from the same one.
    seen = Counter()
    def rank(item):
        seen[item["disk_type"]] += 1
        return seen[item["disk_type"]]

    return sorted((i for i in items if i["disk_type"] != "magnet"), key=rank)[:limit]


def share_statuses(port, targets):
    for pos in range(0, len(targets), 5):
        batch = targets[pos:pos + 5]
        for result in checked(port, batch):
            yield result["validity"]["status"]


def check(port, items, limit):
    return Counter(share_statuses(port, sample_shares(items, limit)))


def verify_combined(port, names, keyword, limit):
    data, source, first, elapsed = search_batch(port, names, keyword)
    if not completed(source):
        raise VerificationError("combined search incomplete")
    # Check the winning source before sharing its verified status. Otherwise a
    # wrongly attributed URL could make two broken plugins appear healthy.
    shared = set()
    for name in names:
        _, _, winners = matches(data, name, keyword)
        shared.update((item["disk_type"], item["url"], item["password"]) for item in winners)
    targets = {}
    contributors = {}
    for name in names:
        rows, _, items = matches(data, name, keyword, shared)
        keys = []
        for item in sample_shares(items, limit):
            key = (item["disk_type"], item["url"], item["password"])
            targets[key] = item
            keys.append(key)
        contributors[name] = (rows, keys)
    # checked() validates both length and order for each batch.
    statuses = dict(zip(targets, share_statuses(port, list(targets.values()))))
    passed = True
    for name, (rows, keys) in contributors.items():
        counts = Counter(statuses[key] for key in keys)
        passed &= counts["valid"] > 0
        print(name, f"matched={rows}", f"checked={len(keys)}", dict(counts))
    verdict = "PASS" if passed else "FAIL"
    print("combined", keyword, source["state"], f"{elapsed:.2f}s", f"first={first}",
          f"checked={len(targets)}", dict(Counter(statuses.values())), verdict, flush=True)
    return verdict


def completed(source):
    return source["state"] in ("succeeded", "cached") and source["pending"] == 0


def verify(port, name, keyword, limit, magnet_activity=False):
    data, source, first, elapsed = search(port, name, keyword)
    rows, total, items = matches(data, name, keyword)
    counts = check(port, items, limit)
    magnets = sum(i["disk_type"] == "magnet" for i in items)
    complete = completed(source)
    activity = Counter()
    if complete and magnets and magnet_activity and limit:
        sample = [item for item in items if item["disk_type"] == "magnet"][:limit]
        activity = check_magnets(port, name, keyword, source["generation"], sample)
        counts["valid"] += activity["seeded"]
        counts["unknown"] += len(sample) - activity["seeded"]
    verdict = "FAIL"
    if complete and rows:
        if counts["valid"]:
            verdict = "PASS"
        elif magnets == len(items) and not magnet_activity:
            verdict = "MAGNET_FORMAT_ONLY"
        elif not limit:
            verdict = "SEARCH_ONLY"
    print(name, keyword, source["state"], f"{elapsed:.2f}s", f"first={first}", f"matched={rows}",
          f"links={total}", f"unique={len(items)}", f"magnets={magnets}",
          f"valid={counts['valid']} invalid={counts['invalid']} unknown={counts['unknown']}",
          *([f"activity={dict(activity)}"] if activity else []), verdict, flush=True)
    return verdict


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cases", nargs="+", metavar="PLUGIN[:KEYWORD]")
    parser.add_argument("--binary", type=Path, default=Path("target/debug/pansou"))
    parser.add_argument("--check-links", type=int, default=4, help="0 for search only, max 32 per case")
    parser.add_argument("--magnet-activity", action="store_true",
                        help="check up to --check-links magnets via the public tracker pool per case")
    parser.add_argument("--combined", action="store_true",
                        help="search public cloud plugins together, checking each shared address once")
    args = parser.parse_args()
    if not 0 <= args.check_links <= 32:
        parser.error("--check-links must be between 0 and 32")
    if args.magnet_activity and not args.check_links:
        parser.error("--magnet-activity requires a positive --check-links value")
    cases = []
    for case in args.cases:
        name, _, keyword = case.partition(":")
        if name == "imjiaozi":
            name = "quarkres"
        cases.append((name, keyword or "流浪地球"))
    if any(not re.fullmatch(r"[a-z0-9_]+", name) for name, _ in cases):
        parser.error("invalid plugin name")
    if args.combined and (args.magnet_activity or not args.check_links or len(cases) < 2
                          or len(dict(cases)) != len(cases) or len({kw for _, kw in cases}) != 1):
        parser.error("--combined requires distinct cloud plugins, one keyword and positive --check-links")
    settings = dict(PANSOU_LOCAL_TEST="1", CACHE_ENABLED="true", PROXY=os.getenv("PROXY", ""),
                    ENABLED_PLUGINS=",".join(dict(cases)))
    outcomes = Counter()
    with server(str(args.binary.resolve()), settings) as port:
        _, _, health = request(port, "GET", "/api/health")
        if args.combined:
            names = list(dict(cases))
            if not set(names) <= set(health["plugins"]) - set(health["management_plugins"]):
                parser.error("--combined requires registered public sources")
            try:
                return int(verify_combined(port, names, cases[0][1], args.check_links) != "PASS")
            except (OSError, ValueError, KeyError, TypeError) as error:
                print("combined FAIL", str(error) if isinstance(error, VerificationError) else type(error).__name__)
                return 1
        if args.magnet_activity and (health.get("magnet_activity_mode") != "public"
                                     or health.get("magnet_activity_version") != 1):
            print("public magnet activity unavailable", flush=True)
            return 1
        for name, kw in cases:
            if name not in health["plugins"] or name in health["management_plugins"]:
                print(name, "unregistered or account source", flush=True)
                outcomes["FAIL"] += 1
                continue
            try:
                outcomes[verify(port, name, kw, args.check_links, args.magnet_activity)] += 1
            except (OSError, ValueError, KeyError, TypeError) as error:
                reason = str(error) if isinstance(error, VerificationError) else type(error).__name__
                print(name, "FAIL", reason, flush=True)
                outcomes["FAIL"] += 1
    print(dict(outcomes))
    return int(bool(outcomes["FAIL"] or (args.check_links and outcomes["MAGNET_FORMAT_ONLY"])))


if __name__ == "__main__":
    raise SystemExit(main())
