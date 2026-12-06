#!/usr/bin/env python3
"""Creates a publishers-only root and its publications document
(PUBLISHING-DESIGN.md) on a running chassis, through its own HTTP routes.

The chassis that runs this holds both documents' write tickets afterwards;
the root's write ticket is what the publishers keep (with a backup
offline). Both tickets are written to --out (mode 600), never printed.

  tools/root-setup.py --chassis http://127.0.0.1:4962 --network testnet \\
      --destination G... --fee 0.02 --days 30 --grace-days 7 \\
      --from-root <old root namespace> --grandfather nobody.news:1 \\
      --lib clients/fauxql/fauxql.js --out ~/root-tickets.json

--from-root copies the old root's presence.ticket (so the fleet keeps one
presence document) and each --grandfather app's apps/<name> entry.
Run against a throwaway chassis and test names first; never real names.
"""

import argparse
import json
import os
import sys
import urllib.parse
import urllib.request

USDC_ISSUER = {
    "testnet": "GBBD47IF6LWK7P7MDEVSCWR7DPUWV3NY3DTQEVFL4NAT4AQH3ZLLFLA5",
    "mainnet": "GA5ZSEJYB37JRC5AVCIA5MOP4RHTM335X2KGX3IHOJAPP5RE34K4KZVN",
}


def request(base, method, path, body=None, content_type="application/json"):
    data = None
    headers = {}
    if body is not None:
        data = body if isinstance(body, bytes) else json.dumps(body).encode()
        headers["Content-Type"] = content_type if not isinstance(body, bytes) else "application/octet-stream"
    req = urllib.request.Request(base + path, data=data, method=method, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=60) as response:
            raw = response.read()
    except urllib.error.HTTPError as error:
        sys.exit(f"{method} {path} failed: {error.code} {error.read().decode(errors='replace')}")
    return raw


def create_doc(base, name):
    query = urllib.parse.urlencode({"name": name, "listed": "0"})
    return json.loads(request(base, "POST", f"/doc?{query}"))


def set_key(base, namespace, key, data):
    blob = json.loads(request(base, "POST", f"/documents/{namespace}/blob", data))
    encoded = urllib.parse.quote(key, safe="/")
    request(base, "POST", f"/documents/{namespace}/doc/{encoded}", {"hash": blob["hash"], "size": blob["size"]})
    print(f"  {key} ({blob['size']} bytes)")


def read_key(base, namespace, key):
    query = urllib.parse.urlencode({"prefix": key})
    entries = json.loads(request(base, "GET", f"/documents/{namespace}/doc?{query}"))
    for entry in entries:
        if entry["key"] == key and entry["size"] > 0:
            return request(base, "GET", f"/documents/{namespace}/blob/{entry['hash']}")
    return None


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--chassis", required=True, help="the chassis's local URL, e.g. http://127.0.0.1:4962")
    parser.add_argument("--network", required=True, choices=["testnet", "mainnet"])
    parser.add_argument("--destination", required=True, help="Stellar account that receives publication fees")
    parser.add_argument("--issuer", help="USDC issuer (defaults to Circle's for the network)")
    parser.add_argument("--fee", type=float, default=0.02, help="minimum fee in USDC (default 0.02)")
    parser.add_argument("--days", type=int, default=30, help="days each payment keeps an app listed (default 30)")
    parser.add_argument("--grace-days", type=int, default=7,
                        help="days after that its name stays reserved for renewal (default 7)")
    parser.add_argument("--name", default="root", help="local name for the new root (default root)")
    parser.add_argument("--from-root", help="old root namespace to copy presence.ticket and grandfathered apps from")
    parser.add_argument("--grandfather", action="append", default=[], metavar="NAME[:ORDER]",
                        help="copy apps/NAME from --from-root to grandfathered/NAME")
    parser.add_argument("--lib", action="append", default=[], metavar="PATH", help="a library file for libs/<file name>")
    parser.add_argument("--out", required=True, help="file the tickets are written to (mode 600)")
    args = parser.parse_args()

    base = args.chassis.rstrip("/")
    if os.path.exists(os.path.expanduser(args.out)):
        sys.exit(f"{args.out} already exists; refusing to overwrite it")
    if args.grandfather and not args.from_root:
        sys.exit("--grandfather needs --from-root")

    pricing = {
        "network": args.network,
        "asset_issuer": args.issuer or USDC_ISSUER[args.network],
        "destination": args.destination,
        "prices": [{"amount": args.fee, "from_ledger": 0, "days": args.days, "grace_days": args.grace_days}],
    }
    presence = None
    grandfathered = []
    if args.from_root:
        presence = read_key(base, args.from_root, "presence.ticket")
        if presence is None:
            print("note: the old root names no presence document; the new root won't either")
        for item in args.grandfather:
            name, _, order = item.partition(":")
            entry = read_key(base, args.from_root, f"apps/{name}")
            if entry is None:
                sys.exit(f"the old root has no apps/{name}")
            value = json.loads(entry)
            if order:
                value["order"] = int(order)
            grandfathered.append((name, json.dumps(value).encode()))
    libs = []
    for path in args.lib:
        with open(path, "rb") as file:
            libs.append((os.path.basename(path), file.read()))

    root = create_doc(base, args.name)
    publications = create_doc(base, f"{args.name}-publications")
    print(f"root {root['namespace']}")
    print(f"publications {publications['namespace']}")
    out = os.path.expanduser(args.out)
    fd = os.open(out, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w") as file:
        json.dump({
            "root_namespace": root["namespace"],
            "root_read_ticket": root["read_ticket"],
            "root_write_ticket": root["write_ticket"],
            "publications_namespace": publications["namespace"],
            "publications_write_ticket": publications["write_ticket"],
        }, file, indent=2)
    print(f"tickets written to {out}")

    ns = root["namespace"]
    set_key(base, ns, "pricing/publish", json.dumps(pricing).encode())
    if presence is not None:
        set_key(base, ns, "presence.ticket", presence)
    for name, data in libs:
        set_key(base, ns, f"libs/{name}", data)
    for name, data in grandfathered:
        set_key(base, ns, f"grandfathered/{name}", data)
    # Last: a root that names a publications document switches chassis to
    # paid publishing, so everything else is in place first.
    set_key(base, ns, "publications.ticket", publications["write_ticket"].encode())
    print("done; chassis join it with BOTTOM_UP_ROOT_TICKET set to root_read_ticket")


if __name__ == "__main__":
    main()
