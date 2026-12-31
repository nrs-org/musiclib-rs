"""The checks on the model's answers, as ../credit-extraction/checks.py of the
first run made them; main.py runs them. Change them there and here together.
"""
import collections as C, re, sqlite3, unicodedata
from render import render

MUSIC = ("composer", "lyricist", "arranger", "vocal", "writer", "original_artist")
nfkc = lambda s: unicodedata.normalize("NFKC", s)
nk = lambda s: re.sub(r"[\W_]", "", nfkc(s).casefold())
rx = lambda s: re.compile(s, re.I)

# What a label must say for each job, after the phrases in NOT are taken out of it.
SAYS = {
    "composer": rx(r"作曲|作編曲|作詞曲|詞曲|作詞曲編|(?<![編原選楽作戯])曲(?!名|目|順|数)|楽曲|音楽|さっきょく|さくへんきょく|compos(?!it(?!ion))|\bcomp\b|作・編曲|music|musik|melody|\btune\b|sáng tác|sang tac|nhạc|pencipta lagu|작곡"),
    "lyricist": rx(r"作詞|(?<![訳])詞|さくし|lyric|lilic|liric|\bwords?\b(?!\s*design)|\blời\b|\blirik|작사"),
    "arranger": rx(r"編曲|作詞曲編|へんきょく|アレンジ|arr?[ae]n?g|\barran\b|hòa âm|hoà âm|phối khí|편곡"),
    "vocal": rx(r"歌|唄|うた|ボーカル|ヴォーカル|ボカル|vo[ck]al|\bvox(al)?\b|\bsing\b|\bv\.?a\b|\bvo\b|(?<![a-z])vo\.|singer|sung|singing|\bc\.?v\b|cover(ed|d)?\s*(vocal|by)|perform|アーティスト|artist|ca sĩ|ca sỹ|thể hiện|trình bày|출연|노래|보컬|\brap\b|ラップ(?!\w*(リリック|詞))|パート|\bparts?\b|役|\bcover\b(?!\s*(art|piano|arr|illust|design|photo|jacket|image|video|movie|mix|inst))|biểu diễn|trình diễn"),
    "writer": rx(r"writ|作家"),
    "original_artist": rx(r"本家|原曲|元曲|原作|original|orignal|origianl|オリジナル|\borig\b|\bog\b|gốc"),
}
NOT = {
    "composer": rx(r"music\s*(video|movie|producer|production|direct\w*|co-?ordinat\w*|arrang\w*|program\w*|editor|label|publish\w*|supervis\w*|studio)|音楽\s*(制作|プロデュ|監督|ディレク|出版|協力|編集)\w*|(movie|video|mv|映像|動画)\s*[&＆/・,]\s*composit\w*|composite?\b|楽曲\s*(提供元|制作協力|協力|管理|使用|情報)|選曲|(作詞)?作曲手伝い|nhạc cụ|sản xuất âm nhạc|giám đốc âm nhạc"),
    "lyricist": rx(r"lyrics?\s*(video|movie|motion|design\w*|animation|mv|translat\w*|vid)|歌詞\s*(翻訳|動画|デザイン|カード|訳)|assistant[\w\s]*lyrics?|作詞(作曲)?手伝い|訳詞|リリック\s*(ビデオ|デザ|モー)\w*|translat\w*[\w\s]*lyrics?|lời\s*việt"),
    "arranger": rx(r"(vocal|chorus|歌唱|ボーカル|orchestra|keyboard|弦|strings?|brass|horns?|コーラス|ストリングス|ブラス|rhythm)\s*(section\s*)?(arrang\w*|編曲|アレンジ)|arrang\w*\s*(drum|support)\w*"),
    "writer": rx(r"(script|screen|scenario|story)[\s\-]*(writ\w*|board\w*)|writ\w*\s*[/&]\s*story\w*"),
    "vocal": rx(r"(vocal|vo\.?|voice|ボーカル|ヴォーカル|歌|歌唱)\s*&?\s*(direct\w*|(?<!& )edit\w*|arr?a?n?g\w*|rec\b|rec\.|record\w*|engineer\w*|tuning|tune\b|produc\w*|program\w*|synth\w*|ディレク\w*|エディ\w*|編集|録音|レコ\w*|収録|指導|調声|調教)|(vocaloid|ボカロ|ボーカロイド)?\s*(調声|調教)|歌詞|歌録り|(back\w*|sub|guide|仮)\s*(vocal|vo\b|歌)\w*|off\s*vocal|歌唱\s*(指導|協力)|edit\w*\s*vocal|(instrumental|cover|jacket|visual|main|cg|3d|2d|technical|vfx|fx|make-?up|background|bg|lighting|concept|storyboard|motion|layout)\s*artist"),
}
# "Vo.Mix: X" sang and mixed when X is the singer, and mixed the voice when not.
VOMIX = rx(r"(vocals?|vo|ボーカル|歌)[\s.]*(mix|ミックス)")
JOB = rx(r"作詞|作曲|編曲|歌唱|[詞曲歌唄絵]\s*(?=[:/_|-])|本家|原曲|original|lyric|words\b|music\b|compos|arrang|アレンジ|vocal|ボーカル|\bvo\b|singer|chorus|コーラス|\bcho\b|\bmix|ミックス|master|マスタリング|\brec\b|record|engineer|エンジニア|guitar|ギター|\bgt\b|bass|ベース|\bba\b|drum|ドラム|\bdr\b|piano|ピアノ|\bpf\b|keyboard|violin|strings|\binst|illust|イラスト|\bart\b|movie|動画|映像|video|animat|アニメ|design|デザイン|logo|ロゴ|produc|プロデュ|direct|ディレクター|監督|editor|編集|translat|翻訳|字幕|thumbnail|サムネ|encod|エンコ|special thanks|協力|制作|staff|スタッフ|choreo|振付")
COMPANY = rx(r"株式会社|合同会社|有限会社|\(株\)|㈱|\binc\b|\bllc\b|\bltd\b|\bcorp\b|co\.,|gmbh|\brecords?\b|レコード|レーベル|エンタ[ーテ]\w*メント|entertainment|\bstudios?\b|スタジオ|ミュージックパブリ|music publish|publishing|出版|製作委員会|制作委員会|事務所|production(?!\w*\s*i\.g)|プロダクション|\bmusic (?:group|japan)\b")
SYNTH = {nk(s) for s in "初音ミク Hatsune Miku Miku ミク 鏡音リン 鏡音レン リン レン 鏡音リン・レン 巡音ルカ KAITO MEIKO GUMI 可不 KAFU IA 重音テト Kasane Teto 星界 裏命 狐子 羽累 flower v_flower v4flower 結月ゆかり 音街ウナ 歌愛ユキ 足立レイ 知声 ナースロボ_タイプT 小春六花 花隈千冬 夏色花梨 ONE MAYU 心華 Lily 神威がくぽ 氷山キヨテル 猫村いろは 歌唱シンセ".split()}
SMALL = rx(r"(様|さま|さん|ちゃん|くん|君|氏|先生|殿)$")
TRACK = re.compile(r"^\W*(?:(?:m|tr|track|disc)?[\s.\-_]*\d{1,2}\s*[.,、:：)）\]】|｜\-・ 　]|[①-⑳])\s*(\S.*)$", re.I)
latin = lambda s: bool(re.search(r"[a-z]", nfkc(s), re.I)) and not re.search(r"[^\x00-\u036f\u1e00-\u206f]", nfkc(s))

