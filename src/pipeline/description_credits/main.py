"""The model's messages and the checks on its answers, for one night's videos.

stdin and stdout are JSON; the library is only read.
  {"mode": "prepare", "db": PATH, "videos": [{id, channel, title, description}]}
      -> the videos that name a job, each with the `message` to send
  {"mode": "check", "db": PATH, "items": [...], "answers": {id: [credits]}}
      -> the credit rows, each accepted, held or unchecked
"""
import collections as C, json, re, sqlite3, sys, unicodedata

import checks
from render import render

nk = checks.nk
# What makes a description worth reading.
WORD = re.compile(r"作詞|作曲|編曲|(?<![\w])[詞曲歌唄]\s*[:：/／]|うた\s*[:：]|歌唱|ボーカル|vocal|\bvo\b|lyric|music\s*(?:by|[:：&/])|words?\s*[:：&/]|compos|arrang|written by|songwrit|produced by|\bmix|sung by|covered by|singer|guitar|本家|原曲", re.I)
# A name must stand on its own in the text: "Record" inside "recording" isn't one.
SPLIT = re.compile(r"[\n\t:：/／・,、&＆×()（）\[\]【】「」『』|｜@＠#~〜]| - |\s{2,}|\bfeat\b|さん|様")
WORDS = set("record recording chorus vocal vocals music lyrics movie mix mixing illust illustration original cover guitar bass drums piano arrange arrangement special thanks credits video animation art mastering unknown live official song singer studio time world orange lights".split())


def said(text):
    text = unicodedata.normalize("NFKC", text)
    parts = SPLIT.split(text)
    # Only Japanese words count without a separator: "is" and "SEE" are artists too.
    parts += [w for p in parts for w in p.split() if not w.isascii()]
    return {nk(p): p.strip() for p in parts if len(nk(p)) > 1 and nk(p) not in WORDS}


def context(db, videos):
    """The names the model is given: the channel's, its members', and artists
    whose name is in the text."""
    m = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    par = {}

    def root(x):
        while par.get(x, x) != x:
            x = par[x]
        return x

    for a, b in m.execute("select entry_a,entry_b from entry_relation where kind='same_identity' and enabled=1"):
        par[root(a)] = root(b)
    pair = {i: root(e) for i, e in m.execute("select identifier,entry_id from entry_source")}
    artists = {root(e) for e, in m.execute("select id from entry where entry_type='artist'")}
    names = C.defaultdict(dict)
    for i, n in m.execute('select identifier,name from entry_alias order by "primary" desc'):
        if i in pair and pair[i] in artists and len(nk(n)) > 1:
            names[pair[i]].setdefault(nk(n), re.sub(r" - Topic$", "", n))
    by_name = C.defaultdict(set)
    for a, known in names.items():
        for n in known:
            by_name[n].add(a)
    members = C.defaultdict(list)
    for i, x in m.execute("select identifier,track_extra from entry_source where track_extra like '%\"members\"%'"):
        members[pair[i]] += [y["name"] for y in json.loads(x)["members"]]
    uploader = {}
    credited = set()
    for i, ai, r, s in m.execute("select identifier,artist_identifier,role,source from contribution"):
        if i not in pair or ai not in pair:
            continue
        if s == "youtube":
            uploader[i] = pair[ai]
            credited.add(pair[ai])
        elif s == "musicbrainz" and r in ("composer", "lyricist", "arranger", "vocal", "writer"):
            credited.add(pair[ai])
    for v in videos:
        up = uploader.get("https://youtu.be/" + v["id"])
        here = said(v["title"] + "\n" + v["description"])
        inside = {here[n] for n in here for a in by_name.get(n, ()) if a != up and a in credited}
        v["context"] = {"channel_names": list(names[up].values())[:6] if up else [],
                        "channel_members": members[up][:12] if up else [],
                        "known_artists_in_text": sorted(inside)[:25]}
    return videos


def prepare(req):
    videos = [v for v in req["videos"] if WORD.search(unicodedata.normalize("NFKC", v["description"]))]
    return [v | {"message": render(v)[0]} for v in context(req["db"], videos)]


def check(req):
    who = checks.aliases(req["db"])
    rows = []
    items = {x["id"]: x | {"entry": None} for x in req["items"]}
    for i, credits in sorted(req["answers"].items()):
        rows += sorted(checks.check(items[i], credits, who), key=lambda q: q["line"])
    checks.backing(rows, items)
    return [{k: row[k] for k in ("id", "line", "text", "label", "kinds", "name", "of", "status")} for row in rows]


if __name__ == "__main__":
    req = json.load(sys.stdin)
    json.dump({"prepare": prepare, "check": check}[req["mode"]](req), sys.stdout, ensure_ascii=False)
