#!/usr/bin/python3
"""Mint a demo-only invite and write the handoff to a private, new file."""
import argparse
from datetime import datetime
import hashlib
import json
import os
from pathlib import Path
import secrets
import time

from gate import FORM_COPY, Gate, PREFIX, derive


WORDS = """
abend adler ahorn amsel apfel atlas bach bahn balkon ballon band berg birke blatt
blume boot brise brot brunnen buche bucht dach dachs dorf drama duefte dune ecke
eiche eimer eis ente erde eule falke farn feder fels feld fern film fink fisch
flamme fluss fuchs gabel gans garten gazelle glas glocke gold gras grau grube
gurt hafen hagel halm hase heide hemd herbst herz himmel honig igel insel jade
jaeger jolle kaffe kamm kanu karte kastanie katze kies kino kirsche klang klee
koralle korn kran kreide kueste kupfer lampe laterne laub leben lehm leine licht
lilie linde linse loewe luft lume malve mandel meer meise melone menge mitte
mond morgen muehle musik nebel nessel nuss oase olive otter palme papier park
pegel perle pfeil pflaume pilz pinguin platz polar puma quader quelle radio
regen reiher ring rose rubin ruder saite salbei sand seil seite segel silber
sonne specht stern strand stuhl tal tanne tasse teich teller tempo tiara tinten
tisch tor traube trommel tunnel turm ufer uhu ulme vogel wabe wagen wald welle
wiese wind wolke wurzel zeder ziegel zinn zitrone zug
""".split()


def new_file(path, data):
    with path.open("x", encoding="utf-8") as handle:
        json.dump(data, handle, ensure_ascii=False, indent=2)
        handle.write("\n")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--origin", required=True, help="HTTPS demo origin without a trailing slash")
    parser.add_argument("--title", default="Protected demo")
    parser.add_argument("--language", choices=FORM_COPY, default="en")
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--handoff", type=Path, required=True)
    parser.add_argument("--expires", required=True, help="Invite expiry with UTC offset")
    args = parser.parse_args()
    expiry = datetime.fromisoformat(args.expires)
    if expiry.utcoffset() is None or not time.time() < expiry.timestamp() <= time.time() + 90 * 86400:
        parser.error("Provide a future invite expiry within 90 days")
    if args.config.exists() or args.handoff.exists() or args.config.resolve() == args.handoff.resolve():
        parser.error("Both output paths must be different and unused")
    assert len(WORDS) == len(set(WORDS)) and len(WORDS) >= 160
    os.umask(0o077)
    origin = args.origin
    password = "-".join(secrets.choice(WORDS) for _ in range(5))
    invite = secrets.token_urlsafe(32)
    salt = secrets.token_bytes(16)
    config = {"origin": origin, "title": args.title, "language": args.language, "password_salt": salt.hex(), "password_digest": derive(password, salt).hex(),
              "invite_digest": hashlib.sha256(invite.encode()).hexdigest(), "invite_expires": int(expiry.timestamp()),
              "session_key": secrets.token_hex(32)}
    try:
        Gate(config, b"")
    except ValueError as exc:
        parser.error(str(exc))
    new_file(args.handoff, {"prompt_url": origin + "/", "invite_url": origin + PREFIX + "/#i=" + invite,
                           "demo_passphrase": password, "invite_expires": expiry.isoformat()})
    new_file(args.config, config)


if __name__ == "__main__":
    main()