KANA = {}
for row in """a アイウエオ aiueo|k カキクケコ|s サシスセソ|t タチツテト|n ナニヌネノ|h ハヒフヘホ|m マミムメモ|r ラリルレロ|g ガギグゲゴ|z ザジズゼゾ|d ダヂヅデド|b バビブベボ|p パピプペポ""".split("|"):
    c, kana, *_ = row.split()
    for k, v in zip(kana, "aiueo"): KANA[k] = ("" if c == "a" else c) + v
KANA |= dict(zip("シチツフジヂヅヤユヨワヲンヴ", "shi chi tsu fu ji ji zu ya yu yo wa o n vu".split())) | dict(zip("ァィゥェォャュョ", "a i u e o ya yu yo".split()))
def romaji(s):
    """Kana titles only, long vowels dropped: きゅうくらりん -> kyukurarin. None if anything else is in it."""
    out = ""
    s = "".join(chr(ord(c) + 0x60) if "ぁ" <= c <= "ゖ" else c for c in nfkc(s))
    for i, c in enumerate(re.sub(r"[^\w]|_", "", s)):
        if c in "ャュョ": out = out[:-1] + ("" if out[-2:-1] and out[-3:-1] in ("sh", "ch") or out[-2:-1] == "j" else "y") + KANA[c][1]
        elif c == "ー" or c == "ッ": continue
        elif c in KANA: out += KANA[c]
        elif c.isascii(): out += c.lower()
        else: return None
    return squash(out)
