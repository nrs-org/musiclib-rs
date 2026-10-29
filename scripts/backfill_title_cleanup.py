#!/usr/bin/env python3
"""One-off: apply the provider title cleanups to names already stored, as a
fresh fetch would store them (`providers::backends::discogs::names`,
`youtube_api::playlist::playlist_title`):

- Discogs: `琥珀糖 = Kohakutou` becomes `琥珀糖` and `Kohakutou`; an artist's
  `Hama (20)` becomes `Hama`.
- YouTube Music album playlists (`OLAK5uy_…`): `Album - X` becomes `X`.

Each cleaned alias row gets its clean names as aliases (the first keeps the
row's primary flag) and is itself kept, demoted (`entry_alias.demoted`).
Discogs credits get the clean `credited_name`, the printed one moving to
`credited_name_raw`. Rows already cleaned are left alone, so it can be rerun.

Run after a build with `entry_alias.demoted` has opened the DB once (the
schema sync adds the column). Dry run unless `--apply`; back up first.

    python3 scripts/backfill_title_cleanup.py [--apply] [MUSICLIB_DB]
"""

import json
import os
import re
import sqlite3
import sys
from collections import Counter

args = [a for a in sys.argv[1:] if a != "--apply"]
APPLY = "--apply" in sys.argv[1:]
DB = args[0] if args else os.path.expanduser("~/.local/share/musiclib-rs/musiclib.db")

DISCOGS_ARTIST = "https://www.discogs.com/artist/"
ARTIST_NUMBER = re.compile(r"^(.*\S.*) \(([0-9]+)\)$")
ALBUM_PREFIXES = ("Album - ", "EP - ", "Single - ")


def discogs_names(raw, artist):
    parts = [p.strip() for p in raw.split(" = ")]
    out = parts if len(parts) > 1 and all(parts) else [raw]
    if artist:
        out = [m.group(1) if (m := ARTIST_NUMBER.match(n)) else n for n in out]
    return list(dict.fromkeys(out))


def playlist_title(identifier, raw):
    if "list=OLAK5uy_" not in identifier:
        return raw
    for prefix in ALBUM_PREFIXES:
        if raw.startswith(prefix) and raw[len(prefix) :].strip():
            return raw[len(prefix) :]
    return raw


def names(source, identifier, raw):
    if source == "discogs":
        return discogs_names(raw, identifier.startswith(DISCOGS_ARTIST))
    if source == "youtube":
        return [playlist_title(identifier, raw)]
    return [raw]


db = sqlite3.connect(DB, timeout=60)
if not any(r[1] == "demoted" for r in db.execute("PRAGMA table_info(entry_alias)")):
    sys.exit("entry_alias.demoted doesn't exist yet: open the DB once with the new build (e.g. start the server).")

# Aliases.
rows = db.execute(
    """SELECT id, source, identifier, name, "primary" FROM entry_alias
       WHERE NOT demoted AND (
         (source = 'discogs' AND (name LIKE '% = %' OR name LIKE '% (%)'))
         OR (source = 'youtube' AND identifier LIKE '%list=OLAK5uy_%' AND name LIKE '% - %'))"""
).fetchall()
live = {}
for s, i, n, p in db.execute(
    """SELECT source, identifier, name, "primary" FROM entry_alias
       WHERE NOT demoted AND locale IS NULL AND extra = 'null'"""
):
    live.setdefault((s, i), set()).add((n, bool(p)))

inserts, demotes, kinds, examples = [], [], Counter(), {}
for alias_id, source, identifier, raw, primary in rows:
    clean = names(source, identifier, raw)
    if clean == [raw]:
        continue
    kind = "discogs =" if " = " in raw and source == "discogs" else f"{source} name"
    kinds[kind] += 1
    examples.setdefault(kind, []).append(f"{raw!r} -> {clean!r}")
    have = live.setdefault((source, identifier), set())
    for n, name in enumerate(clean):
        key = (name, bool(primary) and n == 0)
        if key not in have:
            have.add(key)
            inserts.append((source, identifier, name, int(key[1])))
    demotes.append(alias_id)

# Discogs credits.
credit_updates = []
for contrib_id, extra in db.execute(
    "SELECT id, extra FROM contribution WHERE source = 'discogs' AND extra IS NOT NULL"
):
    value = json.loads(extra)
    raw = value.get("credited_name") if isinstance(value, dict) else None
    if not isinstance(raw, str) or "credited_name_raw" in value:
        continue
    clean = discogs_names(raw, True)[0]
    if clean == raw:
        continue
    value["credited_name"] = clean
    value["credited_name_raw"] = raw
    # serde_json's own form: sorted keys, compact.
    credit_updates.append(
        (json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False), contrib_id)
    )
    examples.setdefault("discogs credit", []).append(f"{raw!r} -> {clean!r}")

for kind, n in sorted(kinds.items()):
    print(f"{kind}: {n} aliases")
print(f"aliases: {len(demotes)} demoted, {len(inserts)} clean ones added")
print(f"discogs credits: {len(credit_updates)} renamed")
for kind, lines in sorted(examples.items()):
    print(f"\n{kind} (first 8 of {len(lines)}):")
    for line in lines[:8]:
        print(f"  {line}")

if not APPLY:
    print("\ndry run: pass --apply to write")
    sys.exit()

with db:
    db.executemany(
        """INSERT INTO entry_alias (source, identifier, name, locale, extra, "primary", demoted, run_id)
           VALUES (?, ?, ?, NULL, 'null', ?, 0, NULL)""",
        inserts,
    )
    db.executemany(
        """UPDATE entry_alias SET demoted = 1, "primary" = 0 WHERE id = ?""",
        [(i,) for i in demotes],
    )
    db.executemany("UPDATE contribution SET extra = ? WHERE id = ?", credit_updates)
print("\napplied")
