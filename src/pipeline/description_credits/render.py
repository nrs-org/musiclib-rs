"""One video as the model sees it: numbered lines, links and empty lines dropped."""
import re, unicodedata

def render(x, max_lines=160, max_chars=6000):
    # Fancy letters (ᴍɪx, 𝗠𝗶𝘅) become plain ones.
    small = str.maketrans("ᴀʙᴄᴅᴇꜰɢʜɪᴊᴋʟᴍɴᴏᴘʀꜱᴛᴜᴠᴡʏᴢ", "ABCDEFGHIJKLMNOPRSTUVWYZ")
    lines = [x["title"]]
    for l in x["description"].split("\n"):
        l = re.sub(r"[(（]?(https?://|www\.)[^\s)）]+[)）]?", "", unicodedata.normalize("NFKC", l).translate(small))
        l = re.sub(r"([^\w\s])\1{4,}", r"\1", re.sub(r"[ \t\u00ad\u200b]+", " ", l)).strip()
        if len(re.sub(r"[\W_]", "", l)) > 0: lines.append(l)
    lines = lines[:max_lines]
    while sum(map(len, lines)) > max_chars and len(lines) > 2: lines.pop()
    c = x["context"]; known = []
    if c["channel_names"]: known.append("channel's artist: " + " = ".join(dict.fromkeys(c["channel_names"])))
    if c["channel_members"]: known.append("its members: " + ", ".join(c["channel_members"]))
    if c["known_artists_in_text"]: known.append("in the text: " + ", ".join(c["known_artists_in_text"]))
    text = f"Channel: {x['channel']}\n" + "".join(f"Known names, {k}\n" for k in known)
    return text + "\n".join(f"{n}|{l}" for n, l in enumerate(lines)), lines