squash = lambda s: re.sub(r"(.)\1+", r"\1", re.sub(r"ou|oo|oh(?![aiueo])", "o", re.sub("uu", "u", re.sub(r"[^a-z0-9]", "", s.lower()))))

# Who has which names, to see that two spellings are one person.
def aliases(db):
    m = sqlite3.connect(f"file:{db}?mode=ro", uri=True)
    par = {}
    def root(x):
        while par.get(x, x) != x: x = par[x]
        return x
    for a, b in m.execute("select entry_a,entry_b from entry_relation where kind='same_identity' and enabled=1"): par[root(a)] = root(b)
    who = C.defaultdict(set)
    for e, n in m.execute("select s.entry_id,a.name from entry_alias a join entry_source s on s.source=a.source and s.identifier=a.identifier join entry e on e.id=s.entry_id where e.entry_type='artist'"):
        if nk(n): who[nk(n)].add(root(e))
    return who

SEP = r"\s*[:：/／|｜_＿\-–—―…・▶▷→⇒=❐❏]\s*"
def title_parts(title):
    """The song's own name, as far as the title shows it: what's in 「」, else what's before the first / or -."""
    t = nfkc(title); quoted = re.findall(r"[「『](.+?)[」』]", t)
    t2 = re.sub(r"[【\[〖].*?[】\]〗]", " ", t)
    first = re.split(r"\s*[/|]\s*|\s+[-–—~〜]\s+|\s(?:feat|ft)\.?\s|\bcover|\(|歌ってみた|を歌", t2.strip(), maxsplit=1, flags=re.I)[0]
    return [p for p in [*quoted, first] if nk(p)]

def strip_label(label, kind):
    """The label without phrases that are another job, and its remains if it still says kind."""
    return NOT[kind].sub(" ", label) if kind in NOT else label

def where(lines, c):
    """(line with the name, position in it), looking below the cited line if it's a heading; None if it's nowhere."""
    n, name = c["line"], nfkc(c["name"]).strip()
    if not name or not 0 <= n < len(lines): return None
    for at in [n, *range(n + 1, min(n + 13, len(lines))), *range(n - 1, max(n - 3, -1), -1)]:
        p = lines[at].casefold().find(name.casefold())
        if p >= 0: return at, p
        if nk(name) and nk(name) in nk(lines[at]): return at, -1
    return None

def label_at(lines, role, at, p):
    """(line, start) of the label nearest above or before the name; the label may also follow it on the same line."""
    want = nk(role)
    if not want: return None
    flat = lambda s: "".join(c if c.isalnum() else " " for c in nfkc(s).casefold())
    pat = re.compile(r"[\W_]*".join(map(re.escape, want)))
    for n in range(at, max(-1, at - 31), -1):
        hits = [h.start() for h in pat.finditer(flat(lines[n]))]
        if n == at and p >= 0: hits = [h for h in hits if h < p] or hits
        if hits: return n, hits[-1]
    return None

def ends_whole(line, p, name):
    """False when the name was cut out of a longer word."""
    if p < 0: return True
    before, after = line[p - 1:p], line[p + len(name):p + len(name) + 1]
    word = lambda a, b: a.isalnum() and b.isalnum() and a.isascii() and b.isascii()
    if before and word(before, name[0]) or after and word(name[-1], after): return False
    kata = lambda ch: "ァ" <= ch <= "ー" and ch != "・"; kan = lambda ch: "一" <= ch <= "鿿"
    rest = line[p + len(name):]
    if after and (kata(name[-1]) and kata(after) or kan(name[-1]) and kan(after) and not re.match(r"様|氏|先生|君|殿|歌|作|編", rest)): return False
    if before and (kata(name[0]) and kata(before) or kan(name[0]) and kan(before) and not re.search(r"(曲|詞|歌|唄|絵|画|像|唱|家)$", line[:p])): return False
    return True

def rule_lines(lines):
    """Clear `label: names` lines, by kind: (line, kinds, label, names)."""
    for n, l in enumerate(lines[1:], 1):
        if len(l) > 160: continue
        # Several of them on one line: 作詞:A 作曲:B 編曲:C
        cut = [m for m in re.finditer(r"(?:^|(?<=[\s/)）]))[^\w\s]*([^\s:：][^:：]{0,40}?)\s*[:：]\s*(?=\S)", l) if JOB.search(m[1])]
        for m, nxt in zip(cut, [*cut[1:], None]):
            label = re.split(r"\s{1,}(?=\S*$)", m[1])[-1] if m.start() and not re.search("[&＆/・,]", m[1]) else m[1]
            label = re.split(r"[」』】]", label)[-1]
            kinds = [k for k in ("composer", "lyricist", "arranger", "vocal") if SAYS[k].search(strip_label(label, k))]
            if not kinds or SAYS["original_artist"].search(label): continue
            if "vocal" in kinds and VOMIX.search(label): kinds.remove("vocal")
            names = re.sub(r"[(（].*?([)）]|$)|https?\S+|@[\w.]+|\b(?:mylist|user|co|sm)/?\d+\S*|#\S+", "", l[m.end():nxt.start() if nxt else None])
            names = [SMALL.sub("", x.strip()).strip() for x in re.split(r"\s*[、,/&＆×]\s*|\s{2,}", names)]
            if kinds: yield n, kinds, label, [x for x in names if nk(x)]

def song_blocks(lines, title):
    """Line -> the numbered track it stands under. Only for texts that list two tracks or more."""
    out = {}; now = None; count = 0
    for n, l in enumerate(lines[1:], 1):
        m = TRACK.match(l)
        if m and re.search(r"[^\W\d]", m[1]) and not re.match(r"\d{1,2}[/:.]\d", l): now = m[1]; count += 1
        if now: out[n] = now
    return out if count > 1 else {}

# Labels of the people who made the video, and of those who made the song.
VISUAL = rx(r"animat|movie|video|illust|direct|design|映像|動画|イラスト|アニメ|デザイン|監督")
SONG = rx(r"詞|曲|lyric|arrang|vocal|music|sound")

def compositing(x, lines, label_line):
    """"Composition" between lines of the video's staff is compositing, when
    another line already says who composed."""
    if not any("composer" in kinds and nk(label) != "composition" for _, kinds, label, _ in rule_lines(lines)): return False
    label_of = lambda l: (m := re.match(r"^\W*([^:：]{1,40}?)\s*[:：]", nfkc(l))) and m[1]
    for block in re.split(r"\n\s*\n", x["description"].replace("\r", "")):
        block = [l for l in block.split("\n") if nk(l)]
        at = next((i for i, l in enumerate(block) if nk(l) == nk(label_line)), None)
        if at is None: continue
        near = [s for l in [*block[max(at - 1, 0):at], *block[at + 1:at + 2]] if (s := label_of(l))]
        return any(VISUAL.search(s) for s in near) and not any(SONG.search(s) for s in near)
    return False

def check(x, credits, who):
    lines = render(x)[1]; title = lines[0]; ctx = x["context"]
    own = {nk(n) for n in [*ctx["channel_names"], *ctx["channel_members"], x["channel"]]}
    known = own | {nk(n) for n in ctx["known_artists_in_text"]}
    songs = title_parts(title); tracks = song_blocks(lines, title)
    in_title = lambda t: any(len(nk(s)) > 1 and nk(s) in nk(t) or nk(s) == nk(re.sub(r"\(.*", "", nfkc(t))) for s in songs)
    cover = bool(re.search(r"cover|歌ってみた|歌いました|歌わせて|カバー", nfkc(title), re.I))
    bare = lambda s: "".join(ch for ch in unicodedata.normalize("NFD", nfkc(s)) if not unicodedata.combining(ch)).replace("đ", "d").replace("Đ", "D")
    def one(a, b):
        if nk(a) == nk(b) or who.get(nk(a), set()) & who.get(nk(b), set()): return True
        if latin(a) and latin(b): return nk(bare(a)) == nk(bare(b))
        a, b = (a, b) if latin(a) else (b, a)
        return latin(a) and (romaji(b) or "") == squash(a) != ""
    plain = lambda label: nk(label) in {"music", "musicby", "song", "songby", "曲", "楽曲", "音楽"}
    is_title = lambda name: next((s for s in songs if nk(s) == nk(name) or latin(name) and not latin(s) and len(squash(name)) > 4 and (q := romaji(s)) and (squash(name) in q or q in squash(name))), None)
    # Credits after the whole list, given once, are for the title's song or for all of them.
    said = C.Counter(k for _, kinds, _, _ in rule_lines(lines) for k in kinds)
    elsewhere = lambda at, k: at in tracks and not in_title(tracks[at]) and not (said[k] < 2 and any(in_title(t) for t in tracks.values()))
    rows = []
    for c in credits:
        name = nfkc(c["name"]).strip(); spot = where(lines, c); music = [k for k in c["kinds"] if k in MUSIC]; other = [k for k in c["kinds"] if k not in MUSIC]
        base = {"id": x["id"], "entry": x["entry"], "line": spot[0] if spot else c["line"], "text": lines[spot[0] if spot else c["line"]] if 0 <= (spot[0] if spot else c["line"]) < len(lines) else "",
                "label": c["role"], "name": c["name"], "of": c["of"]}
        def add(kinds, status, reason=""):
            if kinds: rows.append(base | {"kinds": kinds, "status": status, "reason": reason, "at": lab})
        lab = None
        if not spot: add(c["kinds"], "held", "the name isn't on the cited line or below it"); continue
        at, p = spot; line = lines[at]
        add(other, "unchecked")
        if not music: continue
        found = label_at(lines, c["role"], at, p)
        if not found: add(music, "held", "the label isn't in the text near the name"); continue
        ln, ls = found; lab = ln
        # The label as the line has it, up to its separator: the model may have shortened "Vocal Director" to "Vocal".
        tail = lines[ln][ls: p if ln == at and p > ls else None]
        ext = c["role"] + " ¦ " + re.split(r"[:：]", tail)[0][:max(60, len(c["role"]) + 15)]
        if ln == at and p > ls: between = lines[ln][ls + len(c["role"]):p]; seps = [m for m in JOB.finditer(between) if re.match(r"[^\w]*[:：]", between[m.end():]) or re.match(r"\s*by\b", between[m.end():], re.I)]
        else: seps = []
        why = None
        if at == 0 and len(nk(c["role"])) < 1: why = "no label"
        elif re.fullmatch(r"me|myself|自分|私|俺|僕|本人|まぜ|うた|え|えんこ|mix|vocals?|music|lyrics?|unknown|不明|n/?a|various.*", name, re.I): why = "not a name"
        elif not ends_whole(line, p, name): why = "the name is cut out of a longer word"
        elif seps: why = "another label stands between the label and the name"
        elif ln < at:
            mid = [l for l in lines[ln + 1:at] if (m := re.match(r"^[^\w]*([^:：]{1,40}?)\s*[:：]", l)) and JOB.search(m[1])]
            own_label = re.match(r"^[^\w]*([^:：]{1,40}?)\s*[:：]\s*\S", line)
            head = [l for l in lines[ln + 1:at] if len(l) < 30 and re.match(r"^[\W_]*\S", l) and JOB.search(l) and re.search(r"[】:：■▼◆●]", l)]
            if (mid or head) and "original_artist" not in music: why = "another label stands between the label and the name"
            elif own_label and JOB.search(own_label[1]) and p >= own_label.end(1) and not re.search(r"\bc\.?v\b", own_label[1], re.I): why = "the name has another label on its own line"
        good, bad = [], C.defaultdict(list)
        for k in music:
            if why: bad[why].append(k); continue
            if k == "vocal" and nk(c["role"]) in ("song", "songby") and (nk(name) in SYNTH or any(one(name, o) for o in own)): good.append(k); continue
            if k == "original_artist" and cover and len(nk(c["role"])) > 1 and nk(c["role"]) in nk(title):
                m = re.match(r"\s*[(（]([^)）]+)[)）]", line[p + len(name):]) if p >= 0 else None
                if m and any(nk(q["name"]) == nk(m[1]) for q in credits): bad["a character, not the voice"].append(k)
                else: good.append(k)
                continue
            if k == "composer" and nk(c["role"]) == "composition" and compositing(x, lines, lines[ln]): bad["'Composition' among the video's staff: compositing?"].append(k); continue
            if k == "composer" and re.fullmatch(r"\W*original\s*(music|song|曲)(\s*(by|from))?\W*", c["role"], re.I): bad["'Original music' may only name the original's performer"].append(k); continue
            if not SAYS[k].search(strip_label(ext.split(" ¦ ")[0], k)) or k in NOT and not SAYS[k].search(strip_label(ext.split(" ¦ ")[1], k)) and NOT[k].search(ext):
                song = k == "composer" and re.search(r"\bsong\b", c["role"], re.I)
                if song and re.search(r"lyric|arrang|mix|作詞|編曲", c["role"], re.I): good.append(k); continue
                bad["'Song' doesn't say who composed it" if song else "the label doesn't say this job"].append(k); continue
            if k == "vocal" and VOMIX.search(c["role"]) and not re.search(r"(vocals?|vo|歌)\s*[/&,・＆+]\s*(mix|ミックス)", nfkc(c["role"]), re.I) and not any(nk(name) == o or one(name, o) for o in own):
                bad["'Vo.Mix' of someone other than the channel's singer: mixed the voice?"].append(k); continue
            if k in ("composer", "lyricist", "arranger", "vocal") and COMPANY.search(name): bad["a company's name"].append(k); continue
            pre = line[:p] if p > 0 else ""
            if k in ("composer", "lyricist", "arranger") and re.search(r"(?<![a-z])(?:feat|ft|featuring)\b[^/／:：]*$", pre, re.I): bad["it only follows 'feat.'"].append(k); continue
            if k == "vocal" and p >= 0 and re.match(r"\s*[(（\[]\s*(c\.?v|v\.?a)\b", line[p + len(name):], re.I): bad["a character, not the voice"].append(k); continue
            if k in ("composer", "lyricist", "arranger"):
                t = is_title(name)
                sung = any(nk(q["name"]) == nk(name) and q is not c for q in credits)
                if t and plain(c["role"]) and not sung and (nk(t) != nk(name) or nk(name) not in known or re.search(r"[「『]" + re.escape(t) + r"[」』]", nfkc(title))): bad["the song's own title"].append(k); continue
            if k in ("composer", "lyricist", "arranger", "vocal"):
                if elsewhere(at, k) and not re.search(r"(?<!\w)vocal|歌唱|^\W*歌", c["role"], re.I): bad["it stands under another song of a track list"].append(k); continue
                if k == "vocal" and c["of"] == "original" and any(nk(name) == o or one(name, o) for o in own): bad["marked as the original's singer, but it's the channel's own"].append(k); continue
                if k == "vocal" and c["of"] == "this" and cover and nk(name) in SYNTH and nk(name) not in nk(title): bad["a vocal synth on a cover: the original's singer?"].append(k); continue
            if k == "vocal" and ln == at and p > 0 and re.search(re.escape(c["role"]) + r"\s*[(（]$", line[:p], re.I) and any(q["line"] == at + 1 and nk(q["role"]) == nk(c["role"]) for q in credits): bad["the part's name, not the singer below it"].append(k); continue
            good.append(k)
        for w, ks in bad.items(): add(ks, "held", w)
        add(good, "accepted")

    # A heading with a company below it lists staff, not writers.
    staff = {r["at"] for r in rows if r["reason"] == "a company's name" and r["at"] != r["line"]}
    for r in rows:
        if r["status"] == "accepted" and r["at"] in staff and {"composer", "lyricist", "arranger"} & set(r["kinds"]): r |= {"status": "held", "reason": "in a list of staff and companies"}

    # One singer of the block is the channel's own, so the block isn't about the original.
    ours = {r["at"] for r in rows if r["reason"].startswith("marked as the original's")}
    for r in rows:
        if r["status"] == "accepted" and r["of"] == "original" and r["at"] in ours and "vocal" in r["kinds"]: r |= {"status": "held", "reason": "marked as the original's singer, but it's the channel's own"}

    # The same job stated on separate lines: another spelling, or other songs.
    for k in ("composer", "lyricist", "arranger", "vocal"):
        groups = C.defaultdict(list)
        for r in rows:
            if r["status"] == "accepted" and k in r["kinds"]: groups[r["at"]].append(r)
        def hold(r, why):
            r["kinds"] = [q for q in r["kinds"] if q != k]
            rows.append(r | {"kinds": [k], "status": "held", "reason": why})
        kept = []
        flat = sorted((r for g in groups.values() for r in g), key=lambda r: (r["of"] != "this" and k == "vocal", latin(r["name"]), r["line"]))
        for r in flat:
            twin = next((q for q in kept if one(q["name"], r["name"].lstrip("@")) and (q["line"] != r["line"] or latin(q["name"]) != latin(r["name"]) or nk(q["name"]) == nk(r["name"]))), None)
            if twin: hold(r, f"duplicate: {twin['name']} again")
            else: kept.append(r)
        left = C.defaultdict(list)
        for r in kept: left[r["at"]].append(r)
        if k in ("composer", "lyricist") and len(left) > 1:
            # "Music X" at the top, then a proper list: X is a Latin spelling, the original's performer or the song's title.
            for a in list(left):
                if len(left) > 1 and a <= 3 and plain(left[a][0]["label"]) and all(latin(r["name"]) for r in left[a]):
                    for r in left.pop(a): hold(r, f"the credits below say {', '.join(q['name'] for b in left for q in left[b])}: another spelling, or the song's title?")
            # Different labels close together share the work, and so do names line by line under each other; the same label twice further apart is two songs.
            labels = [nk(g[0]["label"]) for g in left.values()]
            if len(left) > 1 and max(left) - min(left) >= len(left) and (len(set(labels)) < len(labels) or max(left) - min(left) > 8):
                for g in left.values():
                    for r in g: hold(r, f"different people are given as {k} on separate lines: several songs?")
    rows = [r for r in rows if r["kinds"]]
    # A unit's whole list under a video whose title names the few who sing in it.
    for at in {r["at"] for r in rows if r["status"] == "accepted" and "vocal" in r["kinds"]}:
        block = [r for r in rows if r["at"] == at and r["status"] == "accepted" and "vocal" in r["kinds"]]
        there = [r for r in block if len(nk(r["name"])) > 1 and nk(r["name"].lstrip("@")) in nk(title)]
        if len(block) > 8 and 2 <= len(there) < len(block) / 2:
            for r in block:
                if r not in there: r |= {"status": "held", "reason": "the title names only some of this list as its singers"}

    # Clear lines the model skipped.
    for n, kinds, label, names in rule_lines(lines):
        if n in tracks and not in_title(tracks[n]): continue
        for name in names:
            if plain(label) and is_title(name): continue
            miss = [k for k in kinds if not any(k in r["kinds"] and (nk(r["name"]) in nk(name) or nk(name) in nk(r["name"]) or one(r["name"], name)) for r in rows)]
            if miss: rows.append({"id": x["id"], "entry": x["entry"], "line": n, "text": lines[n], "label": label, "name": name, "of": "this", "kinds": miss, "status": "held", "reason": "not from the model: a plain `label: name` line it left out", "at": n})
    return rows

COVER = rx(r"cover|歌ってみた|カバー")
PLAIN = {"music", "musicby", "音楽"}
def backing(rows, T):
    """"Music: X" can be who made a cover's backing track. Held when X does that on three covers or more, most of X's "Music" lines are on covers, and no text says they wrote a song in clearer words than "Music"."""
    makes = C.defaultdict(set); writes = set(); on = C.defaultdict(list)
    for r in rows:
        if r["status"] == "held": continue
        n, cover = nk(r["name"]), bool(COVER.search(nfkc(T[r["id"]]["title"])))
        if {"composer", "lyricist"} & set(r["kinds"]):
            if nk(r["label"]) in PLAIN: on[n].append(cover)
            else: writes.add(n)
        elif cover and re.search(r"inst|オケ|音源|^\W*mix|arrang", r["label"], re.I): makes[n].add(r["id"])
    for r in rows:
        n = nk(r["name"])
        if r["status"] == "accepted" and "composer" in r["kinds"] and nk(r["label"]) in PLAIN and len(makes[n]) > 2 and sum(on[n]) * 2 > len(on[n]) and n not in writes:
            r |= {"status": "held", "reason": "'Music' by someone known only for making covers' backing tracks"}
